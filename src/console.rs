// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! A VM's serial console over a WebSocket.
//!
//! limina's supervisor holds the serial line and gives whoever attaches its recent output, then
//! the rest as it comes. This passes it on, and waits through a stop for the next start, so a page
//! left open shows that boot from its beginning.
//!
//! Binary messages are the line's bytes, either way. Text ones are about it: the page asks for
//! `type` or `watch`, and is told a [`Status`].
//!
//! What is typed reaches the guest only while the VM's `console-input` lever is on, because the
//! line can be a root shell. The lever lets every process of this user type, so Atrium turns it on
//! when the page asks and off again after the last page that did ([`Levers`]).

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket};
use axum::http::HeaderMap;
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::time::timeout;

use crate::access::Role;
use crate::limina::{self, Vm};
use crate::server::Shared;

const LEVER: &str = "console-input";
/// How often to look for a VM that is not up, and at whether the page is still signed in.
const LOOK: Duration = Duration::from_secs(1);
/// How long a browser or a guest may take none of what it is sent.
const STALL: Duration = Duration::from_secs(5);
/// How much of the last run's log is shown while the VM is stopped: what a supervisor keeps too.
const TAIL: u64 = 64 << 10;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Status {
    name: String,
    /// The line is attached. Without it, `note` says why when that is not that the VM is stopped.
    live: bool,
    typing: bool,
    /// The page's key does not let it type.
    watch_only: bool,
    /// What was shown before is not continued by what comes next.
    clear: bool,
    note: Option<String>,
}

/// Why a console ended for good.
pub struct Gone;

/// Serve `ws` until the browser leaves or is signed out.
pub async fn serve(mut ws: WebSocket, app: Arc<Shared>, id: String, headers: HeaderMap) {
    let _ = run(&mut ws, &app, &id, &headers).await;
    let _ = timeout(STALL, ws.send(Message::Close(None))).await;
}

async fn run(
    ws: &mut WebSocket,
    app: &Arc<Shared>,
    id: &str,
    headers: &HeaderMap,
) -> Result<(), Gone> {
    let mut last = None;
    let mut seen_live = false;
    loop {
        let vm = find(app, id).await;
        let mut why = None;
        if let Ok(vm) = &vm
            && let Some(pid) = vm.pid
        {
            match attach(pid).await {
                Ok(line) => {
                    let mut status = Status {
                        name: vm.name.clone(),
                        live: true,
                        typing: false,
                        watch_only: !may_use(app, headers)?,
                        clear: true,
                        note: None,
                    };
                    say(ws, &status).await?;
                    seen_live = true;
                    status.clear = false;
                    pump(ws, app, headers, line, pid, status).await?;
                    last = None;
                    // The supervisor may take a moment to be gone.
                    pause(ws, app, headers).await?;
                    continue;
                }
                Err(e) => why = Some(format!("{e:#}")),
            }
        }
        let (name, note) = match &vm {
            Ok(vm) => (vm.name.clone(), why),
            Err(why) => (String::new(), Some(why.clone())),
        };
        let status = Status {
            name,
            live: false,
            typing: false,
            watch_only: !may_use(app, headers)?,
            clear: false,
            note,
        };
        if last.as_ref() != Some(&status) {
            say(ws, &status).await?;
            // The end of the last run, unless it is on the page already.
            if let Ok(vm) = &vm
                && last.is_none()
                && !seen_live
            {
                let log = tail(&vm.path.join("logs/console.log")).unwrap_or_default();
                send(ws, Message::Binary(log.into())).await?;
            }
            last = Some(status);
        }
        pause(ws, app, headers).await?;
    }
}

/// Pass the line on until the supervisor lets go of it.
async fn pump(
    ws: &mut WebSocket,
    app: &Arc<Shared>,
    headers: &HeaderMap,
    mut line: UnixStream,
    pid: i32,
    mut status: Status,
) -> Result<(), Gone> {
    let mut typing: Option<Typing> = None;
    let mut look = tokio::time::interval(LOOK);
    let mut buf = vec![0u8; 16 << 10];
    loop {
        tokio::select! {
            read = line.read(&mut buf) => match read {
                Ok(0) | Err(_) => return Ok(()),
                Ok(n) => send(ws, Message::Binary(Bytes::copy_from_slice(&buf[..n]))).await?,
            },
            asked = ws.recv() => match asked {
                Some(Ok(Message::Binary(keys))) if typing.is_some() => {
                    // A guest that reads nothing holds up its own console and no other.
                    if !matches!(timeout(STALL, line.write_all(&keys)).await, Ok(Ok(()))) {
                        return Ok(());
                    }
                }
                Some(Ok(Message::Text(what))) => {
                    status.note = None;
                    match what.as_str() {
                        "type" if !may_use(app, headers)? => {
                            typing = None;
                            status.note = Some("Typing needs an operator's key.".into());
                        }
                        "type" if typing.is_none() => match allow(app, pid, LEVER).await {
                            Ok(t) => typing = Some(t),
                            Err(e) => status.note = Some(format!("Typing stays off: {e:#}")),
                        },
                        "watch" => typing = None,
                        _ => {}
                    }
                    status.typing = typing.is_some();
                    say(ws, &status).await?;
                }
                Some(Ok(Message::Close(_)) | Err(_)) | None => return Err(Gone),
                Some(Ok(_)) => {}
            },
            _ = look.tick() => if status.watch_only == may_use(app, headers)? {
                status.watch_only = !status.watch_only;
                typing = None;
                status.typing = false;
                say(ws, &status).await?;
            },
        }
    }
}

/// Wait a moment, unless the page leaves.
pub async fn pause(ws: &mut WebSocket, app: &Shared, headers: &HeaderMap) -> Result<(), Gone> {
    let over = tokio::time::sleep(LOOK);
    tokio::pin!(over);
    loop {
        tokio::select! {
            _ = &mut over => return signed_in(app, headers),
            asked = ws.recv() => match asked {
                Some(Ok(Message::Close(_)) | Err(_)) | None => return Err(Gone),
                Some(Ok(_)) => {}
            },
        }
    }
}

/// A console outlives the request it was opened by, and must not outlive its key.
pub fn signed_in(app: &Shared, headers: &HeaderMap) -> Result<(), Gone> {
    match app.signed_in(headers) {
        Ok(true) => Ok(()),
        _ => Err(Gone),
    }
}

/// Whether the page may type, click and the like, and not only watch.
pub fn may_use(app: &Shared, headers: &HeaderMap) -> Result<bool, Gone> {
    match app.who(headers) {
        Ok(Some(who)) => Ok(who.role >= Role::Operator),
        _ => Err(Gone),
    }
}

async fn say(ws: &mut WebSocket, status: &Status) -> Result<(), Gone> {
    let text = serde_json::to_string(status).map_err(|_| Gone)?;
    send(ws, Message::Text(text.into())).await
}

pub async fn send(ws: &mut WebSocket, message: Message) -> Result<(), Gone> {
    match timeout(STALL, ws.send(message)).await {
        Ok(Ok(())) => Ok(()),
        _ => Err(Gone),
    }
}

pub async fn find(app: &Arc<Shared>, id: &str) -> Result<Vm, String> {
    let (app, id) = (app.clone(), id.to_string());
    let found = tokio::task::spawn_blocking(move || app.control.find(&id)).await;
    match found {
        Ok(Ok(vm)) => Ok(vm),
        Ok(Err(why)) => Err(why.to_string()),
        Err(e) => Err(e.to_string()),
    }
}

/// The supervisor's serial line, past its answer.
async fn attach(pid: i32) -> Result<UnixStream> {
    let ask = async {
        let mut line = UnixStream::connect(limina::socket(pid))
            .await
            .context("the VM does not answer")?;
        line.write_all(b"console\n").await?;
        // By the byte: the output follows the answer at once, and is not to be taken with it.
        let mut answer = Vec::new();
        loop {
            match line.read_u8().await.context("the VM does not answer")? {
                b'\n' => break,
                b if answer.len() < 4096 => answer.push(b),
                _ => anyhow::bail!("the VM's answer makes no sense"),
            }
        }
        let answer = String::from_utf8_lossy(&answer).into_owned();
        anyhow::ensure!(
            answer == "ok",
            "{}",
            answer.strip_prefix("err ").unwrap_or(&answer)
        );
        Ok(line)
    };
    timeout(STALL, ask)
        .await
        .context("the VM does not answer")?
}

/// The last of a log. Its folder came with the bundle, so a link in it is not followed.
fn tail(log: &Path) -> Result<Vec<u8>> {
    let mut file = std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(log)?;
    let meta = file.metadata()?;
    anyhow::ensure!(meta.is_file(), "not a file");
    file.seek(SeekFrom::Start(meta.len().saturating_sub(TAIL)))?;
    let mut bytes = Vec::new();
    file.take(TAIL).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// The levers pages here are using, by supervisor and name.
#[derive(Default)]
pub struct Levers(Mutex<HashMap<(i32, &'static str), Use>>);

struct Use {
    pages: usize,
    /// It was off, so it is turned off again.
    ours: bool,
}

impl Levers {
    fn take(&self, pid: i32, lever: &'static str) -> Result<()> {
        let mut used = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(u) = used.get_mut(&(pid, lever)) {
            u.pages += 1;
            return Ok(());
        }
        let was_on = limina::debug(pid, "status")?
            .iter()
            .any(|l| l.starts_with(&format!("lever {lever} on")));
        if !was_on {
            limina::debug(pid, &format!("lever {lever} on"))?;
        }
        let ours = !was_on;
        used.insert((pid, lever), Use { pages: 1, ours });
        Ok(())
    }

    fn give_back(&self, pid: i32, lever: &'static str) {
        let mut used = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let Some(u) = used.get_mut(&(pid, lever)) else {
            return;
        };
        u.pages -= 1;
        if u.pages > 0 {
            return;
        }
        if u.ours {
            // A VM that is gone took its lever along.
            let _ = limina::debug(pid, &format!("lever {lever} off"));
        }
        used.remove(&(pid, lever));
    }
}

/// A page that may type, for as long as this lives.
pub struct Typing {
    app: Arc<Shared>,
    pid: i32,
    lever: &'static str,
}

pub async fn allow(app: &Arc<Shared>, pid: i32, lever: &'static str) -> Result<Typing> {
    let app = app.clone();
    tokio::task::spawn_blocking(move || {
        app.levers.take(pid, lever)?;
        Ok(Typing { app, pid, lever })
    })
    .await?
}

impl Drop for Typing {
    // Not handed to another thread: when Atrium ends, there may be none to run it.
    fn drop(&mut self) {
        self.app.levers.give_back(self.pid, self.lever);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::control::tests::fake;
    use crate::keys::Keys;
    use crate::limina::tests::bundle;
    use futures_util::{SinkExt, StreamExt};
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
    use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest};

    type Client = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    /// A supervisor's two sockets, with a guest that says back what it is typed.
    pub(crate) struct Supervisor {
        pid: i32,
        pub(crate) lever: Arc<AtomicBool>,
        /// The guest's screen is off, until there is input.
        pub(crate) dark: Arc<AtomicBool>,
        lock: Option<std::fs::File>,
    }

    impl Supervisor {
        pub(crate) fn start(bundle: &Path) -> Self {
            // Above any pid macOS gives out.
            static NEXT: AtomicI32 = AtomicI32::new(0);
            let own = i32::try_from(std::process::id()).unwrap();
            let pid = own * 1000 + 100_000_000 + NEXT.fetch_add(1, Ordering::SeqCst);
            let lever = Arc::new(AtomicBool::new(false));
            let dark = Arc::new(AtomicBool::new(false));
            for debug in [false, true] {
                let path = if debug {
                    limina::debug_socket(pid)
                } else {
                    limina::socket(pid)
                };
                let listener = UnixListener::bind(path).unwrap();
                let (lever, dark) = (lever.clone(), dark.clone());
                std::thread::spawn(move || {
                    for s in listener.incoming() {
                        let (lever, dark) = (lever.clone(), dark.clone());
                        std::thread::spawn(move || answer(s.unwrap(), &lever, &dark));
                    }
                });
            }
            let lock = std::fs::File::create(bundle.join("run/lock")).unwrap();
            lock.lock().unwrap();
            std::fs::write(bundle.join("run/supervisor.pid"), pid.to_string()).unwrap();
            Self {
                pid,
                lever,
                dark,
                lock: Some(lock),
            }
        }
    }

    impl Drop for Supervisor {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(limina::socket(self.pid));
            let _ = std::fs::remove_file(limina::debug_socket(self.pid));
        }
    }

    fn answer(mut s: std::os::unix::net::UnixStream, lever: &AtomicBool, dark: &AtomicBool) {
        let mut line = String::new();
        BufReader::new(s.try_clone().unwrap())
            .read_line(&mut line)
            .unwrap();
        let on = lever.load(Ordering::SeqCst);
        match line.trim() {
            "info" => s.write_all(b"parked no\nok\n").unwrap(),
            "status" => {
                let on = if on { "on" } else { "off" };
                writeln!(s, "lever console-input {on} LIMINA_CONSOLE_INPUT x").unwrap();
                write!(s, "lever input-inject {on} LIMINA_INPUT_INJECT x\nok\n").unwrap();
            }
            "lever console-input on" | "lever input-inject on" => {
                lever.store(true, Ordering::SeqCst);
                s.write_all(b"ok\n").unwrap();
            }
            "lever console-input off" | "lever input-inject off" => {
                lever.store(false, Ordering::SeqCst);
                s.write_all(b"ok\n").unwrap();
            }
            "console" => {
                s.write_all(b"ok\nbacklog").unwrap();
                let mut buf = [0u8; 64];
                while let Ok(n @ 1..) = s.read(&mut buf) {
                    if &buf[..n] == b"poweroff" {
                        return;
                    }
                    if lever.load(Ordering::SeqCst) {
                        s.write_all(&buf[..n]).unwrap();
                    } else {
                        s.write_all(b"REFUSED").unwrap();
                    }
                }
            }
            "screen" => {
                let frame = |s: &mut std::os::unix::net::UnixStream, kind: u8, what: &str| {
                    let mut bytes = vec![kind];
                    bytes.extend((what.len() as u32).to_be_bytes());
                    bytes.extend(what.as_bytes());
                    let _ = s.write_all(&bytes);
                };
                s.write_all(b"ok\n").unwrap();
                while dark.load(Ordering::SeqCst) {
                    frame(&mut s, b'n', "nothing on its main display");
                    std::thread::sleep(Duration::from_millis(50));
                }
                frame(&mut s, b'k', "FRAME");
                for asked in BufReader::new(s.try_clone().unwrap()).lines() {
                    match asked.unwrap_or_default().as_str() {
                        "clipboard on" => frame(&mut s, b'c', "from the guest"),
                        "clipboard off" => {}
                        asked => frame(&mut s, b'd', &format!("[{asked}]")),
                    }
                }
            }
            capture if capture.starts_with("capture still") => {
                s.write_all(b"err the guest has not flipped a frame\n")
                    .unwrap();
            }
            input if input.starts_with("input ") => {
                let on = lever.load(Ordering::SeqCst);
                if on {
                    dark.store(false, Ordering::SeqCst);
                }
                let said: &[u8] = if on { b"ok\n" } else { b"err off\n" };
                let _ = s.write_all(&said.repeat(2));
            }
            // A connection for input that has none yet.
            "" => {}
            other => panic!("asked {other}"),
        }
    }

    pub(crate) struct Site {
        dir: tempfile::TempDir,
        app: Arc<Shared>,
        key: String,
        port: u16,
    }

    pub(crate) async fn site() -> Site {
        let dir = tempfile::tempdir().unwrap();
        bundle(dir.path(), "vm", "u");
        let keys = Keys::at(dir.path().join("keys.toml"));
        let key = keys.create("test", Role::Administrator).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let servers = crate::servers::Servers::at(
            dir.path().join("servers.toml"),
            crate::servers::Secrets::Memory,
        );
        let tasks = crate::tasks::Tasks::open(&dir.path().join("atrium.db")).unwrap();
        let app = Shared::new(fake(dir.path()), keys, servers, tasks, "mac".into());
        let router = crate::server::router(app.clone(), crate::server::Door::loopback(port));
        tokio::spawn(async move { axum::serve(listener, router).await });
        Site {
            dir,
            app,
            key,
            port,
        }
    }

    impl Site {
        pub(crate) fn bundle(&self) -> std::path::PathBuf {
            self.dir.path().join("vm.liminavm")
        }

        pub(crate) async fn open(
            &self,
            what: &str,
            headers: &[(&'static str, String)],
        ) -> tungstenite::Result<Client> {
            let url = format!("ws://127.0.0.1:{}/api/vms/u/{what}", self.port);
            let mut request = url.into_client_request()?;
            for (name, value) in headers {
                request.headers_mut().insert(*name, value.parse().unwrap());
            }
            Ok(tokio_tungstenite::connect_async(request).await?.0)
        }

        pub(crate) fn bearer(&self) -> (&'static str, String) {
            ("authorization", format!("Bearer {}", self.key))
        }
    }

    /// Read until a status, or bytes, that `is` it.
    pub(crate) async fn until(
        ws: &mut Client,
        what: &str,
        is: impl Fn(&str, &serde_json::Value) -> bool,
    ) {
        let mut bytes = String::new();
        let mut status = serde_json::Value::Null;
        let look = async {
            while !is(&bytes, &status) {
                match ws.next().await.expect("it ended").unwrap() {
                    tungstenite::Message::Binary(b) => {
                        bytes.push_str(&String::from_utf8_lossy(&b));
                    }
                    tungstenite::Message::Text(t) => status = serde_json::from_str(&t).unwrap(),
                    _ => {}
                }
            }
        };
        if timeout(Duration::from_secs(10), look).await.is_err() {
            panic!("{what}: got {bytes:?} and {status}");
        }
    }

    pub(crate) async fn soon(what: &str, is: impl Fn() -> bool) {
        for _ in 0..200 {
            if is() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{what}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_console_needs_a_key_and_a_page_of_this_server() {
        let site = site().await;
        let refused =
            async |headers: &[(&'static str, String)]| match site.open("console", headers).await {
                Err(tungstenite::Error::Http(r)) => r.status().as_u16(),
                other => panic!("{:?}", other.map(|_| ())),
            };
        assert_eq!(refused(&[]).await, 401);
        let other = ("origin", "http://localhost:3000".to_string());
        assert_eq!(refused(&[site.bearer(), other]).await, 403);
        // A cookie, and nothing said of where from.
        assert_eq!(refused(&[("cookie", "atrium_session=x".into())]).await, 403);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn it_watches_until_asked_to_type_and_leaves_the_lever_as_it_was() {
        let site = site().await;
        let vm = Supervisor::start(&site.bundle());
        let mut a = site.open("console", &[site.bearer()]).await.unwrap();
        until(&mut a, "backlog", |b, s| {
            b == "backlog" && s["live"] == true
        })
        .await;
        a.send(tungstenite::Message::binary("early")).await.unwrap();
        a.send(tungstenite::Message::text("type")).await.unwrap();
        until(&mut a, "typing", |b, s| {
            assert_eq!(b, "", "what came before leave to type was passed on");
            s["typing"] == true
        })
        .await;
        a.send(tungstenite::Message::binary("ls")).await.unwrap();
        until(&mut a, "echo", |b, _| b == "ls").await;

        let mut b = site.open("console", &[site.bearer()]).await.unwrap();
        b.send(tungstenite::Message::text("type")).await.unwrap();
        until(&mut b, "typing", |_, s| s["typing"] == true).await;
        a.send(tungstenite::Message::text("watch")).await.unwrap();
        until(&mut a, "watching", |_, s| s["typing"] == false).await;
        assert!(vm.lever.load(Ordering::SeqCst), "the other one still types");
        drop(b);
        soon("the lever is off again", || {
            !vm.lever.load(Ordering::SeqCst)
        })
        .await;

        // Turned on by someone else, it is theirs.
        vm.lever.store(true, Ordering::SeqCst);
        a.send(tungstenite::Message::text("type")).await.unwrap();
        until(&mut a, "typing", |_, s| s["typing"] == true).await;
        drop(a);
        soon("the console is given back", || {
            site.app.levers.0.lock().unwrap().is_empty()
        })
        .await;
        assert!(vm.lever.load(Ordering::SeqCst));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn it_shows_the_last_run_and_goes_on_with_the_next() {
        let site = site().await;
        let logs = site.bundle().join("logs");
        std::fs::create_dir(&logs).unwrap();
        std::fs::write(logs.join("console.log"), "last time").unwrap();
        let mut ws = site.open("console", &[site.bearer()]).await.unwrap();
        until(&mut ws, "log", |b, s| {
            b == "last time" && s["live"] == false
        })
        .await;
        let mut vm = Supervisor::start(&site.bundle());
        until(&mut ws, "live", |b, s| b == "backlog" && s["clear"] == true).await;
        ws.send(tungstenite::Message::text("type")).await.unwrap();
        until(&mut ws, "typing", |_, s| s["typing"] == true).await;
        vm.lock = None;
        ws.send(tungstenite::Message::binary("poweroff"))
            .await
            .unwrap();
        until(&mut ws, "stopped", |b, s| {
            assert_eq!(b, "", "the log is on the page already");
            s["live"] == false && s["typing"] == false
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn it_ends_with_its_key() {
        let site = site().await;
        let vm = Supervisor::start(&site.bundle());
        let mut ws = site.open("console", &[site.bearer()]).await.unwrap();
        ws.send(tungstenite::Message::text("type")).await.unwrap();
        until(&mut ws, "typing", |_, s| s["typing"] == true).await;
        site.app.keys.revoke("test", false).unwrap();
        let end = async {
            while let Some(Ok(m)) = ws.next().await
                && !m.is_close()
            {}
        };
        timeout(Duration::from_secs(5), end)
            .await
            .expect("it goes on");
        soon("the lever is off", || !vm.lever.load(Ordering::SeqCst)).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_viewer_watches_and_an_operator_made_one_stops_typing() {
        let site = site().await;
        let vm = Supervisor::start(&site.bundle());
        let key = site.app.keys.create("tv", Role::Viewer).unwrap();
        let bearer = ("authorization", format!("Bearer {key}"));
        let mut ws = site
            .open("console", std::slice::from_ref(&bearer))
            .await
            .unwrap();
        until(&mut ws, "backlog", |b, s| {
            b == "backlog" && s["watch_only"] == true
        })
        .await;
        ws.send(tungstenite::Message::text("type")).await.unwrap();
        ws.send(tungstenite::Message::binary("rm")).await.unwrap();
        until(&mut ws, "refused", |b, s| {
            assert!(b.is_empty() && s["typing"] != true, "a viewer typed: {b}");
            s["note"].as_str().is_some_and(|n| n.contains("operator"))
        })
        .await;
        assert!(!vm.lever.load(Ordering::SeqCst));

        site.app.keys.set_role("tv", Role::Operator, true).unwrap();
        until(&mut ws, "allowed", |_, s| s["watch_only"] == false).await;
        ws.send(tungstenite::Message::text("type")).await.unwrap();
        until(&mut ws, "typing", |_, s| s["typing"] == true).await;
        site.app.keys.set_role("tv", Role::Viewer, true).unwrap();
        until(&mut ws, "stopped", |_, s| {
            s["typing"] == false && s["watch_only"] == true
        })
        .await;
        soon("the lever is off", || !vm.lever.load(Ordering::SeqCst)).await;
    }

    #[test]
    fn a_log_that_is_a_link_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let (real, link) = (dir.path().join("real"), dir.path().join("link"));
        std::fs::write(&real, vec![b'x'; TAIL as usize + 9]).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(tail(&real).unwrap().len(), TAIL as usize);
        assert!(tail(&link).is_err());
    }
}
