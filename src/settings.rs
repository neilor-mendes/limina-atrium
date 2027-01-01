// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva
// The rules, and growing and making disk images, are carried over from limina.

//! A VM's settings and drives: reading them, and changing one thing at a time.
//!
//! limina's command has no verb for this, so what it holds its own Settings window to is held to
//! here (`crates/limina/src/vmlib/{rules,runtime,start_order,disk_image}.rs` and
//! `center/settings.rs` at b0f2aa44): nothing changes under a running VM, a suspended session
//! keeps what it was saved with, and a disk only ever grows.
//!
//! One thing is not done here: agreeing to a file outside the VM's bundle. limina asks about that
//! on the Mac before the next start, and a browser does not answer for the person there.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, TableLike, value};

use crate::control::Refusal;
use crate::keys::hash;

/// The `config_version` these rules are for.
const VERSION: i64 = 1;

/// limina finds its firmware by itself only for a VM with a window. One without gets a copy in its
/// bundle, under this name, so that it is known to be Atrium's.
const FIRMWARE: &str = "atrium-efi.fd";

#[derive(Deserialize)]
struct Definition {
    config_version: i64,
    identity: Identity,
    hardware: Hardware,
    #[serde(default, rename = "disk")]
    disks: Vec<Disk>,
    #[serde(default, rename = "cdrom")]
    cdroms: Vec<Cdrom>,
    #[serde(default, rename = "network")]
    networks: Vec<Network>,
    #[serde(default)]
    display: Display,
    #[serde(default)]
    boot: Boot,
}

#[derive(Default, Deserialize)]
struct Display {
    window: Option<bool>,
    /// A display though there is no window.
    #[serde(default)]
    offscreen: bool,
}

impl Display {
    fn window(&self) -> bool {
        self.window.unwrap_or(true)
    }
}

#[derive(Default, Deserialize)]
struct Boot {
    firmware: Option<PathBuf>,
}

impl Boot {
    fn is_ours(&self) -> bool {
        self.firmware.as_deref() == Some(Path::new(FIRMWARE))
    }
}

#[derive(Deserialize)]
struct Identity {
    name: Option<String>,
}

#[derive(Deserialize)]
struct Hardware {
    cpus: u8,
    memory: String,
    #[serde(default)]
    serial_console: Serial,
}

/// The guest's console on the serial line, as limina has it. A bool is an older definition's.
#[derive(Default, Deserialize)]
#[serde(untagged)]
enum Serial {
    #[default]
    Unset,
    Old(bool),
    Named(SerialConsole),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SerialConsole {
    Off,
    Both,
    Only,
}

impl Serial {
    fn now(&self) -> SerialConsole {
        match self {
            Serial::Unset | Serial::Old(false) => SerialConsole::Off,
            Serial::Old(true) => SerialConsole::Only,
            Serial::Named(s) => *s,
        }
    }
}

#[derive(Deserialize)]
struct Disk {
    path: PathBuf,
    #[serde(default)]
    ro: bool,
    format: Option<String>,
}

#[derive(Deserialize)]
struct Cdrom {
    path: PathBuf,
}

#[derive(Deserialize)]
struct Network {
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    ssh_port: u16,
}

/// How much of a VM can be changed as it is now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Open {
    All,
    /// It is suspended: its name and SSH port, which the guest does not see.
    Outside,
    /// It is running.
    Nothing,
}

#[derive(Debug, Serialize)]
pub struct Settings {
    /// Names the definition this was read from. A change names it back, so one made to something
    /// else than what was shown is refused.
    pub revision: String,
    pub open: Open,
    pub name: Option<String>,
    /// What it is called without a name.
    pub folder: String,
    pub cpus: u8,
    pub memory: String,
    pub serial_console: SerialConsole,
    /// Whether starting it opens a window on the Mac.
    pub window: bool,
    /// Whether it has a screen though it has no window.
    pub screen: bool,
    /// 0 is any free port. `None` without a network that has one.
    pub ssh_port: Option<u16>,
    pub disks: Vec<DiskView>,
    pub cdroms: Vec<CdromView>,
    pub mac: Mac,
}

#[derive(Debug, Serialize)]
pub struct DiskView {
    pub path: PathBuf,
    /// What the guest sees, where that is known.
    pub size: Option<u64>,
    /// What it takes on the Mac.
    pub allocated: Option<u64>,
    /// Why it cannot be grown.
    pub fixed: Option<&'static str>,
    pub read_only: bool,
}

#[derive(Debug, Serialize)]
pub struct CdromView {
    pub path: PathBuf,
    pub problem: Option<&'static str>,
}

/// What this Mac has, to choose by.
#[derive(Debug, Serialize)]
pub struct Mac {
    pub cpus: usize,
    pub memory: Option<u64>,
    /// Room on the volume the VM is on.
    pub free: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "do", rename_all = "kebab-case")]
pub enum Change {
    /// The settings given; the others stay.
    Set {
        name: Option<String>,
        cpus: Option<u8>,
        memory: Option<String>,
        serial_console: Option<SerialConsole>,
        window: Option<bool>,
        screen: Option<bool>,
        ssh_port: Option<u16>,
    },
    GrowDisk {
        index: usize,
        size: String,
    },
    /// A blank disk, made in the bundle.
    NewDisk {
        size: String,
    },
    AttachDisk {
        path: PathBuf,
    },
    /// The image stays where it is.
    DetachDisk {
        index: usize,
    },
    AttachCdrom {
        path: PathBuf,
    },
    DetachCdrom {
        index: usize,
    },
}

impl Change {
    /// Whether the guest of a suspended session would not notice.
    fn is_outside(&self) -> bool {
        matches!(
            self,
            Change::Set {
                cpus: None,
                memory: None,
                serial_console: None,
                window: None,
                screen: None,
                ..
            }
        )
    }
}

pub fn read(bundle: &Path) -> Result<Settings> {
    let (text, def) = definition(bundle)?;
    let open = match hold_stopped(bundle)? {
        None => Open::Nothing,
        Some(_) if crate::limina::has_session(bundle) => Open::Outside,
        Some(_) => Open::All,
    };
    let disks = def.disks.iter().map(|d| view(bundle, d)).collect();
    let cdroms = def.cdroms.iter().map(|c| CdromView {
        problem: match std::fs::metadata(bundle.join(&c.path)) {
            Ok(m) if m.is_file() => None,
            Ok(_) => Some("it is not a file"),
            Err(_) => Some("it is not there"),
        },
        path: c.path.clone(),
    });
    let folder = bundle.file_stem().unwrap_or_default();
    Ok(Settings {
        revision: hash(&text),
        open,
        name: def.identity.name.filter(|n| !n.is_empty()),
        folder: folder.to_string_lossy().into_owned(),
        cpus: def.hardware.cpus,
        serial_console: def.hardware.serial_console.now(),
        window: def.display.window(),
        screen: def.display.offscreen,
        memory: def.hardware.memory,
        ssh_port: def
            .networks
            .first()
            .filter(|n| n.is_nat())
            .map(|n| n.ssh_port),
        disks,
        cdroms: cdroms.collect(),
        mac: mac(bundle),
    })
}

/// What this Mac has, with the room there is where `at` is.
pub fn mac(at: &Path) -> Mac {
    Mac {
        cpus: std::thread::available_parallelism().map_or(1, |n| n.get()),
        memory: mac_memory(),
        free: free_space(at),
    }
}

/// Make `change` to the VM as `revision` named it. Two of these must not run at once. `firmware`
/// is limina's own, which a VM without a window needs a copy of.
pub fn change(
    bundle: &Path,
    revision: &str,
    change: Change,
    firmware: Option<&Path>,
) -> Result<(), Refusal> {
    // Held to the end, so the VM is not started on half of it.
    let Some(_stopped) = hold_stopped(bundle)? else {
        return Err(Refusal::Conflict(
            "The VM is running. Stop it to change its settings.".into(),
        ));
    };
    if crate::limina::has_session(bundle) && !change.is_outside() {
        return Err(Refusal::Conflict(
            "The VM is suspended, and its session goes on with what it was saved with. Resume it \
             and shut it down first."
                .into(),
        ));
    }
    let (text, def) = definition(bundle)?;
    if hash(&text) != revision {
        return Err(Refusal::Conflict(
            "The settings were changed somewhere else meanwhile. Look at them as they are now, \
             and try again."
                .into(),
        ));
    }
    let mut doc: DocumentMut = text.parse().context("vm.toml does not parse")?;
    let mut made = None;
    match change {
        Change::Set {
            name,
            cpus,
            memory,
            serial_console,
            window,
            screen,
            ssh_port,
        } => {
            set(&mut doc, &def, name, cpus, memory, ssh_port)?;
            if let Some(serial) = serial_console.filter(|s| *s != def.hardware.serial_console.now())
            {
                let name = match serial {
                    SerialConsole::Off => "off",
                    SerialConsole::Both => "both",
                    SerialConsole::Only => "only",
                };
                put(
                    section(&mut doc, "hardware")?,
                    "serial_console",
                    value(name),
                );
            }
            if let Some(window) = window.filter(|w| *w != def.display.window()) {
                set_window(&mut doc, &def, window)?;
                if !window && def.boot.firmware.is_none() {
                    copy_firmware(bundle, firmware)?;
                }
            }
            if let Some(screen) = screen.filter(|s| *s != def.display.offscreen) {
                doc.entry("display").or_insert(Item::Table(Table::new()));
                put(section(&mut doc, "display")?, "offscreen", value(screen));
            }
        }
        Change::GrowDisk { index, size } => {
            let disk = def.disks.get(index).context("there is no such disk")?;
            if let Some(why) = view(bundle, disk).fixed {
                return Err(anyhow::anyhow!("The disk cannot be grown: {why}.").into());
            }
            // The definition does not say a disk's size.
            return Ok(grow(&bundle.join(&disk.path), whole_mib(&size)?)?);
        }
        Change::NewDisk { size } => {
            let size = whole_mib(&size)?;
            let path = blank_path(bundle, &def);
            create_blank(&bundle.join(&path), size)?;
            made = Some(bundle.join(&path));
            attach(&mut doc, "disk", &path)?;
        }
        Change::AttachDisk { path } => {
            let path = image(bundle, &def, &path)?;
            attach(&mut doc, "disk", &path)?;
        }
        Change::AttachCdrom { path } => {
            let path = image(bundle, &def, &path)?;
            attach(&mut doc, "cdrom", &path)?;
        }
        Change::DetachDisk { index: 0 } => {
            let why = "The first disk is the one the VM starts from, so it cannot be detached.";
            return Err(anyhow::anyhow!(why).into());
        }
        Change::DetachDisk { index } => {
            let disk = def.disks.get(index).context("there is no such disk")?;
            detach(&mut doc, "disk", index, &disk.path)?;
        }
        Change::DetachCdrom { index } => {
            let cdrom = def.cdroms.get(index).context("there is no such CD-ROM")?;
            detach(&mut doc, "cdrom", index, &cdrom.path)?;
        }
    }
    let text = doc.to_string();
    let saved = parse(&text).and_then(|_| write(bundle, &text));
    if let (Err(_), Some(blank)) = (&saved, made) {
        let _ = std::fs::remove_file(blank);
    }
    Ok(saved?)
}

/// Say whether the VM has a window, and with that whether it needs Atrium's copy of the firmware.
/// A firmware someone chose stays.
fn set_window(doc: &mut DocumentMut, def: &Definition, window: bool) -> Result<()> {
    for key in ["display", "boot"] {
        doc.entry(key).or_insert(Item::Table(Table::new()));
    }
    put(section(doc, "display")?, "window", value(window));
    if !window && def.boot.firmware.is_none() {
        put(section(doc, "boot")?, "firmware", value(FIRMWARE));
    } else if window && def.boot.is_ours() {
        section(doc, "boot")?.remove("firmware");
    }
    Ok(())
}

/// Before a start: bring Atrium's copy of the firmware up to the installed limina's. A suspended
/// session goes on with what it was saved with.
pub fn refresh_firmware(bundle: &Path, firmware: Option<&Path>) -> Result<()> {
    let (_, def) = definition(bundle)?;
    if def.boot.is_ours() && !crate::limina::has_session(bundle) {
        copy_firmware(bundle, firmware)?;
    }
    Ok(())
}

fn copy_firmware(bundle: &Path, firmware: Option<&Path>) -> Result<()> {
    let from =
        firmware.context("limina's firmware was not found, which a VM without a window needs")?;
    let mut from = File::open(from).with_context(|| format!("opening {}", from.display()))?;
    let mut copy = tempfile::Builder::new()
        .prefix(".efi.")
        .tempfile_in(bundle)
        .context("copying the firmware")?;
    std::io::copy(&mut from, &mut copy).context("copying the firmware")?;
    copy.persist(bundle.join(FIRMWARE))
        .context("copying the firmware")?;
    Ok(())
}

fn definition(bundle: &Path) -> Result<(String, Definition)> {
    let text = std::fs::read_to_string(bundle.join("vm.toml")).context("reading vm.toml")?;
    let def = parse(&text)?;
    Ok((text, def))
}

fn parse(text: &str) -> Result<Definition> {
    let def: Definition = toml::from_str(text).context("vm.toml does not parse")?;
    ensure!(
        def.config_version == VERSION,
        "this VM is from another version of limina (config_version {})",
        def.config_version
    );
    Ok(def)
}

/// Atomic, and with the permissions the file has.
fn write(bundle: &Path, text: &str) -> Result<()> {
    let at = bundle.join("vm.toml");
    let mut new = tempfile::Builder::new()
        .prefix(".vm.toml.")
        .tempfile_in(bundle)
        .context("writing vm.toml")?;
    new.write_all(text.as_bytes())?;
    new.as_file()
        .set_permissions(std::fs::metadata(&at)?.permissions())?;
    new.as_file().sync_all()?;
    new.persist(&at).context("writing vm.toml")?;
    Ok(())
}

/// Keep a stopped VM stopped: a start waits a moment and is then refused. `None` when it is
/// running. Shared, as limina's own saves are, so the VM still reads as stopped.
pub fn hold_stopped(bundle: &Path) -> Result<Option<File>> {
    std::fs::create_dir_all(bundle.join("run")).context("creating the VM's run folder")?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(bundle.join("run/lock"))
        .context("opening the VM's run lock")?;
    Ok(flock(&lock, libc::LOCK_SH)
        .context("locking the VM")?
        .then_some(lock))
}

/// Whether the lock was free to take. It goes when `file` is closed.
fn flock(file: &File, how: libc::c_int) -> std::io::Result<bool> {
    // SAFETY: `file` owns the descriptor for as long as the call lasts.
    if unsafe { libc::flock(file.as_raw_fd(), how | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    match std::io::Error::last_os_error() {
        e if e.kind() == std::io::ErrorKind::WouldBlock => Ok(false),
        e => Err(e),
    }
}

fn section<'a>(doc: &'a mut DocumentMut, key: &str) -> Result<&'a mut dyn TableLike> {
    doc.get_mut(key)
        .and_then(Item::as_table_like_mut)
        .with_context(|| format!("vm.toml has no [{key}]"))
}

/// The entries of `key` as `[[key]]` sections, however they are written now.
fn entries<'a>(doc: &'a mut DocumentMut, key: &str) -> Result<&'a mut ArrayOfTables> {
    let item = doc.entry(key).or_insert(Item::None);
    *item = match std::mem::take(item) {
        Item::None => Item::ArrayOfTables(ArrayOfTables::new()),
        list => match list.into_array_of_tables() {
            Ok(tables) => Item::ArrayOfTables(tables),
            // `[]` is no table at all to the conversion.
            Err(l) if l.as_array().is_some_and(|a| a.is_empty()) => {
                Item::ArrayOfTables(ArrayOfTables::new())
            }
            Err(_) => anyhow::bail!("vm.toml has a {key} that is not a list"),
        },
    };
    Ok(item.as_array_of_tables_mut().expect("just made one"))
}

fn set(
    doc: &mut DocumentMut,
    def: &Definition,
    name: Option<String>,
    cpus: Option<u8>,
    memory: Option<String>,
    ssh_port: Option<u16>,
) -> Result<()> {
    if let Some(name) = name {
        let name = name.trim();
        ensure!(
            name.chars().count() <= 100 && !name.chars().any(char::is_control),
            "A name is one line of up to 100 characters."
        );
        let identity = section(doc, "identity")?;
        if name.is_empty() {
            identity.remove("name");
        } else {
            put(identity, "name", value(name));
        }
    }
    if let Some(cpus) = cpus {
        ensure!(cpus > 0, "A VM needs at least one virtual CPU.");
        put(section(doc, "hardware")?, "cpus", value(i64::from(cpus)));
    }
    if let Some(memory) = memory {
        memory_mib(&memory)?;
        put(section(doc, "hardware")?, "memory", value(memory.trim()));
    }
    if let Some(port) = ssh_port {
        ensure!(
            def.networks.first().is_some_and(Network::is_nat),
            "This VM has no network with an SSH port."
        );
        ensure!(
            port == 0 || port >= 1024,
            "The SSH port is from 1024 to 65535, or 0 for any that is free."
        );
        let net = entries(doc, "network")?.get_mut(0).context("no network")?;
        put(net, "ssh_port", value(i64::from(port)));
    }
    Ok(())
}

/// Set `key`, keeping the comment beside it.
fn put(table: &mut dyn TableLike, key: &str, mut new: Item) {
    if let Some(old) = table.get(key).and_then(Item::as_value) {
        let decor = old.decor().clone();
        if let Some(new) = new.as_value_mut() {
            *new.decor_mut() = decor;
        }
    }
    match table.get_mut(key) {
        Some(item) => *item = new,
        None => {
            table.insert(key, new);
        }
    }
}

fn attach(doc: &mut DocumentMut, kind: &str, path: &Path) -> Result<()> {
    let path = path
        .to_str()
        .context("vm.toml cannot name a path that is not UTF-8")?;
    let mut entry = Table::new();
    entry.insert("path", value(path));
    if kind == "disk" {
        entry.insert("ro", value(false));
    }
    entries(doc, kind)?.push(entry);
    Ok(())
}

/// Take a drive out, and its place in the start order with it.
fn detach(doc: &mut DocumentMut, kind: &str, index: usize, path: &Path) -> Result<()> {
    let list = entries(doc, kind)?;
    list.remove(index);
    if list.is_empty() {
        doc.remove(kind);
    }
    let Some(boot) = doc.get_mut("boot").and_then(Item::as_table_like_mut) else {
        return Ok(());
    };
    let Some(order) = boot.get_mut("order").and_then(Item::as_array_mut) else {
        return Ok(());
    };
    let place = order
        .iter()
        .position(|p| p.as_str().map(Path::new) == Some(path));
    if let Some(at) = place {
        order.remove(at);
    }
    if order.is_empty() {
        boot.remove("order");
    }
    Ok(())
}

impl Network {
    fn is_nat(&self) -> bool {
        self.mode.as_deref().is_none_or(|m| m == "nat")
    }
}

fn view(bundle: &Path, disk: &Disk) -> DiskView {
    let at = bundle.join(&disk.path);
    let (size, allocated, fixed) = match std::fs::metadata(&at) {
        Err(_) => (None, None, Some("it is not there")),
        Ok(m) if !m.is_file() => (None, None, Some("it is a device, whose size is its own")),
        Ok(m) => {
            let header = Qcow2::of(&at);
            let taken = Some(m.blocks().saturating_mul(512));
            if header.is_some() || disk.format.is_some() {
                let why = "a qcow2 image keeps its size in itself";
                (header.map(|h| h.size), taken, Some(why))
            } else {
                let fixed = disk.ro.then_some("it is attached read-only");
                (Some(m.len()), taken, fixed)
            }
        }
    };
    DiskView {
        path: disk.path.clone(),
        size,
        allocated,
        fixed,
        read_only: disk.ro,
    }
}

/// What the start of a qcow2 image says. Only ever shown or refused by: a guest can write one on
/// a raw disk of its own.
struct Qcow2 {
    size: u64,
    /// It is based on another file, or keeps its data in one.
    needs_another: bool,
}

impl Qcow2 {
    fn of(path: &Path) -> Option<Self> {
        let mut head = [0u8; 80];
        File::open(path).ok()?.read_exact(&mut head).ok()?;
        let u64_at = |at: usize| u64::from_be_bytes(head[at..at + 8].try_into().expect("eight"));
        if &head[..4] != b"QFI\xfb" {
            return None;
        }
        let version = u32::from_be_bytes(head[4..8].try_into().expect("four"));
        // Bit 2 of a version 3 header's incompatible features: an external data file.
        let data_file = version >= 3 && u64_at(72) & 4 != 0;
        Some(Self {
            size: u64_at(24),
            needs_another: u64_at(8) != 0 || data_file,
        })
    }
}

/// An image on this Mac to attach, as `vm.toml` is to name it: by its place in the bundle when it
/// is in there, so it goes along when the VM is moved.
fn image(bundle: &Path, def: &Definition, path: &Path) -> Result<PathBuf> {
    ensure!(
        path.is_absolute(),
        "Give the whole path of a file on the Mac, starting with /."
    );
    let at = path
        .canonicalize()
        .with_context(|| format!("{} cannot be attached", path.display()))?;
    // Opening a pipe or a device to look at it would block, or do something.
    let kind = std::fs::metadata(&at)?.file_type();
    ensure!(
        kind.is_file() && !kind.is_block_device(),
        "{} is not a file.",
        path.display()
    );
    let attached = def.disks.iter().map(|d| &d.path);
    let attached = attached.chain(def.cdroms.iter().map(|c| &c.path));
    for other in attached {
        ensure!(
            bundle.join(other).canonicalize().ok().as_ref() != Some(&at),
            "{} is already attached to this VM.",
            path.display()
        );
    }
    ensure!(
        !Qcow2::of(&at).is_some_and(|q| q.needs_another),
        "{} is a qcow2 image that needs another file. Attach it by hand in vm.toml if it is yours.",
        path.display()
    );
    let bundle = bundle.canonicalize()?;
    Ok(match at.strip_prefix(&bundle) {
        Ok(inside) => inside.to_path_buf(),
        Err(_) => path.to_path_buf(),
    })
}

/// `disks/data.raw`, or the next number, past any file there is or that the definition names.
fn blank_path(bundle: &Path, def: &Definition) -> PathBuf {
    (1..)
        .map(|n| match n {
            1 => PathBuf::from("disks/data.raw"),
            n => PathBuf::from(format!("disks/data-{n}.raw")),
        })
        .find(|p| {
            let at = bundle.join(p);
            !at.exists() && !def.disks.iter().any(|d| bundle.join(&d.path) == at)
        })
        .expect("an unbounded range has a free name")
}

/// A new sparse image. What is already there is never replaced.
fn create_blank(path: &Path, size: u64) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let file = File::options()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    let sized = file.set_len(size).and_then(|()| file.sync_all());
    if sized.is_err() {
        let _ = std::fs::remove_file(path);
    }
    sized.context("The disk cannot be made that big")
}

/// Make a raw image longer. The guest's file systems end where they did.
fn grow(path: &Path, to: u64) -> Result<()> {
    let file = File::options()
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    ensure!(
        flock(&file, libc::LOCK_EX).context("locking the disk")?,
        "The disk is in use by another VM that is running."
    );
    let now = file.metadata()?.len();
    ensure!(
        to > now,
        "A disk can only be made bigger, and this one is {} MiB now.",
        now >> 20
    );
    file.set_len(to)
        .and_then(|()| file.sync_all())
        .context("The disk cannot be made that big")
}

/// `64G`, `64 GB`, `512M` or `1T`, in bytes. A bare number is refused: it could be meant as either
/// bytes or gigabytes, and growing a disk is not undone.
pub fn whole_mib(text: &str) -> Result<u64> {
    let bad = || {
        format!(
            "{:?} is not a size. Use \"64G\", \"512M\" or \"1T\".",
            text.trim()
        )
    };
    let (number, unit) = number_and_unit(text).with_context(bad)?;
    let shift = match unit.as_str() {
        "m" => 20,
        "g" => 30,
        "t" => 40,
        _ => anyhow::bail!(bad()),
    };
    // What a file's length can be.
    let bytes = number.checked_mul(1 << shift);
    bytes
        .filter(|b| *b > 0 && *b <= i64::MAX as u64)
        .with_context(bad)
}

/// As limina reads it: a bare number is MiB.
fn memory_mib(text: &str) -> Result<u64> {
    let bad = || format!("{:?} is not a size. Use \"8G\" or \"512M\".", text.trim());
    let (number, unit) = number_and_unit(text).with_context(bad)?;
    let mib = match unit.as_str() {
        "g" => number.checked_mul(1024),
        "m" | "" => Some(number),
        _ => None,
    };
    mib.filter(|m| *m > 0 && *m <= 1 << 30).with_context(bad)
}

/// The unit as its first letter, small; `GB` and `GiB` are `g`.
fn number_and_unit(text: &str) -> Option<(u64, String)> {
    let text = text.trim().to_ascii_lowercase();
    let digits = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(digits);
    let unit = unit.trim_start();
    let unit = unit
        .strip_suffix("ib")
        .or_else(|| unit.strip_suffix('b'))
        .unwrap_or(unit);
    Some((number.parse().ok()?, unit.to_string()))
}

fn mac_memory() -> Option<u64> {
    let mut bytes = 0u64;
    let mut len = size_of::<u64>();
    // SAFETY: the name is NUL-terminated, and `len` is the size of what is written to.
    let rc = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&raw mut bytes).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0).then_some(bytes)
}

fn free_space(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: `path` is NUL-terminated, and `st` is read only after a call that filled it.
    let st = unsafe {
        let mut st = std::mem::zeroed::<libc::statfs>();
        (libc::statfs(path.as_ptr(), &mut st) == 0).then_some(st)?
    };
    Some(st.f_bavail.saturating_mul(u64::from(st.f_bsize)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOML: &str = r#"# mine
config_version = 1

[identity]
name = "Box"
uuid = "u"

[hardware]
cpus = 4 # enough
memory = "8G"
future = "kept"

[[disk]]
path = "disks/root.raw"

# the second
[[disk]]
path = "disks/two.raw"
ro = false

[[cdrom]]
path = "cd.iso"

[[network]]
mac = "02:00:00:00:00:01"
ssh_port = 0

[boot]
order = ["cd.iso", "disks/root.raw", "disks/two.raw"]
"#;

    struct Vm(tempfile::TempDir);

    impl Vm {
        fn new() -> Self {
            Self::with(TOML)
        }

        fn with(toml: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join("disks")).unwrap();
            for (name, mib) in [("disks/root.raw", 4), ("disks/two.raw", 2), ("cd.iso", 1)] {
                let f = File::create(dir.path().join(name)).unwrap();
                f.set_len(mib << 20).unwrap();
            }
            std::fs::write(dir.path().join("vm.toml"), toml).unwrap();
            Self(dir)
        }

        /// What stands for limina's own.
        fn firmware(&self) -> PathBuf {
            self.0.path().join("cd.iso")
        }

        fn toml(&self) -> String {
            std::fs::read_to_string(self.0.path().join("vm.toml")).unwrap()
        }

        fn change(&self, json: &str) -> Result<(), String> {
            let revision = read(self.0.path()).unwrap().revision;
            let asked = serde_json::from_str(json).unwrap();
            change(self.0.path(), &revision, asked, Some(&self.firmware())).map_err(|e| match e {
                Refusal::Conflict(why) => format!("conflict: {why}"),
                Refusal::Failed(e) => format!("{e:#}"),
                Refusal::Unknown => "unknown".into(),
            })
        }
    }

    #[test]
    fn a_save_changes_what_was_asked_and_nothing_else_in_the_file() {
        let vm = Vm::new();
        vm.change(r#"{"do":"set","name":" New ","cpus":2,"memory":"4 GB","ssh_port":2230}"#)
            .unwrap();
        let want = TOML
            .replace("\"Box\"", "\"New\"")
            .replace("cpus = 4", "cpus = 2")
            .replace("\"8G\"", "\"4 GB\"")
            .replace("ssh_port = 0", "ssh_port = 2230");
        assert_eq!(vm.toml(), want);
        vm.change(r#"{"do":"set","name":""}"#).unwrap();
        assert_eq!(read(vm.0.path()).unwrap().name, None);
    }

    #[test]
    fn the_serial_console_is_set_by_name_whatever_wrote_it() {
        let vm = Vm::with(&TOML.replace("future", "serial_console = true\nfuture"));
        assert_eq!(
            read(vm.0.path()).unwrap().serial_console,
            SerialConsole::Only
        );
        vm.change(r#"{"do":"set","serial_console":"only"}"#)
            .unwrap();
        assert!(
            vm.toml().contains("serial_console = true"),
            "nothing changed"
        );
        vm.change(r#"{"do":"set","serial_console":"both"}"#)
            .unwrap();
        assert!(vm.toml().contains("serial_console = \"both\""));
    }

    #[test]
    fn a_vm_without_a_window_has_its_firmware_and_one_with_has_it_gone() {
        let vm = Vm::new();
        assert!(read(vm.0.path()).unwrap().window, "limina's default");
        vm.change(r#"{"do":"set","window":true}"#).unwrap();
        assert_eq!(vm.toml(), TOML, "nothing changed");

        vm.change(r#"{"do":"set","window":false}"#).unwrap();
        assert!(!read(vm.0.path()).unwrap().window);
        assert!(vm.toml().contains("firmware = \"atrium-efi.fd\""));
        let copy = vm.0.path().join(FIRMWARE);
        assert_eq!(std::fs::metadata(&copy).unwrap().len(), 1 << 20);
        // limina was updated since.
        let newer = vm.0.path().join("newer.fd");
        std::fs::write(&newer, "newer").unwrap();
        refresh_firmware(vm.0.path(), Some(&newer)).unwrap();
        assert_eq!(std::fs::read(&copy).unwrap(), b"newer");

        vm.change(r#"{"do":"set","window":true}"#).unwrap();
        assert!(!vm.toml().contains("firmware"), "{}", vm.toml());
        refresh_firmware(vm.0.path(), None).unwrap();
    }

    #[test]
    fn a_vm_without_a_window_can_have_a_screen() {
        let vm = Vm::new();
        assert!(!read(vm.0.path()).unwrap().screen, "limina's default");
        vm.change(r#"{"do":"set","screen":false}"#).unwrap();
        assert_eq!(vm.toml(), TOML, "nothing changed");
        vm.change(r#"{"do":"set","window":false,"screen":true}"#)
            .unwrap();
        let now = read(vm.0.path()).unwrap();
        assert!(now.screen && !now.window);
        assert!(vm.toml().contains("offscreen = true"));
        vm.change(r#"{"do":"set","screen":false}"#).unwrap();
        assert!(!read(vm.0.path()).unwrap().screen);
    }

    #[test]
    fn a_firmware_someone_chose_stays() {
        let vm = Vm::with(&TOML.replace("[boot]", "[boot]\nfirmware = \"mine.fd\""));
        for window in [false, true] {
            vm.change(&format!(r#"{{"do":"set","window":{window}}}"#))
                .unwrap();
            assert!(vm.toml().contains("firmware = \"mine.fd\""));
        }
        assert!(!vm.0.path().join(FIRMWARE).exists());
    }

    #[test]
    fn values_limina_would_not_take_are_refused() {
        let vm = Vm::new();
        for bad in [
            r#"{"do":"set","cpus":0}"#,
            r#"{"do":"set","memory":"lots"}"#,
            r#"{"do":"set","memory":"0"}"#,
            r#"{"do":"set","memory":"99999999999999999999G"}"#,
            r#"{"do":"set","ssh_port":80}"#,
            r#"{"do":"set","name":"a\nb"}"#,
            r#"{"do":"new-disk","size":"32"}"#,
            r#"{"do":"new-disk","size":"99999999T"}"#,
            r#"{"do":"grow-disk","index":0,"size":"3M"}"#,
            r#"{"do":"grow-disk","index":0,"size":"4M"}"#,
            r#"{"do":"grow-disk","index":9,"size":"9M"}"#,
            r#"{"do":"detach-disk","index":0}"#,
            r#"{"do":"detach-disk","index":2}"#,
            r#"{"do":"attach-disk","path":"disks/x.raw"}"#,
            r#"{"do":"attach-cdrom","path":"/nowhere.iso"}"#,
            r#"{"do":"attach-cdrom","path":"/dev/null"}"#,
        ] {
            assert!(vm.change(bad).is_err(), "{bad}");
        }
        assert_eq!(vm.toml(), TOML);
        let disks = std::fs::read_dir(vm.0.path().join("disks")).unwrap();
        assert_eq!(disks.count(), 2, "no disk was left behind");
    }

    #[test]
    fn a_change_to_something_else_than_was_shown_is_refused() {
        let vm = Vm::new();
        let shown = read(vm.0.path()).unwrap().revision;
        vm.change(r#"{"do":"detach-disk","index":1}"#).unwrap();
        let again = Change::DetachDisk { index: 1 };
        assert!(matches!(
            change(vm.0.path(), &shown, again, None),
            Err(Refusal::Conflict(_))
        ));
    }

    #[test]
    fn a_running_vm_is_left_alone_and_a_session_keeps_what_it_has() {
        let vm = Vm::new();
        let run = vm.0.path().join("run");
        std::fs::create_dir(&run).unwrap();
        std::fs::write(run.join("snapshot.bin"), "").unwrap();
        assert_eq!(read(vm.0.path()).unwrap().open, Open::Outside);
        for kept in [
            r#"{"do":"set","cpus":2}"#,
            r#"{"do":"set","serial_console":"both"}"#,
            r#"{"do":"set","window":false}"#,
            r#"{"do":"set","screen":true}"#,
            r#"{"do":"grow-disk","index":0,"size":"1G"}"#,
            r#"{"do":"detach-cdrom","index":0}"#,
        ] {
            assert!(vm.change(kept).unwrap_err().starts_with("conflict"));
        }
        vm.change(r#"{"do":"set","name":"Two","ssh_port":2230}"#)
            .unwrap();

        let lock = File::create(run.join("lock")).unwrap();
        lock.lock().unwrap();
        assert_eq!(read(vm.0.path()).unwrap().open, Open::Nothing);
        let renamed = vm.change(r#"{"do":"set","name":"Three"}"#);
        assert!(renamed.unwrap_err().starts_with("conflict"));
        let len = std::fs::metadata(vm.0.path().join("disks/root.raw"))
            .unwrap()
            .len();
        assert_eq!(len, 4 << 20);
    }

    #[test]
    fn a_disk_grows_unless_another_vm_has_it() {
        let vm = Vm::new();
        let root = vm.0.path().join("disks/root.raw");
        std::fs::write(&root, vec![7u8; 4 << 20]).unwrap();
        let worker = File::open(&root).unwrap();
        worker.lock().unwrap();
        assert!(
            vm.change(r#"{"do":"grow-disk","index":0,"size":"8M"}"#)
                .is_err()
        );
        drop(worker);
        vm.change(r#"{"do":"grow-disk","index":0,"size":"8M"}"#)
            .unwrap();
        let bytes = std::fs::read(&root).unwrap();
        assert_eq!(bytes.len(), 8 << 20);
        assert!(
            bytes[..4 << 20].iter().all(|b| *b == 7),
            "what was there is"
        );
        assert_eq!(read(vm.0.path()).unwrap().disks[0].size, Some(8 << 20));
    }

    #[test]
    fn drives_come_and_go_with_their_place_in_the_start_order() {
        let vm = Vm::new();
        vm.change(r#"{"do":"new-disk","size":"32G"}"#).unwrap();
        vm.change(r#"{"do":"new-disk","size":"1G"}"#).unwrap();
        let now = read(vm.0.path()).unwrap();
        assert_eq!(now.disks[2].path, Path::new("disks/data.raw"));
        assert_eq!(now.disks[2].size, Some(32 << 30));
        assert!(now.disks[2].allocated.unwrap() < 1 << 20, "it is sparse");
        assert_eq!(now.disks[3].path, Path::new("disks/data-2.raw"));

        vm.change(r#"{"do":"detach-disk","index":1}"#).unwrap();
        vm.change(r#"{"do":"detach-cdrom","index":0}"#).unwrap();
        let toml = vm.toml();
        assert!(
            toml.contains(r#"order = [ "disks/root.raw"]"#)
                || toml.contains(r#"order = ["disks/root.raw"]"#),
            "{toml}"
        );
        assert!(
            !toml.contains("cd.iso") && !toml.contains("two.raw"),
            "{toml}"
        );
        assert!(
            vm.0.path().join("disks/two.raw").exists(),
            "the image stays"
        );
    }

    #[test]
    fn an_image_is_attached_once_and_by_its_place_in_the_bundle() {
        let vm = Vm::with(&TOML.replace("[[cdrom]]\npath = \"cd.iso\"\n", ""));
        let within = |name: &str| vm.0.path().join(name).display().to_string();
        let attach = |kind: &str, path: &str| {
            vm.change(&format!(r#"{{"do":"attach-{kind}","path":"{path}"}}"#))
        };
        attach("cdrom", &within("cd.iso")).unwrap();
        assert_eq!(
            read(vm.0.path()).unwrap().cdroms[0].path,
            Path::new("cd.iso")
        );
        assert!(
            attach("disk", &within("cd.iso"))
                .unwrap_err()
                .contains("already")
        );

        let outside = tempfile::NamedTempFile::new().unwrap();
        let path = outside.path().display().to_string();
        attach("disk", &path).unwrap();
        assert_eq!(read(vm.0.path()).unwrap().disks[2].path, outside.path());

        let mut based = tempfile::NamedTempFile::new().unwrap();
        let mut head = [0u8; 104];
        head[..8].copy_from_slice(b"QFI\xfb\0\0\0\x03");
        head[15] = 104;
        based.write_all(&head).unwrap();
        let why = attach("disk", &based.path().display().to_string()).unwrap_err();
        assert!(why.contains("another file"), "{why}");
    }

    #[test]
    fn a_list_written_on_one_line_is_the_same_list() {
        let at = TOML.find("[[disk]]").unwrap();
        let end = TOML.find("[[network]]").unwrap();
        let mut toml = TOML.to_string();
        toml.replace_range(at..end, "");
        let toml = toml.replace(
            "config_version = 1",
            "config_version = 1\ncdrom = []\ndisk = [{ path = \"disks/root.raw\" }, { path = \"disks/two.raw\" }]",
        );
        let vm = Vm::with(&toml);
        vm.change(r#"{"do":"detach-disk","index":1}"#).unwrap();
        let iso = vm.0.path().join("cd.iso").display().to_string();
        vm.change(&format!(r#"{{"do":"attach-cdrom","path":"{iso}"}}"#))
            .unwrap();
        let now = read(vm.0.path()).unwrap();
        assert_eq!((now.disks.len(), now.cdroms.len()), (1, 1), "{}", vm.toml());
        assert_eq!(now.cpus, 4);
    }
}
