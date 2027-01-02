// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! Backups of VMs in another folder, as on another disk, at a time of day.
//!
//! A backup is what a snapshot is, with the other files of the VM's folder that its definition names,
//! so that it can be made a VM again when that folder is gone.
//!
//! The disks have to be at rest. A VM that is running is shut down for it and started again, which
//! whoever schedules it has to have agreed to. It is off only while its files are cloned within its
//! own folder; they are copied from there once it is up again. One that does not shut down when it is
//! asked to is left alone, and so is one in use when the Mac wakes long after the time.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use axum::Json;
use axum::extract::{Path as At, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};

use crate::alerts::Kind;
use crate::control::{Cloning, Refusal};
use crate::hours;
use crate::keys::save_private;
use crate::server::{Failure, Shared, blocking};
use crate::snapshots::{self, Snapshot};

/// How often it is looked whether one is due.
const LOOK: Duration = Duration::from_secs(15);
/// A backup this late does not shut a VM down any more.
pub const LATE: i64 = 30 * 60;

/// When, in the Mac's own time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct When {
    /// 0 is Sunday; none is every day.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    weekday: Option<i32>,
    hour: i32,
    minute: i32,
}

impl When {
    fn check(&self) -> Result<()> {
        ensure!(
            self.weekday.is_none_or(|d| (0..7).contains(&d))
                && (0..24).contains(&self.hour)
                && (0..60).contains(&self.minute),
            "That is not a time of day."
        );
        Ok(())
    }

    /// The time it is `days` after the day `now` is in, if it is one of its days.
    fn on(&self, now: i64, days: i32) -> Option<i64> {
        let (at, weekday) = on_day(now, days, self.hour, self.minute);
        self.weekday.is_none_or(|d| d == weekday).then_some(at)
    }

    fn last(&self, now: i64) -> i64 {
        let all = (0..=7).filter_map(|back| self.on(now, -back));
        all.filter(|at| *at <= now).max().unwrap_or(0)
    }

    fn next(&self, now: i64) -> i64 {
        let all = (0..=7).filter_map(|days| self.on(now, days));
        all.filter(|at| *at > now).min().unwrap_or(i64::MAX)
    }
}

/// That time of the day that is `days` after the one `now` is in, and its weekday.
pub fn on_day(now: i64, days: i32, hour: i32, minute: i32) -> (i64, i32) {
    // SAFETY: both only read and write what they are given.
    unsafe {
        let mut day = std::mem::zeroed::<libc::tm>();
        libc::localtime_r(&now, &mut day);
        day.tm_mday += days;
        (day.tm_hour, day.tm_min, day.tm_sec) = (hour, minute, 0);
        day.tm_isdst = -1;
        let at = libc::mktime(&mut day);
        (at, day.tm_wday)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Schedule {
    #[serde(flatten)]
    when: When,
    keep: usize,
    /// What was chosen, and the folder in it that is this VM's.
    folder: PathBuf,
    into: PathBuf,
    /// Up to when what was due is seen to.
    seen: i64,
    /// Why the last one failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    /// The VM was shut down for a backup and is to be started again.
    #[serde(default)]
    down: bool,
}

/// One that is being made, or what came of the last.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Going {
    doing: String,
    id: Option<String>,
    error: Option<String>,
}

impl Going {
    fn is_over(&self) -> bool {
        self.id.is_some() || self.error.is_some()
    }
}

/// The schedules, by the VMs' ids, in `backups.toml` beside the keys.
pub struct Backups {
    path: PathBuf,
    alone: Mutex<()>,
    going: Mutex<HashMap<String, Going>>,
}

type All = BTreeMap<String, Schedule>;

impl Backups {
    pub fn at(path: PathBuf) -> Self {
        Self {
            path,
            alone: Mutex::default(),
            going: Mutex::default(),
        }
    }

    fn read(&self) -> Result<All> {
        let reading = || format!("reading {}", self.path.display());
        match std::fs::read_to_string(&self.path) {
            Ok(text) => toml::from_str(&text).with_context(reading),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(All::new()),
            Err(e) => Err(e).with_context(reading),
        }
    }

    fn change<T>(&self, with: impl FnOnce(&mut All) -> T) -> Result<T> {
        let _alone = self.alone.lock().unwrap_or_else(PoisonError::into_inner);
        let mut all = self.read()?;
        let answer = with(&mut all);
        save_private(&self.path, toml::to_string(&all)?.as_bytes())?;
        Ok(answer)
    }

    fn note(&self, vm: &str, with: impl FnOnce(&mut Schedule)) -> Result<()> {
        self.change(|all| {
            if let Some(schedule) = all.get_mut(vm) {
                with(schedule);
            }
        })
    }

    fn of(&self, vm: &str) -> Result<Option<Schedule>> {
        Ok(self.read()?.remove(vm))
    }

    /// Where a VM's are.
    pub fn folder(&self, vm: &str) -> Result<Option<PathBuf>> {
        Ok(self.of(vm)?.map(|s| s.into))
    }

    /// Whether one of it is being made.
    pub fn is_making(&self, vm: &str) -> bool {
        self.going().get(vm).is_some_and(|g| !g.is_over())
    }

    fn going(&self) -> MutexGuard<'_, HashMap<String, Going>> {
        self.going.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub fn now() -> i64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.unwrap_or_default().as_secs() as i64
}

/// The VM's own folder in the one chosen. It is known by the id at its end, however the VM is called
/// by now.
fn place(folder: &Path, name: &str, id: &str) -> Result<PathBuf> {
    let short: String = id.chars().take(8).collect();
    let end = format!("({short})");
    for entry in std::fs::read_dir(folder)?.flatten() {
        let ours = entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.ends_with(&end));
        if ours && entry.path().is_dir() {
            return Ok(entry.path());
        }
    }
    let plain = name.replace(['/', ':'], "-");
    Ok(folder.join(format!("{} {end}", plain.trim_start_matches('.'))))
}

/// The Mac does not go to sleep by itself while this is there.
pub struct Awake(Option<Child>);

impl Awake {
    pub fn now() -> Self {
        let me = std::process::id().to_string();
        let mut command = Command::new("/usr/bin/caffeinate");
        Self(command.args(["-i", "-w", &me]).spawn().ok())
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Say that one is being made, unless one is.
fn begin(app: &Shared, id: &str) -> Result<(), Refusal> {
    let mut all = app.backups.going();
    if all.get(id).is_some_and(|g| !g.is_over()) {
        let why = "It is being backed up already.";
        return Err(Refusal::Conflict(why.into()));
    }
    all.insert(id.to_string(), Going::default());
    Ok(())
}

/// Make the backup [`begin`] spoke of.
fn run(app: &Shared, id: &str, say: &dyn Fn(&str)) -> Option<String> {
    let note = |with: &dyn Fn(&mut Going)| {
        if let Some(going) = app.backups.going().get_mut(id) {
            with(going);
        }
    };
    let made = make(app, id, &|doing| {
        note(&|g| g.doing = doing.to_string());
        say(doing);
    });
    let error = made.as_ref().err().map(|e| e.to_string());
    if let Err(e) = app.backups.note(id, |s| s.error = error.clone()) {
        eprintln!("keeping what came of a backup: {e:#}");
    }
    note(&|g| match &made {
        Ok(backup) => g.id = Some(backup.id.clone()),
        Err(_) => g.error = error.clone(),
    });
    error
}

fn make(app: &Shared, id: &str, say: &dyn Fn(&str)) -> Result<Snapshot, Refusal> {
    let _awake = Awake::now();
    let schedule = app.backups.of(id)?.context("No backups are set up.")?;
    // Everything that can be known to fail is found out before the VM is shut down.
    if !schedule.folder.is_dir() {
        let why = "is not there. Connect the disk it is on.";
        let why = format!("The folder {} {why}", schedule.folder.display());
        return Err(anyhow::Error::msg(why).into());
    }
    std::fs::create_dir_all(&schedule.into).context("making the VM's folder for backups")?;
    let vm = app.control.find(id)?;
    snapshots::ensure_room(&vm.path, &schedule.into)?;

    let was_up = vm.pid.is_some();
    if was_up {
        say("Shutting the VM down");
        app.backups.note(id, |s| s.down = true)?;
        if let Err(e) = app.control.shut_down(id) {
            app.backups.note(id, |s| s.down = false)?;
            return Err(e);
        }
    }
    say("Copying the disks");
    let taken = app.control.set_aside(id, &schedule.into);
    let started = if was_up {
        say("Starting the VM again");
        let started = app.control.start(id).map(|_| ());
        app.backups.note(id, |s| s.down = false)?;
        started
    } else {
        Ok(())
    };
    let made = taken.and_then(|aside| {
        say("Copying to the backup folder");
        Ok(aside.carry(&schedule.into)?)
    });
    if let Err(e) = started {
        let how = match &made {
            Ok(_) => "It was backed up",
            Err(_) => "It was not backed up",
        };
        let why = format!("{how}, and did not start again afterwards: {e}");
        return Err(anyhow::Error::msg(why).into());
    }
    let made = made?;
    for old in snapshots::list(&schedule.into)?.iter().skip(schedule.keep) {
        snapshots::remove(&schedule.into, &old.id)?;
    }
    Ok(made)
}

/// Make the backups that are due, for as long as Atrium runs.
pub fn keep_making(app: Arc<Shared>) {
    std::thread::spawn(move || {
        start_again(&app);
        loop {
            if let Err(e) = make_due(&app, now()) {
                eprintln!("looking for backups to make: {e:#}");
            }
            // After those, which are to be over before a VM is stopped for the day.
            hours::keep(&app, now());
            std::thread::sleep(LOOK);
        }
    });
}

/// Start the VMs that were down for a backup when Atrium ended.
fn start_again(app: &Shared) {
    for (id, schedule) in app.backups.read().unwrap_or_default() {
        if !schedule.down {
            continue;
        }
        let _ = app.backups.note(&id, |s| s.down = false);
        if let Ok(vm) = app.control.find(&id)
            && vm.pid.is_none()
        {
            app.tasks.carry_out("Backups", "Start", &id, &vm.name, |_| {
                let error = app.control.start(&id).err()?.to_string();
                let why = format!("It did not start again after a backup: {error}");
                app.alerts.tell(Kind::Backup, &vm.name, &why);
                Some(error)
            });
        }
    }
}

fn make_due(app: &Arc<Shared>, now: i64) -> Result<()> {
    for (id, schedule) in app.backups.read()? {
        let due = schedule.when.last(now);
        if due <= schedule.seen {
            continue;
        }
        app.backups.note(&id, |s| s.seen = now)?;
        let Ok(vm) = app.control.find(&id) else {
            continue;
        };
        if now - due > LATE && vm.pid.is_some() {
            let why = "The Mac was asleep or Atrium was not running at the time, and the VM is in \
                       use now, so it was not shut down. The next backup is at the usual time.";
            app.backups.note(&id, |s| s.error = Some(why.into()))?;
            app.alerts.tell(
                Kind::Backup,
                &vm.name,
                "It was not backed up, as it was in use.",
            );
            app.tasks
                .carry_out("Backups", "Back up", &id, &vm.name, |_| {
                    Some(why.to_string())
                });
            continue;
        }
        if begin(app, &id).is_err() {
            continue;
        }
        // Each by itself: a long one would make the next late.
        let app = app.clone();
        std::thread::spawn(move || {
            app.tasks
                .carry_out("Backups", "Back up", &id, &vm.name, |say| {
                    let error = run(&app, &id, say)?;
                    let why = format!("The backup failed: {error}");
                    app.alerts.tell(Kind::Backup, &vm.name, &why);
                    Some(error)
                });
        });
    }
    Ok(())
}

#[derive(Serialize)]
pub struct Shown {
    schedule: Option<ShownSchedule>,
    /// The newest first.
    backups: Vec<Snapshot>,
    /// The folder they are in is not there now.
    away: bool,
    /// What one that is being made is at.
    doing: Option<String>,
}

#[derive(Serialize)]
struct ShownSchedule {
    #[serde(flatten)]
    when: When,
    keep: usize,
    folder: PathBuf,
    into: PathBuf,
    /// In seconds since 1970.
    next: i64,
    error: Option<String>,
}

pub async fn show(
    State(app): State<Arc<Shared>>,
    At(id): At<String>,
) -> Result<Json<Shown>, Failure> {
    let there = app.clone();
    blocking(app, move |control| {
        control.find(&id)?;
        let schedule = there.backups.of(&id)?;
        let into = schedule.as_ref().map(|s| &s.into);
        let going = there.backups.going().get(&id).cloned();
        Ok::<_, Refusal>(Shown {
            backups: into.map_or(Ok(Vec::new()), |i| snapshots::list(i))?,
            away: schedule.as_ref().is_some_and(|s| !s.folder.is_dir()),
            doing: going.filter(|g| !g.is_over()).map(|g| g.doing),
            schedule: schedule.map(|s| ShownSchedule {
                next: s.when.next(now()),
                when: s.when,
                keep: s.keep,
                folder: s.folder,
                into: s.into,
                error: s.error,
            }),
        })
    })
    .await
    .map(Json)
}

#[derive(Deserialize)]
pub struct Plan {
    #[serde(flatten)]
    when: When,
    keep: usize,
    folder: PathBuf,
    /// That the VM is shut down for each was agreed to.
    #[serde(default)]
    shut_down: bool,
}

fn ensure_agreed(agreed: bool, name: &str) -> Result<(), Refusal> {
    if agreed {
        return Ok(());
    }
    Err(Refusal::Conflict(format!(
        "{name} is shut down for a backup if it is running, and started again. Agree to that \
         first: send \"shut_down\": true."
    )))
}

pub async fn set(
    State(app): State<Arc<Shared>>,
    At(id): At<String>,
    Json(plan): Json<Plan>,
) -> Result<StatusCode, Failure> {
    let there = app.clone();
    blocking(app, move |control| {
        let vm = control.find(&id)?;
        ensure_agreed(plan.shut_down, &vm.name)?;
        plan.when.check()?;
        let check = || -> Result<PathBuf> {
            ensure!(
                (1..=365).contains(&plan.keep),
                "Keep from 1 to 365 backups."
            );
            let folder = plan.folder.as_path();
            let at = folder.canonicalize().ok().filter(|f| f.is_dir());
            let at = at
                .filter(|_| folder.is_absolute())
                .with_context(|| format!("There is no folder {} on that Mac.", folder.display()))?;
            ensure!(
                !at.starts_with(vm.path.canonicalize()?),
                "Choose a folder outside the VM's own, or its backups go when it does."
            );
            tempfile::tempfile_in(&at)
                .with_context(|| format!("Atrium cannot write to {}", at.display()))?;
            // Of a VM that cannot be backed up, this says so now and not in the night.
            snapshots::ensure_room(&vm.path, &at)?;
            Ok(at)
        };
        let folder = check()?;
        let into = place(&folder, &vm.name, &id)?;
        there.backups.change(|all| {
            let down = all.get(&id).is_some_and(|s| s.down);
            let schedule = Schedule {
                when: plan.when,
                keep: plan.keep,
                folder,
                into,
                seen: now(),
                error: None,
                down,
            };
            all.insert(id, schedule);
        })?;
        Ok::<_, Refusal>(StatusCode::NO_CONTENT)
    })
    .await
}

/// Make no more. Those there are stay.
pub async fn end(
    State(app): State<Arc<Shared>>,
    At(id): At<String>,
) -> Result<StatusCode, Failure> {
    app.backups.change(|all| all.remove(&id))?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct Now {
    #[serde(default)]
    shut_down: bool,
}

pub async fn make_now(
    State(app): State<Arc<Shared>>,
    At(id): At<String>,
    Json(asked): Json<Now>,
) -> Result<StatusCode, Failure> {
    let there = app.clone();
    blocking(app, move |control| {
        let vm = control.find(&id)?;
        ensure_agreed(asked.shut_down || vm.pid.is_none(), &vm.name)?;
        if there.backups.of(&id)?.is_none() {
            return Err(Refusal::Conflict("Schedule its backups first.".into()));
        }
        begin(&there, &id)?;
        std::thread::spawn(move || run(&there, &id, &|_| {}));
        Ok(StatusCode::ACCEPTED)
    })
    .await
}

pub async fn how_it_goes(
    State(app): State<Arc<Shared>>,
    At(id): At<String>,
) -> Result<Json<Going>, Failure> {
    Ok(Json(look(&app, &id)?))
}

pub fn look(app: &Shared, id: &str) -> Result<Going, Refusal> {
    app.backups.going().get(id).cloned().ok_or(Refusal::Unknown)
}

/// The folder of the VM's backups, if this is one of them: it is a name from a list, and not a path.
fn known(app: &Shared, id: &str, backup: &str) -> Result<PathBuf, Refusal> {
    let into = app.backups.of(id)?.map(|s| s.into);
    if let Some(into) = into
        && snapshots::list(&into)?.iter().any(|b| b.id == backup)
    {
        return Ok(into);
    }
    Err(Refusal::Conflict(
        "There is no such backup any more.".into(),
    ))
}

/// Answers the snapshot of what the VM was until now.
pub async fn go_back(
    State(app): State<Arc<Shared>>,
    At((id, backup)): At<(String, String)>,
) -> Result<Json<Snapshot>, Failure> {
    let there = app.clone();
    blocking(app, move |control| {
        let from = known(&there, &id, &backup)?;
        control.go_back_from(&id, &from, &backup)
    })
    .await
    .map(Json)
}

#[derive(Deserialize)]
pub struct Named {
    name: String,
}

/// Make another VM out of one, and leave the VM it is of as it is.
pub async fn make_vm(
    State(app): State<Arc<Shared>>,
    At((id, backup)): At<(String, String)>,
    Json(Named { name }): Json<Named>,
) -> Result<Json<Cloning>, Failure> {
    let there = app.clone();
    blocking(app, move |control| {
        let from = known(&there, &id, &backup)?;
        control.new_from_backup(&id, &from, &backup, &name)
    })
    .await
    .map(Json)
}

pub async fn making_vm(
    State(app): State<Arc<Shared>>,
    At((id, backup)): At<(String, String)>,
) -> Result<Json<Cloning>, Failure> {
    blocking(app, move |c| c.restoring(&id, &backup))
        .await
        .map(Json)
}

pub async fn remove(
    State(app): State<Arc<Shared>>,
    At((id, backup)): At<(String, String)>,
) -> Result<StatusCode, Failure> {
    let there = app.clone();
    blocking(app, move |_| {
        snapshots::remove(&known(&there, &id, &backup)?, &backup)?;
        Ok::<_, Refusal>(StatusCode::NO_CONTENT)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::tests::fake;
    use crate::keys::Keys;
    use crate::limina::State as Vm;
    use crate::limina::tests::bundle;
    use crate::servers::{Secrets, Servers};
    use crate::tasks::Tasks;

    fn site(dir: &Path, obliging: bool) -> (Arc<Shared>, PathBuf) {
        let vm = bundle(dir, "vm", "u");
        if obliging {
            std::fs::write(vm.join("obliging"), "").unwrap();
        }
        let app = Shared::new(
            fake(dir),
            Keys::at(dir.join("keys.toml")),
            Servers::at(dir.join("servers.toml"), Secrets::Memory),
            Tasks::open(&dir.join("atrium.db")).unwrap(),
            "mac".into(),
        );
        let folder = dir.join("elsewhere");
        std::fs::create_dir(&folder).unwrap();
        (app, folder)
    }

    fn plan(folder: &Path, keep: usize, shut_down: bool) -> Json<Plan> {
        Json(Plan {
            when: When {
                weekday: None,
                hour: 2,
                minute: 0,
            },
            keep,
            folder: folder.into(),
            shut_down,
        })
    }

    async fn schedule(app: &Arc<Shared>, plan: Json<Plan>) -> Result<StatusCode, Failure> {
        set(State(app.clone()), At("u".into()), plan).await
    }

    fn back_up(app: &Shared) -> Option<String> {
        begin(app, "u").unwrap();
        run(app, "u", &|_| {})
    }

    #[test]
    fn the_last_and_the_next_time_are_around_now() {
        let now = 1_800_000_000;
        for weekday in [None, Some(0), Some(3), Some(6)] {
            for (hour, minute) in [(0, 0), (2, 30), (23, 59)] {
                let when = When {
                    weekday,
                    hour,
                    minute,
                };
                let (last, next) = (when.last(now), when.next(now));
                let days = if weekday.is_some() { 7 } else { 1 };
                assert!(last <= now && now < next, "{when:?}");
                // An hour more or less where the clocks change.
                assert!((next - last - days * 86_400).abs() <= 3600, "{when:?}");
                assert_eq!(when.last(next), next);
            }
        }
        let wrong = When {
            weekday: Some(7),
            hour: 1,
            minute: 1,
        };
        assert!(wrong.check().is_err());
    }

    #[tokio::test]
    async fn nothing_is_scheduled_without_agreeing_to_the_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let (app, folder) = site(dir.path(), true);
        let refused = schedule(&app, plan(&folder, 2, false)).await.unwrap_err();
        assert!(refused.0 == StatusCode::CONFLICT && refused.1.contains("shut down"));
        assert!(app.backups.read().unwrap().is_empty());
        for (folder, keep) in [
            (folder.clone(), 0),
            (dir.path().join("none"), 2),
            (dir.path().join("vm.liminavm"), 2),
        ] {
            assert!(schedule(&app, plan(&folder, keep, true)).await.is_err());
        }
        schedule(&app, plan(&folder, 2, true)).await.unwrap();

        app.control.start("u").unwrap();
        let now = |shut_down| make_now(State(app.clone()), At("u".into()), Json(Now { shut_down }));
        assert_eq!(now(false).await.unwrap_err().0, StatusCode::CONFLICT);
        assert!(app.control.find("u").unwrap().pid.is_some());
    }

    #[tokio::test]
    async fn another_vm_is_made_of_a_backup_while_its_own_runs() {
        let dir = tempfile::tempdir().unwrap();
        let (app, folder) = site(dir.path(), true);
        let bundle = dir.path().join("vm.liminavm");
        let text = std::fs::read_to_string(bundle.join("vm.toml")).unwrap();
        let disk = "[[disk]]\npath = \"disks/a.raw\"\n";
        std::fs::write(bundle.join("vm.toml"), text + disk).unwrap();
        std::fs::create_dir_all(bundle.join("disks")).unwrap();
        std::fs::write(bundle.join("disks/a.raw"), "then").unwrap();
        schedule(&app, plan(&folder, 2, true)).await.unwrap();
        let of = |backup: &str, name: &str| {
            let named = Named { name: name.into() };
            let (at, app) = (("u".to_string(), backup.to_string()), app.clone());
            make_vm(State(app), At(at), Json(named))
        };
        assert_eq!(back_up(&app), None);
        let into = app.backups.of("u").unwrap().unwrap().into;
        let backup = snapshots::list(&into).unwrap().remove(0).id;
        app.control.start("u").unwrap();
        std::fs::write(bundle.join("disks/a.raw"), "now").unwrap();
        let made = of(&backup, "new").await.unwrap().0;
        let id = made.id.unwrap();
        assert_ne!(id, "u");
        let new = dir.path().join("new.liminavm");
        let holds = |at: &Path| std::fs::read_to_string(at.join("disks/a.raw")).unwrap();
        assert_eq!((holds(&new), holds(&bundle)), ("then".into(), "now".into()));
        assert!(app.control.find("u").unwrap().pid.is_some());
        assert_eq!(app.control.restoring("u", &backup).unwrap().id, Some(id));

        assert_eq!(
            of(&backup, "new").await.unwrap_err().0,
            StatusCode::CONFLICT
        );
        assert!(of("../..", "other").await.is_err());
        assert!(!dir.path().join("other.liminavm").exists());
    }

    #[tokio::test]
    async fn a_running_vm_is_backed_up_and_runs_again() {
        let dir = tempfile::tempdir().unwrap();
        let (app, folder) = site(dir.path(), true);
        schedule(&app, plan(&folder, 2, true)).await.unwrap();
        let first = app.control.start("u").unwrap().pid;
        assert_eq!(back_up(&app), None);
        let vm = app.control.find("u").unwrap();
        assert!(vm.pid.is_some() && vm.pid != first, "it was started again");
        let into = app.backups.of("u").unwrap().unwrap().into;
        assert_eq!(into, folder.canonicalize().unwrap().join("vm (u)"));
        let one = snapshots::list(&into).unwrap().remove(0);
        assert!(into.join(&one.id).join("files/vm.toml").is_file());
        assert!(!vm.path.join(snapshots::ASIDE).exists());

        // Only the newest stay, and one that was off stays off.
        app.control.stop("u", true).unwrap();
        for _ in 0..2 {
            std::thread::sleep(Duration::from_millis(5));
            assert_eq!(back_up(&app), None);
        }
        let left = snapshots::list(&into).unwrap();
        assert!(left.len() == 2 && !left.contains(&one));
        assert_eq!(app.control.find("u").unwrap().state, Vm::Stopped);

        // And it can be gone back to.
        let toml = vm.path.join("vm.toml");
        let was = std::fs::read_to_string(&toml).unwrap();
        std::fs::write(&toml, format!("{was}# changed\n")).unwrap();
        let at = At(("u".to_string(), left[0].id.clone()));
        let _ = go_back(State(app.clone()), at).await.unwrap();
        assert_eq!(std::fs::read_to_string(&toml).unwrap(), was);
        let at = At(("u".to_string(), "../vm.liminavm".to_string()));
        assert!(remove(State(app.clone()), at).await.is_err());
    }

    #[tokio::test]
    async fn a_vm_is_not_shut_down_for_nothing_or_by_force() {
        let dir = tempfile::tempdir().unwrap();
        let (app, folder) = site(dir.path(), false);
        schedule(&app, plan(&folder, 2, true)).await.unwrap();
        let pid = app.control.start("u").unwrap().pid;
        // It is late, and the VM is in use.
        let due = app.backups.of("u").unwrap().unwrap().when.next(now());
        make_due(&app, due + LATE + 1).unwrap();
        let why = app.backups.of("u").unwrap().unwrap().error.unwrap();
        assert!(why.contains("was not shut down"), "{why}");
        // The disk for them is not connected.
        let away = dir.path().join("away");
        std::fs::rename(&folder, &away).unwrap();
        assert!(back_up(&app).unwrap().contains("is not there"));
        assert!(!folder.exists());
        std::fs::rename(&away, &folder).unwrap();
        assert_eq!(app.control.find("u").unwrap().state, Vm::Running);
        // It does not do as it is asked.
        assert!(back_up(&app).unwrap().contains("did not shut down"));
        assert_eq!(app.control.find("u").unwrap().pid, pid);
        assert!(!app.backups.of("u").unwrap().unwrap().down);
        app.control.stop("u", true).unwrap();

        // Atrium ended while it was down.
        app.backups.note("u", |s| s.down = true).unwrap();
        start_again(&app);
        assert!(app.control.find("u").unwrap().pid.is_some());
        assert!(!app.backups.of("u").unwrap().unwrap().down);
        app.control.stop("u", true).unwrap();
    }
}
