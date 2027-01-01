// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! What takes the Mac's disk space: the VMs, their snapshots and backups, and downloaded images.
//!
//! On APFS a snapshot shares with the VM's disk what neither has changed since, so the sizes of the
//! files add up to more than they take. What is told of snapshots and backups is therefore what is
//! theirs alone, which is what deleting them gives back. Blocks that two snapshots share and the disk
//! no longer has are in neither's, so all of them together can give back more than is said.

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use serde::Serialize;

use crate::catalogue;
use crate::control::Refusal;
use crate::server::{Failure, Shared, blocking};
use crate::snapshots;

#[derive(Serialize)]
pub struct Space {
    /// Of the volume the VMs are on, in bytes.
    total: Option<u64>,
    free: Option<u64>,
    vms: Vec<Taken>,
    images: Amount,
}

#[derive(Serialize)]
struct Taken {
    /// One whose definition cannot be read has none.
    id: Option<String>,
    name: String,
    /// Its folder without the snapshots.
    files: u64,
    snapshots: Amount,
    backups: Amount,
    /// Where the backups are, if it has a schedule.
    folder: Option<PathBuf>,
    /// That folder is not there now.
    away: bool,
}

#[derive(Debug, Default, PartialEq, Serialize)]
pub struct Amount {
    pub count: usize,
    pub bytes: u64,
}

/// What `size` says of every file in a folder, or nothing of one that is not there.
fn sum(folder: &Path, skip: Option<&Path>, size: fn(&Path, &std::fs::Metadata) -> u64) -> u64 {
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
    let sizes = entries.map(|entry| {
        let path = entry.path();
        match entry.metadata() {
            _ if skip == Some(path.as_path()) => 0,
            Ok(about) if about.is_dir() => sum(&path, skip, size),
            Ok(about) if about.is_file() => size(&path, &about),
            _ => 0,
        }
    });
    sizes.sum()
}

fn allocated(_: &Path, about: &std::fs::Metadata) -> u64 {
    about.blocks() * 512
}

/// What deleting a file gives back. All of it where the file system does not say.
fn own(path: &Path, about: &std::fs::Metadata) -> u64 {
    private_size(path).unwrap_or_else(|| allocated(path, about))
}

fn private_size(path: &Path) -> Option<u64> {
    #[repr(C, packed(4))]
    struct Answer {
        length: u32,
        size: i64,
    }
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: the list and the answer are ours, and the answer's size is passed with it. It is read
    // only if the call filled all of it.
    unsafe {
        let mut asked = std::mem::zeroed::<libc::attrlist>();
        asked.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
        asked.forkattr = libc::ATTR_CMNEXT_PRIVATESIZE;
        let mut answer = std::mem::zeroed::<Answer>();
        let length = size_of::<Answer>();
        let failed = libc::getattrlist(
            path.as_ptr(),
            (&raw mut asked).cast(),
            (&raw mut answer).cast(),
            length,
            libc::FSOPT_NOFOLLOW | libc::FSOPT_ATTR_CMN_EXTENDED,
        );
        let filled = failed == 0 && answer.length as usize == length;
        filled.then(|| u64::try_from(answer.size).ok()).flatten()
    }
}

fn kept(folder: &Path) -> Amount {
    Amount {
        count: snapshots::list(folder).map_or(0, |all| all.len()),
        bytes: sum(folder, None, own),
    }
}

/// The files in a folder that `counts` by name.
pub fn files(folder: &Path, counts: impl Fn(&str) -> bool) -> Amount {
    let mut all = Amount::default();
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        if let Ok(about) = entry.metadata()
            && about.is_file()
            && entry.file_name().to_str().is_some_and(&counts)
        {
            all.count += 1;
            all.bytes += own(&entry.path(), &about);
        }
    }
    all
}

pub async fn show(State(app): State<Arc<Shared>>) -> Result<Json<Space>, Failure> {
    let there = app.clone();
    blocking(app, move |control| {
        let mut vms = Vec::new();
        for vm in control.list()? {
            let taken = snapshots::folder(&vm.path);
            let folder = match &vm.id {
                Some(id) => there.backups.folder(id)?,
                None => None,
            };
            vms.push(Taken {
                files: sum(&vm.path, Some(&taken), allocated),
                snapshots: kept(&taken),
                backups: folder.as_deref().map(kept).unwrap_or_default(),
                away: folder.as_ref().is_some_and(|f| !f.is_dir()),
                folder,
                id: vm.id,
                name: vm.name,
            });
        }
        let (total, free) = control.room();
        Ok::<_, Refusal>(Space {
            total,
            free,
            vms,
            images: catalogue::downloaded()?,
        })
    })
    .await
    .map(Json)
}

/// Delete the downloaded images. One that is wanted again is downloaded again.
pub async fn forget_images(State(app): State<Arc<Shared>>) -> Result<StatusCode, Failure> {
    blocking(app, |_| {
        if !catalogue::forget()? {
            let why = "An image is being downloaded or unpacked now. Try again once it is done.";
            return Err(Refusal::Conflict(why.into()));
        }
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_copy_shares_is_not_said_to_be_given_back() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        std::fs::create_dir(at("vm")).unwrap();
        std::fs::create_dir(at("kept")).unwrap();
        let mib = 1 << 20;
        std::fs::write(at("vm/disk"), vec![7; 8 * mib]).unwrap();
        crate::clone::copy(&at("vm/disk"), &at("kept/disk")).unwrap();
        let mib = mib as u64;
        assert!(sum(&at("kept"), None, allocated) >= 8 * mib);
        assert!(sum(&at("kept"), None, own) < mib);
        // The disk is written over: what it was is the copy's alone.
        std::fs::remove_file(at("vm/disk")).unwrap();
        assert!(sum(&at("kept"), None, own) >= 8 * mib);
        assert_eq!(sum(dir.path(), Some(&at("kept")), allocated), 0);
        assert_eq!(sum(&at("none"), None, own), 0);
        assert_eq!(files(&at("kept"), |n| n == "disk").count, 1);
    }
}
