// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! Making, starting, stopping and deleting VMs, through the `limina` command.
//!
//! limina checks a start, asks what it has to ask, and knows how to end a guest in order; Atrium
//! runs its command and reports what comes of it. A VM started here is not Atrium's child in any
//! way that matters: it goes on when Atrium ends, and one started elsewhere is stopped the same.

use std::collections::HashMap;
use std::fs::File;
use std::net::TcpListener;
use std::os::unix::fs::FileExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use objc2_foundation::{NSFileManager, NSString, NSURL};

use crate::alerts;
use crate::catalogue::{self, Image, Setup};
use crate::clone;
use crate::limina::{self, State, Vm};
use crate::mac::{self, Mac};
use crate::settings::{self, Change, Drive, Forward, SerialConsole, Settings};
use crate::snapshots::{self, Aside, Snapshot};
use crate::uploads::Iso;
use crate::usage::{self, Series, Span};

const INSTALLED: &str = "/Applications/Limina.app/Contents/MacOS/limina";

/// How long a start may take to be up, or to say why not.
const START_WAIT: Duration = Duration::from_secs(20);
/// How long limina may take to copy a new VM's disk.
const COPY_WAIT: Duration = Duration::from_secs(900);
/// How long a guest may take to shut down for a backup.
const SHUTDOWN_WAIT: Duration = Duration::from_millis(if cfg!(test) { 1500 } else { 300_000 });
/// How an image of the catalogue is had.
type Fetch = fn(&Image, &dyn Fn(String)) -> Result<PathBuf>;
/// How long to wait for a stop to be under way. The guest then takes as long as it takes.
const STOP_WAIT: Duration = Duration::from_millis(if cfg!(test) { 400 } else { 3000 });
/// How long the guest may take to try a new agent, and that one to connect.
const AGENT_WAIT: Duration = Duration::from_secs(60);
/// How long a guest has to grow a file system before it is left to go on by itself: less than one
/// Atrium waits for another.
const GROW_WAIT: Duration = Duration::from_secs(35);
/// How long a clone may take to be over before it is answered as under way.
const CLONE_WAIT: Duration = Duration::from_secs(5);
/// How much of what the command printed goes into an error.
const TAIL_LINES: usize = 12;

/// Why a VM was not made, started, stopped or deleted.
#[derive(Debug)]
pub enum Refusal {
    /// No VM has that id.
    Unknown,
    /// It is not in a state to be asked that, in words.
    Conflict(String),
    /// limina wants someone to agree first to what the VM reaches on the Mac.
    Agreement {
        /// What it asks, as limina lists it.
        asks: String,
        /// Says that exactly this was shown: see [`Control::agree`].
        token: String,
    },
    /// limina would not, or something went wrong.
    Failed(anyhow::Error),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::Unknown => f.write_str("there is no such VM"),
            Refusal::Conflict(why) => f.write_str(why),
            Refusal::Agreement { asks, .. } => write!(
                f,
                "{asks}\nAn administrator can agree to it here when starting it, or anyone at that Mac."
            ),
            Refusal::Failed(e) => write!(f, "{e:#}"),
        }
    }
}

impl From<anyhow::Error> for Refusal {
    fn from(e: anyhow::Error) -> Self {
        Refusal::Failed(e)
    }
}

pub struct Control {
    limina: PathBuf,
    library: Option<PathBuf>,
    /// The folder whose ISOs a new VM may have without limina asking on the Mac: whoever started
    /// Atrium named it for that.
    images: Option<PathBuf>,
    /// Where those go that are sent from a browser.
    uploads: PathBuf,
    trash: fn(&Path) -> Result<()>,
    /// The supervisors asked to stop, by VM. A second ordinary stop would reach the supervisor as
    /// a second SIGTERM, which it takes as "kill the guest now". Held while a request is carried
    /// out, so two at once are one after the other.
    asked: Mutex<HashMap<String, i32>>,
    /// Held while a definition is changed: it is read, compared and replaced.
    editing: Mutex<()>,
    /// The last clone of each VM since Atrium started.
    clones: Arc<Mutex<HashMap<String, Cloning>>>,
    /// The VMs being made in the background, by a name made up for each.
    making: Mutex<HashMap<String, Making>>,
    fetch: Fetch,
}

/// A clone to make.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Clone {
    name: String,
    /// Whether it has the same CD-ROMs.
    #[serde(default)]
    cdroms: bool,
}

/// How a clone is going: under way, until it has an id or an error.
#[derive(Debug, Clone, Serialize)]
pub struct Cloning {
    pub name: String,
    pub id: Option<String>,
    pub error: Option<String>,
}

impl Cloning {
    fn is_over(&self) -> bool {
        self.id.is_some() || self.error.is_some()
    }
}

/// A VM to make, with a blank disk.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct New {
    name: String,
    cpus: u8,
    memory: String,
    disk: String,
    window: bool,
    installer: Option<Installer>,
}

impl New {
    /// Whether making it may take long, and so is [`Control::make`]'s to do.
    pub fn is_long(&self) -> bool {
        matches!(self.installer, Some(Installer::Cloud(_)))
    }
}

/// The ISO a new VM starts from while its disk is blank.
#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Installer {
    /// One of the images folder's, by name.
    Image(String),
    /// Any other file on the Mac. limina asks before the VM starts with it.
    Path(PathBuf),
    /// None: the disk has a system on it from the start.
    Cloud(Setup),
}

/// A VM being made with a system that may have to be downloaded, or what came of it.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Making {
    name: String,
    /// What it is at.
    doing: String,
    /// The new VM's, once it is made.
    id: Option<String>,
    error: Option<String>,
}

impl Making {
    fn is_over(&self) -> bool {
        self.id.is_some() || self.error.is_some()
    }
}

/// What there is to make a VM with.
#[derive(Debug, Serialize)]
pub struct Means {
    images: Vec<String>,
    /// The same with what else is known of them.
    isos: Vec<Iso>,
    systems: &'static [Image],
    mac: Mac,
}

/// The `limina` to run: the one given, else the installed app's.
pub fn find_limina(given: Option<PathBuf>) -> Result<PathBuf> {
    let path = given.unwrap_or_else(|| INSTALLED.into());
    let path = std::path::absolute(path)?;
    anyhow::ensure!(
        path.is_file(),
        "there is no limina at {}: install Limina.app, or name the command with --limina",
        path.display()
    );
    Ok(path)
}

impl Control {
    /// `library` is where the VMs are; `None` is wherever limina keeps them.
    pub fn new(limina: PathBuf, library: Option<PathBuf>, images: Option<PathBuf>) -> Self {
        Self {
            limina,
            library,
            images,
            uploads: PathBuf::new(),
            trash,
            asked: Mutex::default(),
            editing: Mutex::default(),
            clones: Arc::default(),
            making: Mutex::default(),
            fetch: catalogue::fetch,
        }
    }

    fn asked(&self) -> MutexGuard<'_, HashMap<String, i32>> {
        self.asked.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn library(&self) -> PathBuf {
        self.library.clone().unwrap_or_else(limina::library_dir)
    }

    pub fn list(&self) -> Result<Vec<Vm>> {
        limina::list(&self.library())
    }

    pub fn means(&self) -> Result<Means> {
        let library = self.library();
        // It is made with the first VM.
        let there = library.ancestors().find(|p| p.is_dir());
        let isos = self.isos()?;
        Ok(Means {
            images: isos.iter().map(|i| i.name.clone()).collect(),
            isos,
            systems: catalogue::IMAGES,
            mac: Mac::now(there.unwrap_or(&library)),
        })
    }

    /// How much room the disk the VMs are on has.
    pub fn free_space(&self) -> Option<u64> {
        alerts::free_at(&self.library())
    }

    pub fn set_uploads(&mut self, folder: PathBuf) {
        self.uploads = folder;
    }

    pub fn uploads(&self) -> &Path {
        &self.uploads
    }

    /// The ISOs in the images folder itself, and those uploaded. A link is not one: it may lead out
    /// of it.
    pub fn isos(&self) -> Result<Vec<Iso>> {
        let mut all: Vec<Iso> = Vec::new();
        for (dir, uploaded) in [
            (self.images.as_deref(), false),
            (Some(&*self.uploads), true),
        ] {
            let Some(dir) = dir else { continue };
            let listing = match std::fs::read_dir(dir) {
                // It is made with the first.
                Err(e) if uploaded && e.kind() == std::io::ErrorKind::NotFound => continue,
                listing => listing
                    .with_context(|| format!("reading the images folder {}", dir.display()))?,
            };
            for entry in listing.flatten() {
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                let about = entry.metadata().ok().filter(|m| m.is_file());
                let Some(about) = about else { continue };
                let is_one = name.to_lowercase().ends_with(".iso") && !name.starts_with('.');
                // A name says which one is meant.
                if is_one && all.iter().all(|i| i.name != name) {
                    all.push(Iso {
                        path: entry.path(),
                        bytes: about.len(),
                        name,
                        uploaded,
                    });
                }
            }
        }
        all.sort_by_key(|i| i.name.to_lowercase());
        Ok(all)
    }

    /// Make a VM, stopped. Nothing is left of one that could not be made as asked.
    pub fn create(&self, new: New) -> Result<Vm, Refusal> {
        let _alone = self.editing.lock().unwrap_or_else(|p| p.into_inner());
        let name = new.name.trim();
        ensure_name(name)?;
        let path = self.library().join(format!("{name}.liminavm"));
        if path.exists() {
            return Err(Refusal::Conflict(format!(
                "There is already a VM in a folder named {name}."
            )));
        }
        let size = settings::whole_mib(&new.disk)?;
        if let Some(Installer::Cloud(_)) = new.installer {
            return Err(anyhow::anyhow!("This is made in the background.").into());
        }
        let mut command = Command::new(&self.limina);
        command
            .arg("create")
            .arg("--dir")
            .arg(self.library())
            .arg(format!("--blank={}M", size >> 20));
        // limina takes what its own command attaches as agreed to, so that is only for the folder
        // that was named for it.
        let other = match new.installer {
            None | Some(Installer::Cloud(_)) => None,
            Some(Installer::Path(path)) => Some(path),
            Some(Installer::Image(image)) => {
                let iso = self.isos()?.into_iter().find(|i| i.name == image);
                let iso = iso.with_context(|| {
                    format!("There is no image named {image} in the images folder.")
                })?;
                command.arg("--cdrom").arg(iso.path);
                None
            }
        };
        command.arg("--").arg(name);
        let output = tempfile::tempfile().context("a file for the command's output")?;
        run_until(command, output, START_WAIT, || false)?;
        // The blank disk, and then the installer.
        let drives = |disks: usize| {
            let disks = (0..disks).map(|index| Drive::Disk { index, size: None });
            other.map(|path| disks.chain([Drive::AttachCdrom { path }]).collect())
        };
        let made = self.finish(&path, new.cpus, new.memory, new.window, drives);
        if made.is_err() {
            let _ = std::fs::remove_dir_all(&path);
        }
        made?;
        Ok(limina::read(&path))
    }

    /// Begin to make a VM with one of the catalogue's systems, if what is asked can be. What is
    /// answered is for [`Control::make`], which takes long, and for [`Control::making`].
    pub fn begin_making(&self, new: &New) -> Result<String, Refusal> {
        let Some(Installer::Cloud(setup)) = &new.installer else {
            return Err(anyhow::anyhow!("There is no system to make it with.").into());
        };
        let name = new.name.trim();
        ensure_name(name)?;
        let image = setup.check()?;
        let size = settings::whole_mib(&new.disk)?;
        if size < image.least {
            let least = image.least >> 30;
            let why = format!("{} needs a disk of {least}G or more.", image.name);
            return Err(anyhow::anyhow!(why).into());
        }
        let mut all = held(&self.making);
        if self.library().join(format!("{name}.liminavm")).exists()
            || all.values().any(|m| !m.is_over() && m.name == name)
        {
            return Err(Refusal::Conflict(format!(
                "There is already a VM in a folder named {name}."
            )));
        }
        if all.len() >= 50 {
            all.retain(|_, m| !m.is_over());
        }
        let mut token = [0; 16];
        getrandom::fill(&mut token).map_err(|e| anyhow::anyhow!("{e}"))?;
        let token = format!("{:032x}", u128::from_be_bytes(token));
        let making = Making {
            name: name.into(),
            ..Making::default()
        };
        all.insert(token.clone(), making);
        Ok(token)
    }

    pub fn make(&self, token: &str, new: New) {
        let note = |with: &dyn Fn(&mut Making)| {
            if let Some(making) = held(&self.making).get_mut(token) {
                with(making);
            }
        };
        let made = self.make_with(new, &|doing| note(&|m| m.doing = doing.clone()));
        note(&|m| match &made {
            Ok(id) => m.id = Some(id.clone()),
            Err(e) => m.error = Some(e.to_string()),
        });
    }

    fn make_with(&self, new: New, say: &dyn Fn(String)) -> Result<String, Refusal> {
        let Some(Installer::Cloud(setup)) = &new.installer else {
            return Err(anyhow::anyhow!("There is no system to make it with.").into());
        };
        let disk = (self.fetch)(setup.check()?, say)?;
        say("Making the VM".into());
        let _alone = self.editing.lock().unwrap_or_else(|p| p.into_inner());
        let name = new.name.trim();
        let path = self.library().join(format!("{name}.liminavm"));
        // One made meanwhile is not this one's to remove.
        if path.exists() {
            return Err(Refusal::Conflict(format!(
                "There is already a VM in a folder named {name}."
            )));
        }
        let mut command = Command::new(&self.limina);
        command.arg("create").arg("--dir").arg(self.library());
        command.arg("--disk").arg(disk).args(["--", name]);
        let output = tempfile::tempfile().context("a file for the command's output")?;
        let made = (|| {
            // On another volume than the image it is a full copy.
            run_until(command, output, COPY_WAIT, || false)?;
            let disc = path.join("setup.iso");
            setup.write_disc(name, self.guest_tools().as_deref(), &disc)?;
            let grown = Drive::Disk {
                index: 0,
                size: Some(new.disk.clone()),
            };
            let drives = vec![grown, Drive::AttachCdrom { path: disc }];
            self.finish(&path, new.cpus, new.memory.clone(), false, |_| Some(drives))?;
            Ok(limina::read(&path).id.unwrap_or_default())
        })();
        if made.is_err() {
            let _ = std::fs::remove_dir_all(&path);
        }
        made
    }

    pub fn making(&self, token: &str) -> Result<Making, Refusal> {
        held(&self.making)
            .get(token)
            .cloned()
            .ok_or(Refusal::Unknown)
    }

    /// Give a VM just made the settings asked for, by the rules any change goes by.
    fn finish(
        &self,
        path: &Path,
        cpus: u8,
        memory: String,
        window: bool,
        drives: impl FnOnce(usize) -> Option<Vec<Drive>>,
    ) -> Result<(), Refusal> {
        let now = settings::read(path)?;
        let drives = drives(now.disks.len());
        let change = Change {
            cpus: Some(cpus),
            memory: Some(memory),
            // The installer on the serial line too, for a limina that gives it no screen.
            serial_console: (!window).then_some(SerialConsole::Only),
            window: Some(window),
            screen: Some(!window),
            drives,
            ..Change::default()
        };
        settings::change(path, &now.revision, change, self.firmware().as_deref())
    }

    /// Make another VM like this one, with a copy of its disks. It answers once that is over, or is
    /// taking long and goes on by itself: see [`Control::cloning`].
    pub fn clone_vm(&self, id: &str, asked: Clone) -> Result<Cloning, Refusal> {
        let name = asked.name.trim().to_string();
        let alone = self.editing.lock().unwrap_or_else(|p| p.into_inner());
        let to = self.place_for_new(&name)?;
        // Held until the copy is made, so the disks do not change under it.
        let (vm, stopped) = self.hold_to_copy(id)?;
        let agreed = self.agreed(&vm)?;
        let plan = clone::plan(&vm.path, asked.cdroms, agreed)?;
        self.make_from(plan, &vm, id.to_string(), name, to, (alone, Some(stopped)))
    }

    /// Make another VM out of a backup of this one in `folder`, which may run meanwhile. It answers
    /// as [`Control::clone_vm`] does, and [`Control::restoring`] says how it goes.
    pub fn new_from_backup(
        &self,
        id: &str,
        folder: &Path,
        backup: &str,
        name: &str,
    ) -> Result<Cloning, Refusal> {
        let name = name.trim().to_string();
        let alone = self.editing.lock().unwrap_or_else(|p| p.into_inner());
        let to = self.place_for_new(&name)?;
        let vm = self.find(id)?;
        let key = format!("{id}/{backup}");
        if held(&self.clones).get(&key).is_some_and(|c| !c.is_over()) {
            return Err(Refusal::Conflict(
                "A VM is being made from that backup already.".into(),
            ));
        }
        let agreed = self.agreed(&vm)?;
        let mut plan = clone::plan(&folder.join(backup).join("files"), true, agreed)?;
        plan.system = limina::system(&vm.path);
        self.make_from(plan, &vm, key, name, to, (alone, None))
    }

    /// How making a VM from a backup is going, or went.
    pub fn restoring(&self, id: &str, backup: &str) -> Result<Cloning, Refusal> {
        self.cloning(&format!("{id}/{backup}"))
    }

    /// Make what is planned of `vm`, known by `key` meanwhile. Nothing else is edited until it has
    /// begun, and the VM stays stopped until it is over if that is asked for.
    fn make_from(
        &self,
        plan: clone::Plan,
        vm: &Vm,
        key: String,
        name: String,
        to: PathBuf,
        (alone, stopped): (MutexGuard<'_, ()>, Option<File>),
    ) -> Result<Cloning, Refusal> {
        // With any port it could be given the original's, which then does not start.
        let ssh_port = match settings::pinned_port(&vm.path) {
            Some(pinned) => free_port(pinned, &self.list()?),
            None => 0,
        };
        // Not a name limina or Atrium takes for a VM's.
        let making = tempfile::Builder::new()
            .prefix(".clone-")
            .tempdir_in(self.library())
            .context("making the clone's folder")?;
        let empty = self.make_empty(making.path(), &name)?;
        let cloning = Cloning {
            name,
            id: None,
            error: None,
        };
        held(&self.clones).insert(key.clone(), cloning);
        drop(alone);

        let (clones, of) = (self.clones.clone(), key.clone());
        let copying = std::thread::spawn(move || {
            let made = plan.make(&empty, &to, ssh_port);
            // What is left of one that failed.
            drop(making);
            drop(stopped);
            if let Some(cloning) = held(&clones).get_mut(&of) {
                match made {
                    Ok(()) => cloning.id = Some(limina::read(&to).id.unwrap_or_default()),
                    Err(e) => cloning.error = Some(format!("{e:#}")),
                }
            }
        });
        let until = Instant::now() + CLONE_WAIT;
        while !copying.is_finished() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        let now = self.cloning(&key)?;
        match now.error {
            Some(why) => Err(Refusal::Failed(anyhow::Error::msg(why))),
            None => Ok(now),
        }
    }

    /// Where a new VM of that name goes.
    pub fn place_for_new(&self, name: &str) -> Result<PathBuf, Refusal> {
        ensure_name(name)?;
        let to = self.library().join(format!("{name}.liminavm"));
        match to.exists() {
            false => Ok(to),
            true => Err(Refusal::Conflict(format!(
                "There is already a VM in a folder named {name}."
            ))),
        }
    }

    /// A VM whose disks can be copied, and what keeps it stopped.
    pub fn hold_to_copy(&self, id: &str) -> Result<(Vm, File), Refusal> {
        let vm = self.find(id)?;
        self.ensure_not_cloned(&vm)?;
        let Some(stopped) = settings::hold_stopped(&vm.path)? else {
            return Err(Refusal::Conflict(format!(
                "{} is running. Stop it before cloning it.",
                vm.name
            )));
        };
        if limina::has_session(&vm.path) {
            return Err(Refusal::Conflict(format!(
                "{} is suspended, and its disks are as its session left them. Resume it and shut \
                 it down first.",
                vm.name
            )));
        }
        Ok((vm, stopped))
    }

    /// What was agreed that a VM reaches on this Mac.
    pub fn agreed(&self, vm: &Vm) -> Result<clone::Agreed, Refusal> {
        let approvals = match &self.library {
            Some(library) => library.join(".approvals.toml"),
            None => limina::approvals(),
        };
        let id = vm.id.as_deref().unwrap_or_default();
        clone::Agreed::for_vm(&approvals, id)?.ok_or_else(|| {
            Refusal::Conflict(format!(
                "Nobody agreed yet to what {} reaches on its Mac. Start it once first.",
                vm.name
            ))
        })
    }

    /// Have limina make a VM with no disks in `dir`, and answer where.
    pub fn make_empty(&self, dir: &Path, name: &str) -> Result<PathBuf> {
        let mut command = Command::new(&self.limina);
        command.arg("create").arg("--dir").arg(dir);
        command.args(["--no-window", "--", name]);
        let output = tempfile::tempfile().context("a file for the command's output")?;
        run_until(command, output, START_WAIT, || false)?;
        Ok(dir.join(format!("{name}.liminavm")))
    }

    /// The SSH port a VM from another Mac is to have: the one it is pinned to there, or the next that
    /// is free here.
    pub fn port_like(&self, port: u16) -> Result<u16> {
        Ok(match port {
            0 => 0,
            port => free_port(port - 1, &self.list()?),
        })
    }

    /// Put a VM made elsewhere on this volume in the library, and answer its id.
    pub fn adopt(&self, bundle: &Path, name: &str) -> Result<String, Refusal> {
        let _alone = self.editing.lock().unwrap_or_else(|p| p.into_inner());
        let to = self.place_for_new(name)?;
        std::fs::rename(bundle, &to).context("putting it in the library")?;
        Ok(limina::read(&to).id.unwrap_or_default())
    }

    /// How the last clone of a VM is going, or went.
    pub fn cloning(&self, id: &str) -> Result<Cloning, Refusal> {
        held(&self.clones).get(id).cloned().ok_or(Refusal::Unknown)
    }

    fn ensure_not_cloned(&self, vm: &Vm) -> Result<(), Refusal> {
        let clones = held(&self.clones);
        let last = vm.id.as_ref().and_then(|id| clones.get(id));
        match last {
            Some(c) if !c.is_over() => Err(Refusal::Conflict(format!(
                "{} is being cloned. Wait until that is over.",
                vm.name
            ))),
            _ => Ok(()),
        }
    }

    /// Move a stopped VM to the Trash, with the disks in its folder.
    pub fn delete(&self, id: &str) -> Result<(), Refusal> {
        // Neither a start nor a change of it is under way, then.
        let mut asked = self.asked();
        let _alone = self.editing.lock().unwrap_or_else(|p| p.into_inner());
        let vm = self.find(id)?;
        self.ensure_not_cloned(&vm)?;
        let Some(_stopped) = settings::hold_stopped(&vm.path)? else {
            return Err(Refusal::Conflict(format!(
                "{} is running. Stop it before deleting it.",
                vm.name
            )));
        };
        (self.trash)(&vm.path)?;
        asked.remove(id);
        Ok(())
    }

    pub fn snapshots(&self, id: &str) -> Result<Vec<Snapshot>, Refusal> {
        Ok(snapshots::list(&snapshots::folder(&self.find(id)?.path))?)
    }

    pub fn take_snapshot(&self, id: &str, name: &str) -> Result<Snapshot, Refusal> {
        // It names no file, so it can have a time in it.
        let name = name.trim();
        let good =
            !name.is_empty() && name.chars().count() <= 100 && !name.chars().any(char::is_control);
        if !good {
            let why = "A snapshot needs a name of one line, of up to 100 characters.";
            return Err(anyhow::anyhow!(why).into());
        }
        self.at_rest(id, "taking a snapshot of it", |vm| {
            snapshots::take(vm, name)
        })
    }

    /// Answers the snapshot of what the VM was until now.
    pub fn go_back(&self, id: &str, snapshot: &str) -> Result<Snapshot, Refusal> {
        let folder = snapshots::folder(&self.known(id, snapshot)?.path);
        self.go_back_from(id, &folder, snapshot)
    }

    /// The same for one in `folder`, which the caller knows to be there.
    pub fn go_back_from(&self, id: &str, folder: &Path, one: &str) -> Result<Snapshot, Refusal> {
        self.at_rest(id, "going back", |vm| snapshots::go_back(vm, folder, one))
    }

    /// Take a backup of a VM that is off.
    pub fn set_aside(&self, id: &str, into: &Path) -> Result<Aside, Refusal> {
        self.at_rest(id, "backing it up", |vm| snapshots::set_aside(vm, into))
    }

    /// Ask the guest to shut down, and wait until it has.
    pub fn shut_down(&self, id: &str) -> Result<(), Refusal> {
        let name = self.stop(id, false)?.name;
        let until = Instant::now() + SHUTDOWN_WAIT;
        while Instant::now() < until {
            let vm = self.find(id)?;
            if vm.pid.is_none() && settings::hold_stopped(&vm.path)?.is_some() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Err(Refusal::Conflict(format!(
            "{name} did not shut down when it was asked to, so it was left running and not backed up."
        )))
    }

    pub fn remove_snapshot(&self, id: &str, snapshot: &str) -> Result<(), Refusal> {
        let _alone = self.editing.lock().unwrap_or_else(|p| p.into_inner());
        let vm = self.known(id, snapshot)?;
        Ok(snapshots::remove(&snapshots::folder(&vm.path), snapshot)?)
    }

    /// The VM, if it has that snapshot: what is asked for is a name from a list, and not a path.
    fn known(&self, id: &str, snapshot: &str) -> Result<Vm, Refusal> {
        let vm = self.find(id)?;
        if snapshots::list(&snapshots::folder(&vm.path))?
            .iter()
            .any(|s| s.id == snapshot)
        {
            return Ok(vm);
        }
        Err(Refusal::Conflict(format!(
            "{} has no such snapshot any more.",
            vm.name
        )))
    }

    /// Do something with the files of a VM that is off, and stays so meanwhile.
    fn at_rest<T>(
        &self,
        id: &str,
        what: &str,
        does: impl FnOnce(&Path) -> Result<T>,
    ) -> Result<T, Refusal> {
        // Neither a start nor a change of it is under way, then.
        let _asked = self.asked();
        let _alone = self.editing.lock().unwrap_or_else(|p| p.into_inner());
        let vm = self.find(id)?;
        self.ensure_not_cloned(&vm)?;
        let Some(_stopped) = settings::hold_stopped(&vm.path)? else {
            let why = format!("{} is running. Stop it before {what}.", vm.name);
            return Err(Refusal::Conflict(why));
        };
        if limina::has_session(&vm.path) {
            return Err(Refusal::Conflict(format!(
                "{} is suspended, and its disks are as its session left them. Resume it and shut \
                 it down first.",
                vm.name
            )));
        }
        Ok(does(&vm.path)?)
    }

    pub fn find(&self, id: &str) -> Result<Vm, Refusal> {
        let mut found: Vec<Vm> = self.list()?;
        found.retain(|vm| vm.id.as_deref() == Some(id));
        match found.len() {
            0 => Err(Refusal::Unknown),
            1 => Ok(found.remove(0)),
            // A bundle copied in the Finder has the id of the one it was copied from.
            _ => Err(Refusal::Conflict(format!(
                "{} VMs have this id, so it does not say which: {}",
                found.len(),
                found
                    .iter()
                    .map(|vm| vm.path.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        }
    }

    pub fn settings(&self, id: &str) -> Result<Settings, Refusal> {
        Ok(settings::read(&self.find(id)?.path)?)
    }

    /// Save a change to a VM's definition and drives, and answer it as it is after.
    pub fn change(&self, id: &str, revision: &str, change: Change) -> Result<Settings, Refusal> {
        let _alone = self.editing.lock().unwrap_or_else(|p| p.into_inner());
        let vm = self.find(id)?;
        self.ensure_not_cloned(&vm)?;
        let path = vm.path;
        settings::change(&path, revision, change, self.firmware().as_deref())?;
        Ok(settings::read(&path)?)
    }

    /// Have these ports of the Mac lead to the guest's, at once if the VM is running.
    pub fn set_forwards(&self, id: &str, forwards: &[Forward]) -> Result<Settings, Refusal> {
        let _alone = self.editing.lock().unwrap_or_else(|p| p.into_inner());
        let vm = self.find(id)?;
        self.ensure_not_cloned(&vm)?;
        let mut asking = Command::new(&self.limina);
        asking.args(["forward", "--help"]);
        let knows = asking.output().context("asking limina what it can")?;
        if !knows.status.success() {
            return Err(Refusal::Conflict(
                "The Limina on that Mac is too old to forward ports. Install a newer one there."
                    .into(),
            ));
        }
        settings::set_forwards(&vm.path, forwards, || {
            let all: Vec<String> = forwards.iter().map(Forward::to_string).collect();
            let all = match all.is_empty() {
                true => "none".into(),
                false => all.join(","),
            };
            let mut command = Command::new(&self.limina);
            command.arg("forward").arg(&vm.path).arg("--set").arg(all);
            let output = tempfile::tempfile().context("a file for the command's output")?;
            run_until(command, output, START_WAIT, || false).map_err(|e| match format!("{e:#}") {
                why if why.contains("unknown request") => Refusal::Conflict(format!(
                    "{} was started by an older Limina. Shut it down to change its ports.",
                    vm.name
                )),
                why => {
                    let taken = |f: &&Forward| {
                        why.contains(&format!("forwarding port {} ", f.host))
                            && why.contains("in use")
                    };
                    Refusal::Conflict(match forwards.iter().find(taken) {
                        Some(f) => format!("Another program on that Mac has port {}.", f.host),
                        None => why,
                    })
                }
            })
        })?;
        Ok(settings::read(&vm.path)?)
    }

    /// The firmware limina gives a VM with a window: beside it in the app, or in its build folder.
    /// The folder with the agent and what installs it in a guest. An older limina has none.
    fn guest_tools(&self) -> Option<PathBuf> {
        let limina = self.limina.canonicalize().ok()?;
        let dir = limina.parent()?.join("../Resources/guest");
        dir.is_dir().then_some(dir)
    }

    fn firmware(&self) -> Option<PathBuf> {
        let limina = self.limina.canonicalize().ok()?;
        let dir = limina.parent()?;
        ["../Resources/efi.fd", "../firmware/efi.fd"]
            .map(|f| dir.join(f))
            .into_iter()
            .find(|f| f.is_file())
    }

    /// Start or resume the VM, and wait until it is up.
    pub fn start(&self, id: &str) -> Result<Vm, Refusal> {
        self.launch(&mut self.asked(), id, false)
    }

    /// Start a VM whose [`Refusal::Agreement`] someone agreed to. limina's own `--approve` agrees to
    /// whatever the VM reaches by then, so it is asked again first, and only the very same is.
    pub fn agree(&self, id: &str, token: &str) -> Result<Vm, Refusal> {
        let mut asked = self.asked();
        match self.launch(&mut asked, id, false) {
            Err(Refusal::Agreement { token: now, .. }) if now == token => {
                self.launch(&mut asked, id, true)
            }
            other => other,
        }
    }

    fn launch(
        &self,
        asked: &mut HashMap<String, i32>,
        id: &str,
        approve: bool,
    ) -> Result<Vm, Refusal> {
        let vm = self.find(id)?;
        if vm.pid.is_some() {
            return Err(Refusal::Conflict(format!("{} is already up", vm.name)));
        }
        self.ensure_not_cloned(&vm)?;
        asked.remove(id);
        settings::refresh_firmware(&vm.path, self.firmware().as_deref())?;
        let logs = vm.path.join("logs");
        std::fs::create_dir_all(&logs).context("creating the VM's logs folder")?;
        // Where limina's own control center has it, so there is one place to look.
        let log = File::options()
            .create(true)
            .read(true)
            .append(true)
            .open(logs.join("supervisor.log"))
            .context("opening the VM's log")?;
        let mut command = Command::new(&self.limina);
        command.arg("start").arg(&vm.path);
        if approve {
            command.arg("--approve");
        }
        let started = run_until(command, log, START_WAIT, || {
            limina::read(&vm.path).pid.is_some()
        });
        if let Err(e) = started {
            if let Some(asks) = asks(&e.to_string()) {
                let definition =
                    std::fs::read(vm.path.join("vm.toml")).context("reading vm.toml")?;
                let definition = String::from_utf8_lossy(&definition);
                let token = crate::keys::hash(&format!("{asks}\0{definition}"));
                return Err(Refusal::Agreement { asks, token });
            }
            let others = self.list().unwrap_or_default();
            return Err(Refusal::Failed(port_taken(&vm, &others, e)));
        }
        Ok(limina::read(&vm.path))
    }

    /// Write the guest's session to the disk and end it, for the next start to resume. Answers once
    /// that is under way: the guest may take a minute to go quiet, and may refuse to.
    pub fn suspend(&self, id: &str) -> Result<Vm, Refusal> {
        let asked = self.asked();
        let vm = self.find(id)?;
        let why = match vm.state {
            State::Running if asked.get(id) != vm.pid.as_ref() => None,
            State::Running | State::Stopping => Some("is shutting down"),
            State::Suspending => Some("is already being suspended"),
            State::Suspended | State::Parked => Some("is already suspended"),
            State::PausedDiskFull => Some("is paused: free some space on the Mac first"),
            State::Stopped => Some("is not running"),
        };
        if let Some(why) = why {
            return Err(Refusal::Conflict(format!("{} {why}", vm.name)));
        }
        let mut command = Command::new(&self.limina);
        command.arg("suspend").arg(&vm.path);
        let output = tempfile::tempfile().context("a file for the command's output")?;
        let path = vm.path.clone();
        run_until(command, output, STOP_WAIT, move || {
            limina::read(&path).state != State::Running
        })?;
        Ok(limina::read(&vm.path))
    }

    /// Have limina put its own agent in the place of the guest's.
    pub fn update_agent(&self, id: &str) -> Result<Vm, Refusal> {
        let vm = self.find(id)?;
        let agent = vm.guest.as_ref().and_then(|g| g.agent.as_ref());
        let why = match agent.map(|a| a.standing.as_str()) {
            Some("other") => None,
            Some("current") => Some("'s agent is up to date already"),
            Some("old") => Some("'s agent is too old to be updated from here: install a new one"),
            Some(_) => Some("'s agent cannot be updated: the Limina on that Mac has none to give"),
            None => Some(" has no agent that is connected"),
        };
        if let Some(why) = why {
            return Err(Refusal::Conflict(format!("{}{why}.", vm.name)));
        }
        let mut command = Command::new(&self.limina);
        command.arg("agent").arg(&vm.path).arg("--update");
        let output = tempfile::tempfile().context("a file for the command's output")?;
        run_until(command, output, AGENT_WAIT, || false)
            .map_err(|e| Refusal::Conflict(format!("{e:#}").replace("update-agent: ", "")))?;
        Ok(limina::read(&vm.path))
    }

    /// Have the guest give the file system mounted there the space its disk was grown by.
    pub fn grow_in_guest(&self, id: &str, mount: &str) -> Result<Vm, Refusal> {
        let vm = self.find(id)?;
        let conflict = |why: &str| Refusal::Conflict(format!("{}: {why}", vm.name));
        growable(vm.guest.as_ref(), mount).map_err(|why| conflict(&why))?;
        let mut command = Command::new(&self.limina);
        command.arg("agent").arg(&vm.path).args(["--grow", mount]);
        let output = tempfile::tempfile().context("a file for the command's output")?;
        run_until(command, output, GROW_WAIT, || false).map_err(|e| {
            let said = format!("{e:#}");
            conflict(&said.replace(&format!("grow-disk {mount}: "), ""))
        })?;
        let now = limina::read(&vm.path);
        // The guest tells of its new size before it says that it is done.
        match growable(now.guest.as_ref(), mount) {
            Ok(()) => Err(conflict("the guest has not said yet that it is done")),
            Err(_) => Ok(now),
        }
    }

    /// What installs the agent in a guest over SSH, to be run in a terminal on this Mac: ssh and
    /// sudo may ask for passwords, which are not Atrium's to see.
    pub fn agent_command(&self, id: &str) -> Result<String, Refusal> {
        let vm = self.find(id)?;
        let quoted = |path: &Path| {
            let text = path.to_string_lossy();
            let fine = |c: char| c.is_ascii_alphanumeric() || "/._-".contains(c);
            match text.chars().all(fine) {
                true => text.into_owned(),
                false => format!("'{}'", text.replace('\'', r"'\''")),
            }
        };
        let (limina, path) = (quoted(&self.limina), quoted(&vm.path));
        Ok(format!("{limina} agent {path} --install USER"))
    }

    /// How much the volume the VMs are on holds, and how much of it is free.
    pub fn room(&self) -> (Option<u64>, Option<u64>) {
        let library = self.library();
        (mac::volume_size(&library), mac::free_space(&library))
    }

    /// What one VM used, or all of them together.
    pub fn usage(&self, id: Option<&str>, span: Span) -> Result<Series, Refusal> {
        let vms = match id {
            Some(id) => vec![self.find(id)?],
            None => self.list()?,
        };
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let now = now.map_or(0, |d| d.as_secs() as i64);
        Ok(usage::series(
            vms.iter().map(|vm| vm.path.as_path()),
            span,
            now,
        ))
    }

    /// Ask the guest to power off; with `force`, end it now.
    pub fn stop(&self, id: &str, force: bool) -> Result<Vm, Refusal> {
        let mut asked = self.asked();
        let vm = self.find(id)?;
        let Some(pid) = vm.pid else {
            return Err(Refusal::Conflict(format!("{} is not running", vm.name)));
        };
        if vm.state == State::Parked {
            return Err(Refusal::Conflict(format!(
                "{} is already suspended, with its window open on the Mac",
                vm.name
            )));
        }
        if !force && vm.state == State::Suspending {
            return Err(Refusal::Conflict(format!("{} is being suspended", vm.name)));
        }
        if !force && (vm.state == State::Stopping || asked.get(id) == Some(&pid)) {
            return Err(Refusal::Conflict(format!(
                "{} is already shutting down",
                vm.name
            )));
        }
        let mut command = Command::new(&self.limina);
        command.arg("stop").arg(&vm.path);
        if force {
            command.arg("--force");
        }
        // From here the supervisor may have the signal, whatever else happens.
        asked.insert(id.to_string(), pid);
        let output = tempfile::tempfile().context("a file for the command's output")?;
        let path = vm.path.clone();
        run_until(command, output, STOP_WAIT, move || {
            let now = limina::read(&path);
            now.pid != Some(pid) || (!force && now.state == State::Stopping)
        })?;
        Ok(limina::read(&vm.path))
    }
}

fn held<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// A port past `from` that no VM is pinned to or has now, and that nothing else on the Mac listens
/// on. 0, which is any, if there is none.
fn free_port(from: u16, vms: &[Vm]) -> u16 {
    let taken: Vec<u16> = vms
        .iter()
        .flat_map(|vm| {
            let forwards = settings::definition(&vm.path).map(|(_, def)| def.forwards());
            let forwards = forwards.unwrap_or_default().into_iter().map(|f| f.host);
            let ssh = [vm.ssh_port, settings::pinned_port(&vm.path)];
            ssh.into_iter().flatten().chain(forwards)
        })
        .collect();
    (from..=u16::MAX)
        .skip(1)
        .filter(|port| !taken.contains(port))
        .find(|port| TcpListener::bind(("127.0.0.1", *port)).is_ok())
        .unwrap_or(0)
}

/// Why a VM did not start, and which other has its SSH port if that is why.
fn asks(said: &str) -> Option<String> {
    let (asks, _how) = said.split_once("\nStart it in a terminal to be asked")?;
    let is = asks.contains(" needs your agreement to start. ");
    is.then(|| asks.to_string())
}

fn port_taken(vm: &Vm, others: &[Vm], why: anyhow::Error) -> anyhow::Error {
    let pinned = settings::pinned_port(&vm.path);
    let holder = others
        .iter()
        .find(|o| o.path != vm.path && o.ssh_port.is_some() && o.ssh_port == pinned);
    match (pinned, holder) {
        (Some(port), Some(holder)) if why.to_string().contains("already in use") => {
            anyhow::anyhow!(
                "{} is pinned to SSH port {port}, which {} has now. Stop {1}, or change the port \
                 under Network in the Hardware of either.",
                vm.name,
                holder.name
            )
        }
        _ => why,
    }
}

/// The name is the folder's too.
fn ensure_name(name: &str) -> Result<()> {
    ensure!(!name.is_empty(), "The VM needs a name.");
    ensure!(
        name.len() <= 100 && !name.chars().any(char::is_control),
        "A name is one line of up to 100 characters."
    );
    ensure!(
        !name.contains(['/', ':']) && !name.starts_with('.'),
        "A name has no / or : in it, and does not start with a dot."
    );
    Ok(())
}

fn trash(path: &Path) -> Result<()> {
    let text = path.to_str().context("the VM's path is not UTF-8")?;
    let url = NSURL::fileURLWithPath(&NSString::from_str(text));
    NSFileManager::defaultManager()
        .trashItemAtURL_resultingItemURL_error(&url, None)
        .map_err(|e| anyhow::anyhow!("It could not be moved to the Trash: {e}"))
}

/// Whether the guest told of space that this file system could be given.
fn growable(guest: Option<&limina::Guest>, mount: &str) -> Result<(), String> {
    let disks = guest.map_or(&[][..], |g| &g.disks);
    let Some(disk) = disks.iter().find(|d| d.mount == mount) else {
        return Err("its guest tells of no such file system".into());
    };
    match (&disk.stuck, disk.room_mib) {
        (Some(why), _) => Err(why.clone()),
        (None, None) => Err(format!("there is no space for {mount} to grow into")),
        (None, Some(_)) => Ok(()),
    }
}

/// Run `command` with its output to `out`, until `done` or `wait` is over. It goes on by itself
/// after that. An error is a command that failed first, with the end of what it printed.
fn run_until(
    mut command: Command,
    out: File,
    wait: Duration,
    done: impl Fn() -> bool,
) -> Result<()> {
    let from = out.metadata()?.len();
    let mut child = command
        // Not in Atrium's group, so a Ctrl-C there does not reach a VM.
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(out.try_clone()?)
        .spawn()
        .with_context(|| format!("running {}", Path::new(command.get_program()).display()))?;
    let until = Instant::now() + wait;
    let ended: Option<ExitStatus> = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if done() || Instant::now() > until {
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    match ended {
        None => {
            std::thread::spawn(move || child.wait());
            Ok(())
        }
        Some(status) if status.success() || done() => Ok(()),
        Some(status) => {
            let said = tail(&out, from);
            anyhow::bail!(
                "{}",
                if said.is_empty() {
                    status.to_string()
                } else {
                    said
                }
            )
        }
    }
}

/// The end of what `out` holds past `from`: from the command's `Error:` when it printed one.
fn tail(out: &File, from: u64) -> String {
    let len = out.metadata().map_or(from, |m| m.len());
    let mut bytes = vec![0; len.saturating_sub(from).min(64 << 10) as usize];
    let start = len - bytes.len() as u64;
    if out.read_exact_at(&mut bytes, start).is_err() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    let error = lines.iter().rposition(|l| l.starts_with("Error: "));
    let first = error.unwrap_or(lines.len().saturating_sub(TAIL_LINES));
    let said = lines[first..].join("\n");
    said.trim().trim_start_matches("Error: ").to_string()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::limina::tests::bundle;
    use std::os::unix::fs::PermissionsExt;

    /// A stand-in for `limina`: `start` holds the run lock as a supervisor does, `stop` signals
    /// it, and each call is written to `calls`. Like an old supervisor it does not say that it is
    /// stopping, and like a stubborn guest it ignores an ordinary stop.
    const FAKE: &str = r#"#!/usr/bin/perl
use Fcntl ':flock';
my ($verb, $vm, @rest) = @ARGV;
open(my $calls, '>>', $verb eq 'create' ? "$rest[0]/calls" : "$vm/../calls"); print $calls "$verb @rest\n"; close $calls;
if ($verb eq 'create') {
    ($vm) = map { /^(.*)$/ } "$rest[0]/$rest[-1].liminavm";
    mkdir "$vm"; mkdir "$vm/run"; mkdir "$vm/disks";
    my ($cd) = map { $rest[$_] eq '--cdrom' ? $rest[$_ + 1] : () } 0 .. $#rest;
    open(my $t, '>', "$vm/vm.toml");
    print $t "config_version = 1\n[identity]\nuuid = \"new-$rest[-1]\"\n[hardware]\ncpus = 4\nmemory = \"4G\"\n";
    print $t "[[cdrom]]\npath = \"$cd\"\n" if $cd;
    if (grep { $_ eq '--disk' } @rest) {
        open(my $d, '>', "$vm/disks/root.raw"); truncate($d, 1 << 20); close $d;
        print $t "[[disk]]\npath = \"disks/root.raw\"\n";
    }
} elsif ($verb eq 'start') {
    if (-e "$vm/refuse") { print STDERR "noise\nError: it cannot start\n\nCaused by:\n    no disk\n"; exit 1; }
    if (-e "$vm/asks" && !grep { $_ eq '--approve' } @rest) {
        open(my $a, '<', "$vm/asks"); my $what = join('', <$a>); chomp $what;
        print STDERR "Error: vm needs your agreement to start. It asks to use:\n    Disk        $what\nStart it in a terminal to be asked, or with --approve to agree.\n"; exit 1;
    }
    open(my $lock, '>', "$vm/run/lock"); flock($lock, LOCK_EX);
    open(my $p, '>', "$vm/run/supervisor.pid"); print $p "$$\n"; close $p;
    $SIG{TERM} = -e "$vm/obliging" ? sub { exit 0 } : 'IGNORE';
    sleep 30;
} elsif ($verb eq 'forward') {
    if (-e "$vm/taken") { print STDERR "Error: forwarding port 8080 to 80: Address already in use\n"; exit 1; }
} elsif ($verb eq 'suspend' && -e "$vm/restless") {
    print STDERR "Error: it was not suspended\n"; exit 1;
} elsif ($verb eq 'suspend') {
    open(my $p, '<', "$vm/run/supervisor.pid"); my $pid = <$p>; chomp $pid;
    open(my $s, '>', "$vm/run/snapshot.bin"); kill('KILL', $pid);
} else {
    open(my $p, '<', "$vm/run/supervisor.pid"); my $pid = <$p>; chomp $pid;
    kill(($rest[0] // '') eq '--force' ? 'KILL' : 'TERM', $pid);
    sleep 5 unless @rest;
}
"#;

    pub(crate) fn fake(library: &Path) -> Control {
        for dir in ["bin", "firmware"] {
            std::fs::create_dir_all(library.join(dir)).unwrap();
        }
        std::fs::write(library.join("firmware/efi.fd"), "x").unwrap();
        let limina = library.join("bin/limina");
        std::fs::write(&limina, FAKE).unwrap();
        std::fs::set_permissions(&limina, std::fs::Permissions::from_mode(0o755)).unwrap();
        let agreed = "[machines.u]\n[machines.new-two]\n";
        std::fs::write(library.join(".approvals.toml"), agreed).unwrap();
        let mut control = Control::new(limina, Some(library.to_path_buf()), None);
        control.trash = |path| Ok(std::fs::rename(path, path.with_extension("trashed"))?);
        control.fetch = |image, say| {
            say("Downloading the image: 50%".into());
            anyhow::ensure!(image.id != "fedora-45", "downloading: no network");
            Ok(image.id.into())
        };
        control
    }

    #[test]
    fn only_a_file_system_with_space_beside_it_grows() {
        let disk = |mount: &str, room_mib, stuck: Option<&str>| limina::GuestDisk {
            mount: mount.into(),
            used_mib: 1,
            total_mib: 2,
            room_mib,
            stuck: stuck.map(Into::into),
        };
        let guest = limina::Guest {
            disks: vec![
                disk("/boot", None, None),
                disk("/", Some(9), None),
                disk("/srv", Some(9), Some("swap is in between")),
            ],
            ..Default::default()
        };
        assert_eq!(growable(Some(&guest), "/"), Ok(()));
        for (mount, why) in [
            ("/boot", "no space"),
            ("/srv", "in between"),
            ("--install", "no such"),
        ] {
            let said = growable(Some(&guest), mount).unwrap_err();
            assert!(said.contains(why), "{said}");
        }
        assert!(growable(None, "/").is_err());
        let lib = tempfile::tempdir().unwrap();
        bundle(lib.path(), "vm", "u");
        match fake(lib.path()).grow_in_guest("u", "/") {
            Err(Refusal::Conflict(why)) => assert!(why.contains("no such"), "{why}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_vm_that_is_up_or_suspended_has_no_snapshot_taken() {
        let lib = tempfile::tempdir().unwrap();
        bundle(lib.path(), "vm", "u");
        let control = fake(lib.path());
        let then = control.take_snapshot("u", " 1/2, 07:18 ").unwrap();
        assert_eq!(then.name, "1/2, 07:18");
        assert!(control.take_snapshot("u", " ").is_err());
        let conflict = |r: Result<Snapshot, Refusal>, what: &str| match r {
            Err(Refusal::Conflict(why)) => assert!(why.contains(what), "{why}"),
            other => panic!("{other:?}"),
        };
        conflict(control.go_back("u", "../vm"), "no such snapshot");
        control.start("u").unwrap();
        conflict(control.take_snapshot("u", "x"), "is running");
        conflict(control.go_back("u", &then.id), "is running");
        control.suspend("u").unwrap();
        conflict(control.go_back("u", &then.id), "suspended");
        std::fs::remove_file(lib.path().join("vm.liminavm/run/snapshot.bin")).unwrap();
        control.go_back("u", &then.id).unwrap();
        control.remove_snapshot("u", &then.id).unwrap();
        assert_eq!(control.snapshots("u").unwrap().len(), 1);
    }

    #[test]
    fn the_command_for_an_agent_can_be_pasted() {
        let lib = tempfile::tempdir().unwrap();
        bundle(lib.path(), "Ana's vm", "u");
        let control = fake(lib.path());
        let command = control.agent_command("u").unwrap();
        assert!(
            command.ends_with(r"/Ana'\''s vm.liminavm' --install USER"),
            "{command}"
        );
        match control.update_agent("u") {
            Err(Refusal::Conflict(why)) => assert!(why.contains("no agent"), "{why}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_port_leads_to_the_guest_at_once_or_at_the_next_start() {
        let lib = tempfile::tempdir().unwrap();
        let vm = bundle(lib.path(), "vm", "u");
        let control = fake(lib.path());
        let list = |all: &[(u16, u16)]| -> Vec<Forward> {
            let one = |&(host, guest)| Forward { host, guest };
            all.iter().map(one).collect()
        };
        let set = |all: &[(u16, u16)]| control.set_forwards("u", &list(all));
        let refused = |all: &[(u16, u16)], why: &str| match set(all) {
            Err(Refusal::Conflict(e)) => assert!(e.contains(why), "{e}"),
            other => panic!("{other:?}"),
        };
        refused(&[(8080, 80)], "NAT");
        let toml = vm.join("vm.toml");
        let text = std::fs::read_to_string(&toml).unwrap();
        let net = "[[network]] # mine\nmode = \"nat\"\nmac = \"m\"\nssh_port = 2222\n";
        std::fs::write(&toml, format!("{text}{net}")).unwrap();
        for (bad, why) in [
            (&[(80, 80)][..], "from 1024"),
            (&[(8080, 0)], "from 1024"),
            (&[(2222, 22)], "SSH port"),
            (&[(8080, 80), (8080, 81)], "twice"),
        ] {
            refused(bad, why);
        }
        let calls = || std::fs::read_to_string(lib.path().join("calls")).unwrap_or_default();
        let now = set(&[(8080, 80), (5432, 5432)]).unwrap();
        assert_eq!(now.forwards, list(&[(8080, 80), (5432, 5432)]));
        let text = std::fs::read_to_string(&toml).unwrap();
        let line = "forward = [\"8080:80\", \"5432:5432\"]";
        assert!(text.contains(line) && text.contains("# mine"), "{text}");
        assert!(!calls().contains("--set"), "it is not running");

        control.start("u").unwrap();
        set(&[(8080, 8000)]).unwrap();
        assert!(calls().contains("forward --set 8080:8000"), "{}", calls());
        // What the running VM does not take is not kept either.
        std::fs::write(vm.join("taken"), "").unwrap();
        refused(&[(8080, 80)], "Another program on that Mac has port 8080.");
        let kept = control.settings("u").unwrap().forwards;
        assert_eq!(kept, list(&[(8080, 8000)]));
        std::fs::remove_file(vm.join("taken")).unwrap();
        assert!(set(&[]).unwrap().forwards.is_empty());
        assert!(calls().contains("forward --set none"));
        control.stop("u", true).unwrap();

        // The clone has none: the two could not run at once.
        set(&[(8080, 80)]).unwrap();
        let two = serde_json::from_str(r#"{"name":"two"}"#).unwrap();
        let two = control.clone_vm("u", two).unwrap().id.unwrap();
        assert!(control.settings(&two).unwrap().forwards.is_empty());
        assert!(!set(&[(8080, 80)]).unwrap().forwards.is_empty());
    }

    #[test]
    fn only_what_was_shown_is_agreed_to() {
        let lib = tempfile::tempdir().unwrap();
        bundle(lib.path(), "vm", "u");
        let control = fake(lib.path());
        let asks = lib.path().join("vm.liminavm/asks");
        std::fs::write(&asks, "/a.iso").unwrap();
        let shown = |refused: Result<Vm, Refusal>| match refused {
            Err(Refusal::Agreement { asks, token }) => (asks, token),
            other => panic!("{other:?}"),
        };
        let (what, token) = shown(control.start("u"));
        assert!(what.ends_with("Disk        /a.iso"), "{what}");

        std::fs::write(&asks, "/b.iso").unwrap();
        let (what, new) = shown(control.agree("u", &token));
        assert!(what.contains("/b.iso") && new != token, "{what}");
        // Another definition, even if it asks the same.
        let toml = lib.path().join("vm.liminavm/vm.toml");
        let text = std::fs::read_to_string(&toml).unwrap();
        std::fs::write(&toml, format!("{text}\n# other\n")).unwrap();
        let (_, newer) = shown(control.agree("u", &new));
        assert!(!calls(lib.path()).contains("--approve"));

        assert_eq!(control.agree("u", &newer).unwrap().state, State::Running);
        assert_eq!(calls(lib.path()).matches("--approve").count(), 1);
        control.stop("u", true).unwrap();
    }

    fn calls(library: &Path) -> String {
        std::fs::read_to_string(library.join("calls")).unwrap_or_default()
    }

    fn new(json: &str) -> New {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn a_vm_is_made_with_a_system_on_it() {
        let lib = tempfile::tempdir().unwrap();
        let control = fake(lib.path());
        let asked = |name: &str, image: &str, disk: &str| {
            new(&format!(
                r#"{{"name":"{name}","cpus":2,"memory":"2G","disk":"{disk}","window":true,
                "installer":{{"cloud":{{"image":"{image}","user":"me","password":"x"}}}}}}"#
            ))
        };
        let token = control
            .begin_making(&asked("Box", "debian-13", "8G"))
            .unwrap();
        assert!(!control.making(&token).unwrap().is_over());
        let again = control.begin_making(&asked("Box", "debian-13", "8G"));
        assert!(matches!(again, Err(Refusal::Conflict(_))));
        control.make(&token, asked("Box", "debian-13", "8G"));
        let made = control.making(&token).unwrap();
        assert_eq!((made.id.as_deref(), made.error), (Some("new-Box"), None));
        let now = control.settings("new-Box").unwrap();
        assert!(!now.window && now.cdroms[0].path.ends_with("setup.iso"));
        let disk = lib.path().join("Box.liminavm/disks/root.raw");
        assert_eq!(disk.metadata().unwrap().len(), 8 << 30);

        let token = control
            .begin_making(&asked("No", "fedora-45", "8G"))
            .unwrap();
        control.make(&token, asked("No", "fedora-45", "8G"));
        let why = control.making(&token).unwrap().error.unwrap();
        assert!(why.contains("no network"), "{why}");
        assert!(!lib.path().join("No.liminavm").exists());
        assert!(
            control
                .begin_making(&asked("No", "fedora-45", "4G"))
                .is_err()
        );
        assert!(control.create(asked("No", "debian-13", "8G")).is_err());
    }

    #[test]
    fn a_vm_is_made_as_asked_or_not_at_all() {
        let lib = tempfile::tempdir().unwrap();
        let images = tempfile::tempdir().unwrap();
        for name in ["a.iso", "B.ISO", "notes.txt"] {
            std::fs::write(images.path().join(name), "x").unwrap();
        }
        std::os::unix::fs::symlink("/etc/hosts", images.path().join("link.iso")).unwrap();
        let mut control = fake(lib.path());
        control.images = Some(images.path().to_path_buf());
        assert_eq!(control.means().unwrap().images, ["a.iso", "B.ISO"]);

        let asked = r#"{"name":" Box ","cpus":2,"memory":"2G","disk":"8G","window":true,"installer":{"image":"a.iso"}}"#;
        let vm = control.create(new(asked)).unwrap();
        assert_eq!((vm.name.as_str(), vm.state), ("Box", State::Stopped));
        let made = control.settings("new-Box").unwrap();
        assert_eq!((made.cpus, made.memory.as_str()), (2, "2G"));
        assert_eq!(made.cdroms[0].path, images.path().join("a.iso"));
        assert!(calls(lib.path()).contains("--blank=8192M --cdrom"));
        assert!(matches!(
            control.create(new(asked)),
            Err(Refusal::Conflict(_))
        ));

        // Another file is not limina's command's to attach, which would count as agreed to.
        let other = images.path().join("notes.txt");
        let asked = format!(
            r#"{{"name":"Two","cpus":1,"memory":"1G","disk":"8G","window":true,"installer":{{"path":{other:?}}}}}"#
        );
        control.create(new(&asked)).unwrap();
        assert_eq!(control.settings("new-Two").unwrap().cdroms[0].path, other);
        assert!(!calls(lib.path()).contains("notes.txt"));

        for wrong in [
            r#""name":"../x","cpus":1,"memory":"1G","disk":"8G""#,
            r#""name":"No","cpus":0,"memory":"1G","disk":"8G""#,
            r#""name":"No","cpus":1,"memory":"lots","disk":"8G""#,
            r#""name":"No","cpus":1,"memory":"1G","disk":"8""#,
            r#""name":"No","cpus":1,"memory":"1G","disk":"8G","installer":{"image":"link.iso"}"#,
            r#""name":"No","cpus":1,"memory":"1G","disk":"8G","installer":{"image":"../a.iso"}"#,
            r#""name":"No","cpus":1,"memory":"1G","disk":"8G","installer":{"path":"/no/such.iso"}"#,
        ] {
            let asked = new(&format!("{{{wrong},\"window\":true}}"));
            assert!(control.create(asked).is_err(), "{wrong}");
            assert!(!lib.path().join("No.liminavm").exists(), "{wrong}");
        }
    }

    #[test]
    fn only_a_stopped_vm_is_deleted() {
        let lib = tempfile::tempdir().unwrap();
        bundle(lib.path(), "vm", "u");
        let control = fake(lib.path());
        control.start("u").unwrap();
        assert!(matches!(control.delete("u"), Err(Refusal::Conflict(_))));
        control.stop("u", true).unwrap();
        control.delete("u").unwrap();
        assert!(lib.path().join("vm.trashed/vm.toml").exists());
        assert!(matches!(control.delete("u"), Err(Refusal::Unknown)));
    }

    #[test]
    fn a_vm_is_started_and_an_ordinary_stop_is_sent_once() {
        let lib = tempfile::tempdir().unwrap();
        bundle(lib.path(), "vm", "u");
        let control = fake(lib.path());
        assert!(matches!(
            control.stop("u", false),
            Err(Refusal::Conflict(_))
        ));
        assert_eq!(control.start("u").unwrap().state, State::Running);
        assert!(matches!(control.start("u"), Err(Refusal::Conflict(_))));

        // The guest is still there, and its supervisor does not say it was asked. Asking again
        // would kill it.
        assert_eq!(control.stop("u", false).unwrap().state, State::Running);
        assert!(matches!(
            control.stop("u", false),
            Err(Refusal::Conflict(_))
        ));
        assert_eq!(calls(lib.path()), "start \nstop \n");

        assert_eq!(control.stop("u", true).unwrap().state, State::Stopped);
        // Another run is another supervisor, which has not been asked.
        control.start("u").unwrap();
        control.stop("u", false).unwrap();
        control.stop("u", true).unwrap();
    }

    #[test]
    fn a_stopped_vm_is_cloned_and_left_alone_meanwhile() {
        let lib = tempfile::tempdir().unwrap();
        let vm = bundle(lib.path(), "vm", "u");
        let control = fake(lib.path());
        let clone = |json: &str| control.clone_vm("u", serde_json::from_str(json).unwrap());
        let refused = |r: Result<Cloning, Refusal>, why: &str| match r {
            Err(Refusal::Conflict(e)) => assert!(e.contains(why), "{e}"),
            other => panic!("{other:?}"),
        };
        control.start("u").unwrap();
        refused(clone(r#"{"name":"two"}"#), "is running");
        control.stop("u", true).unwrap();
        std::fs::write(vm.join("run/snapshot.bin"), "").unwrap();
        refused(clone(r#"{"name":"two"}"#), "is suspended");
        std::fs::remove_file(vm.join("run/snapshot.bin")).unwrap();
        refused(clone(r#"{"name":"vm"}"#), "already a VM");
        assert!(clone(r#"{"name":"../two"}"#).is_err());

        let id = clone(r#"{"name":" two "}"#).unwrap().id.unwrap();
        let two = control.find(&id).unwrap();
        assert_eq!((two.name.as_str(), two.state), ("two", State::Stopped));
        assert_eq!(control.list().unwrap().len(), 2);
        control.start(&id).unwrap();
        control.stop(&id, true).unwrap();

        // One nobody agreed to start does not become one that starts.
        bundle(lib.path(), "foreign", "f");
        let foreign = control.clone_vm("f", serde_json::from_str(r#"{"name":"x"}"#).unwrap());
        refused(foreign, "Nobody agreed");
        let hidden = |e: std::io::Result<std::fs::DirEntry>| {
            e.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".clone-")
        };
        assert!(!std::fs::read_dir(lib.path()).unwrap().any(hidden));

        // While one is being made nothing else is done to the VM it is of.
        held(&control.clones).get_mut("u").unwrap().id = None;
        refused(clone(r#"{"name":"three"}"#), "being cloned");
        let revision = control.settings("u").unwrap().revision;
        assert!(control.change("u", &revision, Change::default()).is_err());
        assert!(control.start("u").is_err() && control.delete("u").is_err());
    }

    #[test]
    fn a_clone_does_not_compete_for_the_ssh_port() {
        let lib = tempfile::tempdir().unwrap();
        let control = fake(lib.path());
        let pin = |folder: &str, id: &str, port: u16| {
            let vm = bundle(lib.path(), folder, id);
            let text = std::fs::read_to_string(vm.join("vm.toml")).unwrap();
            let net = format!("[[network]]\nmode = \"nat\"\nssh_port = {port}\n");
            std::fs::write(vm.join("vm.toml"), text + &net).unwrap();
            vm
        };
        // Three in a row, the last of them something else's.
        let other = TcpListener::bind("127.0.0.1:0").unwrap();
        let busy = other.local_addr().unwrap().port();
        let vm = pin("vm", "u", busy - 2);
        pin("another", "a", busy - 1);
        let clone = serde_json::from_str(r#"{"name":"two"}"#).unwrap();
        control.clone_vm("u", clone).unwrap();
        let port = settings::pinned_port(&lib.path().join("two.liminavm")).unwrap();
        assert!(port > busy, "{port}");

        // Another that was given it all the same is named.
        let (vm, mut two) = (limina::read(&vm), control.find("a").unwrap());
        let refused = || anyhow::anyhow!("host port {} is already in use", busy - 2);
        let why = |others: &[Vm]| port_taken(&vm, others, refused()).to_string();
        assert!(why(&[two.clone()]).starts_with("host port"));
        two.ssh_port = Some(busy - 2);
        assert!(why(&[two]).contains("which another has now. Stop another, or"));
    }

    #[test]
    fn only_a_running_vm_is_suspended() {
        let lib = tempfile::tempdir().unwrap();
        let path = bundle(lib.path(), "vm", "u");
        let control = fake(lib.path());
        let refused = |why: &str| {
            let said = control.suspend("u").unwrap_err().to_string();
            assert!(said.contains(why), "{said}");
        };
        refused("is not running");
        control.start("u").unwrap();
        std::fs::write(path.join("restless"), "").unwrap();
        refused("it was not suspended");
        std::fs::remove_file(path.join("restless")).unwrap();
        control.suspend("u").unwrap();
        assert_eq!(control.find("u").unwrap().state, State::Suspended);
        refused("is already suspended");
        control.start("u").unwrap();
        // The fake guest ignores it. One that is shutting down is not to be suspended.
        control.stop("u", false).unwrap();
        refused("is shutting down");
        control.stop("u", true).unwrap();
    }

    #[test]
    fn a_refused_start_says_what_limina_said() {
        let lib = tempfile::tempdir().unwrap();
        let path = bundle(lib.path(), "vm", "u");
        std::fs::write(path.join("refuse"), "").unwrap();
        let Err(Refusal::Failed(e)) = fake(lib.path()).start("u") else {
            panic!("it started");
        };
        assert_eq!(e.to_string(), "it cannot start\n\nCaused by:\n    no disk");
    }

    #[test]
    fn an_id_that_is_nobodys_or_two_vms_is_refused() {
        let lib = tempfile::tempdir().unwrap();
        bundle(lib.path(), "vm", "u");
        bundle(lib.path(), "vm copy", "u");
        let control = fake(lib.path());
        assert!(matches!(control.start("other"), Err(Refusal::Unknown)));
        assert!(matches!(control.start("u"), Err(Refusal::Conflict(_))));
        assert_eq!(calls(lib.path()), "");
    }
}
