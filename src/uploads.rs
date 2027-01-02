// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! ISOs sent from a browser, for new VMs to install from.
//!
//! They come in pieces, in order, and go to a folder of Atrium's own beside the keys: what the user
//! has in the folder named with `--images` is never written to. A file is there under its name only
//! once it is whole. One whose pieces stop coming is given up, and nothing of it is left.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Context;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path as At, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::backups::Awake;
use crate::control::{Control, Refusal};
use crate::keys::random_token;
use crate::mac::free_space;
use crate::server::{Failure, Shared, blocking};
use crate::settings;
use crate::transfer::PIECE;

const UNFINISHED: &str = ".upload-";
/// How long the next piece may take.
const PATIENCE: Duration = Duration::from_secs(120);
/// As many at once as anyone needs.
const MOST: usize = 4;
/// Where an ISO says that it is one, and what it says: ISO 9660, or UDF alone.
const MARK_AT: usize = 32769;
const MARKS: [&[u8]; 2] = [b"CD001", b"BEA01"];

const NOT_ISO: &str = "This file is not an ISO image.";

enum Upload {
    Coming {
        name: String,
        size: u64,
        /// The next piece.
        next: u64,
        file: NamedTempFile,
        heard: Instant,
        _awake: Awake,
    },
    /// Its name, or why there is none.
    Over(Result<String, String>),
}

#[derive(Default)]
pub struct Uploads(Mutex<HashMap<String, Upload>>);

fn conflict<T>(why: impl Into<String>) -> Result<T, Refusal> {
    Err(Refusal::Conflict(why.into()))
}

/// Whether a file of this name would be listed, and is only a name.
fn ensure_name(name: &str) -> Result<(), Refusal> {
    let plain = !name.starts_with('.') && !name.contains(['/', ':']) && name.len() <= 200;
    if plain && !name.chars().any(char::is_control) && name.to_lowercase().ends_with(".iso") {
        return Ok(());
    }
    conflict("An installer image is a file named as debian.iso.")
}

/// Remove what an Atrium that was killed left.
pub fn clear_left(folder: &Path) {
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        if entry.file_name().to_string_lossy().starts_with(UNFINISHED) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

impl Uploads {
    /// All of them, those given up that no piece came of for too long.
    fn all(&self) -> MutexGuard<'_, HashMap<String, Upload>> {
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        for upload in all.values_mut() {
            if matches!(upload, Upload::Coming { heard, .. } if heard.elapsed() > PATIENCE) {
                *upload = Upload::Over(Err("The browser stopped sending it.".into()));
            }
        }
        all
    }

    fn begin(&self, control: &Control, name: &str, size: u64) -> Result<String, Refusal> {
        ensure_name(name)?;
        if size <= MARK_AT as u64 {
            return conflict(NOT_ISO);
        }
        let mut all = self.all();
        let coming = |u: &&Upload| matches!(u, Upload::Coming { .. });
        if all.values().filter(coming).count() >= MOST {
            return conflict("Other images are being uploaded. Wait until one is there.");
        }
        let same = |other: &str| other.to_lowercase() == name.to_lowercase();
        let on_the_way = all
            .values()
            .any(|u| matches!(u, Upload::Coming { name, .. } if same(name)));
        if on_the_way || control.isos()?.iter().any(|iso| same(&iso.name)) {
            return conflict(format!("There is already an image named {name}."));
        }
        let folder = control.uploads();
        std::fs::create_dir_all(folder).context("making the folder for images")?;
        // A full Mac pauses the VMs that are running.
        if free_space(folder).is_some_and(|free| size >= free) {
            return conflict(format!(
                "There is not enough room for it: it takes {:.1} GB.",
                size as f64 / 1e9
            ));
        }
        let file = tempfile::Builder::new()
            .prefix(UNFINISHED)
            .tempfile_in(folder)
            .context("making the image's file")?;
        let token = random_token()?;
        // Nobody asks after the older ones any more.
        if all.len() > 100 {
            all.retain(|_, u| matches!(u, Upload::Coming { .. }));
        }
        let upload = Upload::Coming {
            name: name.into(),
            size,
            next: 0,
            file,
            heard: Instant::now(),
            _awake: Awake::now(),
        };
        all.insert(token.clone(), upload);
        Ok(token)
    }

    fn take(&self, token: &str, piece: u64, bytes: &[u8]) -> Result<(), Refusal> {
        let mut all = self.all();
        let upload = all.get_mut(token).ok_or(Refusal::Unknown)?;
        let (size, next, file, heard) = match upload {
            Upload::Coming {
                size,
                next,
                file,
                heard,
                ..
            } => (*size, next, file, heard),
            Upload::Over(Err(why)) => return conflict(why.clone()),
            Upload::Over(Ok(_)) => return Err(Refusal::Unknown),
        };
        *heard = Instant::now();
        // Sent again, as its answer was lost.
        if piece + 1 == *next {
            return Ok(());
        }
        if piece != *next || size.saturating_sub(piece * PIECE).min(PIECE) != bytes.len() as u64 {
            return conflict("That is not the next piece.");
        }
        let marked = |mark: &&[u8]| bytes.get(MARK_AT..).is_some_and(|b| b.starts_with(mark));
        let problem = if piece == 0 && !MARKS.iter().any(marked) {
            NOT_ISO
        } else if let Err(e) = file.write_all(bytes) {
            eprintln!("writing an uploaded image: {e}");
            "It could not be written. The Mac's disk may be full."
        } else {
            *next += 1;
            return Ok(());
        };
        *upload = Upload::Over(Err(problem.into()));
        conflict(problem)
    }

    fn end(&self, control: &Control, token: &str, done: bool) -> Result<(), Refusal> {
        let mut all = self.all();
        let upload = all.get_mut(token).ok_or(Refusal::Unknown)?;
        let Upload::Coming { size, next, .. } = upload else {
            return match upload {
                Upload::Over(Err(why)) if done => conflict(why.clone()),
                _ => Ok(()),
            };
        };
        if done && *next != size.div_ceil(PIECE) {
            return conflict("Not all of it has come yet.");
        }
        let over = Upload::Over(Err("It was cancelled.".into()));
        let Upload::Coming { name, file, .. } = std::mem::replace(upload, over) else {
            return Err(Refusal::Unknown);
        };
        if !done {
            return Ok(());
        }
        let kept = file
            .persist_noclobber(control.uploads().join(&name))
            .map_err(|e| format!("{name} could not be kept: {}", e.error));
        *upload = Upload::Over(kept.as_ref().map(|_| name).map_err(String::clone));
        kept.map(drop).map_err(Refusal::Conflict)
    }

    /// As a clone says how it goes.
    pub fn look(&self, token: &str) -> Result<Going, Refusal> {
        Ok(match self.all().get(token).ok_or(Refusal::Unknown)? {
            Upload::Coming { size, next, .. } => Going {
                doing: Some(format!("{}%", (next * PIECE * 100 / size).min(100))),
                ..Going::default()
            },
            Upload::Over(Ok(name)) => Going {
                id: Some(name.clone()),
                ..Going::default()
            },
            Upload::Over(Err(why)) => Going {
                error: Some(why.clone()),
                ..Going::default()
            },
        })
    }
}

#[derive(Debug, Default, Serialize)]
pub struct Going {
    id: Option<String>,
    doing: Option<String>,
    error: Option<String>,
}

/// An ISO that is offered for a new VM.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Iso {
    pub name: String,
    pub path: PathBuf,
    pub bytes: u64,
    /// It came from a browser, and can be deleted here.
    pub uploaded: bool,
}

/// Delete one that was uploaded, unless a VM has it.
fn delete(control: &Control, name: &str) -> Result<(), Refusal> {
    let isos = control.isos()?;
    let Some(iso) = isos.iter().find(|i| i.uploaded && i.name == name) else {
        return conflict("There is no such uploaded image any more.");
    };
    let at = iso.path.canonicalize().context("finding the image")?;
    for vm in control.list()? {
        let Ok((_, def)) = settings::definition(&vm.path) else {
            continue;
        };
        if def.reads(&vm.path, &at) {
            return conflict(format!(
                "{} has it as a CD-ROM, and would not start without it. Eject it there first.",
                vm.name
            ));
        }
    }
    std::fs::remove_file(&at).context("deleting the image")?;
    Ok(())
}

// ---- The requests

type App = State<Arc<Shared>>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToUpload {
    name: String,
    size: u64,
}

#[derive(Serialize)]
pub struct Begun {
    uploading: String,
    /// How many bytes each piece has, but the last.
    piece: u64,
}

pub async fn begin(State(app): App, Json(asked): Json<ToUpload>) -> Result<Json<Begun>, Failure> {
    let there = app.clone();
    let token = blocking(app, move |c| {
        there.uploads.begin(c, asked.name.trim(), asked.size)
    });
    Ok(Json(Begun {
        uploading: token.await?,
        piece: PIECE,
    }))
}

pub async fn take(
    State(app): App,
    At((token, piece)): At<(String, u64)>,
    bytes: Bytes,
) -> Result<StatusCode, Failure> {
    let there = app.clone();
    blocking(app, move |_| there.uploads.take(&token, piece, &bytes)).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn look(State(app): App, At(token): At<String>) -> Result<Json<Going>, Failure> {
    app.uploads.look(&token).map(Json).map_err(Into::into)
}

#[derive(Deserialize)]
pub struct ToEnd {
    done: bool,
}

pub async fn end(
    State(app): App,
    At(token): At<String>,
    Json(ToEnd { done }): Json<ToEnd>,
) -> Result<StatusCode, Failure> {
    let there = app.clone();
    blocking(app, move |c| there.uploads.end(c, &token, done)).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct Named {
    name: String,
}

pub async fn remove(
    State(app): App,
    Json(Named { name }): Json<Named>,
) -> Result<StatusCode, Failure> {
    blocking(app, move |c| delete(c, &name)).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::tests::fake;
    use crate::limina::tests::bundle;
    use crate::servers::tests::atrium;

    fn iso(size: usize) -> Vec<u8> {
        let mut bytes = vec![7; size];
        bytes[MARK_AT..MARK_AT + 5].copy_from_slice(MARKS[0]);
        bytes
    }

    #[test]
    fn an_image_comes_in_pieces_and_is_offered_when_it_is_whole() {
        let lib = tempfile::tempdir().unwrap();
        let mut control = fake(lib.path());
        control.set_uploads(lib.path().join("images"));
        let uploads = Uploads::default();
        let names = || -> Vec<String> {
            let all = control.isos().unwrap();
            all.into_iter().map(|i| i.name).collect()
        };
        for name in ["a.img", ".a.iso", "../a.iso", "a\n.iso", ""] {
            assert!(uploads.begin(&control, name, 40_000).is_err(), "{name:?}");
        }
        for size in [0, 9, u64::MAX] {
            assert!(uploads.begin(&control, "a.iso", size).is_err());
        }

        let bytes = iso(PIECE as usize + 9);
        let (one, two) = bytes.split_at(PIECE as usize);
        let token = uploads
            .begin(&control, "a.iso", bytes.len() as u64)
            .unwrap();
        assert!(
            uploads.begin(&control, "A.iso", 40_000).is_err(),
            "on its way"
        );
        assert!(uploads.take(&token, 1, two).is_err(), "out of order");
        assert!(uploads.take(&token, 0, two).is_err(), "not all of it");
        uploads.take(&token, 0, one).unwrap();
        uploads.take(&token, 0, one).unwrap();
        assert!(uploads.end(&control, &token, true).is_err(), "not whole");
        assert!(uploads.look(&token).unwrap().doing.is_some());
        assert!(names().is_empty());
        uploads.take(&token, 1, two).unwrap();
        uploads.end(&control, &token, true).unwrap();
        assert_eq!(uploads.look(&token).unwrap().id.as_deref(), Some("a.iso"));
        assert_eq!(names(), ["a.iso"]);
        let at = lib.path().join("images/a.iso");
        assert_eq!(std::fs::read(&at).unwrap(), bytes);
        assert!(
            uploads.begin(&control, "A.ISO", 40_000).is_err(),
            "it is there"
        );

        // One a VM has stays.
        let vm = bundle(lib.path(), "vm", "u");
        let toml = std::fs::read_to_string(vm.join("vm.toml")).unwrap();
        let with = format!("{toml}[[cdrom]]\npath = {at:?}\n");
        std::fs::write(vm.join("vm.toml"), with).unwrap();
        assert!(delete(&control, "a.iso").is_err() && at.exists());
        std::fs::write(vm.join("vm.toml"), toml).unwrap();
        delete(&control, "a.iso").unwrap();
        assert!(!at.exists() && delete(&control, "a.iso").is_err());
    }

    #[tokio::test]
    async fn an_image_goes_to_another_server_through_this_one() {
        let (here, there) = (atrium("here", false).await, atrium("there", true).await);
        let (status, added) = here.add(&there, &there.key).await;
        assert_eq!(status, 200, "{added}");
        let id = here.app.servers.list().unwrap().remove(0).id;
        let base = format!("/api/servers/{id}/vms/images");
        let bytes = String::from_utf8(iso(PIECE as usize + 9)).unwrap();
        let (one, two) = bytes.split_at(PIECE as usize);
        let asked = format!(r#"{{"name":"a.iso","size":{}}}"#, bytes.len());
        let (status, begun) = here.ask("POST", &base, &asked).await;
        assert_eq!(status, 200, "{begun}");
        let begun: serde_json::Value = serde_json::from_str(&begun).unwrap();
        let at = format!("{base}/{}", begun["uploading"].as_str().unwrap());
        for (n, piece) in [one, two].iter().enumerate() {
            let sent = here.ask("PUT", &format!("{at}/pieces/{n}"), piece).await;
            assert_eq!(sent.0, 204, "{}", sent.1);
        }
        let ended = here
            .ask("POST", &format!("{at}/end"), r#"{"done":true}"#)
            .await;
        assert_eq!(ended.0, 204, "{}", ended.1);
        let got = std::fs::read_to_string(there.dir.path().join("images/a.iso")).unwrap();
        assert!(got == bytes && !here.dir.path().join("images").exists());
    }

    #[test]
    fn nothing_is_left_of_one_that_does_not_come_through() {
        let lib = tempfile::tempdir().unwrap();
        let folder = lib.path().join("images");
        let mut control = fake(lib.path());
        control.set_uploads(folder.clone());
        let uploads = Uploads::default();
        let left = || std::fs::read_dir(&folder).unwrap().count();

        let token = uploads.begin(&control, "no.iso", 40_000).unwrap();
        assert_eq!(left(), 1);
        let refused = uploads.take(&token, 0, &[0; 40_000]).unwrap_err();
        assert!(refused.to_string().contains("not an ISO"));
        assert_eq!(left(), 0);
        assert!(uploads.end(&control, &token, true).is_err());

        let token = uploads.begin(&control, "no.iso", 40_000).unwrap();
        uploads.end(&control, &token, false).unwrap();
        assert!(uploads.look(&token).unwrap().error.is_some() && left() == 0);

        let token = uploads.begin(&control, "no.iso", 40_000).unwrap();
        if let Some(Upload::Coming { heard, .. }) = uploads.0.lock().unwrap().get_mut(&token) {
            *heard = Instant::now().checked_sub(PATIENCE * 2).unwrap();
        }
        assert!(uploads.take(&token, 0, &iso(40_000)).is_err() && left() == 0);

        std::fs::write(folder.join(".upload-x"), "").unwrap();
        clear_left(&folder);
        assert_eq!(left(), 0);
    }
}
