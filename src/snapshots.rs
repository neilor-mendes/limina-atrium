// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! Snapshots of a stopped VM: its disks, settings, TPM and firmware variables as they were, to go
//! back to.
//!
//! Each is a folder in `snapshots/` in the VM's own, so it goes where the VM goes, to the Trash too.
//! It holds its files at the places they have in the VM, under `files/`. On APFS a copy shares its
//! blocks with the file it is of, and takes room only as either changes.
//!
//! Going back takes a snapshot of how the VM is first. It copies everything before it replaces
//! anything, so that what can fail has by then: a full disk leaves the VM as it was.
//!
//! A disk outside the VM's folder is not the VM's alone to take back, so a VM that writes to one has
//! no snapshots. What it only reads, as installers, is left out.

use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use toml_edit::DocumentMut;

use crate::clone::{STATE, copy};
use crate::mac::free_space;
use crate::settings::{self, Qcow2};

const FOLDER: &str = "snapshots";
const ABOUT: &str = "snapshot.toml";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct About {
    name: String,
    taken: String,
    /// What it holds, by its place in the VM's folder.
    files: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Snapshot {
    pub id: String,
    pub name: String,
    pub taken: String,
}

/// The newest first. What is not one, as a folder someone put there, is left out.
pub fn list(bundle: &Path) -> Result<Vec<Snapshot>> {
    let folder = match std::fs::read_dir(bundle.join(FOLDER)) {
        Ok(folder) => folder,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).context("reading the VM's snapshots"),
    };
    let mut all = Vec::new();
    for entry in folder {
        let Ok(id) = entry?.file_name().into_string() else {
            continue;
        };
        if let Ok(About { name, taken, .. }) = about(bundle, &id) {
            all.push(Snapshot { id, name, taken });
        }
    }
    all.sort_by(|a, b| b.id.cmp(&a.id));
    Ok(all)
}

fn about(bundle: &Path, id: &str) -> Result<About> {
    ensure!(!id.starts_with('.'), "it is not finished");
    let text = std::fs::read_to_string(bundle.join(FOLDER).join(id).join(ABOUT))?;
    Ok(toml::from_str(&text)?)
}

/// What in the VM's folder makes it what it is now.
fn files(bundle: &Path) -> Result<Vec<PathBuf>> {
    let (text, _) = settings::definition(bundle)?;
    let mut doc: DocumentMut = text.parse().context("vm.toml does not parse")?;
    let mut files = vec![PathBuf::from("vm.toml")];
    let there = STATE.iter().filter(|name| bundle.join(name).is_file());
    files.extend(there.map(PathBuf::from));
    if doc.contains_key("disk") {
        for disk in settings::entries(&mut doc, "disk")?.iter() {
            let path = disk.get("path").and_then(|p| p.as_str());
            let path = path.context("vm.toml has a disk without a path")?;
            let at = bundle.join(path);
            let at = at
                .canonicalize()
                .with_context(|| format!("{} is not there", at.display()))?;
            let read_only = disk.get("ro").and_then(|r| r.as_bool()) == Some(true);
            let Ok(place) = at.strip_prefix(bundle) else {
                ensure!(
                    read_only,
                    "It writes to {}, which is outside its folder. Only the disks in it can be in a snapshot.",
                    at.display()
                );
                continue;
            };
            ensure!(at.is_file(), "{} is not a file.", at.display());
            ensure!(
                !Qcow2::of(&at).is_some_and(|q| q.needs_another),
                "{} is a qcow2 image that needs another file, so it cannot be in a snapshot.",
                at.display()
            );
            if !files.iter().any(|f| f == place) {
                files.push(place.to_path_buf());
            }
        }
    }
    Ok(files)
}

/// Copy `files` from one folder to the same places in another, which has none of them yet.
fn bring(files: &[PathBuf], from: &Path, to: &Path) -> Result<()> {
    let mut needed = 0;
    for file in files {
        let plain = file.components().all(|c| matches!(c, Component::Normal(_)));
        ensure!(
            plain && !file.as_os_str().is_empty(),
            "{file:?} is not a place in the VM's folder"
        );
        needed += std::fs::symlink_metadata(from.join(file))
            .with_context(|| format!("looking at {}", file.display()))?
            .blocks()
            * 512;
    }
    // A full Mac pauses the VMs that are running.
    ensure!(
        shares_blocks(to) || free_space(to).is_none_or(|free| needed < free),
        "There is not enough room for it: the copy takes {} GB.",
        needed.div_ceil(1_000_000_000)
    );
    for file in files {
        let place = to.join(file);
        std::fs::create_dir_all(place.parent().context("no folder")?)?;
        copy(&from.join(file), &place).with_context(|| format!("copying {}", file.display()))?;
    }
    Ok(())
}

fn shares_blocks(at: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(at.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `path` is NUL-terminated, and `st` is read only after a call that filled it.
    let kind = unsafe {
        let mut st = std::mem::zeroed::<libc::statfs>();
        if libc::statfs(path.as_ptr(), &mut st) != 0 {
            return false;
        }
        st.f_fstypename
    };
    kind.iter().map(|c| *c as u8).take(5).eq(*b"apfs\0")
}

/// Take a snapshot of the VM in `bundle`, which the caller keeps stopped.
pub fn take(bundle: &Path, name: &str) -> Result<Snapshot> {
    let bundle = &bundle.canonicalize()?;
    let files = files(bundle)?;
    let folder = bundle.join(FOLDER);
    std::fs::create_dir_all(&folder)?;
    // Named only when it is whole. One begun is gone again if it fails.
    let making = tempfile::Builder::new()
        .prefix(".making-")
        .tempdir_in(&folder)?;
    let held = making.path().join("files");
    std::fs::create_dir(&held)?;
    bring(&files, bundle, &held)?;
    let taken = humantime::format_rfc3339_millis(SystemTime::now()).to_string();
    let about = About {
        name: name.to_string(),
        taken: taken.clone(),
        files,
    };
    std::fs::write(making.path().join(ABOUT), toml::to_string(&about)?)?;
    // Sorts by when it was taken, and needs no escaping in an address.
    let id: String = taken.chars().filter(char::is_ascii_alphanumeric).collect();
    let to = folder.join(&id);
    ensure!(!to.exists(), "There is one of this very moment already.");
    std::fs::rename(making.path(), &to)?;
    // It is not there any more under the name that would be removed.
    let _ = making.keep();
    Ok(Snapshot {
        id,
        name: about.name,
        taken,
    })
}

/// Make the VM in `bundle`, which the caller keeps stopped, what it was. Answers the snapshot of
/// what it was until now.
pub fn go_back(bundle: &Path, id: &str) -> Result<Snapshot> {
    let bundle = &bundle.canonicalize()?;
    let about = about(bundle, id).context("reading the snapshot")?;
    let back = tempfile::Builder::new()
        .prefix(".going-back-")
        .tempdir_in(bundle)?;
    let held = bundle.join(FOLDER).join(id).join("files");
    bring(&about.files, &held, back.path())?;
    settings::definition(back.path()).context("the snapshot's settings")?;
    let now = take(bundle, &format!("Before going back to {}", about.name))?;
    // The definition last: until then the VM is still said to be what it was.
    for file in about.files.iter().rev() {
        let to = bundle.join(file);
        std::fs::create_dir_all(to.parent().context("no folder")?)?;
        std::fs::rename(back.path().join(file), &to).with_context(|| {
            format!(
                "putting {} back. How the VM was is in the snapshot {:?}",
                file.display(),
                now.name
            )
        })?;
    }
    // What was made since is not of then, and would not go with the rest.
    for name in STATE
        .iter()
        .filter(|n| !about.files.contains(&PathBuf::from(n)))
    {
        match std::fs::remove_file(bundle.join(name)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    Ok(now)
}

pub fn remove(bundle: &Path, id: &str) -> Result<()> {
    about(bundle, id).context("reading the snapshot")?;
    std::fs::remove_dir_all(bundle.join(FOLDER).join(id)).context("deleting the snapshot")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vm() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().join("vm.liminavm");
        std::fs::create_dir_all(bundle.join("disks")).unwrap();
        define(&bundle, 2, &["disks/root.raw"]);
        std::fs::write(bundle.join("disks/root.raw"), "then").unwrap();
        std::fs::write(bundle.join("tpm.state"), "tpm then").unwrap();
        (dir, bundle)
    }

    fn define(bundle: &Path, cpus: u32, disks: &[&str]) {
        let disks: String = disks
            .iter()
            .map(|d| format!("[[disk]]\npath = {d:?}\n"))
            .collect();
        let text = format!(
            "config_version = 1\n[identity]\nuuid = \"u\"\n[hardware]\ncpus = {cpus}\nmemory = \"2G\"\n{disks}"
        );
        std::fs::write(bundle.join("vm.toml"), text).unwrap();
    }

    fn read(bundle: &Path, name: &str) -> String {
        std::fs::read_to_string(bundle.join(name)).unwrap()
    }

    #[test]
    fn going_back_undoes_what_was_done_since_and_can_itself_be_undone() {
        let (_dir, bundle) = vm();
        assert!(list(&bundle).unwrap().is_empty());
        let then = take(&bundle, "then").unwrap();
        std::fs::write(bundle.join("disks/root.raw"), "now, and longer").unwrap();
        std::fs::write(bundle.join("disks/new.raw"), "new").unwrap();
        std::fs::write(bundle.join("efi.vars"), "made since").unwrap();
        std::fs::remove_file(bundle.join("tpm.state")).unwrap();
        define(&bundle, 4, &["disks/root.raw", "disks/new.raw"]);

        let now = go_back(&bundle, &then.id).unwrap();
        assert_eq!(read(&bundle, "disks/root.raw"), "then");
        assert_eq!(read(&bundle, "tpm.state"), "tpm then");
        assert!(read(&bundle, "vm.toml").contains("cpus = 2"));
        assert!(!bundle.join("efi.vars").exists());
        let names: Vec<_> = list(&bundle).unwrap().into_iter().map(|s| s.name).collect();
        assert_eq!(names, ["Before going back to then", "then"]);

        go_back(&bundle, &now.id).unwrap();
        assert_eq!(read(&bundle, "disks/root.raw"), "now, and longer");
        assert_eq!(read(&bundle, "disks/new.raw"), "new");
        assert_eq!(read(&bundle, "efi.vars"), "made since");
        assert!(read(&bundle, "vm.toml").contains("cpus = 4"));

        // The snapshot is what it was, whatever the VM did after going back to it.
        std::fs::write(bundle.join("disks/root.raw"), "later").unwrap();
        go_back(&bundle, &then.id).unwrap();
        assert_eq!(read(&bundle, "disks/root.raw"), "then");
        remove(&bundle, &then.id).unwrap();
        assert!(go_back(&bundle, &then.id).is_err());
        assert_eq!(read(&bundle, "disks/root.raw"), "then");
        let left: Vec<_> = std::fs::read_dir(&bundle)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.starts_with('.'))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn a_damaged_snapshot_changes_nothing() {
        let (_dir, bundle) = vm();
        let then = take(&bundle, "then").unwrap();
        std::fs::write(bundle.join("disks/root.raw"), "now").unwrap();
        let held = bundle.join(FOLDER).join(&then.id);
        std::fs::remove_file(held.join("files/disks/root.raw")).unwrap();
        assert!(go_back(&bundle, &then.id).is_err());
        assert_eq!(read(&bundle, "disks/root.raw"), "now");

        let about = read(&held, ABOUT).replace("disks/root.raw", "../../other");
        std::fs::write(held.join(ABOUT), about).unwrap();
        let why = go_back(&bundle, &then.id).unwrap_err().to_string();
        assert!(why.contains("not a place"), "{why}");
        assert_eq!(list(&bundle).unwrap().len(), 1, "nothing to undo");
    }

    #[test]
    fn a_disk_outside_is_refused_unless_it_is_only_read() {
        let (dir, bundle) = vm();
        let outside = dir.path().join("out.raw");
        std::fs::write(&outside, "x").unwrap();
        let outside = outside.canonicalize().unwrap();
        define(&bundle, 2, &["disks/root.raw", outside.to_str().unwrap()]);
        let why = take(&bundle, "x").unwrap_err().to_string();
        assert!(why.contains("outside its folder"), "{why}");
        let text = read(&bundle, "vm.toml") + "ro = true\n";
        std::fs::write(bundle.join("vm.toml"), text).unwrap();
        let then = take(&bundle, "x").unwrap();
        assert_eq!(
            about(&bundle, &then.id).unwrap().files,
            ["vm.toml", "tpm.state", "disks/root.raw"].map(PathBuf::from)
        );
    }
}
