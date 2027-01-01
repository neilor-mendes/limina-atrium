// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! A trial: a VM's screen over a WebSocket.
//!
//! limina's supervisor writes the frame on glass to a PNG when asked (`capture still`), and takes
//! keys and pointer moves for the guest (`input`). Both are its debugging aids, so this needs
//! nothing new of limina, and nothing says a later one still has them as they are. A VM without a
//! window has no display at all, so there is nothing to show of it.
//!
//! A binary message is a picture, sent when the screen has changed and the page has drawn the one
//! before: a slow connection gets fewer, not late ones. The page's messages are an [`Asked`]. The
//! guest's pointer is not in the pictures; the browser's own stands in for it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use axum::extract::ws::{Message, WebSocket};
use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::console::{Gone, Typing, allow, find, may_use, pause, send};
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
    note: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
enum Asked {
    /// The last picture is drawn.
    Drawn,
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
            Asked::Drawn | Asked::Control(_) => return None,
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
    loop {
        let (name, mut note) = match find(app, id).await {
            Ok(vm) => match vm.pid {
                Some(pid) => {
                    let why = watch(ws, app, headers, pid, &vm, dir.path()).await?;
                    (vm.name, Some(why))
                }
                None => (vm.name, None),
            },
            Err(why) => (String::new(), Some(why)),
        };
        if let Some(n) = note.as_mut().filter(|n| n.contains("no window")) {
            *n = "This VM runs without a window or a screen. Screen, under Display in its Hardware, gives it one from its next start, if the Limina there knows how.".into();
        }
        let status = Status {
            name,
            live: false,
            control: false,
            watch_only: !may_use(app, headers)?,
            note,
        };
        if last.as_ref() != Some(&status) {
            say(ws, &status).await?;
            last = Some(status);
        }
        pause(ws, app, headers).await?;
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
        note: None,
    };
    let mut hands: Option<Hands> = None;
    let mut seen = String::new();
    let mut active = Instant::now();
    let mut started = false;
    let mut there = Instant::now();
    // One look at a time, and none while the page is still drawing.
    let mut shot = Some(take(seen.clone(), Duration::ZERO));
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
                            say(ws, &status).await?;
                        }
                        active = Instant::now();
                        seen = picture.frame;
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
            asked = ws.recv() => {
                let text = match asked {
                    Some(Ok(Message::Text(text))) => text,
                    Some(Ok(Message::Close(_)) | Err(_)) | None => return Err(Gone),
                    Some(Ok(_)) => continue,
                };
                let Ok(asked) = serde_json::from_str::<Asked>(&text) else { continue };
                match &asked {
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
                    say(ws, &status).await?;
                }
            },
            _ = signed.tick() => if status.watch_only == may_use(app, headers)? {
                status.watch_only = !status.watch_only;
                hands = None;
                status.control = false;
                say(ws, &status).await?;
            },
        }
    }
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
