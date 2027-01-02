// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! A VM's screen over a WebSocket.
//!
//! A page that plays video says so, and is then sent what limina's supervisor streams (`screen` on
//! its socket): H.264, and an exact picture once the screen rests. With a limina that does not
//! stream, or a page that does not play, there are pictures alone: the supervisor writes the frame
//! on glass to a PNG when asked (`capture still`). Keys and pointer moves go to the guest by its
//! `input`. That and `capture still` are debugging aids, and nothing says a later limina still has
//! them as they are.
//!
//! A binary message is a PNG as it is, or a byte naming what follows: `k` and `d` for video that
//! needs nothing before it and that does, `p` for a PNG. The page answers each once it is drawn,
//! and no more than a few are on their way: a slow connection gets fewer, not late ones. The page's
//! messages are an [`Asked`]. The guest's pointer is not in the pictures; the browser's own stands
//! in for it.
//!
//! Text goes between the guest's clipboard and the browser's for a page that uses the VM, and for no
//! other: what is copied there is as private as what is typed.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use axum::extract::ws::{Message, WebSocket};
use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::OwnedWriteHalf;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::console::{Gone, Typing, allow, find, may_use, send, signed_in};
use crate::limina::{self, Vm};
use crate::server::Shared;

const LEVER: &str = "input-inject";
const LOOK: Duration = Duration::from_secs(1);
const STALL: Duration = Duration::from_secs(5);
/// Between two looks at a screen that is changing or being used, and at one that is not.
const BUSY: Duration = Duration::from_millis(25);
const IDLE: Duration = Duration::from_millis(200);
/// How long after the last change or input it counts as idle.
const LINGER: Duration = Duration::from_secs(2);
/// How long a screen that was there may be gone, as it is for a moment when the guest changes its mode.
const GAP: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Status {
    name: String,
    live: bool,
    control: bool,
    /// The page's key does not let it use them.
    watch_only: bool,
    /// Text goes to and from the guest's clipboard.
    clipboard: bool,
    /// The VM runs, whether or not there is something to see of it.
    up: bool,
    /// It has a screen, and its guest shows nothing on it: desktops turn it off when they are idle.
    dark: bool,
    note: Option<String>,
}

/// Text that was copied in the guest.
#[derive(Serialize)]
struct Copied {
    copied: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
enum Asked {
    /// The page plays video.
    Video,
    /// It lost its place in it, and needs a frame to begin with.
    Restart,
    /// Have the guest turn its screen on again.
    Wake,
    /// The last picture is drawn.
    Drawn,
    /// What the guest's next paste is to be.
    Paste(String),
    /// Use the keyboard and pointer, or only watch.
    Control(bool),
    /// The pointer, from 0 to 1 across and down the screen.
    At(f64, f64),
    Button(Button, bool),
    Key(String, bool),
    /// Wheel detents, up and right.
    Scroll(f64, f64),
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Button {
    Left,
    Middle,
    Right,
}

impl Asked {
    /// As limina's `input` verb. `None` for what is not input, or is no input there is.
    fn verb(&self) -> Option<String> {
        let way = |down: &bool| if *down { "down" } else { "up" };
        Some(match self {
            Asked::Video
            | Asked::Restart
            | Asked::Wake
            | Asked::Drawn
            | Asked::Paste(_)
            | Asked::Control(_) => {
                return None;
            }
            Asked::At(x, y) => {
                format!("abs-norm {:.5} {:.5}", x.clamp(0., 1.), y.clamp(0., 1.))
            }
            Asked::Button(button, down) => {
                let name = match button {
                    Button::Left => "left",
                    Button::Middle => "middle",
                    Button::Right => "right",
                };
                format!("button {} {name}", way(down))
            }
            Asked::Key(name, down) => {
                let known = name.strip_prefix("KEY_").is_some_and(|n| {
                    (1..=24).contains(&n.len())
                        && n.bytes()
                            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                });
                if !known {
                    return None;
                }
                format!("key {} {name}", way(down))
            }
            Asked::Scroll(up, right) => {
                let most = |v: &f64| v.clamp(-20., 20.);
                format!("scroll {:.3} {:.3}", most(up), most(right))
            }
        })
    }
}

/// The keyboard and pointer, for as long as this lives: limina lets go of what the connection
/// holds pressed when it closes, and then the lever is given back.
struct Hands {
    line: UnixStream,
    _lever: Typing,
}

impl Hands {
    async fn take(app: &Arc<Shared>, pid: i32) -> Result<Self> {
        let lever = allow(app, pid, LEVER).await?;
        let line = UnixStream::connect(limina::socket(pid))
            .await
            .context("the VM does not answer")?;
        Ok(Self {
            line,
            _lever: lever,
        })
    }
}

/// What limina says of a screen on which there is nothing now.
fn is_dark(why: &str) -> bool {
    why.contains("has not flipped a frame") || why.contains("on glass yet")
}

/// Move the guest's pointer there and back, as someone at it would to have the screen come on.
async fn wake(app: &Arc<Shared>, pid: i32) -> Result<()> {
    let mut hands = Hands::take(app, pid).await?;
    hands
        .line
        .write_all(b"input rel 1 0\ninput rel -1 0\n")
        .await?;
    // Both are answered once they are done, and not before is the lever let go of.
    let mut answers = BufReader::new(&mut hands.line);
    for _ in 0..2 {
        let mut said = String::new();
        timeout(STALL, answers.read_line(&mut said)).await??;
        anyhow::ensure!(said == "ok\n", "{}", said.trim());
    }
    Ok(())
}

/// Wait before the next look at a VM with nothing to show, and answer whether it is to be woken.
async fn rest(
    ws: &mut WebSocket,
    app: &Shared,
    headers: &HeaderMap,
    plays: &mut bool,
) -> Result<bool, Gone> {
    let over = tokio::time::sleep(LOOK);
    tokio::pin!(over);
    loop {
        tokio::select! {
            () = &mut over => return signed_in(app, headers).map(|()| false),
            asked = ws.recv() => match asked {
                Some(Ok(Message::Close(_)) | Err(_)) | None => return Err(Gone),
                Some(Ok(Message::Text(text))) => match serde_json::from_str(&text) {
                    Ok(Asked::Video) => *plays = true,
                    Ok(Asked::Wake) => return Ok(true),
                    _ => {}
                },
                Some(Ok(_)) => {}
            },
        }
    }
}

/// The longest thing there is in a stream: an exact picture of a very large screen.
const LONGEST: usize = 64 << 20;

/// limina's stream of the screen.
struct Video {
    ask: OwnedWriteHalf,
    /// What comes, by its kind. It ends with the stream.
    comes: mpsc::Receiver<(u8, Vec<u8>)>,
}

impl Video {
    async fn open(pid: i32) -> Result<Self> {
        let stream = UnixStream::connect(limina::socket(pid)).await?;
        let (read, mut ask) = stream.into_split();
        let mut read = BufReader::new(read);
        ask.write_all(b"screen\n").await?;
        let mut said = String::new();
        timeout(STALL, read.read_line(&mut said)).await??;
        anyhow::ensure!(said == "ok\n", "limina does not stream: {}", said.trim());
        // limina sends no more than a few ahead of what is drawn.
        let (to, comes) = mpsc::channel(4);
        tokio::spawn(async move {
            // Ends with the stream, or with who reads it.
            while let Ok(one) = one_of(&mut read).await
                && to.send(one).await.is_ok()
            {}
        });
        Ok(Self { ask, comes })
    }

    async fn ask(&mut self, line: &str) -> Result<()> {
        timeout(STALL, self.ask.write_all(format!("{line}\n").as_bytes())).await??;
        Ok(())
    }
}

/// The next thing in the stream: its kind, its length, and that much.
async fn one_of(read: &mut (impl AsyncReadExt + Unpin)) -> Result<(u8, Vec<u8>)> {
    let kind = read.read_u8().await?;
    let len = read.read_u32().await? as usize;
    anyhow::ensure!(len <= LONGEST, "a frame of {len} bytes");
    let mut bytes = vec![0; len];
    read.read_exact(&mut bytes).await?;
    Ok((kind, bytes))
}

struct Picture {
    /// Which frame it is: the same words as long as the screen has not changed.
    frame: String,
    png: Vec<u8>,
}

/// The frame on glass, unless it is `seen`.
fn look(pid: i32, dir: &Path, seen: &str) -> Result<Option<Picture>> {
    // A file of its own: a look that was given up on may still be writing.
    let file = tempfile::Builder::new().suffix(".png").tempfile_in(dir)?;
    let file = file.path();
    #[derive(Deserialize)]
    struct Tag {
        slot: u32,
        epoch: u64,
        flip: u64,
    }
    let said = limina::debug(pid, &format!("capture still main {}", file.display()))?;
    let tag: Tag = serde_json::from_str(said.first().context("limina said nothing of it")?)?;
    let frame = format!("{}/{}/{}", tag.slot, tag.epoch, tag.flip);
    if frame == seen {
        return Ok(None);
    }
    let png = std::fs::read(file)?;
    Ok(Some(Picture { frame, png }))
}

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
    // Readable by this user alone, and gone with the page.
    let dir = tempfile::tempdir().map_err(|_| Gone)?;
    let mut last = None;
    let mut plays = false;
    loop {
        let mut pid = None;
        let (name, mut note) = match find(app, id).await {
            Ok(vm) => match vm.pid {
                Some(at) => {
                    let why = watch(ws, app, headers, at, &vm, dir.path(), &mut plays).await?;
                    pid = up(app, &vm, at).await.then_some(at);
                    (vm.name, Some(why))
                }
                None => (vm.name, None),
            },
            Err(why) => (String::new(), Some(why)),
        };
        let dark = pid.is_some() && note.as_deref().is_some_and(is_dark);
        if dark {
            note = None;
        }
        if let Some(n) = note.as_mut().filter(|n| n.contains("no window")) {
            *n = "This VM runs without a window or a screen. Screen, under Display in its Hardware, gives it one from its next start, if the Limina there knows how.".into();
        }
        let status = Status {
            name,
            live: false,
            control: false,
            watch_only: !may_use(app, headers)?,
            clipboard: false,
            up: pid.is_some(),
            dark,
            note,
        };
        // A watch in between may have said something else.
        if pid.is_some() || last.as_ref() != Some(&status) {
            say(ws, &status).await?;
            last = Some(status);
        }
        if rest(ws, app, headers, &mut plays).await?
            && let Some(pid) = pid.filter(|_| dark)
            && may_use(app, headers)?
        {
            // One that failed can be asked for again.
            let _ = wake(app, pid).await;
        }
    }
}

/// Show the screen until it cannot be had, and answer why.
async fn watch(
    ws: &mut WebSocket,
    app: &Arc<Shared>,
    headers: &HeaderMap,
    pid: i32,
    vm: &Vm,
    dir: &Path,
    plays: &mut bool,
) -> Result<String, Gone> {
    let take = |seen: String, wait: Duration| -> JoinHandle<Result<Option<Picture>>> {
        let dir: PathBuf = dir.into();
        tokio::spawn(async move {
            tokio::time::sleep(wait).await;
            tokio::task::spawn_blocking(move || look(pid, &dir, &seen)).await?
        })
    };
    let mut status = Status {
        name: vm.name.clone(),
        live: true,
        control: false,
        watch_only: !may_use(app, headers)?,
        clipboard: false,
        up: true,
        dark: false,
        note: None,
    };
    let mut hands: Option<Hands> = None;
    let mut seen = String::new();
    let mut active = Instant::now();
    let mut started = false;
    let mut there = Instant::now();
    let mut video = match *plays {
        true => Video::open(pid).await.ok(),
        false => None,
    };
    // One look at a time, and none while the page is still drawing, or there is video.
    let mut shot = video.is_none().then(|| take(seen.clone(), Duration::ZERO));
    // A picture of ours is not drawn yet, which the stream is not to hear of.
    let mut owed = false;
    // A stream says that there is nothing to see only after a while.
    let asleep = tokio::time::sleep(2 * LOOK);
    tokio::pin!(asleep);
    let mut told = false;
    let mut signed = tokio::time::interval(LOOK);
    let mut answers = [0u8; 1024];
    loop {
        tokio::select! {
            taken = async { shot.as_mut().expect("guarded").await }, if shot.is_some() => {
                shot = None;
                let taken = taken.map_err(anyhow::Error::from).flatten();
                if taken.is_ok() {
                    there = Instant::now();
                }
                match taken {
                    Ok(Some(picture)) => {
                        if !started {
                            started = true;
                            status.live = true;
                            status.dark = false;
                            say(ws, &status).await?;
                        }
                        active = Instant::now();
                        seen = picture.frame;
                        owed = true;
                        send(ws, Message::Binary(picture.png.into())).await?;
                    }
                    Ok(None) => {
                        let wait = if active.elapsed() < LINGER { BUSY } else { IDLE };
                        shot = Some(take(seen.clone(), wait));
                    }
                    // What holds the keyboard and mouse goes on holding them meanwhile.
                    Err(_) if started && there.elapsed() < GAP && up(app, vm, pid).await => {
                        shot = Some(take(seen.clone(), IDLE));
                    }
                    Err(e) => return Ok(format!("{e:#}")),
                }
            },
            came = async { video.as_mut().expect("guarded").comes.recv().await }, if video.is_some() => {
                match came {
                    Some((b'c', text)) => if hands.is_some() {
                        let copied = String::from_utf8_lossy(&text).into_owned();
                        let text = serde_json::to_string(&Copied { copied }).map_err(|_| Gone)?;
                        send(ws, Message::Text(text.into())).await?;
                    },
                    Some((b'n', _)) => {
                        started = false;
                        told = true;
                        status.live = false;
                        status.dark = true;
                        status.note = None;
                        say(ws, &status).await?;
                    }
                    Some((kind, mut bytes)) => {
                        if !started {
                            started = true;
                            status.live = true;
                            status.dark = false;
                            status.note = None;
                            say(ws, &status).await?;
                        }
                        there = Instant::now();
                        bytes.insert(0, kind);
                        send(ws, Message::Binary(bytes.into())).await?;
                    }
                    // It cannot be streamed, or no longer: pictures do, if there are any.
                    None => {
                        video = None;
                        if std::mem::take(&mut status.clipboard) {
                            say(ws, &status).await?;
                        }
                        shot = Some(take(String::new(), Duration::ZERO));
                    }
                }
            },
            () = &mut asleep, if video.is_some() && !started && !told => {
                told = true;
                status.live = false;
                status.dark = true;
                say(ws, &status).await?;
            },
            asked = ws.recv() => {
                let text = match asked {
                    Some(Ok(Message::Text(text))) => text,
                    Some(Ok(Message::Close(_)) | Err(_)) | None => return Err(Gone),
                    Some(Ok(_)) => continue,
                };
                let Ok(asked) = serde_json::from_str::<Asked>(&text) else { continue };
                match &asked {
                    Asked::Video => if !*plays {
                        *plays = true;
                        video = Video::open(pid).await.ok();
                        if video.is_some() && let Some(s) = shot.take() {
                            s.abort();
                        }
                    },
                    Asked::Wake => if status.dark && may_use(app, headers)? {
                        let _ = wake(app, pid).await;
                    },
                    Asked::Drawn if owed => {
                        owed = false;
                        if shot.is_none() && video.is_none() {
                            shot = Some(take(seen.clone(), BUSY));
                        }
                    }
                    Asked::Drawn | Asked::Restart | Asked::Paste(_) if video.is_some() => {
                        let line = match &asked {
                            Asked::Drawn => "drawn".into(),
                            Asked::Restart => "key".into(),
                            Asked::Paste(text) if hands.is_some() => {
                                format!("paste {}", serde_json::to_string(text).map_err(|_| Gone)?)
                            }
                            _ => continue,
                        };
                        // One that is gone is seen as it is read.
                        let _ = video.as_mut().expect("guarded").ask(&line).await;
                    }
                    Asked::Drawn if shot.is_none() => shot = Some(take(seen.clone(), BUSY)),
                    Asked::Control(on) => {
                        status.note = None;
                        if !on {
                            hands = None;
                        } else if !may_use(app, headers)? {
                            hands = None;
                            status.note = Some("Using it needs an operator's key.".into());
                        } else if hands.is_none() {
                            match Hands::take(app, pid).await {
                                Ok(h) => hands = Some(h),
                                Err(e) => status.note = Some(format!("It stays off: {e:#}")),
                            }
                        }
                        status.control = hands.is_some();
                        status.clipboard = shares(&mut video, status.control).await;
                        say(ws, &status).await?;
                    }
                    input => {
                        let Some((h, verb)) = hands.as_mut().zip(input.verb()) else { continue };
                        // A look put off while nothing happened is due now.
                        if active.elapsed() >= LINGER && let Some(s) = shot.take() {
                            s.abort();
                            shot = Some(take(seen.clone(), Duration::ZERO));
                        }
                        active = Instant::now();
                        let line = format!("input {verb}\n");
                        if !matches!(timeout(STALL, h.line.write_all(line.as_bytes())).await, Ok(Ok(()))) {
                            return Ok("The VM no longer takes input.".into());
                        }
                    }
                }
            },
            // Each verb is answered. Unread, the answers would hold up the next ones.
            read = async { hands.as_mut().expect("guarded").line.read(&mut answers).await }, if hands.is_some() => {
                if !matches!(read, Ok(n) if n > 0) {
                    hands = None;
                    status.control = false;
                    status.clipboard = shares(&mut video, false).await;
                    say(ws, &status).await?;
                }
            },
            _ = signed.tick() => if status.watch_only == may_use(app, headers)? {
                status.watch_only = !status.watch_only;
                hands = None;
                status.control = false;
                status.clipboard = shares(&mut video, false).await;
                say(ws, &status).await?;
            },
        }
    }
}

/// Have the guest's clipboard shared with the page, or no longer, and answer whether it is.
async fn shares(video: &mut Option<Video>, on: bool) -> bool {
    let Some(video) = video else { return false };
    let line = if on { "clipboard on" } else { "clipboard off" };
    video.ask(line).await.is_ok() && on
}

/// Whether that run of the VM goes on.
async fn up(app: &Arc<Shared>, vm: &Vm, pid: i32) -> bool {
    let Some(id) = &vm.id else { return false };
    find(app, id).await.is_ok_and(|now| now.pid == Some(pid))
}

async fn say(ws: &mut WebSocket, status: &Status) -> Result<(), Gone> {
    let text = serde_json::to_string(status).map_err(|_| Gone)?;
    send(ws, Message::Text(text.into())).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::console::tests::{Supervisor, site, until};
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite;

    #[tokio::test(flavor = "multi_thread")]
    async fn video_is_passed_on_and_text_only_to_who_uses_it() {
        let site = site().await;
        let _vm = Supervisor::start(&site.bundle());
        let mut ws = site.open("screen", &[site.bearer()]).await.unwrap();
        let mut ask = async |text: &str| {
            ws.send(tungstenite::Message::text(text)).await.unwrap();
        };
        // The fake says back what it is asked as a frame.
        ask(r#""video""#).await;
        ask(r#""drawn""#).await;
        ask(r#"{"paste":"early"}"#).await;
        ask(r#""restart""#).await;
        until(&mut ws, "a key frame, and no paste", |b, s| {
            b == "kFRAMEd[drawn]d[key]" && s["live"] == true && s["clipboard"] == false
        })
        .await;
        let ask = r#"{"control":true}"#;
        ws.send(tungstenite::Message::text(ask)).await.unwrap();
        until(&mut ws, "the clipboard", |_, s| {
            s["control"] == true && s["clipboard"] == true
        })
        .await;
        until(&mut ws, "copied", |_, s| s["copied"] == "from the guest").await;
        let ask = r#"{"paste":"two\nlines"}"#;
        ws.send(tungstenite::Message::text(ask)).await.unwrap();
        until(&mut ws, "a paste on one line", |b, _| {
            b.contains(r#"d[paste "two\nlines"]"#)
        })
        .await;
        let end = async { while let Some(Ok(_)) = ws.next().await {} };
        drop(timeout(Duration::from_millis(1), end).await);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_screen_that_is_off_is_said_to_be_and_can_be_woken() {
        let site = site().await;
        let vm = Supervisor::start(&site.bundle());
        vm.dark.store(true, std::sync::atomic::Ordering::SeqCst);
        let mut ws = site.open("screen", &[site.bearer()]).await.unwrap();
        until(&mut ws, "dark", |_, s| {
            s["live"] == false && s["up"] == true && s["dark"] == true
        })
        .await;
        // Said while there is nothing to play.
        for ask in [r#""video""#, r#""wake""#] {
            ws.send(tungstenite::Message::text(ask)).await.unwrap();
        }
        until(&mut ws, "it is video that comes", |b, s| {
            b == "kFRAME" && s["live"] == true && s["dark"] == false
        })
        .await;
        assert!(!vm.dark.load(std::sync::atomic::Ordering::SeqCst));
        crate::console::tests::soon("the lever is off again", || {
            !vm.lever.load(std::sync::atomic::Ordering::SeqCst)
        })
        .await;
    }

    #[tokio::test]
    async fn a_frame_too_large_to_be_one_is_not_waited_for() {
        let read = async |bytes: &[u8]| one_of(&mut &bytes[..]).await;
        assert_eq!(
            read(b"d\0\0\0\x02ab").await.unwrap(),
            (b'd', b"ab".to_vec())
        );
        assert!(read(b"d\xff\xff\xff\xffab").await.is_err());
        assert!(read(b"d\0\0\0\x03ab").await.is_err());
    }

    #[test]
    fn what_a_page_asks_for_becomes_one_verb_or_none() {
        let verb = |json: &str| {
            serde_json::from_str::<Asked>(json)
                .ok()
                .and_then(|a| a.verb())
        };
        for (json, expected) in [
            (r#"{"at":[0.5,2]}"#, Some("abs-norm 0.50000 1.00000")),
            (r#"{"button":["left",true]}"#, Some("button down left")),
            (r#"{"key":["KEY_A",false]}"#, Some("key up KEY_A")),
            (r#"{"scroll":[-1,1e9]}"#, Some("scroll -1.000 20.000")),
            (r#""drawn""#, None),
            // Nothing that could be a line of its own, or another verb.
            (r#"{"key":["KEY_A\nreset",true]}"#, None),
            (r#"{"key":["KEY_A KEY_B",true]}"#, None),
            (r#"{"button":["left\n",true]}"#, None),
        ] {
            assert_eq!(verb(json).as_deref(), expected, "{json}");
        }
    }
}
