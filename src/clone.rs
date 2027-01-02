// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! Cloning a VM: another with the same settings and a copy of its disks, and an identity of its own.
//!
//! It is in two steps, so that the copy can go to another Mac. [`plan`] reads the VM and says what
//! its clone is made of: a definition, and files by their place in the new bundle. [`Plan::make`]
//! puts that in a library on this Mac, and `transfer` sends it to another.
//!
//! limina asks on the Mac before it starts a VM that was not made there, or that uses something
//! outside its folder nobody agreed to. So a clone begins as an empty VM that limina made, whose id
//! it has: what it uses outside is asked about as with any other. What is copied into it would not
//! be, and has to be [`Agreed`] to for the VM it is of.
//!
//! What tells one VM from another is made anew: its id, the MAC that goes with that, and a pinned
//! SSH port. Its passkeys stay with the VM that made them. Its TPM and its firmware's variables are
//! copied, since a guest may not start without them.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use toml_edit::{Array, DocumentMut, TableLike, value};

use crate::mac::free_space;
use crate::settings::{self, Qcow2};

/// Kept beside the definition, and copied when there.
pub const STATE: [&str; 2] = ["efi.vars", "tpm.state"];
/// Like `cp -S` without the zeros: libc has no name for it.
const COPYFILE_DATA_SPARSE: libc::copyfile_flags_t = 1 << 27;

/// What the user agreed on the Mac that a VM may use outside its folder, as limina keeps it.
#[derive(Debug, Default, Deserialize)]
pub struct Agreed {
    #[serde(default)]
    reach: BTreeSet<String>,
}

impl Agreed {
    /// `None` for a VM nobody agreed to start yet. `store` is limina's `approvals.toml`.
    pub fn for_vm(store: &Path, id: &str) -> Result<Option<Self>> {
        #[derive(Deserialize)]
        struct Store {
            #[serde(default)]
            machines: BTreeMap<String, Agreed>,
        }
        let reading = || format!("reading {}", store.display());
        match std::fs::read_to_string(store) {
            Ok(text) => {
                let mut store: Store = toml::from_str(&text).with_context(reading)?;
                Ok(store.machines.remove(id))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(reading),
        }
    }

    fn to_write(&self, disk: &Path) -> bool {
        self.reach
            .contains(&format!("disk write {}", disk.display()))
    }

    fn to_read(&self, file: &Path) -> bool {
        let file = file.display();
        self.reach.contains(&format!("disk read {file}"))
            || self.reach.contains(&format!("file {file}"))
    }
}

/// What a clone is made of.
#[derive(Debug)]
pub struct Plan {
    /// The VM it is of.
    bundle: PathBuf,
    /// It goes to another Mac, which has nothing of this one's.
    elsewhere: bool,
    pub definition: DocumentMut,
    agreed: Agreed,
    /// Each file, and its place in the new bundle.
    pub files: Vec<(PathBuf, PathBuf)>,
    /// What it runs, which its clone does too.
    pub system: Option<String>,
}

/// What a clone of the stopped VM in `bundle` is made of. Without `cdroms` it has none.
pub fn plan(bundle: &Path, cdroms: bool, agreed: Agreed) -> Result<Plan> {
    plan_for(bundle, cdroms, agreed, false)
}

/// The same for another Mac. What the VM only reads outside its folder is copied too, and it has no
/// shared folders, which are this Mac's.
pub fn plan_for_elsewhere(bundle: &Path, cdroms: bool, agreed: Agreed) -> Result<Plan> {
    plan_for(bundle, cdroms, agreed, true)
}

fn plan_for(bundle: &Path, cdroms: bool, agreed: Agreed, elsewhere: bool) -> Result<Plan> {
    let (text, _) = settings::definition(bundle)?;
    let mut doc: DocumentMut = text.parse().context("vm.toml does not parse")?;
    let mut plan = Plan {
        bundle: bundle.canonicalize()?,
        elsewhere,
        definition: DocumentMut::new(),
        agreed,
        files: Vec::new(),
        system: crate::limina::system(bundle),
    };
    for name in STATE {
        if bundle.join(name).is_file() {
            plan.bring(Path::new(name), true)?;
        }
    }

    // Each drive as the definition names it, and as the clone's does.
    let mut drives: Vec<(String, String)> = Vec::new();
    if !cdroms {
        doc.remove("cdrom");
    }
    if elsewhere {
        doc.remove("share");
    }
    for kind in ["disk", "cdrom"] {
        if !doc.contains_key(kind) {
            continue;
        }
        for drive in settings::entries(&mut doc, kind)?.iter_mut() {
            let path = text_at(drive, "path").context("vm.toml has a drive without a path")?;
            let read_only =
                kind == "cdrom" || drive.get("ro").and_then(|r| r.as_bool()) == Some(true);
            // Two VMs that write to one image destroy it.
            let new = plan.bring(Path::new(&path), !read_only)?;
            settings::put(drive, "path", value(&new));
            drives.push((path, new));
        }
    }
    if let Some(boot) = doc.get_mut("boot").and_then(|b| b.as_table_like_mut()) {
        for key in ["firmware", "logo"] {
            if let Some(path) = text_at(boot, key) {
                settings::put(boot, key, value(plan.bring(Path::new(&path), false)?));
            }
        }
        if let Some(order) = boot.get("order").and_then(|o| o.as_array()) {
            let named = order.iter().filter_map(|o| o.as_str());
            let kept = named.filter_map(|o| Some(&drives.iter().find(|(old, _)| old == o)?.1));
            let order: Array = kept.map(String::as_str).collect();
            settings::put(boot, "order", value(order));
        }
    }

    plan.definition = doc;
    Ok(plan)
}

/// The definition for a VM limina has just made, which gave it its identity. `ssh_port` is its own,
/// 0 for any that is free. One that was `moved` is the only one of its kind, and keeps its MACs: an
/// address may be reserved for them.
pub fn with_identity(
    mut doc: DocumentMut,
    made: &DocumentMut,
    ssh_port: u16,
    moved: bool,
) -> Result<String> {
    let of = |key: &str| made.get("identity").and_then(|i| i.get(key)?.as_str());
    let id = of("uuid").context("limina gave it no id")?;
    let was = doc.get("identity").and_then(|i| i.get("uuid")?.as_str());
    let was = was.unwrap_or_default().to_string();
    let identity = settings::section(&mut doc, "identity")?;
    settings::put(identity, "uuid", value(id));
    if let Some(created) = of("created") {
        settings::put(identity, "created", value(created));
    }
    // It is called as its folder, and limina gives it a colour.
    identity.remove("name");
    identity.remove("colour");

    let of = if moved { was.as_str() } else { id };
    let mut macs = (0..).map(|n| match n {
        0 => settings::mac_for(of),
        n => settings::mac_for(&format!("{of}/{n}")),
    });
    let mut ports = std::iter::once(ssh_port).chain(std::iter::repeat(0));
    let mut anew = |network: &mut dyn TableLike| {
        let mac = macs.next().expect("no end to them");
        if !moved || !network.contains_key("mac") {
            settings::put(network, "mac", value(mac));
        }
        let port = ports.next().expect("no end to them");
        // Two VMs cannot have one port, and nobody would know which others the clone had.
        if !moved {
            network.remove("forward");
        }
        if network.contains_key("ssh_port") {
            settings::put(network, "ssh_port", value(i64::from(port)));
        }
    };
    if doc.contains_key("network") {
        let networks = settings::entries(&mut doc, "network")?;
        networks.iter_mut().for_each(|n| anew(n));
    }
    if let Some(off) = doc
        .get_mut("network_off")
        .and_then(|n| n.as_table_like_mut())
    {
        anew(off);
    }
    Ok(doc.to_string())
}

impl Plan {
    /// Have the clone use the file the definition names `path`, and answer what its own calls it.
    /// One in the bundle is copied to the same place. One outside is too if the VM is to `write` to
    /// it or goes to another Mac, and is otherwise used where it is.
    fn bring(&mut self, path: &Path, write: bool) -> Result<String> {
        let copy = write || self.elsewhere;
        let at = self.bundle.join(path);
        let Ok(at) = at.canonicalize() else {
            ensure!(
                !copy,
                "{} is not there, so it cannot be cloned.",
                at.display()
            );
            return text_of(path);
        };
        let inside = at.strip_prefix(&self.bundle).ok().map(Path::to_path_buf);
        if inside.is_none() && !copy {
            return text_of(if path.is_absolute() { path } else { &at });
        }
        ensure!(
            inside.is_some() || self.agreed.to_write(&at) || !write && self.agreed.to_read(&at),
            "Nobody agreed yet that the VM may use {}. Start it once first.",
            at.display()
        );
        if let Some((_, to)) = self.files.iter().find(|(from, _)| *from == at) {
            return text_of(to);
        }
        ensure!(
            at.is_file(),
            "{} is not a file, so it cannot be cloned.",
            at.display()
        );
        ensure!(
            !Qcow2::of(&at).is_some_and(|q| q.needs_another),
            "{} is a qcow2 image that needs another file, so it cannot be cloned.",
            at.display()
        );
        let to = inside.unwrap_or_else(|| self.place_for(&at));
        let text = text_of(&to)?;
        self.files.push((at, to));
        Ok(text)
    }

    /// A place in `disks/` no other file has, here or in the clone.
    fn place_for(&self, file: &Path) -> PathBuf {
        let stem = file.file_stem().unwrap_or_default().to_string_lossy();
        let end = file
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy()));
        let end = end.unwrap_or_default();
        (1..)
            .map(|n| match n {
                1 => PathBuf::from(format!("disks/{stem}{end}")),
                n => PathBuf::from(format!("disks/{stem}-{n}{end}")),
            })
            .find(|p| !self.bundle.join(p).exists() && self.files.iter().all(|(_, to)| to != p))
            .expect("an unbounded range has a free name")
    }

    /// Make the clone at `to`, which is not there yet, out of the empty VM limina made in `bundle`
    /// for it on the same volume. It is there whole or not at all.
    pub fn make(self, bundle: &Path, to: &Path, ssh_port: u16) -> Result<()> {
        let library = to.parent().context("no library to make it in")?;
        // On one volume the copies share their blocks until either is written to.
        let volume = std::fs::metadata(library)?.dev();
        let mut needed = 0;
        for (from, _) in &self.files {
            let file = std::fs::metadata(from)?;
            if file.dev() != volume {
                needed += file.blocks() * 512;
            }
        }
        // A full Mac pauses the VMs that are running.
        ensure!(
            free_space(library).is_none_or(|free| needed < free),
            "There is not enough room for it: its disks take {} GB.",
            needed.div_ceil(1_000_000_000)
        );
        for (from, place) in &self.files {
            let place = bundle.join(place);
            std::fs::create_dir_all(place.parent().context("no folder")?)?;
            copy(from, &place).with_context(|| format!("copying {}", from.display()))?;
        }
        let at = bundle.join("vm.toml");
        let made: DocumentMut = std::fs::read_to_string(&at)?.parse()?;
        std::fs::write(&at, with_identity(self.definition, &made, ssh_port, false)?)?;
        // Known before the clone has started. The rest of the file is the other VM's own.
        if let Some(system) = self.system {
            let mut state = DocumentMut::new();
            state["system"] = value(system);
            std::fs::write(bundle.join("state.toml"), state.to_string())?;
        }
        ensure!(!to.exists(), "{} was made meanwhile.", to.display());
        std::fs::rename(bundle, to).context("putting it in the library")
    }
}

/// Copy a file, sharing its blocks where the volume can, and without filling its holes.
pub fn copy(from: &Path, to: &Path) -> Result<()> {
    let (from, to) = (
        CString::new(from.as_os_str().as_bytes())?,
        CString::new(to.as_os_str().as_bytes())?,
    );
    let how = libc::COPYFILE_CLONE | COPYFILE_DATA_SPARSE;
    // SAFETY: both are C strings that outlive the call, and no state is passed.
    let done = unsafe { libc::copyfile(from.as_ptr(), to.as_ptr(), std::ptr::null_mut(), how) };
    ensure!(done == 0, std::io::Error::last_os_error());
    Ok(())
}

fn text_at(table: &dyn TableLike, key: &str) -> Option<String> {
    Some(table.get(key)?.as_str()?.to_string())
}

fn text_of(path: &Path) -> Result<String> {
    Ok(settings::text_of(path)?.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::FileExt;

    const VM: &str = r#"# mine
config_version = 1
[identity]
name = "Old"
uuid = "u"
created = "then"
colour = "blue"
[hardware]
cpus = 2 # enough
memory = "2G"
[[disk]]
path = "disks/root.raw"
ro = false
[[disk]]
path = "OUT/root.raw"
ro = false
[[disk]]
path = "OUT/shared.raw"
ro = true
[[cdrom]]
path = "OUT/a.iso"
[[network]]
mode = "nat"
mac = "02:00:00:00:00:01"
ssh_port = 2222
[[network]]
mode = "nat"
mac = "02:00:00:00:00:02"
[boot]
firmware = "atrium-efi.fd"
order = ["OUT/a.iso", "OUT/root.raw", "disks/root.raw"]
[[share]]
path = "OUT/folder"
"#;

    fn vm(library: &Path, outside: &Path) -> PathBuf {
        let bundle = library.join("old.liminavm");
        for folder in ["disks", "run", "logs"] {
            std::fs::create_dir_all(bundle.join(folder)).unwrap();
        }
        let text = VM.replace("OUT", outside.to_str().unwrap());
        std::fs::write(bundle.join("vm.toml"), text).unwrap();
        for name in ["efi.vars", "tpm.state", "atrium-efi.fd", "disks/root.raw"] {
            std::fs::write(bundle.join(name), name).unwrap();
        }
        for name in [
            "fido-credentials.json",
            "pipeline-cache.key",
            "state.toml",
            "logs/x",
            "run/usage",
        ] {
            std::fs::write(bundle.join(name), "its own").unwrap();
        }
        let state = "guest_pointer = true\nsystem = \"Debian 13\"\n";
        std::fs::write(bundle.join("state.toml"), state).unwrap();
        for name in ["root.raw", "shared.raw", "a.iso"] {
            std::fs::write(outside.join(name), format!("outside {name}")).unwrap();
        }
        bundle
    }

    fn agreed(outside: &Path) -> Agreed {
        let reach = BTreeSet::from([format!("disk write {}/root.raw", outside.display())]);
        Agreed { reach }
    }

    /// What `limina create` leaves.
    fn empty(library: &Path) -> PathBuf {
        let made = library.join("made");
        std::fs::create_dir_all(made.join("disks")).unwrap();
        let text = "[identity]\nuuid = \"new\"\ncreated = \"now\"\ncolour = \"red\"\n";
        std::fs::write(made.join("vm.toml"), text).unwrap();
        made
    }

    #[test]
    fn a_clone_has_its_own_disks_and_identity() {
        let (library, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let outside = outside.path().canonicalize().unwrap();
        let old = vm(library.path(), &outside);
        let before = std::fs::read_to_string(old.join("vm.toml")).unwrap();
        let new = library.path().join("new.liminavm");
        let made = plan(&old, true, agreed(&outside)).unwrap();
        made.make(&empty(library.path()), &new, 2224).unwrap();

        let text = std::fs::read_to_string(new.join("vm.toml")).unwrap();
        let doc: toml::Table = text.parse().unwrap();
        let id = doc["identity"]["uuid"].as_str().unwrap();
        assert_eq!(
            (id, doc["identity"]["created"].as_str()),
            ("new", Some("now"))
        );
        assert!(doc["identity"].get("name").is_none() && doc["identity"].get("colour").is_none());
        assert!(text.contains("# mine") && text.contains("# enough"));
        assert_eq!(
            doc["network"][0]["mac"].as_str().unwrap(),
            settings::mac_for(id)
        );
        assert_ne!(doc["network"][0]["mac"], doc["network"][1]["mac"]);
        assert!(!text.contains("02:00:00:00:00:0"), "{text}");
        assert_eq!(doc["network"][0]["ssh_port"].as_integer(), Some(2224));

        // What it writes to is its own; what it only reads may be where it was.
        let out = |name: &str| outside.join(name).to_str().unwrap().to_string();
        let path = |kind: &str, n: usize| doc[kind][n]["path"].as_str().unwrap().to_string();
        assert_eq!(path("disk", 0), "disks/root.raw");
        assert_eq!(path("disk", 1), "disks/root-2.raw");
        assert_eq!(path("disk", 2), out("shared.raw"));
        assert_eq!(path("cdrom", 0), out("a.iso"));
        let order: Vec<&str> = doc["boot"]["order"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|o| o.as_str())
            .collect();
        assert_eq!(order, [&out("a.iso"), "disks/root-2.raw", "disks/root.raw"]);
        let read = |name: &str| std::fs::read_to_string(new.join(name)).unwrap();
        assert_eq!(read("disks/root-2.raw"), "outside root.raw");
        for name in ["efi.vars", "tpm.state", "atrium-efi.fd", "disks/root.raw"] {
            assert_eq!(read(name), name);
        }
        for name in [
            "fido-credentials.json",
            "pipeline-cache.key",
            "logs/x",
            "run/usage",
        ] {
            assert!(!new.join(name).exists(), "{name}");
        }
        assert_eq!(read("state.toml"), "system = \"Debian 13\"\n");
        std::fs::write(new.join("disks/root.raw"), "changed").unwrap();
        assert_eq!(
            std::fs::read(old.join("disks/root.raw")).unwrap(),
            b"disks/root.raw"
        );
        assert_eq!(
            std::fs::read_to_string(old.join("vm.toml")).unwrap(),
            before
        );

        let text = plan(&old, false, agreed(&outside))
            .unwrap()
            .definition
            .to_string();
        assert!(
            !text.contains("a.iso") && text.contains("order = [\"disks/root-2.raw\", "),
            "{text}"
        );
    }

    #[test]
    fn nothing_is_left_of_one_that_fails() {
        let (library, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let outside = outside.path().canonicalize().unwrap();
        let old = vm(library.path(), &outside);
        let new = library.path().join("new.liminavm");

        let plan = || plan(&old, true, agreed(&outside));
        let why = |p: Result<Plan>| format!("{:#}", p.unwrap_err());

        let made = plan().unwrap();
        std::fs::remove_file(outside.join("root.raw")).unwrap();
        assert!(made.make(&empty(library.path()), &new, 2224).is_err() && !new.exists());
        assert!(why(plan()).contains("is not there"));

        // One based on another file would still use the original's.
        let mut based = vec![0u8; 80];
        based[..4].copy_from_slice(b"QFI\xfb");
        based[7] = 3;
        based[15] = 1;
        std::fs::write(outside.join("root.raw"), based).unwrap();
        assert!(why(plan()).contains("needs another file"));

        // Nor does one take the place of a VM.
        std::fs::write(outside.join("root.raw"), "x").unwrap();
        std::fs::create_dir(&new).unwrap();
        assert!(
            plan()
                .unwrap()
                .make(&empty(library.path()), &new, 2224)
                .is_err()
        );
        assert_eq!(std::fs::read_dir(&new).unwrap().count(), 0);

        // Or a file nobody agreed to would be in the clone, which limina does not ask about.
        let nothing = super::plan(&old, true, Agreed::default());
        assert!(why(nothing).contains("Nobody agreed"));
    }

    #[test]
    fn a_copy_keeps_its_holes() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        let file = std::fs::File::create(&a).unwrap();
        file.set_len(1 << 30).unwrap();
        file.write_all_at(b"end", (1 << 30) - 3).unwrap();
        copy(&a, &b).unwrap();
        let copied = std::fs::metadata(&b).unwrap();
        assert!(copied.len() == 1 << 30 && copied.blocks() * 512 < 1 << 24);
    }
}
