// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! Copying or moving a VM from one Mac to another.
//!
//! The Atrium it is asked of carries it: it reads from the one Atrium and writes to the other, either
//! of which may be itself. So neither has to know the other, and a VM can be brought as well as sent.
//! What each does is a part of its API that an administrator's key is needed for: `send` lists the
//! VM's definition and files and gives their pieces, `receive` takes them.
//!
//! A piece is asked for by its number, so a connection that breaks goes on where it was. Holes are not
//! sent. The VM is in the other library whole or not at all, and the one moved goes to the Trash only
//! after that.

use std::collections::HashMap;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Component, Path};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail, ensure};
use axum::body::Bytes;
use axum::extract::{Path as At, State};
use axum::http::{Extensions, HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};
use tempfile::TempDir;
use toml_edit::{DocumentMut, value};

use crate::access::{ROLE, Role, Who};
use crate::backups::Awake;
use crate::clone;
use crate::control::{Control, Refusal};
use crate::keys::random_token;
use crate::mac::free_space;
use crate::server::{Failure, Shared, blocking, sender};
use crate::servers::{self, Line};
use crate::{settings, snapshots};

/// How much is sent at once. It is not to be more than `servers` takes for an answer, nor take a slow
/// connection longer than it waits for one.
pub const PIECE: u64 = if cfg!(test) { 64 << 10 } else { 2 << 20 };
/// The most of a request: a piece, or the list of them all.
pub const LARGEST: usize = 5 << 20;
/// The most pieces of one VM: 16 TiB of them.
const MOST: u64 = 1 << 23;
/// How long a connection may be gone before it is given up.
const GONE: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 600 });
/// How long a side waits for the next request before it takes the other for gone.
const IDLE: Duration = Duration::from_secs(1800);
const SENDING: &str = ".sending-";
const RECEIVING: &str = ".receiving-";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Part {
    /// Its place in the VM's folder.
    place: String,
    size: u64,
    /// The pieces that have something in them: the first, and how many.
    data: Vec<(u64, u64)>,
}

/// What a VM is made of.
#[derive(Debug, Serialize, Deserialize)]
struct Made {
    definition: String,
    system: Option<String>,
    files: Vec<Part>,
}

impl Made {
    /// How many pieces there are to copy, if the list makes sense: another server made it.
    fn pieces(&self) -> Result<u64> {
        let mut all: u64 = 0;
        for file in &self.files {
            let mut at = 0;
            for &(from, count) in &file.data {
                let end = from.checked_add(count);
                let end = end.filter(|end| *end <= file.size.div_ceil(PIECE));
                let end = end.filter(|_| from >= at && count > 0);
                at = end.context("The list of the VM's files makes no sense.")?;
                all = all.saturating_add(count);
            }
        }
        ensure!(all <= MOST, "The VM is too large to copy.");
        Ok(all)
    }
}

#[derive(Serialize, Deserialize)]
pub struct ToSend {
    vm: String,
    cdroms: bool,
    moving: bool,
}

#[derive(Serialize, Deserialize)]
pub struct Sending {
    token: String,
    #[serde(flatten)]
    made: Made,
}

#[derive(Serialize, Deserialize)]
pub struct ToReceive {
    name: String,
    moving: bool,
    #[serde(flatten)]
    made: Made,
}

#[derive(Serialize, Deserialize)]
pub struct Receiving {
    token: String,
}

#[derive(Serialize, Deserialize)]
pub struct ToEnd {
    /// That all of it is there: to put the VM in the library, or to move the original to the Trash.
    done: bool,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Ended {
    id: Option<String>,
}

/// A VM being sent.
struct Out {
    vm: String,
    files: Vec<(File, u64)>,
    /// It is not started while it is read in place, or if it is to go.
    hold: Option<File>,
    _aside: Option<TempDir>,
    _awake: Awake,
}

/// A VM being received.
struct In {
    asked: ToReceive,
    making: TempDir,
    files: Vec<(File, u64)>,
    _awake: Awake,
}

enum Side {
    Out(Out),
    In(In),
    /// What came of it, for a request whose answer was lost.
    Over(Option<String>),
}

struct Session {
    side: Mutex<Side>,
    used: Mutex<Instant>,
}

/// What this Atrium sends and receives, and what it carries.
#[derive(Default)]
pub struct Transfers {
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    /// Those to be given up, by their tasks.
    stop: Mutex<HashMap<i64, Arc<AtomicBool>>>,
}

fn held<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Transfers {
    fn keep(&self, side: Side) -> Result<String> {
        let token = random_token()?;
        let session = Session {
            side: Mutex::new(side),
            used: Mutex::new(Instant::now()),
        };
        held(&self.sessions).insert(token.clone(), Arc::new(session));
        Ok(token)
    }

    fn get(&self, token: &str) -> Result<Arc<Session>, Refusal> {
        let session = held(&self.sessions).get(token).cloned();
        let session = session.ok_or(Refusal::Unknown)?;
        *held(&session.used) = Instant::now();
        Ok(session)
    }

    /// Forget those nobody asks about any more.
    fn clear(&self) {
        held(&self.sessions).retain(|_, s| held(&s.used).elapsed() < IDLE);
    }
}

/// Look now and then for transfers that were left.
pub fn clear_left(app: Arc<Shared>) {
    std::thread::spawn(move || {
        loop {
            app.transfers.clear();
            std::thread::sleep(Duration::from_secs(60));
        }
    });
}

/// What an Atrium that was killed left in the library. One that is under way was written to lately.
fn clear_unfinished(library: &Path) {
    for entry in std::fs::read_dir(library).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let old = entry.metadata().and_then(|m| m.modified()).is_ok_and(|at| {
            let age = SystemTime::now().duration_since(at);
            age.is_ok_and(|age| age > Duration::from_secs(7 * 86_400))
        });
        if old && (name.starts_with(SENDING) || name.starts_with(RECEIVING)) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// The pieces of a file that are not holes.
fn pieces(file: &File, size: u64) -> Vec<(u64, u64)> {
    let seek = |from: u64, whence| {
        // SAFETY: `file` owns the descriptor for as long as the call lasts.
        let at = unsafe { libc::lseek(file.as_raw_fd(), from as libc::off_t, whence) };
        u64::try_from(at).ok()
    };
    let mut all: Vec<(u64, u64)> = Vec::new();
    let mut at = 0;
    while at < size {
        // Past the last of the data it fails.
        let Some(begin) = seek(at, libc::SEEK_DATA).filter(|b| *b < size) else {
            break;
        };
        let end = seek(begin, libc::SEEK_HOLE).map_or(size, |e| e.clamp(begin + 1, size));
        let (first, last) = (begin / PIECE, (end - 1) / PIECE);
        if let Some((from, count)) = all.last_mut()
            && first <= *from + *count
        {
            let until = (*from + *count).max(last + 1);
            *count = until - *from;
        } else {
            all.push((first, last + 1 - first));
        }
        at = end;
    }
    all
}

fn length(size: u64, piece: u64) -> Option<usize> {
    let left = size.checked_sub(piece.checked_mul(PIECE)?)?;
    (left > 0).then_some(left.min(PIECE) as usize)
}

fn begin_sending(app: &Shared, control: &Control, asked: ToSend) -> Result<Sending, Refusal> {
    let (vm, hold) = control.hold_to_copy(&asked.vm)?;
    let agreed = control.agreed(&vm)?;
    let plan = clone::plan_for_elsewhere(&vm.path, asked.cdroms, agreed)?;
    let library = control.library();
    clear_unfinished(&library);
    // Cloned aside, its files stay as they are while the VM is used again.
    let volume = std::fs::metadata(&library).context("the library")?.dev();
    let aside = match snapshots::shares_blocks(&library) {
        true => Some(
            tempfile::Builder::new()
                .prefix(SENDING)
                .tempdir_in(&library),
        ),
        false => None,
    };
    let aside = aside.transpose().context("making a folder for it")?;
    let (mut files, mut parts, mut in_place) = (Vec::new(), Vec::new(), false);
    for (n, (from, place)) in plan.files.iter().enumerate() {
        let there = std::fs::metadata(from).with_context(|| format!("{}", from.display()))?;
        let mut at = from.clone();
        match &aside {
            Some(aside) if there.dev() == volume => {
                at = aside.path().join(n.to_string());
                clone::copy(from, &at).with_context(|| format!("copying {}", from.display()))?;
            }
            _ => in_place = true,
        }
        let file = File::open(&at).with_context(|| format!("opening {}", from.display()))?;
        let size = file.metadata().context("its size")?.len();
        parts.push(Part {
            place: settings::text_of(place)?.to_string(),
            size,
            data: pieces(&file, size),
        });
        files.push((file, size));
    }
    let token = app.transfers.keep(Side::Out(Out {
        vm: asked.vm,
        files,
        hold: (in_place || asked.moving).then_some(hold),
        _aside: aside,
        _awake: Awake::now(),
    }))?;
    Ok(Sending {
        token,
        made: Made {
            definition: plan.definition.to_string(),
            system: plan.system,
            files: parts,
        },
    })
}

/// One of a file's pieces, or nothing if there is nothing but zeros in it.
fn piece(app: &Shared, token: &str, file: usize, piece: u64) -> Result<Bytes, Refusal> {
    let session = app.transfers.get(token)?;
    let side = held(&session.side);
    let Side::Out(out) = &*side else {
        return Err(Refusal::Unknown);
    };
    let (file, size) = out.files.get(file).ok_or(Refusal::Unknown)?;
    let mut bytes = vec![0; length(*size, piece).ok_or(Refusal::Unknown)?];
    file.read_exact_at(&mut bytes, piece * PIECE)
        .context("reading the VM's disk")?;
    if bytes.iter().all(|b| *b == 0) {
        bytes.clear();
    }
    Ok(bytes.into())
}

fn end_sending(app: &Shared, control: &Control, token: &str, done: bool) -> Result<(), Refusal> {
    let session = app.transfers.get(token)?;
    let mut side = held(&session.side);
    let Side::Out(out) = &mut *side else {
        return Ok(());
    };
    let vm = out.vm.clone();
    // Deleting it takes the lock itself.
    drop(out.hold.take());
    if done {
        control.delete(&vm)?;
    }
    *side = Side::Over(None);
    Ok(())
}

/// Whether a file may be put there: not where limina or Atrium keep what is a VM's own.
fn ensure_place(place: &str) -> Result<()> {
    const TAKEN: [&str; 7] = [
        "vm.toml",
        "state.toml",
        "state.toml.lock",
        "run",
        "logs",
        "snapshots",
        "pipeline-cache.key",
    ];
    let parts: Vec<Component> = Path::new(place).components().collect();
    let plain = parts.iter().all(|c| match c {
        Component::Normal(name) => !name.to_string_lossy().starts_with('.'),
        _ => false,
    });
    let first = parts.first().map(|c| c.as_os_str().to_string_lossy());
    ensure!(
        plain && first.is_some_and(|f| !TAKEN.iter().any(|t| f.eq_ignore_ascii_case(t))),
        "{place:?} is not a place for a VM's file."
    );
    Ok(())
}

fn begin_receiving(
    app: &Shared,
    control: &Control,
    mut asked: ToReceive,
) -> Result<Receiving, Refusal> {
    asked.name = asked.name.trim().into();
    let to = control.place_for_new(&asked.name)?;
    settings::parse(&asked.made.definition)?;
    let needed = asked.made.pieces()? * PIECE;
    let library = to.parent().context("no library")?.to_path_buf();
    std::fs::create_dir_all(&library).context("making the library")?;
    clear_unfinished(&library);
    // A full Mac pauses the VMs that are running.
    if free_space(&library).is_some_and(|free| needed >= free) {
        let gb = needed.div_ceil(1_000_000_000);
        let why = format!("There is not enough room for it there: it takes up to {gb} GB.");
        return Err(Refusal::Conflict(why));
    }
    let making = tempfile::Builder::new()
        .prefix(RECEIVING)
        .tempdir_in(&library)
        .context("making a folder for it")?;
    let bundle = control.make_empty(making.path(), &asked.name)?;
    let mut files = Vec::new();
    for part in &asked.made.files {
        ensure_place(&part.place)?;
        let at = bundle.join(&part.place);
        std::fs::create_dir_all(at.parent().context("no folder")?).context("making a folder")?;
        // What limina made with the empty VM, as its firmware's variables, is the other's instead.
        if clone::STATE.contains(&part.place.as_str()) {
            let _ = std::fs::remove_file(&at);
        }
        let file = File::options().write(true).create_new(true).open(&at);
        let file = file.with_context(|| format!("making {}", part.place))?;
        file.set_len(part.size).context("making a disk")?;
        files.push((file, part.size));
    }
    let token = app.transfers.keep(Side::In(In {
        asked,
        making,
        files,
        _awake: Awake::now(),
    }))?;
    Ok(Receiving { token })
}

fn take(app: &Shared, token: &str, file: usize, piece: u64, bytes: &[u8]) -> Result<(), Refusal> {
    let session = app.transfers.get(token)?;
    let side = held(&session.side);
    let Side::In(to) = &*side else {
        return Err(Refusal::Unknown);
    };
    let (file, size) = to.files.get(file).ok_or(Refusal::Unknown)?;
    let length = length(*size, piece).ok_or(Refusal::Unknown)?;
    if bytes.is_empty() {
        return Ok(());
    }
    if bytes.len() != length {
        return Err(Refusal::Conflict("That is not all of the piece.".into()));
    }
    file.write_all_at(bytes, piece * PIECE)
        .context("writing the VM's disk")?;
    Ok(())
}

/// Put it in the library, or give it up. Answers its id.
fn end_receiving(
    app: &Shared,
    control: &Control,
    token: &str,
    done: bool,
) -> Result<Option<String>, Refusal> {
    let session = app.transfers.get(token)?;
    let mut side = held(&session.side);
    let to = match &*side {
        Side::In(to) => to,
        Side::Over(id) => return Ok(id.clone()),
        Side::Out(_) => return Err(Refusal::Unknown),
    };
    if !done {
        *side = Side::Over(None);
        return Ok(None);
    }
    for (file, _) in &to.files {
        file.sync_all().context("writing the VM's disks")?;
    }
    let ToReceive { name, moving, made } = &to.asked;
    let bundle = to.making.path().join(format!("{name}.liminavm"));
    let doc: DocumentMut = made.definition.parse().context("its vm.toml")?;
    let at = bundle.join("vm.toml");
    let own: DocumentMut = std::fs::read_to_string(&at)
        .context("reading vm.toml")?
        .parse()
        .context("reading vm.toml")?;
    let port = control.port_like(settings::parse(&made.definition)?.ssh_port())?;
    let text = clone::with_identity(doc, &own, port, *moving)?;
    std::fs::write(&at, text).context("writing vm.toml")?;
    if let Some(system) = &made.system {
        let mut state = DocumentMut::new();
        state["system"] = value(system);
        std::fs::write(bundle.join("state.toml"), state.to_string()).context("its state")?;
    }
    let id = control.adopt(&bundle, name)?;
    *side = Side::Over(Some(id.clone()));
    Ok(Some(id))
}

// ---- The requests each side answers

type App = State<Arc<Shared>>;

pub async fn send(State(app): App, Json(asked): Json<ToSend>) -> Result<Json<Sending>, Failure> {
    let there = app.clone();
    let begin = move |control: &Control| begin_sending(&there, control, asked);
    blocking(app, begin).await.map(Json)
}

pub async fn give(
    State(app): App,
    At((token, file, number)): At<(String, usize, u64)>,
) -> Result<Response, Failure> {
    let there = app.clone();
    let bytes = blocking(app, move |_| piece(&there, &token, file, number)).await?;
    Ok(([(header::CONTENT_TYPE, "application/octet-stream")], bytes).into_response())
}

pub async fn sent(
    State(app): App,
    Extension(who): Extension<Who>,
    At(token): At<String>,
    from: Extensions,
    Json(ToEnd { done }): Json<ToEnd>,
) -> Result<StatusCode, Failure> {
    let (there, from) = (app.clone(), sender(&from));
    blocking(app, move |control| {
        end_sending(&there, control, &token, done)?;
        if done {
            there
                .tasks
                .noted(&who.name, from, "Moved to another server", "");
        }
        Ok::<_, Refusal>(StatusCode::NO_CONTENT)
    })
    .await
}

pub async fn receive(
    State(app): App,
    Json(asked): Json<ToReceive>,
) -> Result<Json<Receiving>, Failure> {
    let there = app.clone();
    let begin = move |control: &Control| begin_receiving(&there, control, asked);
    blocking(app, begin).await.map(Json)
}

pub async fn put(
    State(app): App,
    At((token, file, number)): At<(String, usize, u64)>,
    bytes: Bytes,
) -> Result<StatusCode, Failure> {
    let there = app.clone();
    blocking(app, move |_| take(&there, &token, file, number, &bytes)).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn received(
    State(app): App,
    Extension(who): Extension<Who>,
    At(token): At<String>,
    from: Extensions,
    Json(ToEnd { done }): Json<ToEnd>,
) -> Result<Json<Ended>, Failure> {
    let (there, from) = (app.clone(), sender(&from));
    blocking(app, move |control| {
        let id = end_receiving(&there, control, &token, done)?;
        if let Some(id) = &id {
            let name = control.find(id).map(|vm| vm.name).unwrap_or_default();
            there.tasks.noted(&who.name, from, "Receive VM", &name);
        }
        Ok::<_, Refusal>(Json(Ended { id }))
    })
    .await
}

// ---- Carrying one from the one to the other

/// An Atrium: this one, or one of its servers.
struct Mac {
    app: Arc<Shared>,
    server: Option<String>,
    name: String,
    line: Option<Line>,
    stop: Arc<AtomicBool>,
    /// Told when it has to be waited for.
    task: i64,
}

const PATH: &str = "/api/vms/transfer";

impl Mac {
    fn of(app: &Arc<Shared>, server: Option<String>, stop: &Arc<AtomicBool>) -> Result<Self> {
        let name = match &server {
            None => app.name.clone(),
            Some(id) => {
                app.servers
                    .get(id)?
                    .context("There is no such server.")?
                    .name
            }
        };
        Ok(Self {
            app: app.clone(),
            server,
            name,
            line: None,
            stop: stop.clone(),
            task: 0,
        })
    }

    async fn here<T: Send + 'static>(
        &self,
        does: impl FnOnce(&Shared, &Control) -> Result<T, Refusal> + Send + 'static,
    ) -> Result<T> {
        let app = self.app.clone();
        let done = tokio::task::spawn_blocking(move || does(&app, &app.control)).await?;
        done.map_err(|refusal| match refusal {
            Refusal::Unknown => anyhow::anyhow!("It is not there any more."),
            other => anyhow::anyhow!("{other}"),
        })
    }

    async fn once(
        &mut self,
        id: &str,
        method: Method,
        path: &str,
        body: Bytes,
    ) -> Result<(StatusCode, Bytes)> {
        let mut line = match self.line.take() {
            Some(line) => line,
            None => servers::line(&self.app, id).await?,
        };
        let mut headers = HeaderMap::new();
        let kind = match method {
            Method::PUT => "application/octet-stream",
            _ => "application/json",
        };
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
        headers.insert(ROLE, Role::Administrator.header());
        let answer = line.ask(method, path, headers, body).await?;
        self.line = Some(line);
        Ok(answer)
    }

    /// Ask another server. With `again`, for as long as it may be back.
    async fn there(
        &mut self,
        id: &str,
        method: Method,
        path: String,
        body: Bytes,
        again: bool,
    ) -> Result<Bytes> {
        let path = format!("{PATH}{path}");
        let (begun, mut wait) = (Instant::now(), Duration::from_millis(250));
        loop {
            match self.once(id, method.clone(), &path, body.clone()).await {
                Ok((status, body)) if status.is_success() => return Ok(body),
                Ok((status, body)) => {
                    let said: Option<serde_json::Value> = serde_json::from_slice(&body).ok();
                    let why = said.as_ref().and_then(|s| s["error"].as_str());
                    match (status, why) {
                        (StatusCode::UNAUTHORIZED, _) => {
                            bail!("{}: {}", self.name, servers::KEY_REFUSED)
                        }
                        (_, Some(why)) => bail!("{}: {why}", self.name),
                        (StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED, _) => bail!(
                            "The Atrium of {} is too old for this. Update it there.",
                            self.name
                        ),
                        _ => bail!("{} answered {status}.", self.name),
                    }
                }
                Err(e) if !again || begun.elapsed() > GONE => {
                    return Err(e.context(format!("{} cannot be reached", self.name)));
                }
                Err(_) => {}
            }
            ensure!(!self.stop.load(Ordering::Relaxed), STOPPED);
            let doing = format!("Waiting for {} to answer", self.name);
            self.app.tasks.say(self.task, &doing);
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(Duration::from_secs(10));
        }
    }

    async fn send(&mut self, asked: ToSend) -> Result<Sending> {
        let Some(id) = self.server.clone() else {
            return self.here(move |a, c| begin_sending(a, c, asked)).await;
        };
        let body = serde_json::to_vec(&asked)?.into();
        let said = self.there(&id, Method::POST, "/send".into(), body, false);
        Ok(serde_json::from_slice(&said.await?)?)
    }

    async fn piece(&mut self, token: &str, file: usize, number: u64) -> Result<Bytes> {
        let Some(id) = self.server.clone() else {
            let token = token.to_string();
            return self.here(move |a, _| piece(a, &token, file, number)).await;
        };
        let path = format!("/send/{token}/{file}/{number}");
        self.there(&id, Method::GET, path, Bytes::new(), true).await
    }

    async fn end_sending(&mut self, token: &str, done: bool, again: bool) -> Result<()> {
        let Some(id) = self.server.clone() else {
            let token = token.to_string();
            return self.here(move |a, c| end_sending(a, c, &token, done)).await;
        };
        let (path, body) = (
            format!("/send/{token}/end"),
            serde_json::to_vec(&ToEnd { done })?,
        );
        self.there(&id, Method::POST, path, body.into(), again)
            .await?;
        Ok(())
    }

    async fn receive(&mut self, asked: ToReceive) -> Result<String> {
        let Some(id) = self.server.clone() else {
            let begun = self.here(move |a, c| begin_receiving(a, c, asked)).await;
            return Ok(begun?.token);
        };
        let body = serde_json::to_vec(&asked)?.into();
        let said = self.there(&id, Method::POST, "/receive".into(), body, false);
        Ok(serde_json::from_slice::<Receiving>(&said.await?)?.token)
    }

    async fn put(&mut self, token: &str, file: usize, number: u64, bytes: Bytes) -> Result<()> {
        let Some(id) = self.server.clone() else {
            let token = token.to_string();
            let take = move |a: &Shared, _: &Control| take(a, &token, file, number, &bytes);
            return self.here(take).await;
        };
        let path = format!("/receive/{token}/{file}/{number}");
        self.there(&id, Method::PUT, path, bytes, true).await?;
        Ok(())
    }

    async fn end_receiving(&mut self, token: &str, done: bool, again: bool) -> Result<()> {
        let Some(id) = self.server.clone() else {
            let token = token.to_string();
            let end = move |a: &Shared, c: &Control| end_receiving(a, c, &token, done);
            return self.here(end).await.map(|_| ());
        };
        let path = format!("/receive/{token}/end");
        let body = serde_json::to_vec(&ToEnd { done })?.into();
        self.there(&id, Method::POST, path, body, again).await?;
        Ok(())
    }
}

const STOPPED: &str = "It was cancelled.";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Asked {
    /// The server it is on, by its id here. `None` is this one.
    from: Option<String>,
    vm: String,
    to: Option<String>,
    name: String,
    #[serde(default)]
    cdroms: bool,
    /// The original goes to the Trash once the other is there.
    #[serde(default, rename = "move")]
    moving: bool,
}

#[derive(Serialize)]
pub struct Begun {
    task: i64,
}

pub async fn begin(
    State(app): App,
    Extension(who): Extension<Who>,
    from: Extensions,
    Json(asked): Json<Asked>,
) -> Result<(StatusCode, Json<Begun>), Failure> {
    let from = sender(&from);
    if asked.from == asked.to {
        let why = "It is on that server already. Clone it there.";
        return Err(Refusal::Conflict(why.into()).into());
    }
    let stop = Arc::new(AtomicBool::new(false));
    let mut source = Mac::of(&app, asked.from.clone(), &stop)?;
    let mut target = Mac::of(&app, asked.to.clone(), &stop)?;
    let what = if asked.moving {
        "Move to server"
    } else {
        "Copy to server"
    };
    let name = format!("{} → {}", asked.name, target.name);
    let server = asked
        .from
        .as_ref()
        .map(|id| (id.as_str(), source.name.as_str()));
    let by = (who.name.as_str(), from);
    let task = app.tasks.begin_long(by, what, server, &asked.vm, &name);
    (source.task, target.task) = (task, task);
    held(&app.transfers.stop).insert(task, stop.clone());
    tokio::spawn(async move {
        let _awake = Awake::now();
        let say = |doing: &str| app.tasks.say(task, doing);
        let error = carry(source, target, asked, &stop, &say).await.err();
        held(&app.transfers.stop).remove(&task);
        app.tasks
            .end(task, error.map(|e| format!("{e:#}")).as_deref());
    });
    Ok((StatusCode::ACCEPTED, Json(Begun { task })))
}

/// Give one up. What was copied of it is deleted, and the original stays.
pub async fn cancel(State(app): App, At(task): At<i64>) -> Result<StatusCode, Failure> {
    let stop = held(&app.transfers.stop).get(&task).cloned();
    let stop = stop.ok_or(Refusal::Unknown)?;
    stop.store(true, Ordering::Relaxed);
    Ok(StatusCode::NO_CONTENT)
}

async fn carry(
    mut source: Mac,
    mut target: Mac,
    asked: Asked,
    stop: &AtomicBool,
    say: &(impl Fn(&str) + Sync),
) -> Result<()> {
    say("Getting it ready");
    let moving = asked.moving;
    let sending = source
        .send(ToSend {
            vm: asked.vm,
            cdroms: asked.cdroms,
            moving,
        })
        .await?;
    let files = sending.made.files.clone();
    let receiving = match sending.made.pieces() {
        Err(e) => Err(e),
        Ok(_) => {
            let asked = ToReceive {
                name: asked.name,
                moving,
                made: sending.made,
            };
            target.receive(asked).await
        }
    };
    let receiving = match receiving {
        Ok(token) => token,
        Err(e) => {
            let _ = source.end_sending(&sending.token, false, false).await;
            return Err(e);
        }
    };
    let ends = (sending.token.as_str(), receiving.as_str());
    let mut copied = copy(&mut source, &mut target, ends, &files, stop, say).await;
    if copied.is_ok() {
        say("Putting it in the library");
        copied = target.end_receiving(&receiving, true, true).await;
    }
    if let Err(e) = copied {
        let _ = target.end_receiving(&receiving, false, false).await;
        let _ = source.end_sending(&sending.token, false, false).await;
        return Err(e);
    }
    source
        .end_sending(&sending.token, moving, moving)
        .await
        .or_else(|e| match moving {
            true => Err(e.context("It is there, but the original is not in the Trash")),
            false => Ok(()),
        })
}

async fn copy(
    source: &mut Mac,
    target: &mut Mac,
    (sending, receiving): (&str, &str),
    files: &[Part],
    stop: &AtomicBool,
    say: &(impl Fn(&str) + Sync),
) -> Result<()> {
    let all: Vec<(usize, u64)> = files
        .iter()
        .enumerate()
        .flat_map(|(n, file)| {
            let numbers = file
                .data
                .iter()
                .flat_map(|(from, count)| *from..from + count);
            numbers.map(move |number| (n, number))
        })
        .collect();
    let gb = all.len() as f64 * PIECE as f64 / (1u64 << 30) as f64;
    let Some((file, number)) = all.first() else {
        return Ok(());
    };
    let mut bytes = source.piece(sending, *file, *number).await?;
    for (done, (file, number)) in all.iter().enumerate() {
        ensure!(!stop.load(Ordering::Relaxed), STOPPED);
        say(&format!(
            "Copying: {}% of {gb:.1} GB",
            done * 100 / all.len()
        ));
        // The next is read while this one is written.
        let next = async {
            match all.get(done + 1) {
                Some((file, number)) => source.piece(sending, *file, *number).await,
                None => Ok(Bytes::new()),
            }
        };
        let (next, put) = tokio::join!(next, target.put(receiving, *file, *number, bytes));
        put?;
        bytes = next?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::servers::tests::{Atrium, atrium};
    use serde_json::{Value, json};
    use std::path::PathBuf;

    /// APFS fills the holes of a small file.
    const SIZE: u64 = 1000 * PIECE + 1000;

    /// Give the VM of `from` two disks, one outside its folder, a CD-ROM, a shared folder and its
    /// firmware's variables.
    fn furnish(from: &Atrium) -> (PathBuf, Vec<u8>) {
        let library = from.dir.path().canonicalize().unwrap();
        let vm = library.join("vm.liminavm");
        std::fs::create_dir_all(vm.join("disks")).unwrap();
        let disk = File::create(vm.join("disks/root.raw")).unwrap();
        disk.set_len(SIZE).unwrap();
        let noise = |n: u64| -> Vec<u8> { (0..n).map(|i| (i * i % 251) as u8 + 1).collect() };
        disk.write_all_at(&noise(12 * PIECE), 0).unwrap();
        disk.write_all_at(&noise(1000), 1000 * PIECE).unwrap();
        for (name, what) in [("data.raw", "outside"), ("cd.iso", "the cd")] {
            std::fs::write(library.join(name), what).unwrap();
        }
        std::fs::write(vm.join("efi.vars"), "variables").unwrap();
        let (data, cd) = (library.join("data.raw"), library.join("cd.iso"));
        let text = format!(
            "config_version = 1\n[identity]\nuuid = \"u\"\n[hardware]\ncpus = 4\nmemory = \"8G\"\n\
             [[disk]]\npath = \"disks/root.raw\"\n[[disk]]\npath = {data:?}\n\
             [[cdrom]]\npath = {cd:?}\n[[share]]\npath = \"/tmp\"\ntag = \"t\"\n\
             [[network]]\nmode = \"nat\"\nmac = \"52:54:00:00:00:07\"\n"
        );
        std::fs::write(vm.join("vm.toml"), text).unwrap();
        let agreed = format!(
            "[machines.u]\nreach = [{:?}, {:?}]\n",
            format!("disk write {}", data.display()),
            format!("disk read {}", cd.display())
        );
        std::fs::write(library.join(".approvals.toml"), agreed).unwrap();
        let whole = std::fs::read(vm.join("disks/root.raw")).unwrap();
        (vm, whole)
    }

    /// Ask for one, and wait for what came of it.
    async fn carried(by: &Atrium, asked: Value) -> Option<String> {
        let (status, said) = by.ask("POST", "/api/transfers", &asked.to_string()).await;
        assert_eq!(status, 202, "{said}");
        let task = serde_json::from_str::<Value>(&said).unwrap()["task"].clone();
        for _ in 0..1000 {
            let (_, said) = by.ask("GET", "/api/tasks/0", "").await;
            let said: Value = serde_json::from_str(&said).unwrap();
            let all = said["tasks"].as_array().unwrap();
            let it = all.iter().find(|t| t["id"] == task).unwrap();
            if it["ended"].is_number() {
                return it["error"].as_str().map(str::to_string);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("it never ended");
    }

    async fn two(other: &str) -> (Atrium, Atrium, String) {
        let (here, there) = (atrium("here", false).await, atrium(other, true).await);
        let (status, said) = here.add(&there, &there.key).await;
        assert_eq!(status, 200, "{said}");
        let id = serde_json::from_str::<Value>(&said).unwrap()["id"].clone();
        (here, there, id.as_str().unwrap().to_string())
    }

    fn nothing_is_left(of: &Atrium) {
        for entry in std::fs::read_dir(of.dir.path()).unwrap().flatten() {
            let name = entry.file_name().into_string().unwrap();
            assert!(!name.contains("ing-"), "{name}");
        }
    }

    #[tokio::test]
    async fn a_vm_is_copied_to_another_server() {
        let (here, there, to) = two("there").await;
        let (vm, whole) = furnish(&here);
        let asked = json!({"vm": "u", "to": to, "name": " web ", "cdroms": true});
        assert_eq!(carried(&here, asked.clone()).await, None);

        let web = there.dir.path().join("web.liminavm");
        let disk = web.join("disks/root.raw");
        assert!(std::fs::read(&disk).unwrap() == whole);
        let taken = std::fs::metadata(&disk).unwrap().blocks() * 512;
        assert!(taken < SIZE / 2, "its holes were filled: {taken}");
        let read = |name: &str| std::fs::read_to_string(web.join(name)).unwrap();
        assert_eq!(read("disks/data.raw"), "outside");
        assert_eq!(read("disks/cd.iso"), "the cd");
        assert_eq!(read("efi.vars"), "variables");
        let text = read("vm.toml");
        assert!(text.contains("uuid = \"new-web\""), "{text}");
        for gone in [
            "share",
            "/cd.iso\"\n[[share",
            "00:00:07",
            here.dir.path().to_str().unwrap(),
        ] {
            assert!(!text.contains(gone), "{gone}: {text}");
        }
        assert!(vm.exists());
        nothing_is_left(&here);
        nothing_is_left(&there);

        let again = carried(&here, asked).await.unwrap();
        assert!(again.contains("already a VM"), "{again}");
        nothing_is_left(&here);
        let log = rusqlite::Connection::open(there.dir.path().join("atrium.db")).unwrap();
        let noted = "SELECT name FROM task WHERE what = 'Receive VM'";
        let noted: String = log.query_row(noted, [], |r| r.get(0)).unwrap();
        assert_eq!(noted, "web");
    }

    #[tokio::test]
    async fn a_moved_vm_keeps_its_address_and_goes_to_the_trash() {
        let (here, there, from) = two("there").await;
        let (vm, whole) = furnish(&there);
        let asked = json!({"from": from, "vm": "u", "name": "web", "move": true});
        assert_eq!(carried(&here, asked).await, None);
        let web = here.dir.path().join("web.liminavm");
        assert!(std::fs::read(web.join("disks/root.raw")).unwrap() == whole);
        let text = std::fs::read_to_string(web.join("vm.toml")).unwrap();
        assert!(text.contains("52:54:00:00:00:07"), "{text}");
        assert!(!text.contains("cdrom"), "{text}");
        assert!(!vm.exists() && vm.with_extension("trashed").exists());
        nothing_is_left(&here);
        nothing_is_left(&there);
    }

    #[tokio::test]
    async fn a_connection_that_breaks_goes_on_where_it_was() {
        let (here, there, to) = two("shaky").await;
        let (_, whole) = furnish(&here);
        let asked = json!({"vm": "u", "to": to, "name": "web"});
        assert_eq!(carried(&here, asked).await, None);
        let disk = there.dir.path().join("web.liminavm/disks/root.raw");
        assert!(std::fs::read(disk).unwrap() == whole);
    }

    #[tokio::test]
    async fn one_that_is_copied_may_start_meanwhile_and_one_that_is_moved_not() {
        let here = atrium("here", false).await;
        let (_, whole) = furnish(&here);
        let (app, control) = (&here.app, &here.app.control);
        let begin = |moving| {
            let asked = ToSend {
                vm: "u".into(),
                cdroms: false,
                moving,
            };
            begin_sending(app, control, asked).unwrap().token
        };
        let holds = |token: &str| match &*held(&app.transfers.get(token).unwrap().side) {
            Side::Out(out) => out.hold.is_some(),
            _ => false,
        };
        let moved = begin(true);
        assert!(holds(&moved));
        end_sending(app, control, &moved, false).unwrap();
        let copied = begin(false);
        assert!(!holds(&copied));
        control.start("u").unwrap();
        // What the guest writes now is not in the copy.
        let disk = here.dir.path().join("vm.liminavm/disks/root.raw");
        let disk = File::options().write(true).open(disk).unwrap();
        disk.write_all_at(&[0xff; 100], 0).unwrap();
        // The first file is the firmware's variables.
        let first = piece(app, &copied, 1, 0).unwrap();
        assert!(first[..] == whole[..PIECE as usize]);
        control.stop("u", true).unwrap();
        end_sending(app, control, &copied, false).unwrap();
        nothing_is_left(&here);
    }

    #[tokio::test]
    async fn one_that_cannot_be_copied_stays_as_it_is() {
        let (here, there, to) = two("there").await;
        let (vm, _) = furnish(&here);
        let asked = json!({"vm": "u", "to": to, "name": "web", "move": true});
        let refused = async |asked: &Value, why: &str| {
            let said = carried(&here, asked.clone()).await.unwrap();
            assert!(said.contains(why), "{said}");
            assert!(vm.exists());
            assert!(!there.dir.path().join("web.liminavm").exists());
            nothing_is_left(&here);
            nothing_is_left(&there);
        };
        here.app.control.start("u").unwrap();
        refused(&asked, "is running").await;
        here.app.control.stop("u", true).unwrap();
        // A file nobody agreed that the VM may have does not go to another Mac.
        let store = here.dir.path().join(".approvals.toml");
        let agreed = std::fs::read_to_string(&store).unwrap();
        std::fs::write(&store, "[machines.u]\n").unwrap();
        refused(&asked, "Nobody agreed yet").await;
        std::fs::write(&store, agreed).unwrap();

        let same = json!({"vm": "u", "name": "web"});
        let (status, _) = here.ask("POST", "/api/transfers", &same.to_string()).await;
        assert_eq!(status, 409);
        assert_eq!(
            here.ask("POST", "/api/transfers/99/cancel", "").await.0,
            404
        );
    }

    #[test]
    fn a_list_from_another_server_is_looked_at() {
        for good in ["disks/a.raw", "efi.vars", "atrium-efi.fd", "a b/c"] {
            ensure_place(good).unwrap();
        }
        for bad in [
            "",
            "/etc/x",
            "../x",
            "disks/../../x",
            "vm.toml",
            "VM.toml",
            "run/lock",
            "state.toml",
            ".x",
            "disks/.x",
            "logs/a",
            "snapshots/1/a",
        ] {
            assert!(ensure_place(bad).is_err(), "{bad}");
        }
        let made = |size, data| Made {
            definition: String::new(),
            system: None,
            files: vec![Part {
                place: "a".into(),
                size,
                data,
            }],
        };
        assert_eq!(made(PIECE * 3, vec![(0, 1), (2, 1)]).pieces().unwrap(), 2);
        for (size, data) in [
            (PIECE, vec![(0, 2)]),
            (PIECE, vec![(u64::MAX, 2)]),
            (PIECE * 3, vec![(1, 1), (0, 1)]),
            (PIECE * 3, vec![(0, 2), (1, 1)]),
            (PIECE * 3, vec![(0, 0)]),
            (u64::MAX, vec![(0, MOST + 1)]),
        ] {
            assert!(made(size, data).pieces().is_err());
        }
    }
}
