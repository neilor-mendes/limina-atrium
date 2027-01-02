// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva
// The rules, and growing and making disk images, are carried over from limina.

//! A VM's settings and drives: reading them, and saving what was changed in one go.
//!
//! limina's command has no verb for this, so what it holds its own Settings window to is held to
//! here (`crates/limina/src/vmlib/{rules,runtime,start_order,disk_image}.rs` and
//! `center/settings.rs` at b0f2aa44): nothing changes under a running VM, a suspended session
//! keeps what it was saved with, and a disk only ever grows.
//!
//! One thing is not done here: agreeing to a file outside the VM's bundle. limina asks about that
//! before the next start, and starting is where an administrator answers: see `Control::agree`.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, TableLike, value};

use crate::control::Refusal;
use crate::keys::hash;
use crate::mac::Mac;

/// The `config_version` these rules are for.
const VERSION: i64 = 1;

/// limina finds its firmware by itself only for a VM with a window. One without gets a copy in its
/// bundle, under this name, so that it is known to be Atrium's.
const FIRMWARE: &str = "atrium-efi.fd";

/// Where a VM's virtual TPM is kept. limina makes a new one at a start without it.
const TPM: &str = "tpm.state";

#[derive(Deserialize)]
pub struct Definition {
    config_version: i64,
    identity: Identity,
    hardware: Hardware,
    #[serde(default, rename = "disk")]
    disks: Vec<Disk>,
    #[serde(default, rename = "cdrom")]
    cdroms: Vec<Cdrom>,
    #[serde(default, rename = "share")]
    shares: Vec<ShareEntry>,
    #[serde(default, rename = "network")]
    networks: Vec<Network>,
    /// The network of a VM whose network is turned off, kept for when it is turned on again.
    network_off: Option<Network>,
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
    resolution: Option<String>,
    notch: Option<String>,
    #[serde(rename = "edge-resistance")]
    edge_resistance: Option<f64>,
    #[serde(default)]
    metal_transport: bool,
    gpu: Option<String>,
}

impl Display {
    fn window(&self) -> bool {
        self.window.unwrap_or(true)
    }
}

#[derive(Default, Deserialize)]
struct Boot {
    firmware: Option<PathBuf>,
    /// The drives by their paths, in the order the VM tries them.
    #[serde(default)]
    order: Vec<PathBuf>,
}

impl Boot {
    fn is_ours(&self) -> bool {
        self.firmware.as_deref() == Some(Path::new(FIRMWARE))
    }
}

#[derive(Deserialize)]
struct Identity {
    name: Option<String>,
    #[serde(default)]
    uuid: String,
    colour: Option<String>,
}

#[derive(Deserialize)]
struct Hardware {
    cpus: u8,
    memory: String,
    #[serde(default)]
    serial_console: Serial,
    cpu_reclaim: Option<String>,
    reclaim: Option<String>,
    ipa_granule: Option<String>,
    machine: Option<String>,
    #[serde(default)]
    tpm: bool,
    #[serde(default)]
    nested_virt: bool,
    snd: Option<bool>,
    snd_short_steps: Option<bool>,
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
struct ShareEntry {
    name: Option<String>,
    path: PathBuf,
    #[serde(default)]
    ro: bool,
}

/// A folder of the Mac the guest has too, at `/media/<name>` where limina's agent runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Share {
    pub name: String,
    pub path: PathBuf,
    pub read_only: bool,
}

#[derive(Debug, Serialize)]
pub struct ShareView {
    #[serde(flatten)]
    share: Share,
    problem: Option<&'static str>,
}

impl ShareEntry {
    /// With the name limina gives one that has none, and the characters it puts for others.
    fn share(&self) -> Share {
        let last = || Some(self.path.file_name()?.to_string_lossy().into_owned());
        let name = self.name.clone().or_else(last).unwrap_or_default();
        Share {
            name: name.replace(|c| !in_share_name(c), "-"),
            path: self.path.clone(),
            read_only: self.ro,
        }
    }
}

fn in_share_name(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == '_'
}

/// Why limina would not start a VM that has this folder.
fn share_problem(path: &Path) -> Option<&'static str> {
    match std::fs::symlink_metadata(path) {
        Err(_) => Some("it is not there"),
        Ok(m) if m.is_symlink() => Some("it is a link to another place"),
        Ok(m) if !m.is_dir() => Some("it is not a folder"),
        Ok(_) => None,
    }
}

/// The longest name limina has room for.
const SHARE_NAME: usize = 29;

/// More than anyone has use for. Each is a device of the VM.
const MAX_SHARES: usize = 8;

#[derive(Deserialize)]
struct Network {
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    ssh_port: u16,
    /// As `8080:80`.
    #[serde(default, rename = "forward")]
    forwards: Vec<String>,
    uplink: Option<String>,
    #[serde(default)]
    mac: String,
}

impl Network {
    fn net(&self) -> Net {
        match self.mode.as_deref() {
            Some("bridged") => Net::Bridged {
                uplink: self.uplink.clone(),
            },
            _ => Net::Nat,
        }
    }
}

/// A TCP port of the Mac, for itself only, that leads to one of the guest's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Forward {
    pub host: u16,
    pub guest: u16,
}

impl std::fmt::Display for Forward {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}:{}", self.host, self.guest)
    }
}

impl Forward {
    fn from(text: &str) -> Option<Self> {
        let (host, guest) = text.split_once(':')?;
        Some(Self {
            host: host.parse().ok()?,
            guest: guest.parse().ok()?,
        })
    }
}

/// More than anyone has use for.
const MAX_FORWARDS: usize = 50;

/// The most networks limina gives a VM.
const MAX_NETWORKS: usize = 8;

/// How much of a VM can be changed as it is now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Open {
    All,
    /// It is suspended: only what its guest does not see.
    Outside,
    /// It is running.
    Nothing,
}

// What limina takes for a setting that is one of a few, its default first.
const CPU_RECLAIM: [&str; 4] = ["disabled", "light", "moderate", "aggressive"];
const RECLAIM: [&str; 4] = ["moderate", "disabled", "light", "aggressive"];
const PAGES: [&str; 2] = ["4k", "16k"];
const MACHINES: [&str; 2] = ["acpi", "device-tree"];
const NOTCH: [&str; 2] = ["avoid", "extend"];
const COLOURS: [&str; 11] = [
    "blue", "orange", "green", "purple", "pink", "teal", "indigo", "yellow", "brown", "mint",
    "cyan",
];
/// How long the pointer is held at a full-screen guest's top edge, in seconds.
const EDGE_HOLD: [(&str, f64); 4] = [
    ("standard", 0.3),
    ("off", 0.0),
    ("light", 0.15),
    ("firm", 0.6),
];

#[derive(Debug, Serialize)]
pub struct Settings {
    /// Names the definition this was read from. A change names it back, so one made to something
    /// else than what was shown is refused.
    pub revision: String,
    pub open: Open,
    pub name: Option<String>,
    /// What it is called without a name.
    pub folder: String,
    /// Where it is on the Mac.
    pub location: PathBuf,
    /// `None` is for limina to choose.
    pub colour: Option<String>,
    pub cpus: u8,
    pub cpu_reclaim: String,
    pub memory: String,
    pub reclaim: String,
    pub ipa_granule: String,
    pub serial_console: SerialConsole,
    /// Whether starting it opens a window on the Mac.
    pub window: bool,
    /// Whether it has a screen though it has no window.
    pub screen: bool,
    /// `host`, `dynamic` or `1920x1080`.
    pub resolution: String,
    pub notch: String,
    pub edge_hold: &'static str,
    pub metal_transport: bool,
    /// Whether its GPU could use that.
    pub metal_possible: bool,
    pub network: Net,
    /// The networks after that one. They are off when it is.
    pub more_networks: Vec<Net>,
    /// 0 is any free port. Used with NAT, and kept without.
    pub ssh_port: u16,
    pub forwards: Vec<Forward>,
    pub tpm: bool,
    /// Whether there is a TPM to reset yet.
    pub tpm_state: bool,
    pub machine: String,
    pub nested_virt: bool,
    pub snd: bool,
    pub snd_short_steps: bool,
    pub disks: Vec<DiskView>,
    pub cdroms: Vec<CdromView>,
    pub shares: Vec<ShareView>,
    /// Every drive, in the order the VM tries them at start.
    pub order: Vec<Place>,
    pub mac: Mac,
}

/// How a VM reaches the network.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "lowercase")]
pub enum Net {
    None,
    Nat,
    /// On the network of this interface of the Mac. limina does not start one that names none.
    Bridged {
        uplink: Option<String>,
    },
}

/// A network after the first.
#[derive(Debug, Deserialize)]
pub struct MoreNet {
    /// Its place among those the VM has; none for a new one.
    pub index: Option<usize>,
    #[serde(flatten)]
    pub net: Net,
}

/// A drive, by its place among its kind in `vm.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Place {
    Disk { index: usize },
    Cdrom { index: usize },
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

/// The settings given; the others stay. All of it is made, or what was not is said.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Change {
    pub name: Option<String>,
    /// Empty leaves it to limina.
    pub colour: Option<String>,
    pub cpus: Option<u8>,
    pub cpu_reclaim: Option<String>,
    pub memory: Option<String>,
    pub reclaim: Option<String>,
    pub ipa_granule: Option<String>,
    pub serial_console: Option<SerialConsole>,
    pub window: Option<bool>,
    pub screen: Option<bool>,
    pub resolution: Option<String>,
    pub notch: Option<String>,
    pub edge_hold: Option<String>,
    pub metal_transport: Option<bool>,
    pub network: Option<Net>,
    /// Every network after the first that is to be there.
    pub more_networks: Option<Vec<MoreNet>>,
    pub ssh_port: Option<u16>,
    pub tpm: Option<bool>,
    /// Have the next start make a new TPM. What is sealed to the one there is lost.
    pub reset_tpm: bool,
    pub machine: Option<String>,
    pub nested_virt: Option<bool>,
    pub snd_short_steps: Option<bool>,
    /// Every drive the VM is to have, in the order it tries them at start. One that is left out
    /// is detached, and its image stays where it is.
    pub drives: Option<Vec<Drive>>,
    /// Every folder of the Mac the VM is to have.
    pub shares: Option<Vec<Share>>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Drive {
    /// One it has, grown to `size` if that is given.
    Disk {
        index: usize,
        size: Option<String>,
    },
    /// A blank disk, made in the bundle.
    NewDisk {
        size: String,
    },
    AttachDisk {
        path: PathBuf,
    },
    Cdrom {
        index: usize,
    },
    AttachCdrom {
        path: PathBuf,
    },
}

impl Change {
    /// Whether the guest of a suspended session would not notice.
    fn is_outside(&self) -> bool {
        matches!(
            self,
            Change {
                name: _,
                colour: _,
                cpu_reclaim: _,
                reclaim: _,
                ssh_port: _,
                cpus: None,
                memory: None,
                ipa_granule: None,
                serial_console: None,
                window: None,
                screen: None,
                resolution: None,
                notch: None,
                edge_hold: None,
                metal_transport: None,
                network: None,
                more_networks: None,
                tpm: None,
                reset_tpm: false,
                machine: None,
                nested_virt: None,
                snd_short_steps: None,
                drives: None,
                shares: None,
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
    let (network, ssh_port) = (def.network(), def.ssh_port());
    let forwards = def.forwards();
    let more_networks = def.more_networks().iter().map(Network::net).collect();
    let shares = def.shares.iter().map(ShareEntry::share);
    let shares = shares.map(|share| ShareView {
        problem: share_problem(&share.path),
        share,
    });
    let shares = shares.collect();
    let order = def.order();
    let (hardware, display) = (def.hardware, def.display);
    let or = |value: Option<String>, choices: &[&str]| value.unwrap_or_else(|| choices[0].into());
    Ok(Settings {
        revision: hash(&text),
        open,
        name: def.identity.name.filter(|n| !n.is_empty()),
        folder: folder.to_string_lossy().into_owned(),
        location: bundle.to_path_buf(),
        colour: def.identity.colour,
        cpus: hardware.cpus,
        cpu_reclaim: or(hardware.cpu_reclaim, &CPU_RECLAIM),
        reclaim: or(hardware.reclaim, &RECLAIM),
        ipa_granule: or(hardware.ipa_granule, &PAGES),
        serial_console: hardware.serial_console.now(),
        window: display.window(),
        screen: display.offscreen,
        resolution: display.resolution.unwrap_or_else(|| "host".into()),
        notch: or(display.notch, &NOTCH),
        edge_hold: edge_hold(display.edge_resistance),
        metal_transport: display.metal_transport,
        metal_possible: display.gpu.as_deref() != Some("software-2d"),
        memory: hardware.memory,
        network,
        more_networks,
        ssh_port,
        forwards,
        tpm: hardware.tpm,
        tpm_state: bundle.join(TPM).exists(),
        machine: or(hardware.machine, &MACHINES),
        nested_virt: hardware.nested_virt,
        snd: hardware.snd.unwrap_or(true),
        snd_short_steps: hardware.snd_short_steps.unwrap_or(true),
        disks,
        cdroms: cdroms.collect(),
        shares,
        order,
        mac: Mac::now(bundle),
    })
}

/// The name of a hold in `vm.toml`, as limina reads it: one of 10 and more is in an older unit.
fn edge_hold(value: Option<f64>) -> &'static str {
    let Some(value) = value else {
        return EDGE_HOLD[0].0;
    };
    if value.is_nan() || value <= 0.0 {
        return "off";
    }
    if value >= 10.0 {
        return match value as u32 {
            50 => "light",
            200 => "firm",
            _ => "standard",
        };
    }
    let holds = EDGE_HOLD.iter().filter(|(_, s)| *s > 0.0);
    let off = |s: f64| (s - value).abs();
    holds
        .min_by(|a, b| off(a.1).total_cmp(&off(b.1)))
        .map_or("standard", |(name, _)| name)
}

impl Definition {
    fn network(&self) -> Net {
        match self.networks.first() {
            Some(n) if self.network_off.is_none() => n.net(),
            _ => Net::None,
        }
    }

    /// Those after the first, which is not in the list while the network is off.
    fn more_networks(&self) -> &[Network] {
        let first = usize::from(self.network_off.is_none());
        self.networks.get(first..).unwrap_or_default()
    }

    pub fn ssh_port(&self) -> u16 {
        let kept = self.network_off.as_ref().or(self.networks.first());
        kept.map_or(0, |n| n.ssh_port)
    }

    /// The ports of the Mac that lead to the guest's, beside the SSH port.
    pub fn forwards(&self) -> Vec<Forward> {
        let kept = self.network_off.as_ref().or(self.networks.first());
        let all = kept.iter().flat_map(|n| &n.forwards);
        all.filter_map(|f| Forward::from(f)).collect()
    }

    /// Whether it has the file as a CD-ROM.
    pub fn reads(&self, bundle: &Path, file: &Path) -> bool {
        let mut cdroms = self.cdroms.iter();
        cdroms.any(|c| {
            bundle
                .join(&c.path)
                .canonicalize()
                .is_ok_and(|at| at == file)
        })
    }

    /// Every drive in the order limina has the VM try them: those `[boot] order` names, then the
    /// others, the disks before the CD-ROMs.
    fn order(&self) -> Vec<Place> {
        let disks = self.disks.iter().enumerate();
        let cdroms = self.cdroms.iter().enumerate();
        let mut left: Vec<(Place, &Path)> = disks
            .map(|(index, d)| (Place::Disk { index }, d.path.as_path()))
            .chain(cdroms.map(|(index, c)| (Place::Cdrom { index }, c.path.as_path())))
            .collect();
        let mut order = Vec::with_capacity(left.len());
        for named in &self.boot.order {
            if let Some(at) = left.iter().position(|(_, path)| path == named) {
                order.push(left.remove(at).0);
            }
        }
        order.extend(left.iter().map(|(place, _)| *place));
        order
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
            "The settings were changed somewhere else meanwhile. Revert to see them as they are \
             now, and change them again."
                .into(),
        ));
    }
    let mut doc: DocumentMut = text.parse().context("vm.toml does not parse")?;
    set(&mut doc, &def, &change)?;
    let plan = match &change.drives {
        Some(drives) => set_drives(&mut doc, bundle, &def, drives)?,
        None => Plan::default(),
    };
    if change.window == Some(false) && def.display.window() && def.boot.firmware.is_none() {
        copy_firmware(bundle, firmware)?;
    }
    let text = doc.to_string();
    parse(&text)?;

    // What cannot be undone comes first, and nothing is written unless all of it went through.
    let mut grown = Vec::new();
    for (path, size) in &plan.grow {
        if let Err(e) = grow(path, *size) {
            return Err(e.context(grew(&grown)).into());
        }
        grown.push(path.display().to_string());
    }
    let mut made = Vec::new();
    let saved = plan
        .make
        .iter()
        .try_for_each(|(path, size)| {
            create_blank(path, *size)?;
            made.push(path);
            Ok(())
        })
        .and_then(|()| write(bundle, &text));
    if let Err(e) = saved {
        for blank in made {
            let _ = std::fs::remove_file(blank);
        }
        return Err(e.context(grew(&grown)).into());
    }
    if change.reset_tpm {
        match std::fs::remove_file(bundle.join(TPM)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                let why = "The settings were saved, but the TPM could not be reset";
                return Err(anyhow::Error::new(e).context(why).into());
            }
            _ => {}
        }
    }
    Ok(())
}

/// What a save that failed had done by then.
fn grew(disks: &[String]) -> String {
    if disks.is_empty() {
        return "Nothing was changed".into();
    }
    format!(
        "No setting was saved, but these disks were grown, which cannot be undone: {}",
        disks.join(", ")
    )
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

/// The SSH port a VM is pinned to, if it is.
pub fn pinned_port(bundle: &Path) -> Option<u16> {
    let (_, def) = definition(bundle).ok()?;
    Some(def.ssh_port()).filter(|port| *port != 0)
}

pub fn definition(bundle: &Path) -> Result<(String, Definition)> {
    let text = std::fs::read_to_string(bundle.join("vm.toml")).context("reading vm.toml")?;
    let def = parse(&text)?;
    Ok((text, def))
}

pub fn parse(text: &str) -> Result<Definition> {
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

pub fn section<'a>(doc: &'a mut DocumentMut, key: &str) -> Result<&'a mut dyn TableLike> {
    doc.get_mut(key)
        .and_then(Item::as_table_like_mut)
        .with_context(|| format!("vm.toml has no [{key}]"))
}

/// The entries of `key` as `[[key]]` sections, however they are written now.
pub fn entries<'a>(doc: &'a mut DocumentMut, key: &str) -> Result<&'a mut ArrayOfTables> {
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

fn set(doc: &mut DocumentMut, def: &Definition, change: &Change) -> Result<()> {
    if let Some(name) = &change.name {
        let name = name.trim();
        ensure!(
            name.chars().count() <= 100 && !name.chars().any(char::is_control),
            "A name is one line of up to 100 characters."
        );
        put_or_remove(section(doc, "identity")?, "name", name);
    }
    if let Some(colour) = &change.colour {
        ensure!(
            colour.is_empty() || COLOURS.contains(&colour.as_str()),
            "{colour:?} is not one of limina's colours."
        );
        put_or_remove(section(doc, "identity")?, "colour", colour);
    }
    if let Some(cpus) = change.cpus {
        ensure!(cpus > 0, "A VM needs at least one virtual CPU.");
        put(section(doc, "hardware")?, "cpus", value(i64::from(cpus)));
    }
    if let Some(memory) = &change.memory {
        memory_mib(memory)?;
        put(section(doc, "hardware")?, "memory", value(memory.trim()));
    }
    let serial = change.serial_console;
    if let Some(serial) = serial.filter(|s| *s != def.hardware.serial_console.now()) {
        let name = match serial {
            SerialConsole::Off => "off",
            SerialConsole::Both => "both",
            SerialConsole::Only => "only",
        };
        put(section(doc, "hardware")?, "serial_console", value(name));
    }
    for (key, want, now, choices) in [
        (
            "hardware.cpu_reclaim",
            &change.cpu_reclaim,
            &def.hardware.cpu_reclaim,
            &CPU_RECLAIM[..],
        ),
        (
            "hardware.reclaim",
            &change.reclaim,
            &def.hardware.reclaim,
            &RECLAIM,
        ),
        (
            "hardware.ipa_granule",
            &change.ipa_granule,
            &def.hardware.ipa_granule,
            &PAGES,
        ),
        (
            "hardware.machine",
            &change.machine,
            &def.hardware.machine,
            &MACHINES,
        ),
        ("display.notch", &change.notch, &def.display.notch, &NOTCH),
    ] {
        let Some(want) = want else { continue };
        ensure!(
            choices.contains(&want.as_str()),
            "{want:?} is not one of {}.",
            choices.join(", ")
        );
        if want != now.as_deref().unwrap_or(choices[0]) {
            put_at(doc, key, value(want))?;
        }
    }
    if let Some(size) = &change.resolution {
        let fixed = size
            .split_once('x')
            .and_then(|(w, h)| Some(w.parse::<u32>().ok()?.min(h.parse::<u32>().ok()?)));
        ensure!(
            size == "host" || size == "dynamic" || fixed.is_some_and(|least| least >= 64),
            "{size:?} is not a resolution. Use one such as \"1920x1080\"."
        );
        if size != def.display.resolution.as_deref().unwrap_or("host") {
            put_at(doc, "display.resolution", value(size))?;
        }
    }
    if let Some(hold) = &change.edge_hold {
        let (name, seconds) = EDGE_HOLD
            .iter()
            .find(|(name, _)| name == hold)
            .with_context(|| format!("{hold:?} is not one of limina's holds."))?;
        if *name != edge_hold(def.display.edge_resistance) {
            put_at(doc, "display.edge-resistance", value(*seconds))?;
        }
    }
    ensure!(
        change.nested_virt != Some(true) || def.hardware.nested_virt || crate::mac::nested(),
        "A guest can run VMs of its own only on a Mac with an M3 or later."
    );
    for (key, want, now) in [
        ("hardware.tpm", change.tpm, def.hardware.tpm),
        (
            "hardware.nested_virt",
            change.nested_virt,
            def.hardware.nested_virt,
        ),
        (
            "hardware.snd_short_steps",
            change.snd_short_steps,
            def.hardware.snd_short_steps.unwrap_or(true),
        ),
        (
            "display.metal_transport",
            change.metal_transport,
            def.display.metal_transport,
        ),
        ("display.offscreen", change.screen, def.display.offscreen),
    ] {
        if let Some(want) = want.filter(|w| *w != now) {
            put_at(doc, key, value(want))?;
        }
    }
    if let Some(window) = change.window.filter(|w| *w != def.display.window()) {
        set_window(doc, def, window)?;
    }
    let now = def.network();
    let net = change.network.as_ref().unwrap_or(&now);
    if *net != now {
        set_network(doc, def, net)?;
    }
    if let Some(port) = change.ssh_port {
        ensure!(
            *net == Net::Nat,
            "Only a VM with a NAT network has an SSH port on the Mac."
        );
        ensure!(
            port == 0 || port >= 1024,
            "The SSH port is from 1024 to 65535, or 0 for any that is free."
        );
        let net = entries(doc, "network")?.get_mut(0).context("no network")?;
        put(net, "ssh_port", value(i64::from(port)));
    }
    if let Some(more) = &change.more_networks {
        set_more_networks(doc, def, *net != Net::None, more)?;
    }
    if let Some(shares) = &change.shares {
        set_shares(doc, def, shares)?;
    }
    Ok(())
}

fn set_shares(doc: &mut DocumentMut, def: &Definition, shares: &[Share]) -> Result<()> {
    let had: Vec<Share> = def.shares.iter().map(ShareEntry::share).collect();
    if had == shares {
        return Ok(());
    }
    ensure!(
        shares.len() <= MAX_SHARES,
        "A VM can have up to {MAX_SHARES} shared folders."
    );
    for (i, share) in shares.iter().enumerate() {
        let Share { name, path, .. } = share;
        ensure!(
            (1..=SHARE_NAME).contains(&name.len()) && name.chars().all(in_share_name),
            "A shared folder's name is up to {SHARE_NAME} letters, digits, - and _."
        );
        ensure!(
            shares[..i].iter().all(|other| other.name != *name),
            "Two shared folders are named {name}."
        );
        // One it has may be on a disk that is not connected now.
        if !had.iter().any(|h| h.path == *path) {
            ensure!(
                path.is_absolute(),
                "Type the folder's whole path, starting with /."
            );
            if let Some(why) = share_problem(path) {
                bail!("{} cannot be shared: {why}.", path.display());
            }
        }
    }
    if shares.is_empty() {
        doc.remove("share");
        return Ok(());
    }
    let list = entries(doc, "share")?;
    list.clear();
    for share in shares {
        let mut entry = Table::new();
        entry.insert("name", value(&share.name));
        entry.insert("path", value(text_of(&share.path)?));
        if share.read_only {
            entry.insert("ro", value(true));
        }
        list.push(entry);
    }
    Ok(())
}

/// Have these ports of the Mac lead to the guest's, and no others. A running VM has them once
/// `apply` is through, and one that is not with its next start.
pub fn set_forwards(
    bundle: &Path,
    forwards: &[Forward],
    apply: impl FnOnce() -> Result<(), Refusal>,
) -> Result<(), Refusal> {
    let (text, def) = definition(bundle)?;
    let refuse = |why: String| Err(Refusal::Conflict(why));
    if def.network() != Net::Nat {
        return refuse("Only a VM with a NAT network has ports forwarded to it.".into());
    }
    if forwards.len() > MAX_FORWARDS {
        return refuse(format!(
            "A VM can have up to {MAX_FORWARDS} forwarded ports."
        ));
    }
    for (i, f) in forwards.iter().enumerate() {
        if f.host < 1024 || f.guest == 0 {
            return refuse(
                "A port on the Mac is from 1024 to 65535, and one in the guest from 1.".into(),
            );
        }
        if f.host == def.ssh_port() {
            return refuse(format!("Port {} is the VM's SSH port.", f.host));
        }
        if forwards[..i].iter().any(|other| other.host == f.host) {
            return refuse(format!("Port {} of the Mac is there twice.", f.host));
        }
    }
    let mut doc: DocumentMut = text.parse().context("vm.toml does not parse")?;
    let net = entries(&mut doc, "network")?
        .get_mut(0)
        .context("no network")?;
    if forwards.is_empty() {
        net.remove("forward");
    } else {
        let all: toml_edit::Array = forwards.iter().map(Forward::to_string).collect();
        put(net, "forward", value(all));
    }
    let text = doc.to_string();
    parse(&text)?;
    // Held until it is written, so that a start has either all of it or nothing.
    let stopped = hold_stopped(bundle)?;
    if stopped.is_none() {
        apply()?;
    }
    write(bundle, &text)?;
    Ok(())
}

/// Make the networks after the first what `more` says. `first` is whether that is in the list now.
fn set_more_networks(
    doc: &mut DocumentMut,
    def: &Definition,
    first: bool,
    more: &[MoreNet],
) -> Result<()> {
    ensure!(
        more.len() < MAX_NETWORKS,
        "A VM can have up to {MAX_NETWORKS} networks."
    );
    let had = def.more_networks();
    let same = |(n, m): (usize, &MoreNet)| m.index == Some(n) && had[n].net() == m.net;
    if more.len() == had.len() && more.iter().enumerate().all(same) {
        return Ok(());
    }
    ensure!(first, "Turn the VM's network on to have more than one.");
    let mut macs: Vec<String> = (def.networks.iter().chain(&def.network_off))
        .map(|n| n.mac.to_lowercase())
        .collect();
    let list = entries(doc, "network")?;
    let mut before: Vec<Option<Table>> = list.iter().cloned().map(Some).collect();
    let mut after = vec![before[0].take().context("no network")?];
    for m in more {
        let mut entry = match m.index {
            Some(n) => before
                .get_mut(n + 1)
                .and_then(Option::take)
                .context("That network is not there.")?,
            None => {
                let mac = (1..)
                    .map(|n| mac_for(&format!("{}/{n}", def.identity.uuid)))
                    .find(|mac| !macs.contains(mac))
                    .context("no address left")?;
                let mut entry = Table::new();
                entry.insert("mac", value(&mac));
                macs.push(mac);
                entry
            }
        };
        if m.index.is_none_or(|n| had[n].net() != m.net) {
            put_net(&mut entry, &m.net)?;
        }
        after.push(entry);
    }
    // Where each stood in the file would otherwise decide which is first.
    after.iter_mut().for_each(|t| t.set_position(None));
    *list = after.into_iter().collect();
    Ok(())
}

/// Write how a network is reached into its entry.
fn put_net(entry: &mut dyn TableLike, net: &Net) -> Result<()> {
    match net {
        Net::None => bail!("A network is NAT or bridged."),
        Net::Nat => {
            put(entry, "mode", value("nat"));
            entry.remove("uplink");
        }
        Net::Bridged { uplink } => {
            let uplink = uplink.as_deref().unwrap_or_default();
            ensure!(
                !uplink.is_empty() && uplink.chars().all(|c| c.is_ascii_alphanumeric()),
                "Choose the Mac's interface the VM is to be bridged onto."
            );
            put(entry, "mode", value("bridged"));
            put(entry, "uplink", value(uplink));
        }
    }
    Ok(())
}

/// Turn the network off, on, or to another kind. One that is off keeps its entry, with its MAC and
/// SSH port, under `[network_off]`.
fn set_network(doc: &mut DocumentMut, def: &Definition, net: &Net) -> Result<()> {
    if *net == Net::None {
        let list = entries(doc, "network")?;
        let mut entry = list.get(0).context("no network")?.clone();
        list.remove(0);
        if list.is_empty() {
            doc.remove("network");
        }
        entry.set_position(None);
        doc.insert("network_off", Item::Table(entry));
        return Ok(());
    }
    if def.network_off.is_some() || def.networks.is_empty() {
        let kept = doc.remove("network_off").and_then(|n| n.into_table().ok());
        let mut entry = kept.unwrap_or_else(|| {
            let mut entry = Table::new();
            entry.insert("mac", value(mac_for(&def.identity.uuid)));
            entry.insert("ssh_port", value(0));
            entry
        });
        entry.set_position(None);
        let list = entries(doc, "network")?;
        let mut others: Vec<Table> = list.iter().cloned().collect();
        // Where each stood in the file would otherwise decide which is first.
        others.iter_mut().for_each(|t| t.set_position(None));
        *list = std::iter::once(entry).chain(others).collect();
    }
    let entry = entries(doc, "network")?.get_mut(0).context("no network")?;
    put_net(entry, net)
}

/// The MAC limina gives a VM: made from its id, so it is the same each time.
pub fn mac_for(uuid: &str) -> String {
    let hash = uuid.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    });
    let mut mac = [0; 6];
    mac.copy_from_slice(&hash.to_be_bytes()[2..]);
    mac[0] = mac[0] & 0xfe | 0x02;
    mac.map(|b| format!("{b:02x}")).join(":")
}

/// What is to be done to disk images for a change to the drives.
#[derive(Default)]
struct Plan {
    grow: Vec<(PathBuf, u64)>,
    make: Vec<(PathBuf, u64)>,
}

/// Write the drives the VM is to have, and their order, into `doc`.
fn set_drives(
    doc: &mut DocumentMut,
    bundle: &Path,
    def: &Definition,
    drives: &[Drive],
) -> Result<Plan> {
    let mut plan = Plan::default();
    let (mut disks, mut cdroms) = (Vec::new(), Vec::new());
    for drive in drives {
        let (kept, index, path) = match drive {
            Drive::Disk { index, .. } => {
                (&mut disks, *index, def.disks.get(*index).map(|d| &d.path))
            }
            Drive::Cdrom { index } => {
                (&mut cdroms, *index, def.cdroms.get(*index).map(|c| &c.path))
            }
            _ => continue,
        };
        ensure!(
            path.is_some() && !kept.contains(&index),
            "There is no such drive, or it is there twice."
        );
        kept.push(index);
    }
    ensure!(
        def.disks.is_empty() || disks.contains(&0),
        "The first disk is the one the VM starts from, so it cannot be detached."
    );
    // By path, as `vm.toml` names them.
    let kept_disks = disks.iter().map(|i| def.disks[*i].path.clone());
    let mut attached: Vec<PathBuf> = kept_disks
        .chain(cdroms.iter().map(|i| def.cdroms[*i].path.clone()))
        .collect();
    let (mut new_disks, mut new_cdroms, mut order) = (Vec::new(), Vec::new(), Vec::new());
    for drive in drives {
        let path = match drive {
            Drive::Cdrom { index } => def.cdroms[*index].path.clone(),
            Drive::Disk { index, size } => {
                let disk = &def.disks[*index];
                if let Some(size) = size {
                    if let Some(why) = view(bundle, disk).fixed {
                        anyhow::bail!("{} cannot be grown: {why}.", disk.path.display());
                    }
                    plan.grow.push((bundle.join(&disk.path), whole_mib(size)?));
                }
                disk.path.clone()
            }
            Drive::NewDisk { size } => {
                let size = whole_mib(size)?;
                let path = blank_path(bundle, def, &attached);
                plan.make.push((bundle.join(&path), size));
                new_disks.push(path.clone());
                attached.push(path.clone());
                path
            }
            Drive::AttachDisk { path } => {
                let path = image(bundle, &attached, path)?;
                new_disks.push(path.clone());
                attached.push(path.clone());
                path
            }
            Drive::AttachCdrom { path } => {
                let path = image(bundle, &attached, path)?;
                new_cdroms.push(path.clone());
                attached.push(path.clone());
                path
            }
        };
        order.push(path);
    }
    let mut usual = Vec::new();
    disks.sort_unstable();
    cdroms.sort_unstable();
    usual.extend(disks.iter().map(|i| def.disks[*i].path.clone()));
    usual.extend(new_disks.iter().cloned());
    usual.extend(cdroms.iter().map(|i| def.cdroms[*i].path.clone()));
    usual.extend(new_cdroms.iter().cloned());

    for (kind, had, kept, new) in [
        ("disk", def.disks.len(), &disks, &new_disks),
        ("cdrom", def.cdroms.len(), &cdroms, &new_cdroms),
    ] {
        if had == kept.len() && new.is_empty() {
            continue;
        }
        let list = entries(doc, kind)?;
        for gone in (0..had).rev().filter(|i| !kept.contains(i)) {
            list.remove(gone);
        }
        for path in new {
            let mut entry = Table::new();
            entry.insert("path", value(text_of(path)?));
            if kind == "disk" {
                entry.insert("ro", value(false));
            }
            list.push(entry);
        }
        if list.is_empty() {
            doc.remove(kind);
        }
    }
    if order == usual {
        if !def.boot.order.is_empty() {
            section(doc, "boot")?.remove("order");
        }
    } else if order != def.boot.order {
        let paths: Vec<&str> = order.iter().map(|p| text_of(p)).collect::<Result<_>>()?;
        put_at(doc, "boot.order", value(toml_edit::Array::from_iter(paths)))?;
    }
    Ok(plan)
}

pub fn text_of(path: &Path) -> Result<&str> {
    path.to_str()
        .context("vm.toml cannot name a path that is not UTF-8")
}

/// Set `section.key`, where there may be no such section yet.
fn put_at(doc: &mut DocumentMut, at: &str, new: Item) -> Result<()> {
    let (table, key) = at.split_once('.').expect("a section and a key");
    doc.entry(table).or_insert(Item::Table(Table::new()));
    put(section(doc, table)?, key, new);
    Ok(())
}

fn put_or_remove(table: &mut dyn TableLike, key: &str, text: &str) {
    if text.is_empty() {
        table.remove(key);
    } else {
        put(table, key, value(text));
    }
}

/// Set `key`, keeping the comment beside it.
pub fn put(table: &mut dyn TableLike, key: &str, mut new: Item) {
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
pub struct Qcow2 {
    size: u64,
    /// It is based on another file, or keeps its data in one.
    pub needs_another: bool,
}

impl Qcow2 {
    pub fn of(path: &Path) -> Option<Self> {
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
fn image(bundle: &Path, attached: &[PathBuf], path: &Path) -> Result<PathBuf> {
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
fn blank_path(bundle: &Path, def: &Definition, attached: &[PathBuf]) -> PathBuf {
    (1..)
        .map(|n| match n {
            1 => PathBuf::from("disks/data.raw"),
            n => PathBuf::from(format!("disks/data-{n}.raw")),
        })
        .find(|p| {
            let at = bundle.join(p);
            !at.exists()
                && !attached.contains(p)
                && !def.disks.iter().any(|d| bundle.join(&d.path) == at)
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

/// The least memory a VM is given here, in MiB. With a few MiB not even the firmware runs.
const LEAST_MEMORY: u64 = 256;

/// As limina reads it: a bare number is MiB. So a "4" that was meant as gigabytes is refused, for
/// being too little.
fn memory_mib(text: &str) -> Result<u64> {
    let bad = || format!("{:?} is not a size. Use \"8G\" or \"512M\".", text.trim());
    let (number, unit) = number_and_unit(text).with_context(bad)?;
    let mib = match unit.as_str() {
        "g" => number.checked_mul(1024),
        "m" | "" => Some(number),
        _ => None,
    };
    let mib = mib.filter(|m| *m <= 1 << 30).with_context(bad)?;
    ensure!(
        mib >= LEAST_MEMORY,
        "{mib} MB of memory is too little for a VM to start. Use {LEAST_MEMORY}M or more, and a G \
         for gigabytes, as in \"4G\"."
    );
    Ok(mib)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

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
                other => other.to_string(),
            })
        }
    }

    #[test]
    fn a_save_changes_what_was_asked_and_nothing_else_in_the_file() {
        let vm = Vm::new();
        vm.change(r#"{"name":" New ","cpus":2,"memory":"4 GB","ssh_port":2230}"#)
            .unwrap();
        let want = TOML
            .replace("\"Box\"", "\"New\"")
            .replace("cpus = 4", "cpus = 2")
            .replace("\"8G\"", "\"4 GB\"")
            .replace("ssh_port = 0", "ssh_port = 2230");
        assert_eq!(vm.toml(), want);
        vm.change(r#"{"name":""}"#).unwrap();
        assert_eq!(read(vm.0.path()).unwrap().name, None);
    }

    #[test]
    fn the_serial_console_is_set_by_name_whatever_wrote_it() {
        let vm = Vm::with(&TOML.replace("future", "serial_console = true\nfuture"));
        assert_eq!(
            read(vm.0.path()).unwrap().serial_console,
            SerialConsole::Only
        );
        vm.change(r#"{"serial_console":"only"}"#).unwrap();
        assert!(
            vm.toml().contains("serial_console = true"),
            "nothing changed"
        );
        vm.change(r#"{"serial_console":"both"}"#).unwrap();
        assert!(vm.toml().contains("serial_console = \"both\""));
    }

    #[test]
    fn a_vm_without_a_window_has_its_firmware_and_one_with_has_it_gone() {
        let vm = Vm::new();
        assert!(read(vm.0.path()).unwrap().window, "limina's default");
        vm.change(r#"{"window":true}"#).unwrap();
        assert_eq!(vm.toml(), TOML, "nothing changed");

        vm.change(r#"{"window":false}"#).unwrap();
        assert!(!read(vm.0.path()).unwrap().window);
        assert!(vm.toml().contains("firmware = \"atrium-efi.fd\""));
        let copy = vm.0.path().join(FIRMWARE);
        assert_eq!(std::fs::metadata(&copy).unwrap().len(), 1 << 20);
        // limina was updated since.
        let newer = vm.0.path().join("newer.fd");
        std::fs::write(&newer, "newer").unwrap();
        refresh_firmware(vm.0.path(), Some(&newer)).unwrap();
        assert_eq!(std::fs::read(&copy).unwrap(), b"newer");

        vm.change(r#"{"window":true}"#).unwrap();
        assert!(!vm.toml().contains("firmware"), "{}", vm.toml());
        refresh_firmware(vm.0.path(), None).unwrap();
    }

    #[test]
    fn a_vm_without_a_window_can_have_a_screen() {
        let vm = Vm::new();
        assert!(!read(vm.0.path()).unwrap().screen, "limina's default");
        vm.change(r#"{"screen":false}"#).unwrap();
        assert_eq!(vm.toml(), TOML, "nothing changed");
        vm.change(r#"{"window":false,"screen":true}"#).unwrap();
        let now = read(vm.0.path()).unwrap();
        assert!(now.screen && !now.window);
        assert!(vm.toml().contains("offscreen = true"));
        vm.change(r#"{"screen":false}"#).unwrap();
        assert!(!read(vm.0.path()).unwrap().screen);
    }

    #[test]
    fn a_firmware_someone_chose_stays() {
        let vm = Vm::with(&TOML.replace("[boot]", "[boot]\nfirmware = \"mine.fd\""));
        for window in [false, true] {
            vm.change(&format!(r#"{{"window":{window}}}"#)).unwrap();
            assert!(vm.toml().contains("firmware = \"mine.fd\""));
        }
        assert!(!vm.0.path().join(FIRMWARE).exists());
    }

    #[test]
    fn values_limina_would_not_take_are_refused() {
        let vm = Vm::new();
        for bad in [
            r#"{"cpus":0}"#,
            r#"{"memory":"lots"}"#,
            r#"{"memory":"0"}"#,
            r#"{"memory":"4"}"#,
            r#"{"memory":"128M"}"#,
            r#"{"memory":"99999999999999999999G"}"#,
            r#"{"ssh_port":80}"#,
            r#"{"name":"a\nb"}"#,
            r#"{"colour":"red"}"#,
            r#"{"reclaim":"some"}"#,
            r#"{"resolution":"1920"}"#,
            r#"{"resolution":"20x20"}"#,
            r#"{"edge_hold":"hard"}"#,
            r#"{"network":{"mode":"bridged","uplink":null}}"#,
            r#"{"network":{"mode":"bridged","uplink":"en0 x"}}"#,
            r#"{"drives":[{"kind":"disk","index":0},{"kind":"new-disk","size":"32"}]}"#,
            r#"{"drives":[{"kind":"disk","index":0},{"kind":"new-disk","size":"99999999T"}]}"#,
            r#"{"drives":[{"kind":"disk","index":0,"size":"3M"}]}"#,
            r#"{"drives":[{"kind":"disk","index":0,"size":"4M"}]}"#,
            r#"{"drives":[{"kind":"disk","index":0},{"kind":"disk","index":9,"size":"9M"}]}"#,
            r#"{"drives":[{"kind":"disk","index":1}]}"#,
            r#"{"drives":[{"kind":"disk","index":0},{"kind":"disk","index":0}]}"#,
            r#"{"drives":[{"kind":"disk","index":0},{"kind":"attach-disk","path":"disks/x.raw"}]}"#,
            r#"{"drives":[{"kind":"disk","index":0},{"kind":"attach-cdrom","path":"/nowhere.iso"}]}"#,
            r#"{"drives":[{"kind":"disk","index":0},{"kind":"attach-cdrom","path":"/dev/null"}]}"#,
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
        vm.change(r#"{"cpus":2}"#).unwrap();
        let again = Change {
            cpus: Some(3),
            ..Change::default()
        };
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
            r#"{"cpus":2}"#,
            r#"{"network":{"mode":"none"}}"#,
            r#"{"reset_tpm":true}"#,
            r#"{"serial_console":"both"}"#,
            r#"{"window":false}"#,
            r#"{"screen":true}"#,
            r#"{"drives":[{"kind":"disk","index":0,"size":"1G"}]}"#,
            r#"{"drives":[{"kind":"disk","index":0},{"kind":"disk","index":1}]}"#,
        ] {
            assert!(vm.change(kept).unwrap_err().starts_with("conflict"));
        }
        vm.change(r#"{"name":"Two","ssh_port":2230,"colour":"mint","reclaim":"light"}"#)
            .unwrap();

        let lock = File::create(run.join("lock")).unwrap();
        lock.lock().unwrap();
        assert_eq!(read(vm.0.path()).unwrap().open, Open::Nothing);
        let renamed = vm.change(r#"{"name":"Three"}"#);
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
            vm.change(r#"{"drives":[{"kind":"disk","index":0,"size":"8M"}]}"#)
                .is_err()
        );
        drop(worker);
        vm.change(r#"{"drives":[{"kind":"disk","index":0,"size":"8M"}]}"#)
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
        vm.change(r#"{"drives":[{"kind":"disk","index":0},{"kind":"disk","index":1},{"kind":"cdrom","index":0},{"kind":"new-disk","size":"32G"},{"kind":"new-disk","size":"1G"}]}"#).unwrap();
        assert_eq!(
            read(vm.0.path()).unwrap().order[2],
            Place::Cdrom { index: 0 },
            "as listed, not as vm.toml has them"
        );
        let now = read(vm.0.path()).unwrap();
        assert_eq!(now.disks[2].path, Path::new("disks/data.raw"));
        assert_eq!(now.disks[2].size, Some(32 << 30));
        assert!(now.disks[2].allocated.unwrap() < 1 << 20, "it is sparse");
        assert_eq!(now.disks[3].path, Path::new("disks/data-2.raw"));

        vm.change(r#"{"drives":[{"kind":"disk","index":2},{"kind":"disk","index":0}]}"#)
            .unwrap();
        let toml = vm.toml();
        assert!(
            toml.contains(r#"order = ["disks/data.raw", "disks/root.raw"]"#),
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
        vm.change(r#"{"drives":[{"kind":"disk","index":0},{"kind":"disk","index":1}]}"#)
            .unwrap();
        assert!(
            !vm.toml().contains("order"),
            "the usual order is not written"
        );
    }

    #[test]
    fn a_save_that_fails_leaves_no_disk_and_says_which_grew() {
        let vm = Vm::new();
        let worker = File::open(vm.0.path().join("disks/two.raw")).unwrap();
        worker.lock().unwrap();
        let why = vm
            .change(r#"{"cpus":2,"drives":[{"kind":"new-disk","size":"1G"},{"kind":"disk","index":0,"size":"8M"},{"kind":"disk","index":1,"size":"8M"}]}"#)
            .unwrap_err();
        assert!(
            why.contains("were grown") && why.contains("root.raw"),
            "{why}"
        );
        assert_eq!(vm.toml(), TOML);
        assert!(!vm.0.path().join("disks/data.raw").exists());
        let why = vm
            .change(
                r#"{"drives":[{"kind":"disk","index":0},{"kind":"disk","index":1,"size":"9M"}]}"#,
            )
            .unwrap_err();
        assert!(why.starts_with("Nothing was changed"), "{why}");
    }

    #[test]
    fn every_setting_reads_as_limina_has_it_and_back_as_it_was_set() {
        let vm = Vm::new();
        let shown = |vm: &Vm| {
            let mut now = serde_json::to_value(read(vm.0.path()).unwrap()).unwrap();
            for other in ["revision", "location", "disks", "cdroms", "order", "mac"] {
                now.as_object_mut().unwrap().remove(other);
            }
            now
        };
        let mut want = serde_json::json!({
            "open": "all", "name": "Box", "folder": vm.0.path().file_stem().unwrap().to_str(),
            "colour": null, "cpus": 4, "cpu_reclaim": "disabled", "memory": "8G",
            "reclaim": "moderate", "ipa_granule": "4k", "serial_console": "off", "window": true,
            "screen": false, "resolution": "host", "notch": "avoid", "edge_hold": "standard",
            "metal_transport": false, "metal_possible": true, "network": {"mode": "nat"}, "more_networks": [],
            "ssh_port": 0, "forwards": [], "tpm": false, "tpm_state": false, "machine": "acpi",
            "nested_virt": false, "snd": true, "snd_short_steps": true, "shares": [],
        });
        assert_eq!(shown(&vm), want);
        let same = r#"{"cpu_reclaim":"disabled","reclaim":"moderate","ipa_granule":"4k","resolution":"host","notch":"avoid","edge_hold":"standard","metal_transport":false,"network":{"mode":"nat"},"tpm":false,"machine":"acpi","nested_virt":false,"snd_short_steps":true}"#;
        vm.change(same).unwrap();
        assert_eq!(vm.toml(), TOML, "a default is not written");

        let set = serde_json::json!({
            "colour": "teal", "cpu_reclaim": "light", "reclaim": "aggressive",
            "ipa_granule": "16k", "resolution": "1920x1080", "notch": "extend",
            "edge_hold": "firm", "metal_transport": true, "tpm": true, "machine": "device-tree",
            "snd_short_steps": false,
        });
        vm.change(&set.to_string()).unwrap();
        want.as_object_mut()
            .unwrap()
            .extend(set.as_object().unwrap().clone());
        assert_eq!(shown(&vm), want);
        assert!(vm.toml().contains("edge-resistance = 0.6"));
        vm.change(r#"{"colour":""}"#).unwrap();
        assert!(!vm.toml().contains("colour"));
    }

    #[test]
    fn an_older_edge_hold_reads_as_limina_reads_it() {
        for (value, name) in [
            (0.0, "off"),
            (-1.0, "off"),
            (0.1, "light"),
            (0.3, "standard"),
            (5.0, "firm"),
            (50.0, "light"),
            (100.0, "standard"),
            (200.0, "firm"),
        ] {
            assert_eq!(edge_hold(Some(value)), name, "{value}");
        }
    }

    #[test]
    fn a_network_turned_off_comes_back_as_it_was() {
        let vm = Vm::with(&TOML.replace("ssh_port = 0", "ssh_port = 2230 # mine\nlater = 1"));
        vm.change(r#"{"network":{"mode":"none"}}"#).unwrap();
        let toml = vm.toml();
        assert!(
            toml.contains("[network_off]") && !toml.contains("[[network]]"),
            "{toml}"
        );
        assert_eq!(read(vm.0.path()).unwrap().network, Net::None);
        assert!(vm.change(r#"{"ssh_port":2240}"#).is_err(), "nothing has it");

        vm.change(r#"{"network":{"mode":"bridged","uplink":"en0"}}"#)
            .unwrap();
        let toml = vm.toml();
        for kept in ["02:00:00:00:00:01", "ssh_port = 2230 # mine", "later = 1"] {
            assert!(toml.contains(kept), "{toml}");
        }
        assert!(!toml.contains("network_off"));
        vm.change(r#"{"network":{"mode":"nat"},"ssh_port":2240}"#)
            .unwrap();
        let now = read(vm.0.path()).unwrap();
        assert_eq!((now.network, now.ssh_port), (Net::Nat, 2240));
        assert!(!vm.toml().contains("uplink"));
    }

    #[test]
    fn a_vm_has_folders_of_the_mac() {
        let vm = Vm::new();
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        std::fs::create_dir(at("My files")).unwrap();
        std::fs::write(at("file"), "").unwrap();
        std::os::unix::fs::symlink(at("My files"), at("link")).unwrap();
        let share = |name: &str, path: &Path, ro: bool| serde_json::json!({"name": name, "path": path, "read_only": ro});
        let set = |shares: &[serde_json::Value]| {
            vm.change(&serde_json::json!({"shares": shares}).to_string())
        };
        let now = || read(vm.0.path()).unwrap().shares;
        set(&[]).unwrap();
        assert_eq!(vm.toml(), TOML, "nothing changed");

        let good = at("My files");
        set(&[share("files", &good, true), share("rw", &good, false)]).unwrap();
        assert!(now().iter().all(|s| s.problem.is_none()));
        assert_eq!(now().len(), 2);
        assert!(now()[0].share.read_only && !now()[1].share.read_only);
        let text = vm.toml();
        for (name, path) in [
            ("a b", &good),
            ("", &good),
            (&"x".repeat(30), &good),
            ("a", &at("none")),
            ("a", &at("file")),
            ("a", &at("link")),
            ("a", &PathBuf::from("disks")),
        ] {
            assert!(set(&[share(name, path, true)]).is_err(), "{name} {path:?}");
        }
        let twice = [share("a", &good, true), share("a", &good, false)];
        assert!(set(&twice).is_err());
        assert_eq!(vm.toml(), text);

        // One that is not there now can stay, and is said to be a problem.
        std::fs::rename(&good, at("away")).unwrap();
        set(&[share("files", &good, false)]).unwrap();
        assert!(now().len() == 1 && now()[0].problem.is_some());
        set(&[]).unwrap();
        assert!(now().is_empty() && !vm.toml().contains("share"));

        // One limina wrote without a name has the name limina gives it.
        let old = format!("{TOML}\n[[share]]\npath = \"/Users/me/My files\"\n");
        assert_eq!(
            read(Vm::with(&old).0.path()).unwrap().shares[0].share.name,
            "My-files"
        );
    }

    #[test]
    fn a_vm_has_several_networks() {
        let vm = Vm::new();
        let en0 = Net::Bridged {
            uplink: Some("en0".into()),
        };
        let more = || read(vm.0.path()).unwrap().more_networks;
        vm.change(r#"{"more_networks":[]}"#).unwrap();
        assert_eq!(vm.toml(), TOML, "nothing changed");
        vm.change(r#"{"more_networks":[{"mode":"bridged","uplink":"en0"},{"mode":"nat"}]}"#)
            .unwrap();
        assert_eq!(more(), [en0.clone(), Net::Nat]);
        let toml = vm.toml();
        let macs: HashSet<&str> = toml.lines().filter(|l| l.starts_with("mac")).collect();
        assert_eq!(macs.len(), 3, "each has its own: {toml}");
        assert!(toml.find("02:00:00").unwrap() < toml.find("en0").unwrap());

        // Off, they stay, and come back after the first.
        vm.change(r#"{"network":{"mode":"none"}}"#).unwrap();
        assert_eq!(more(), [en0.clone(), Net::Nat]);
        assert!(vm.change(r#"{"more_networks":[]}"#).is_err(), "it is off");
        vm.change(r#"{"network":{"mode":"nat"}}"#).unwrap();
        let now = read(vm.0.path()).unwrap();
        assert_eq!((now.network, more()), (Net::Nat, vec![en0, Net::Nat]));

        // One goes, another changes and keeps its address, and the one that comes has a new one.
        let kept = vm.toml();
        let second = kept
            .lines()
            .filter(|l| l.starts_with("mac"))
            .nth(2)
            .unwrap();
        vm.change(
            r#"{"more_networks":[{"index":1,"mode":"bridged","uplink":"en1"},{"mode":"nat"}]}"#,
        )
        .unwrap();
        let toml = vm.toml();
        let macs: Vec<&str> = toml.lines().filter(|l| l.starts_with("mac")).collect();
        assert_eq!(macs[1], second);
        assert_eq!(macs.iter().collect::<HashSet<_>>().len(), 3, "{toml}");

        let nat = r#"{"mode":"nat"}"#;
        let many = |n: usize| format!(r#"{{"more_networks":[{}]}}"#, vec![nat; n].join(","));
        for bad in [
            many(8).as_str(),
            r#"{"more_networks":[{"mode":"none"}]}"#,
            r#"{"more_networks":[{"mode":"bridged","uplink":null}]}"#,
            r#"{"more_networks":[{"index":5,"mode":"nat"}]}"#,
            r#"{"more_networks":[{"index":0,"mode":"nat"},{"index":0,"mode":"nat"}]}"#,
        ] {
            assert!(vm.change(bad).is_err(), "{bad}");
        }
        assert_eq!(vm.toml(), toml);
        vm.change(&many(7)).unwrap();
        vm.change(r#"{"more_networks":[]}"#).unwrap();
        assert!(more().is_empty());
    }

    #[test]
    fn a_vm_without_a_network_gets_one_with_liminas_mac() {
        let at = TOML.find("[[network]]").unwrap();
        let end = TOML.find("[boot]").unwrap();
        let mut toml = TOML.to_string();
        toml.replace_range(at..end, "");
        let vm = Vm::with(&toml);
        assert_eq!(read(vm.0.path()).unwrap().network, Net::None);
        vm.change(r#"{"network":{"mode":"nat"}}"#).unwrap();
        assert!(vm.toml().contains(&mac_for("u")), "{}", vm.toml());
        // As limina's own mac_for_uuid works it out.
        assert_eq!(mac_for("u"), "ea:4c:86:02:00:f0");
    }

    #[test]
    fn a_tpm_is_reset_by_a_save() {
        let vm = Vm::new();
        std::fs::write(vm.0.path().join(TPM), "sealed").unwrap();
        assert!(read(vm.0.path()).unwrap().tpm_state);
        assert!(vm.change(r#"{"cpus":0,"reset_tpm":true}"#).is_err());
        assert!(vm.0.path().join(TPM).exists(), "nothing was saved");
        vm.change(r#"{"reset_tpm":true}"#).unwrap();
        assert!(!vm.0.path().join(TPM).exists());
        vm.change(r#"{"reset_tpm":true}"#).unwrap();
    }

    #[test]
    fn an_image_is_attached_once_and_by_its_place_in_the_bundle() {
        let vm = Vm::with(&TOML.replace("[[cdrom]]\npath = \"cd.iso\"\n", ""));
        let within = |name: &str| vm.0.path().join(name).display().to_string();
        let attach = |kind: &str, path: &str| {
            let now = read(vm.0.path()).unwrap();
            let drive = |p: &Place| match p {
                Place::Disk { index } => format!(r#"{{"kind":"disk","index":{index}}}"#),
                Place::Cdrom { index } => format!(r#"{{"kind":"cdrom","index":{index}}}"#),
            };
            let had: Vec<String> = now.order.iter().map(drive).collect();
            vm.change(&format!(
                r#"{{"drives":[{},{{"kind":"attach-{kind}","path":"{path}"}}]}}"#,
                had.join(",")
            ))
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
        let iso = vm.0.path().join("cd.iso").display().to_string();
        vm.change(&format!(
            r#"{{"drives":[{{"kind":"disk","index":0}},{{"kind":"attach-cdrom","path":"{iso}"}}]}}"#
        ))
        .unwrap();
        let now = read(vm.0.path()).unwrap();
        assert_eq!((now.disks.len(), now.cdroms.len()), (1, 1), "{}", vm.toml());
        assert_eq!(now.cpus, 4);
    }
}
