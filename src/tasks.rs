// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! What was asked through this Atrium, of its own VMs and of other servers', and what came of it. The
//! last of it is the page's Recent tasks. All of it, with who signed in and what was refused, is the
//! log, which is an administrator's to read.
//!
//! It is in SQLite, in `atrium.db` beside the keys, so that it is there after a restart.

use std::collections::HashMap;
use std::net::IpAddr;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use axum::body::{Body, to_bytes};
use axum::extract::{Query, Request, State};
use axum::http::{Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::access::Who;
use crate::backups;
use crate::server::{Failure, Shared, sender};
use crate::servers;

/// How many are kept.
const KEPT: i64 = if cfg!(test) { 260 } else { 20_000 };
/// And how many of what was refused: whoever has no key can add to those, and is not to push the
/// rest out with them.
const KEPT_REFUSED: i64 = if cfg!(test) { 20 } else { 1000 };
/// How many are Recent tasks.
const RECENT: i64 = 200;
/// How many of the log are answered at once.
const PAGE: i64 = 100;
/// How often a VM is looked at while it shuts down or is suspended.
const LOOK: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 1500 });
/// How long a guest may take for it.
const LONGEST: Duration = Duration::from_secs(600);
/// How long a VM may seem to do nothing about it: limina gives a suspend 75 seconds.
const UNHEARD: Duration = Duration::from_millis(if cfg!(test) { 300 } else { 90_000 });

pub struct Tasks {
    db: Mutex<Connection>,
    /// Another number whenever something changed, so that a page that asks again is told only that
    /// nothing did.
    revision: Mutex<i64>,
    /// What a long one is at, by its id.
    doing: Mutex<HashMap<i64, String>>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Task {
    id: i64,
    /// When it was asked and was over, in milliseconds since 1970.
    begun: i64,
    ended: Option<i64>,
    who: String,
    what: String,
    /// The other server it was for, if it was not this one.
    server: Option<String>,
    /// What that was called then.
    server_name: Option<String>,
    vm: Option<String>,
    /// What it was done to, as it was called then.
    name: String,
    /// Why it failed.
    error: Option<String>,
    /// What it is at, if it takes long and says so.
    doing: Option<String>,
}

impl Task {
    fn from(r: &rusqlite::Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get(0)?,
            doing: None,
            begun: r.get(1)?,
            ended: r.get(2)?,
            who: r.get(3)?,
            what: r.get(4)?,
            server: r.get(5)?,
            server_name: r.get(6)?,
            vm: r.get(7)?,
            name: r.get(8)?,
            error: r.get(9)?,
        })
    }
}

/// One of the log.
#[derive(Debug, Serialize)]
struct Entry {
    #[serde(flatten)]
    task: Task,
    /// The address it came from. None for what Atrium did by itself.
    sender: Option<String>,
    /// What was changed, or to which role.
    detail: Option<String>,
}

#[derive(Deserialize)]
pub struct Asked {
    #[serde(default)]
    find: String,
    before: Option<i64>,
}

pub async fn log(
    State(app): State<Arc<Shared>>,
    Query(asked): Query<Asked>,
) -> Result<Json<Value>, Failure> {
    let before = asked.before.unwrap_or(i64::MAX);
    let mut entries = app.tasks.logged(asked.find.trim(), before, PAGE + 1)?;
    let more = entries.len() as i64 > PAGE;
    entries.truncate(PAGE as usize);
    Ok(Json(
        serde_json::json!({ "entries": entries, "more": more }),
    ))
}

/// A field of a CSV file. What a spreadsheet would take for a formula is made text: an address or a
/// name someone else chose may be one.
fn field(text: &str) -> String {
    let formula = text.starts_with(['=', '+', '-', '@', '\t', '\r']);
    let mark = if formula { "'" } else { "" };
    format!("\"{mark}{}\"", text.replace('"', "\"\""))
}

fn utc(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    // SAFETY: both only read and write what they are given.
    let t = unsafe {
        let mut t = std::mem::zeroed::<libc::tm>();
        libc::gmtime_r(&secs, &mut t);
        t
    };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        t.tm_year + 1900,
        t.tm_mon + 1,
        t.tm_mday,
        t.tm_hour,
        t.tm_min,
        t.tm_sec
    )
}

/// All of it that has what is looked for, as a file.
pub async fn log_file(
    State(app): State<Arc<Shared>>,
    Query(asked): Query<Asked>,
) -> Result<Response, Failure> {
    let mut text = String::from("begun,ended,key,from,action,object,server,detail,error\r\n");
    let all = app.tasks.logged(asked.find.trim(), i64::MAX, KEPT)?;
    for Entry {
        task,
        sender,
        detail,
    } in all
    {
        let fields = [
            utc(task.begun),
            task.ended.map(utc).unwrap_or_default(),
            task.who,
            sender.unwrap_or_default(),
            task.what,
            task.name,
            task.server_name.unwrap_or_default(),
            detail.unwrap_or_default(),
            task.error.unwrap_or_default(),
        ];
        text.push_str(&fields.map(|f| field(&f)).join(","));
        text.push_str("\r\n");
    }
    let about = [
        (header::CONTENT_TYPE, "text/csv; charset=utf-8"),
        (
            header::CONTENT_DISPOSITION,
            "attachment; filename=\"atrium-log.csv\"",
        ),
    ];
    Ok((about, text).into_response())
}

fn now_ms() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |d| d.as_millis() as i64)
}

fn held<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Tasks {
    pub fn open(path: &Path) -> Result<Self> {
        let opening = || format!("opening {}", path.display());
        // Only this user's, from the moment it is made.
        if let Some(dir) = path.parent() {
            let mut make = std::fs::DirBuilder::new();
            make.recursive(true).mode(0o700).create(dir)?;
        }
        let mut file = std::fs::OpenOptions::new();
        file.create(true).append(true).mode(0o600);
        file.open(path).with_context(opening)?;
        let mut db = Connection::open(path).with_context(opening)?;
        let version: i64 = db
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .with_context(opening)?;
        anyhow::ensure!(
            version <= 2,
            "{} was made by a newer Atrium",
            path.display()
        );
        if version == 0 {
            let change = db.transaction()?;
            change.execute_batch(
                "CREATE TABLE task (
                   id INTEGER PRIMARY KEY AUTOINCREMENT,
                   begun INTEGER NOT NULL,
                   ended INTEGER,
                   who TEXT NOT NULL,
                   what TEXT NOT NULL,
                   server TEXT,
                   server_name TEXT,
                   vm TEXT,
                   name TEXT NOT NULL,
                   error TEXT
                 ) STRICT;
                 PRAGMA user_version = 1;",
            )?;
            change.commit()?;
        }
        if version <= 1 {
            let change = db.transaction()?;
            // `task` is 0 for what is in the log only.
            change.execute_batch(
                "ALTER TABLE task ADD COLUMN sender TEXT;
                 ALTER TABLE task ADD COLUMN detail TEXT;
                 ALTER TABLE task ADD COLUMN task INTEGER NOT NULL DEFAULT 1;
                 PRAGMA user_version = 2;",
            )?;
            change.commit()?;
        }
        db.execute(
            "UPDATE task SET ended = begun, error = 'Atrium ended before this was over.'
             WHERE ended IS NULL",
            [],
        )?;
        Ok(Self {
            db: Mutex::new(db),
            revision: Mutex::new(now_ms()),
            doing: Mutex::default(),
        })
    }

    /// Change the record. What was asked goes on if it cannot be written.
    fn write(&self, change: impl FnOnce(&Connection) -> rusqlite::Result<i64>) -> i64 {
        let result = change(&held(&self.db));
        *held(&self.revision) += 1;
        result.unwrap_or_else(|e| {
            eprintln!("recording a task: {e}");
            0
        })
    }

    fn begin(&self, who: &str, job: &Job, server_name: Option<&str>) -> i64 {
        self.write(|db| {
            db.execute(
                "INSERT INTO task (begun, who, what, server, server_name, vm, name)
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
                params![
                    now_ms(),
                    who,
                    job.what,
                    job.server,
                    server_name,
                    job.vm,
                    job.name
                ],
            )?;
            let id = db.last_insert_rowid();
            db.execute(
                "DELETE FROM task WHERE id <= (
                   SELECT id FROM task ORDER BY id DESC LIMIT 1 OFFSET ?)",
                [KEPT],
            )?;
            Ok(id)
        })
    }

    /// Where it was asked from, and what of it was asked.
    fn came(&self, id: i64, from: IpAddr, detail: &str) {
        self.write(|db| {
            db.execute(
                "UPDATE task SET sender = ?, detail = ? WHERE id = ?",
                params![from.to_string(), detail, id],
            )?;
            Ok(0)
        });
    }

    /// Put something in the log that is no task.
    fn log(&self, who: &str, from: IpAddr, job: &Job, error: Option<&str>) {
        self.write(|db| {
            db.execute(
                "INSERT INTO task (begun, ended, who, what, server, vm, name, error, sender, task)
                 VALUES (?1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0)",
                params![
                    now_ms(),
                    who,
                    job.what,
                    job.server,
                    job.vm,
                    job.name,
                    error,
                    from.to_string()
                ],
            )?;
            db.execute(
                "DELETE FROM task WHERE task = 0 AND error IS NOT NULL AND id <= (
                   SELECT id FROM task WHERE task = 0 AND error IS NOT NULL
                   ORDER BY id DESC LIMIT 1 OFFSET ?)",
                [KEPT_REFUSED],
            )?;
            Ok(0)
        });
    }

    /// Someone signed in, or out, or could not.
    pub fn signed(&self, who: &str, from: IpAddr, what: &'static str, error: Option<&str>) {
        let job = Job {
            what,
            server: None,
            vm: None,
            name: String::new(),
        };
        self.log(who, from, &job, error);
    }

    /// A change was asked with a key whose role does not allow it.
    pub fn refused(&self, who: &str, from: IpAddr, method: &Method, path: &str, why: &str) {
        if let Some(job) = job(method, path, b"") {
            self.log(who, from, &job, Some(why));
        }
    }

    /// Those with `find` in them, the newest first, that are older than `before`.
    fn logged(&self, find: &str, before: i64, most: i64) -> Result<Vec<Entry>> {
        let db = held(&self.db);
        let mut all = db.prepare(
            "SELECT id, begun, ended, who, what, server, server_name, vm, name, error, sender, detail
             FROM task WHERE id < ?1 AND (?2 = '' OR instr(lower(concat_ws(char(10), who, what,
               server_name, name, error, sender, detail)), lower(?2)) > 0)
             ORDER BY id DESC LIMIT ?3",
        )?;
        let rows = all.query_map(params![before, find, most], |r| {
            Ok(Entry {
                task: Task::from(r)?,
                sender: r.get(10)?,
                detail: r.get(11)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn name(&self, id: i64, name: &str) {
        self.write(|db| {
            db.execute("UPDATE task SET name = ? WHERE id = ?", params![name, id])?;
            Ok(0)
        });
    }

    /// Do something Atrium does by itself, and record it. `does` answers why it failed.
    pub fn carry_out(
        &self,
        who: &str,
        what: &'static str,
        vm: &str,
        name: &str,
        does: impl FnOnce(&dyn Fn(&str)) -> Option<String>,
    ) {
        let job = Job {
            what,
            server: None,
            vm: Some(vm.into()),
            name: name.into(),
        };
        let task = self.begin(who, &job, None);
        let error = does(&|doing| self.say(task, doing));
        self.end(task, error.as_deref());
    }

    /// Record that something went wrong by itself.
    pub fn alarm(&self, what: &'static str, vm: Option<&str>, name: &str, why: &str) {
        let job = Job {
            what,
            server: None,
            vm: vm.map(str::to_string),
            name: name.into(),
        };
        let task = self.begin("Atrium", &job, None);
        self.end(task, Some(why));
    }

    /// Begin one that goes on after its request was answered. `server` is the one its VM is on, by
    /// id and name.
    pub fn begin_long(
        &self,
        (who, from): (&str, IpAddr),
        what: &'static str,
        server: Option<(&str, &str)>,
        vm: &str,
        name: &str,
    ) -> i64 {
        let job = Job {
            what,
            server: server.map(|(id, _)| id.into()),
            vm: Some(vm.into()),
            name: name.into(),
        };
        let id = self.begin(who, &job, server.map(|(_, name)| name));
        self.came(id, from, "");
        id
    }

    /// Log what another Atrium had done here.
    pub fn noted(&self, who: &str, from: IpAddr, what: &'static str, name: &str) {
        let job = Job {
            what,
            server: None,
            vm: None,
            name: name.into(),
        };
        self.log(who, from, &job, None);
    }

    pub fn say(&self, id: i64, doing: &str) {
        let before = held(&self.doing).insert(id, doing.to_string());
        if before.as_deref() != Some(doing) {
            *held(&self.revision) += 1;
        }
    }

    pub fn end(&self, id: i64, error: Option<&str>) {
        held(&self.doing).remove(&id);
        self.write(|db| {
            db.execute(
                "UPDATE task SET ended = ?, error = ? WHERE id = ?",
                params![now_ms(), error, id],
            )?;
            Ok(0)
        });
    }

    #[cfg(test)]
    pub fn count(&self) -> usize {
        self.list().unwrap().len()
    }

    /// The newest first.
    fn list(&self) -> Result<Vec<Task>> {
        let doing = held(&self.doing).clone();
        let db = held(&self.db);
        let mut all = db.prepare(
            "SELECT id, begun, ended, who, what, server, server_name, vm, name, error FROM task
             WHERE task = 1 ORDER BY id DESC LIMIT ?",
        )?;
        let rows = all.query_map([RECENT], |r| {
            let mut task = Task::from(r)?;
            task.doing = doing.get(&task.id).cloned();
            Ok(task)
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

#[derive(Serialize)]
pub struct Listing {
    revision: i64,
    /// Not there if nothing changed since the revision asked about.
    tasks: Option<Vec<Task>>,
}

pub async fn list(
    State(app): State<Arc<Shared>>,
    axum::extract::Path(seen): axum::extract::Path<i64>,
) -> Result<Json<Listing>, Failure> {
    let revision = *held(&app.tasks.revision);
    let tasks = (revision != seen).then(|| app.tasks.list()).transpose()?;
    Ok(Json(Listing { revision, tasks }))
}

/// Something asked, as the request says it.
#[derive(Debug, PartialEq)]
struct Job {
    what: &'static str,
    server: Option<String>,
    vm: Option<String>,
    name: String,
}

const NEW_FROM_BACKUP: &str = "New VM from backup";

/// What of a request's body says what it is.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Said {
    force: bool,
    name: String,
    address: String,
    role: String,
    change: serde_json::Map<String, Value>,
}

/// What of a request the log says beside its name: never a value, which may be a password.
fn detail(body: &[u8]) -> String {
    let said: Said = serde_json::from_slice(body).unwrap_or_default();
    let changed: Vec<String> = said.change.into_iter().map(|(what, _)| what).collect();
    match said.role {
        role if role.is_empty() => changed.join(", "),
        role => role,
    }
}

/// `None` for a request that changes nothing.
fn job(method: &Method, path: &str, body: &[u8]) -> Option<Job> {
    let said: Said = serde_json::from_slice(body).unwrap_or_default();
    let parts: Vec<&str> = path.strip_prefix("/api/")?.split('/').collect();
    let (server, rest) = match parts.as_slice() {
        ["servers"] if method == Method::POST => {
            return Some(Job {
                what: "Add server",
                server: None,
                vm: None,
                name: said.address,
            });
        }
        ["servers", id, rest @ ..] => (Some(id.to_string()), rest),
        rest => (None, rest),
    };
    let (what, vm) = match *rest {
        [] if method == Method::DELETE => ("Remove server", None),
        // Only for one that was refused: `transfer` says itself what it does.
        ["transfers"] if method == Method::POST => ("Copy to server", None),
        ["vms", "transfer", "send"] => ("Send VM", None),
        ["vms", "transfer", "receive"] => ("Receive VM", None),
        ["keys"] if method == Method::POST => ("Create key", None),
        ["keys", "role"] if method == Method::POST => ("Change key role", None),
        ["keys", "revoke"] if method == Method::POST => ("Revoke key", None),
        ["vms", "new"] if method == Method::POST => ("Create VM", None),
        ["vms", "alerts"] if method == Method::POST => ("Change alerts", None),
        ["vms", "alerts", "test"] if method == Method::POST => ("Test alerts", None),
        ["vms", "images"] if method == Method::POST => ("Upload image", None),
        ["vms", "images", "delete"] if method == Method::POST => ("Delete image", None),
        ["vms", "storage", _] if method == Method::POST => ("Delete downloaded images", None),
        ["vms", id, "snapshots"] if method == Method::POST => {
            ("Take snapshot", Some(id.to_string()))
        }
        ["vms", id, "backups", verb] if method == Method::POST => {
            let what = match verb {
                "schedule" => "Schedule backups",
                "end" => "Turn off backups",
                "now" => "Back up",
                _ => return None,
            };
            (what, Some(id.to_string()))
        }
        ["vms", id, "backups", _, verb] if method == Method::POST => {
            let what = match verb {
                "restore" => "Go back to backup",
                "vm" => NEW_FROM_BACKUP,
                "delete" => "Delete backup",
                _ => return None,
            };
            (what, Some(id.to_string()))
        }
        ["vms", id, "snapshots", _, verb] if method == Method::POST => {
            let what = match verb {
                "restore" => "Go back to snapshot",
                "delete" => "Delete snapshot",
                _ => return None,
            };
            (what, Some(id.to_string()))
        }
        ["vms", id, verb] if method == Method::POST => {
            let what = match verb {
                "start" => "Start",
                "agree" => "Agree and start",
                "stop" if said.force => "Force stop",
                "stop" => "Shut down",
                "suspend" => "Suspend",
                "clone" => "Clone",
                "delete" => "Move to Trash",
                "settings" => "Change settings",
                "forwards" => "Change port forwarding",
                "agent" => "Update agent",
                "guest-disk" => "Grow disk in the guest",
                "login" => "Change start at login",
                "hours" => "Change running hours",
                "labels" => "Change folder and tags",
                "template" => "Change template",
                _ => return None,
            };
            (what, Some(id.to_string()))
        }
        _ => return None,
    };
    let name = if vm.is_none() || matches!(what, "Clone" | NEW_FROM_BACKUP) {
        said.name
    } else {
        String::new()
    };
    Some(Job {
        what,
        server,
        vm,
        name,
    })
}

/// Start the VMs chosen for it, one after another, unless they were at this login already.
pub async fn start_chosen(app: Arc<Shared>) {
    let due = app.chosen.due().unwrap_or_else(|e| {
        eprintln!("starting VMs at login: {e:#}");
        Default::default()
    });
    for id in due {
        let app = app.clone();
        let one = tokio::task::spawn_blocking(move || {
            let Ok(vm) = app.control.find(&id) else {
                return;
            };
            if vm.pid.is_some() {
                return;
            }
            let job = Job {
                what: "Start",
                server: None,
                vm: Some(id.clone()),
                name: vm.name,
            };
            let task = app.tasks.begin("Login", &job, None);
            let error = app.control.start(&id).err().map(|e| e.to_string());
            app.tasks.end(task, error.as_deref());
        });
        let _ = one.await;
    }
}

/// The VMs of a server, as its API tells them.
async fn vms(app: &Arc<Shared>, server: Option<&str>) -> Result<Vec<Value>> {
    if let Some(id) = server {
        return servers::vms(app, id).await;
    }
    let app = app.clone();
    let list = tokio::task::spawn_blocking(move || app.control.list()).await??;
    Ok(list
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<_, _>>()?)
}

fn with_id<'a>(vms: &'a [Value], id: &str) -> Option<&'a Value> {
    vms.iter().find(|vm| vm["id"] == id)
}

/// Carry out a request that changes something, and keep what came of it. It is carried out to its
/// end even if whoever asked goes away.
pub async fn record(
    State(app): State<Arc<Shared>>,
    Extension(Who { name: who, .. }): Extension<Who>,
    request: Request,
    next: Next,
) -> Result<Response, Failure> {
    if request.method() == Method::GET {
        return Ok(next.run(request).await);
    }
    let (parts, body) = request.into_parts();
    let body = to_bytes(body, 4 << 10)
        .await
        .map_err(|e| Failure(StatusCode::PAYLOAD_TOO_LARGE, e.to_string()))?;
    let job = job(&parts.method, parts.uri.path(), &body);
    // The last but one of `…/backups/{backup}/vm`.
    let backup = job.as_ref().filter(|job| job.what == NEW_FROM_BACKUP);
    let backup = backup.and_then(|_| parts.uri.path().rsplit('/').nth(1).map(str::to_string));
    let (from, detail) = (sender(&parts.extensions), detail(&body));
    let request = Request::from_parts(parts, Body::from(body));
    let Some(job) = job else {
        return Ok(next.run(request).await);
    };
    let all = tokio::spawn(async move {
        let server = job
            .server
            .as_deref()
            .and_then(|id| app.servers.get(id).ok()?);
        let server_name = server.map(|s| s.name);
        let id = app.tasks.begin(&who, &job, server_name.as_deref());
        app.tasks.came(id, from, &detail);
        let learn_name = async {
            if let Some(vm) = &job.vm
                && let Ok(vms) = vms(&app, job.server.as_deref()).await
                && let Some(name) = with_id(&vms, vm).and_then(|vm| vm["name"].as_str())
            {
                match job.what {
                    "Clone" | NEW_FROM_BACKUP => {
                        app.tasks.name(id, &format!("{name} → {}", job.name))
                    }
                    _ => app.tasks.name(id, name),
                }
            }
        };
        let response = if job.what == "Move to Trash" {
            learn_name.await;
            next.run(request).await
        } else {
            tokio::join!(learn_name, next.run(request)).1
        };
        if response.status().is_client_error() || response.status().is_server_error() {
            let (parts, body) = response.into_parts();
            let body = to_bytes(body, 64 << 10).await.unwrap_or_default();
            let said: Option<Value> = serde_json::from_slice(&body).ok();
            let why = said.as_ref().and_then(|v| v["error"].as_str());
            let text = String::from_utf8_lossy(&body);
            app.tasks.end(id, Some(why.unwrap_or(&text)));
            return Response::from_parts(parts, Body::from(body));
        }
        let goes_on = response.status() == StatusCode::ACCEPTED && job.what == "Create VM";
        if goes_on || job.what == "Upload image" {
            let (parts, body) = response.into_parts();
            let body = to_bytes(body, 64 << 10).await.unwrap_or_default();
            let said: Value = serde_json::from_slice(&body).unwrap_or_default();
            let token = |key: &str| said[key].as_str().unwrap_or_default().to_string();
            let long = match goes_on {
                true => Long::Making(token("making")),
                false => Long::Upload(token("uploading")),
            };
            tokio::spawn(async move {
                let error = long.follow(&app, job.server.as_deref(), id).await;
                app.tasks.end(id, error.as_deref());
            });
            return Response::from_parts(parts, Body::from(body));
        }
        match job {
            Job {
                what: "Clone" | NEW_FROM_BACKUP,
                server,
                vm: Some(vm),
                ..
            } => {
                let long = match backup {
                    Some(backup) => Long::FromBackup(vm, backup),
                    None => Long::Clone(vm),
                };
                let error = tokio::time::timeout(LOOK, long.follow(&app, server.as_deref(), id));
                // Most are over by now, and are then told so at once.
                if let Ok(error) = error.await {
                    app.tasks.end(id, error.as_deref());
                } else {
                    tokio::spawn(async move {
                        let error = long.follow(&app, server.as_deref(), id).await;
                        app.tasks.end(id, error.as_deref());
                    });
                }
            }
            Job {
                what: "Back up",
                server,
                vm: Some(vm),
                ..
            } => {
                tokio::spawn(async move {
                    let long = Long::Backup(vm);
                    let error = long.follow(&app, server.as_deref(), id).await;
                    app.tasks.end(id, error.as_deref());
                });
            }
            Job {
                what: what @ ("Shut down" | "Suspend"),
                server,
                vm: Some(vm),
                ..
            } => {
                tokio::spawn(async move {
                    let error = follow(&app, what == "Suspend", server.as_deref(), &vm).await;
                    app.tasks.end(id, error);
                });
            }
            _ => app.tasks.end(id, None),
        }
        response
    });
    Ok(all.await.unwrap_or_else(|e| {
        let kind = [(header::CONTENT_TYPE, "text/plain")];
        (StatusCode::INTERNAL_SERVER_ERROR, kind, e.to_string()).into_response()
    }))
}

/// What goes on after it is asked for, and can be looked at.
enum Long {
    /// A clone of the VM with this id.
    Clone(String),
    /// A VM being made from this VM's backup.
    FromBackup(String, String),
    Making(String),
    Upload(String),
    /// The backup being made of the VM with this id.
    Backup(String),
}

impl Long {
    async fn look(&self, app: &Arc<Shared>, server: Option<&str>) -> Result<Value> {
        let why = |e| anyhow::anyhow!("{e}");
        let path = match (self, server) {
            (Self::Clone(id), None) => {
                return Ok(serde_json::to_value(app.control.cloning(id).map_err(why)?)?);
            }
            (Self::FromBackup(id, backup), None) => {
                let now = app.control.restoring(id, backup).map_err(why)?;
                return Ok(serde_json::to_value(now)?);
            }
            (Self::Making(token), None) => {
                return Ok(serde_json::to_value(
                    app.control.making(token).map_err(why)?,
                )?);
            }
            (Self::Upload(token), None) => {
                return Ok(serde_json::to_value(app.uploads.look(token).map_err(why)?)?);
            }
            (Self::Upload(token), Some(_)) => format!("/api/vms/images/{token}"),
            (Self::Backup(id), None) => {
                return Ok(serde_json::to_value(backups::look(app, id).map_err(why)?)?);
            }
            (Self::Backup(id), Some(_)) => format!("/api/vms/{id}/backups/now"),
            (Self::FromBackup(id, backup), Some(_)) => {
                format!("/api/vms/{id}/backups/{backup}/vm")
            }
            (Self::Clone(id), Some(_)) => format!("/api/vms/{id}/clone"),
            (Self::Making(token), Some(_)) => format!("/api/vms/new/{token}"),
        };
        servers::get(app, server.unwrap_or_default(), &path).await
    }

    /// Wait until it is over, however long it takes, and answer why it failed.
    async fn follow(&self, app: &Arc<Shared>, server: Option<&str>, task: i64) -> Option<String> {
        let mut heard = Instant::now();
        loop {
            if let Ok(now) = self.look(app, server).await {
                heard = Instant::now();
                if let Some(why) = now["error"].as_str() {
                    return Some(why.to_string());
                }
                if now["id"].is_string() {
                    return None;
                }
                if let Some(doing) = now["doing"].as_str().filter(|d| !d.is_empty()) {
                    app.tasks.say(task, doing);
                }
            } else if heard.elapsed() > LONGEST {
                return Some("The server stopped telling how it was going.".into());
            }
            tokio::time::sleep(LOOK).await;
        }
    }
}

/// Wait for the guest to have shut down, or to be suspended, and answer why it was not.
async fn follow(
    app: &Arc<Shared>,
    suspend: bool,
    server: Option<&str>,
    id: &str,
) -> Option<&'static str> {
    let begun = Instant::now();
    let mut seen = false;
    loop {
        tokio::time::sleep(LOOK).await;
        let waited = begun.elapsed();
        if waited > LONGEST {
            return Some("It was still not over after 10 minutes.");
        }
        // One that does not answer now may later.
        let Ok(vms) = vms(app, server).await else {
            continue;
        };
        let state = with_id(&vms, id).and_then(|vm| vm["state"].as_str());
        match (suspend, state) {
            (false, None | Some("stopped" | "suspended")) => return None,
            (true, Some("suspended" | "parked")) => return None,
            (true, None | Some("stopped")) => return Some("It stopped without being suspended."),
            (false, Some("stopping")) | (true, Some("suspending")) => seen = true,
            // It was over, and it was started again since.
            (false, _) if seen => return None,
            (true, _) if seen || waited > UNHEARD => {
                return Some(
                    "It was not suspended, and goes on running. A guest that cannot go quiet, as \
                     one with a shared folder, is woken again.",
                );
            }
            (false, _) if waited > UNHEARD => return Some("It goes on running."),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn job_named(name: &str) -> Job {
        Job {
            what: "Start",
            server: None,
            vm: Some("u".into()),
            name: name.into(),
        }
    }

    #[test]
    fn tasks_outlive_atrium_and_only_the_last_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new/atrium.db");
        let tasks = Tasks::open(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        for i in 0..KEPT + 5 {
            let id = tasks.begin("laptop", &job_named(&i.to_string()), None);
            tasks.end(id, (i == KEPT).then_some("no room"));
        }
        let open = tasks.begin("laptop", &job_named(""), None);
        tasks.name(open, "it's \"here\"");
        drop(tasks);

        let tasks = Tasks::open(&path).unwrap();
        assert_eq!(tasks.logged("", i64::MAX, 999).unwrap().len() as i64, KEPT);
        let list = tasks.list().unwrap();
        assert_eq!(list.len() as i64, RECENT);
        assert_eq!(list[0].name, "it's \"here\"");
        assert!(list[0].ended.is_some());
        let ended = list[0].error.as_deref().unwrap();
        assert!(ended.contains("Atrium ended"), "{ended}");
        assert_eq!((list[1].who.as_str(), &list[1].error), ("laptop", &None));
        assert_eq!(list[5].error.as_deref(), Some("no room"));
    }

    #[test]
    fn an_older_atriums_record_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("atrium.db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE task (id INTEGER PRIMARY KEY AUTOINCREMENT, begun INTEGER NOT NULL,
               ended INTEGER, who TEXT NOT NULL, what TEXT NOT NULL, server TEXT,
               server_name TEXT, vm TEXT, name TEXT NOT NULL, error TEXT) STRICT;
             INSERT INTO task (begun, ended, who, what, name) VALUES (1, 2, 'me', 'Start', 'box');
             PRAGMA user_version = 1;",
        )
        .unwrap();
        drop(db);
        for _ in 0..2 {
            let tasks = Tasks::open(&path).unwrap();
            assert_eq!(tasks.list().unwrap()[0].name, "box");
            assert_eq!(tasks.logged("", i64::MAX, 9).unwrap().len(), 1);
        }
    }

    #[test]
    fn wrong_keys_do_not_push_the_rest_out_of_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let tasks = Tasks::open(&dir.path().join("atrium.db")).unwrap();
        let here = IpAddr::from([127, 0, 0, 1]);
        tasks.signed("me", here, "Sign in", None);
        tasks.begin("me", &job_named("box"), None);
        for _ in 0..KEPT + KEPT_REFUSED {
            tasks.signed("", here, "Sign in", Some("no"));
        }
        tasks.begin("me", &job_named("another"), None);
        let all = tasks.logged("", i64::MAX, KEPT).unwrap();
        assert_eq!(all.len() as i64, KEPT_REFUSED + 3);
        assert!(all.iter().any(|e| e.task.name == "box"));
        assert_eq!(
            tasks.logged("", all[4].task.id, 3).unwrap()[0].task.id,
            all[5].task.id
        );
    }

    #[test]
    fn a_newer_atriums_record_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("atrium.db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch("PRAGMA user_version = 3").unwrap();
        let why = Tasks::open(&path).err().unwrap().to_string();
        assert!(why.contains("newer"), "{why}");
    }

    #[test]
    fn a_request_says_what_is_asked() {
        let of = |method: Method, path: &str, body: &str| {
            job(&method, path, body.as_bytes()).map(|j| {
                let (server, vm) = (j.server.unwrap_or_default(), j.vm.unwrap_or_default());
                format!("{}|{server}|{vm}|{}", j.what, j.name)
            })
        };
        for (path, body, job) in [
            ("vms/u/stop", "{}", "Shut down||u|"),
            ("vms/u/stop", r#"{"force":true}"#, "Force stop||u|"),
            ("servers/s/vms/u/suspend", "", "Suspend|s|u|"),
            ("vms/u/settings", "{\"change\":{}}", "Change settings||u|"),
            ("servers/s/vms/new", r#"{"name":"x"}"#, "Create VM|s||x"),
            ("keys/role", r#"{"name":"x"}"#, "Change key role|||x"),
            ("vms/u/agree", "{}", "Agree and start||u|"),
            ("vms/u/snapshots", r#"{"name":"x"}"#, "Take snapshot||u|"),
            (
                "servers/s/vms/u/snapshots/i/restore",
                "",
                "Go back to snapshot|s|u|",
            ),
            (
                "servers",
                r#"{"address":"a:1","key":"k"}"#,
                "Add server|||a:1",
            ),
        ] {
            let path = format!("/api/{path}");
            assert_eq!(of(Method::POST, &path, body).as_deref(), Some(job));
        }
        let removed = of(Method::DELETE, "/api/servers/s", "");
        assert_eq!(removed.as_deref(), Some("Remove server|s||"));
        assert_eq!(of(Method::POST, "/api/servers/look", "{}"), None);
        assert_eq!(of(Method::POST, "/api/vms/u/other", "{}"), None);
    }
}
