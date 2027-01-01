// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! Making, starting, stopping and deleting VMs, through the `limina` command.
//!
//! limina checks a start, asks what it has to ask, and knows how to end a guest in order; Atrium
//! runs its command and reports what comes of it. A VM started here is not Atrium's child in any
//! way that matters: it goes on when Atrium ends, and one started elsewhere is stopped the same.

use std::collections::HashMap;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use objc2_foundation::{NSFileManager, NSString, NSURL};

use crate::limina::{self, State, Vm};
use crate::mac::Mac;
use crate::settings::{self, Change, Drive, SerialConsole, Settings};
use crate::usage::{self, Series, Span};

const INSTALLED: &str = "/Applications/Limina.app/Contents/MacOS/limina";

/// How long a start may take to be up, or to say why not.
const START_WAIT: Duration = Duration::from_secs(20);
/// How long to wait for a stop to be under way. The guest then takes as long as it takes.
const STOP_WAIT: Duration = Duration::from_millis(if cfg!(test) { 400 } else { 3000 });
/// How much of what the command printed goes into an error.
const TAIL_LINES: usize = 12;

/// Why a VM was not made, started, stopped or deleted.
#[derive(Debug)]
pub enum Refusal {
    /// No VM has that id.
    Unknown,
    /// It is not in a state to be asked that, in words.
    Conflict(String),
    /// limina would not, or something went wrong.
    Failed(anyhow::Error),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::Unknown => f.write_str("there is no such VM"),
            Refusal::Conflict(why) => f.write_str(why),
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
    trash: fn(&Path) -> Result<()>,
    /// The supervisors asked to stop, by VM. A second ordinary stop would reach the supervisor as
    /// a second SIGTERM, which it takes as "kill the guest now". Held while a request is carried
    /// out, so two at once are one after the other.
    asked: Mutex<HashMap<String, i32>>,
    /// Held while a definition is changed: it is read, compared and replaced.
    editing: Mutex<()>,
}

/// A VM to make, with a blank disk.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct New {
    name: String,
    cpus: u8,
    memory: String,
    disk: String,
    window: bool,
    installer: Option<Installer>,
}

/// The ISO a new VM starts from while its disk is blank.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Installer {
    /// One of the images folder's, by name.
    Image(String),
    /// Any other file on the Mac. limina asks there before the VM starts with it.
    Path(PathBuf),
}

/// What there is to make a VM with.
#[derive(Debug, Serialize)]
pub struct Means {
    images: Vec<String>,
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
            trash,
            asked: Mutex::default(),
            editing: Mutex::default(),
        }
    }

    fn asked(&self) -> MutexGuard<'_, HashMap<String, i32>> {
        self.asked.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn library(&self) -> PathBuf {
        self.library.clone().unwrap_or_else(limina::library_dir)
    }

    pub fn list(&self) -> Result<Vec<Vm>> {
        limina::list(&self.library())
    }

    pub fn means(&self) -> Result<Means> {
        let library = self.library();
        // It is made with the first VM.
        let there = library.ancestors().find(|p| p.is_dir());
        Ok(Means {
            images: self.images()?,
            mac: Mac::now(there.unwrap_or(&library)),
        })
    }

    /// The ISOs in the images folder itself. A link is not one: it may lead out of it.
    fn images(&self) -> Result<Vec<String>> {
        let Some(dir) = &self.images else {
            return Ok(Vec::new());
        };
        let listing = std::fs::read_dir(dir)
            .with_context(|| format!("reading the images folder {}", dir.display()))?;
        let mut names: Vec<String> = listing
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.to_lowercase().ends_with(".iso") && !n.starts_with('.'))
            .collect();
        names.sort_by_key(|n| n.to_lowercase());
        Ok(names)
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
        let mut command = Command::new(&self.limina);
        command
            .arg("create")
            .arg("--dir")
            .arg(self.library())
            .arg(format!("--blank={}M", size >> 20));
        // limina takes what its own command attaches as agreed to, so that is only for the folder
        // that was named for it.
        let other = match new.installer {
            None => None,
            Some(Installer::Path(path)) => Some(path),
            Some(Installer::Image(image)) => {
                let dir = self
                    .images
                    .as_ref()
                    .filter(|_| self.images().is_ok_and(|i| i.contains(&image)));
                let dir = dir.with_context(|| {
                    format!("There is no image named {image} in the images folder.")
                })?;
                command.arg("--cdrom").arg(dir.join(&image));
                None
            }
        };
        command.arg("--").arg(name);
        let output = tempfile::tempfile().context("a file for the command's output")?;
        run_until(command, output, START_WAIT, || false)?;
        let made = self.finish(&path, new.cpus, new.memory, new.window, other);
        if made.is_err() {
            let _ = std::fs::remove_dir_all(&path);
        }
        made?;
        Ok(limina::read(&path))
    }

    /// Give a VM just made the settings asked for, by the rules any change goes by.
    fn finish(
        &self,
        path: &Path,
        cpus: u8,
        memory: String,
        window: bool,
        cdrom: Option<PathBuf>,
    ) -> Result<(), Refusal> {
        let now = settings::read(path)?;
        // The blank disk, and then the installer.
        let drives = cdrom.map(|path| {
            let disks = (0..now.disks.len()).map(|index| Drive::Disk { index, size: None });
            disks.chain([Drive::AttachCdrom { path }]).collect()
        });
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

    /// Move a stopped VM to the Trash, with the disks in its folder.
    pub fn delete(&self, id: &str) -> Result<(), Refusal> {
        // Neither a start nor a change of it is under way, then.
        let mut asked = self.asked();
        let _alone = self.editing.lock().unwrap_or_else(|p| p.into_inner());
        let vm = self.find(id)?;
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
        let path = self.find(id)?.path;
        settings::change(&path, revision, change, self.firmware().as_deref())?;
        Ok(settings::read(&path)?)
    }

    /// The firmware limina gives a VM with a window: beside it in the app, or in its build folder.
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
        let mut asked = self.asked();
        let vm = self.find(id)?;
        if vm.pid.is_some() {
            return Err(Refusal::Conflict(format!("{} is already up", vm.name)));
        }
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
        run_until(command, log, START_WAIT, || {
            limina::read(&vm.path).pid.is_some()
        })?;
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
} elsif ($verb eq 'start') {
    if (-e "$vm/refuse") { print STDERR "noise\nError: it cannot start\n\nCaused by:\n    no disk\n"; exit 1; }
    open(my $lock, '>', "$vm/run/lock"); flock($lock, LOCK_EX);
    open(my $p, '>', "$vm/run/supervisor.pid"); print $p "$$\n"; close $p;
    $SIG{TERM} = 'IGNORE';
    sleep 30;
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
        let limina = library.join("fake-limina");
        std::fs::write(&limina, FAKE).unwrap();
        std::fs::set_permissions(&limina, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut control = Control::new(limina, Some(library.to_path_buf()), None);
        control.trash = |path| Ok(std::fs::rename(path, path.with_extension("trashed"))?);
        control
    }

    fn calls(library: &Path) -> String {
        std::fs::read_to_string(library.join("calls")).unwrap_or_default()
    }

    fn new(json: &str) -> New {
        serde_json::from_str(json).unwrap()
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
