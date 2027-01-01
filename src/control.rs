// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! Starting and stopping VMs, through the `limina` command.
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
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::limina::{self, State, Vm};
use crate::settings::{self, Change, Settings};

const INSTALLED: &str = "/Applications/Limina.app/Contents/MacOS/limina";

/// How long a start may take to be up, or to say why not.
const START_WAIT: Duration = Duration::from_secs(20);
/// How long to wait for a stop to be under way. The guest then takes as long as it takes.
const STOP_WAIT: Duration = Duration::from_millis(if cfg!(test) { 400 } else { 3000 });
/// How much of what the command printed goes into an error.
const TAIL_LINES: usize = 12;

/// Why a VM was not started or stopped.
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
    /// The supervisors asked to stop, by VM. A second ordinary stop would reach the supervisor as
    /// a second SIGTERM, which it takes as "kill the guest now". Held while a request is carried
    /// out, so two at once are one after the other.
    asked: Mutex<HashMap<String, i32>>,
    /// Held while a definition is changed: it is read, compared and replaced.
    editing: Mutex<()>,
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
    pub fn new(limina: PathBuf, library: Option<PathBuf>) -> Self {
        Self {
            limina,
            library,
            asked: Mutex::default(),
            editing: Mutex::default(),
        }
    }

    fn asked(&self) -> MutexGuard<'_, HashMap<String, i32>> {
        self.asked.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn list(&self) -> Result<Vec<Vm>> {
        let library = self.library.clone().unwrap_or_else(limina::library_dir);
        limina::list(&library)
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

    /// Make one change to a VM's definition or drives, and answer it as it is after.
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
open(my $calls, '>>', "$vm/../calls"); print $calls "$verb @rest\n"; close $calls;
if ($verb eq 'start') {
    if (-e "$vm/refuse") { print STDERR "noise\nError: it cannot start\n\nCaused by:\n    no disk\n"; exit 1; }
    open(my $lock, '>', "$vm/run/lock"); flock($lock, LOCK_EX);
    open(my $p, '>', "$vm/run/supervisor.pid"); print $p "$$\n"; close $p;
    $SIG{TERM} = 'IGNORE';
    sleep 30;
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
        Control::new(limina, Some(library.to_path_buf()))
    }

    fn calls(library: &Path) -> String {
        std::fs::read_to_string(library.join("calls")).unwrap_or_default()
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
