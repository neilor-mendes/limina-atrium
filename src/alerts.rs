// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! Notifications on the Mac for what goes wrong while nobody looks: a backup or a start that
//! failed, a VM that stopped by itself, a disk that fills up. Each is in the log too.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, ensure};
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};

use crate::control::Refusal;
use crate::keys::save_private;
use crate::limina::Vm;
use crate::mac;
use crate::server::{Failure, Shared, blocking};

const LOOK: Duration = Duration::from_secs(5);
/// Every how many looks the disks are looked at.
const DISKS: u32 = 12;
/// What a VM's log says of its end is of this one if it is no older.
const RECENT: Duration = Duration::from_secs(60);

const GIB: u64 = 1 << 30;
/// The Mac's disk is filling up with less than this free, and no longer is with more than that.
const MAC_FREE: (u64, u64) = (10 * GIB, 12 * GIB);
/// And a guest's from this percentage on, until it is below that.
const GUEST_USED: (u64, u64) = (90, 85);

#[derive(Debug, Clone, Copy)]
pub enum Kind {
    Backup,
    Run,
    Space,
}

/// Which of them to show.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Choice {
    backups: bool,
    runs: bool,
    space: bool,
}

impl Default for Choice {
    fn default() -> Self {
        Self {
            backups: true,
            runs: true,
            space: true,
        }
    }
}

impl Choice {
    fn has(&self, kind: Kind) -> bool {
        match kind {
            Kind::Backup => self.backups,
            Kind::Run => self.runs,
            Kind::Space => self.space,
        }
    }
}

/// The choice is in `alerts.toml` beside the keys.
pub struct Alerts {
    path: PathBuf,
    alone: Mutex<()>,
}

impl Alerts {
    pub fn at(path: PathBuf) -> Self {
        Self {
            path,
            alone: Mutex::default(),
        }
    }

    fn choice(&self) -> Result<Choice> {
        let reading = || format!("reading {}", self.path.display());
        match std::fs::read_to_string(&self.path) {
            Ok(text) => toml::from_str(&text).with_context(reading),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Choice::default()),
            Err(e) => Err(e).with_context(reading),
        }
    }

    /// Notify, if that kind is chosen. Whether it can be shown is not waited for.
    pub fn tell(&self, kind: Kind, title: &str, text: &str) {
        // A file that cannot be read turns nothing off.
        if !self.choice().unwrap_or_default().has(kind) || cfg!(test) {
            return;
        }
        let (title, text) = (title.to_string(), text.to_string());
        std::thread::spawn(move || {
            if let Err(e) = notify(&title, &text) {
                eprintln!("notifying of {title:?}: {e:#}");
            }
        });
    }
}

/// A command has no notifications of its own, so macOS shows it as Script Editor's. The texts are
/// arguments and not part of the script, as a VM's name is in them.
fn notify(title: &str, text: &str) -> Result<()> {
    let output = Command::new("/usr/bin/osascript")
        .args(["-e", "on run argv"])
        .args([
            "-e",
            "display notification (item 2 of argv) with title (item 1 of argv)",
        ])
        .args(["-e", "end run", "--", title, text])
        .output()?;
    let said = String::from_utf8_lossy(&output.stderr);
    ensure!(output.status.success(), "osascript: {}", said.trim());
    Ok(())
}

/// Why a VM that is no longer up ended, if it was by itself. limina's supervisor logs it
/// (`report_exit` in its `supervisor.rs`), and that someone forced it to.
fn ended_by_itself(log: &str, now: SystemTime) -> Option<String> {
    let mut why = None;
    for line in log.lines() {
        let at = line.strip_prefix('[').and_then(|l| l.split(' ').next());
        let Some(at) = at.and_then(|at| humantime::parse_rfc3339(at).ok()) else {
            continue;
        };
        // One in the future is as old as none.
        if now.duration_since(at).unwrap_or_default() > RECENT {
            continue;
        }
        if line.contains("force stop requested") {
            return None;
        }
        if let Some((_, how)) = line.split_once("VM stopped — worker ") {
            let how = how.replace("terminated", "was terminated");
            why = Some(format!("Its process {how}."));
        } else if line.contains("resume refused: ") {
            why = Some("It could not be resumed from where it was suspended.".into());
        }
    }
    why
}

/// The end of a VM's log.
fn log_of(vm: &Path) -> Result<String> {
    let mut file = std::fs::File::open(vm.join("logs/supervisor.log"))?;
    let size = file.metadata()?.len();
    file.seek(SeekFrom::Start(size.saturating_sub(64 * 1024)))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[derive(Default)]
struct Watch {
    /// The VMs that were up, and their supervisors.
    up: HashMap<String, i32>,
    /// The disks that were told of: the Mac's is "".
    full: HashSet<String>,
}

impl Watch {
    fn runs(&mut self, app: &Shared, vms: &[Vm]) {
        let mut up = HashMap::new();
        for vm in vms {
            let Some(id) = &vm.id else { continue };
            if let Some(pid) = vm.pid {
                up.insert(id.clone(), pid);
            } else if self.up.contains_key(id) {
                let log = log_of(&vm.path).unwrap_or_default();
                if let Some(why) = ended_by_itself(&log, SystemTime::now()) {
                    app.tasks
                        .alarm("Stopped by itself", Some(id), &vm.name, &why);
                    let why = format!("It stopped by itself. {why}");
                    app.alerts.tell(Kind::Run, &vm.name, &why);
                }
            }
        }
        self.up = up;
    }

    /// Whether to tell of a disk now: once, until there is room on it again.
    fn fills(&mut self, disk: &str, full: bool, room: bool) -> bool {
        if room {
            self.full.remove(disk);
        }
        full && self.full.insert(disk.to_string())
    }

    fn disks(&mut self, app: &Shared, vms: &[Vm], free: Option<u64>) {
        if let Some(free) = free
            && self.fills("", free < MAC_FREE.0, free > MAC_FREE.1)
        {
            let free = free as f64 / GIB as f64;
            let why = format!("{free:.1} GB of disk space left. VMs pause when it runs out.");
            app.tasks.alarm("Disk space", None, &app.name, &why);
            app.alerts.tell(Kind::Space, &app.name, &why);
        }
        for vm in vms {
            let (Some(id), Some(guest)) = (&vm.id, &vm.guest) else {
                continue;
            };
            for disk in guest.disks.iter().filter(|d| d.total_mib > 0) {
                let used = disk.used_mib * 100 / disk.total_mib;
                let key = format!("{id} {}", disk.mount);
                if self.fills(&key, used >= GUEST_USED.0, used < GUEST_USED.1) {
                    let why = format!("{} in the guest is {used}% full.", disk.mount);
                    app.tasks.alarm("Disk space", Some(id), &vm.name, &why);
                    app.alerts.tell(Kind::Space, &vm.name, &why);
                }
            }
        }
    }
}

/// Look for what to tell of, for as long as Atrium runs.
pub fn keep_watching(app: Arc<Shared>) {
    std::thread::spawn(move || {
        let mut watch = Watch::default();
        // The disks at once, and then at times.
        let mut turn = 0;
        loop {
            match app.control.list() {
                Ok(vms) => {
                    watch.runs(&app, &vms);
                    if turn == 0 {
                        let free = app.control.free_space();
                        watch.disks(&app, &vms, free);
                    }
                }
                Err(e) => eprintln!("watching the VMs: {e:#}"),
            }
            turn = (turn + 1) % DISKS;
            std::thread::sleep(LOOK);
        }
    });
}

pub async fn show(State(app): State<Arc<Shared>>) -> Result<Json<Choice>, Failure> {
    Ok(Json(app.alerts.choice()?))
}

pub async fn set(
    State(app): State<Arc<Shared>>,
    Json(choice): Json<Choice>,
) -> Result<Json<Choice>, Failure> {
    let _alone = app
        .alerts
        .alone
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    save_private(
        &app.alerts.path,
        toml::to_string(&choice)
            .map_err(anyhow::Error::from)?
            .as_bytes(),
    )?;
    Ok(Json(choice))
}

/// Show one, to see that they arrive.
pub async fn test(State(app): State<Arc<Shared>>) -> Result<StatusCode, Failure> {
    blocking(app, |_| {
        notify("Atrium", "Alerts about this Mac's VMs look like this.")?;
        Ok::<_, Refusal>(StatusCode::NO_CONTENT)
    })
    .await
}

/// How much room there is for VMs at `library`, which may not be there yet.
pub fn free_at(library: &Path) -> Option<u64> {
    library
        .ancestors()
        .find(|p| p.is_dir())
        .and_then(mac::free_space)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::tests::fake;
    use crate::keys::Keys;
    use crate::limina::tests::bundle;
    use crate::limina::{Guest, GuestDisk};
    use crate::servers::{Secrets, Servers};
    use crate::tasks::Tasks;

    fn site(dir: &Path) -> Arc<Shared> {
        let tasks = Tasks::open(&dir.join("atrium.db")).unwrap();
        let servers = Servers::at(dir.join("servers.toml"), Secrets::Memory);
        let keys = Keys::at(dir.join("keys.toml"));
        Shared::new(fake(dir), keys, servers, tasks, "mac".into())
    }

    fn line(at: SystemTime, text: &str) -> String {
        let at = humantime::format_rfc3339_seconds(at);
        format!("[{at} WARN  limina::supervisor] {text}\n")
    }

    #[test]
    fn only_a_vm_nobody_stopped_stopped_by_itself() {
        let now = SystemTime::now();
        let crash = line(now, "VM stopped — worker terminated by signal 11");
        let why = ended_by_itself(&crash, now).unwrap();
        assert!(
            why.ends_with("Its process was terminated by signal 11."),
            "{why}"
        );
        let refused = line(now, "resume refused: the snapshot is another's");
        assert!(ended_by_itself(&refused, now).is_some());
        let before = line(now - RECENT * 2, "VM stopped — worker exited with code 1");
        let forced = line(now, "force stop requested (second signal); SIGKILL");
        let clean = line(now, "VM powered off cleanly (worker exit 0)");
        for log in [
            forced + &crash,
            before + &clean,
            "VM stopped — worker".into(),
        ] {
            assert_eq!(ended_by_itself(&log, now), None, "{log}");
        }
    }

    #[test]
    fn a_vm_that_stops_by_itself_is_told_of_once() {
        let dir = tempfile::tempdir().unwrap();
        let vm = bundle(dir.path(), "vm", "u");
        let app = site(dir.path());
        app.control.start("u").unwrap();
        let mut watch = Watch::default();
        let mut look = || watch.runs(&app, &app.control.list().unwrap());
        look();
        app.control.stop("u", true).unwrap();
        let crash = line(SystemTime::now(), "VM stopped — worker exited with code 1");
        std::fs::write(vm.join("logs/supervisor.log"), crash).unwrap();
        look();
        look();
        assert_eq!(app.tasks.count(), 1);
    }

    #[test]
    fn a_disk_is_told_of_once_until_it_has_room_again() {
        let dir = tempfile::tempdir().unwrap();
        bundle(dir.path(), "vm", "u");
        let app = site(dir.path());
        let mut vms = app.control.list().unwrap();
        let mut watch = Watch::default();
        let mut told = |used_mib, free| {
            let mount = "/".to_string();
            let disks = vec![GuestDisk {
                mount,
                used_mib,
                total_mib: 1000,
                room_mib: None,
                stuck: None,
            }];
            vms[0].guest = Some(Guest {
                disks,
                ..Guest::default()
            });
            let before = app.tasks.count();
            watch.disks(&app, &vms, Some(free * GIB));
            app.tasks.count() - before
        };
        for (used, free, want) in [
            (500, 50, 0),
            (900, 50, 1),
            (950, 9, 1),
            (870, 11, 0),
            (920, 8, 0),
            (840, 13, 0),
            (900, 9, 2),
        ] {
            assert_eq!(told(used, free), want, "{used} {free}");
        }
    }

    #[test]
    fn everything_is_told_of_until_it_is_turned_off() {
        let dir = tempfile::tempdir().unwrap();
        let alerts = Alerts::at(dir.path().join("alerts.toml"));
        assert_eq!(alerts.choice().unwrap(), Choice::default());
        std::fs::write(&alerts.path, "space = false").unwrap();
        let choice = alerts.choice().unwrap();
        assert!(choice.has(Kind::Backup) && choice.has(Kind::Run) && !choice.has(Kind::Space));
    }
}
