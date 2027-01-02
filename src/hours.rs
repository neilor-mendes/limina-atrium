// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! Running hours: VMs that are started and shut down at times of the day, in the Mac's own time.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context, Result, ensure};
use axum::Json;
use axum::extract::{Path as At, State};
use serde::{Deserialize, Serialize};

use crate::alerts::Kind;
use crate::backups::{self, LATE, on_day};
use crate::control::Refusal;
use crate::keys::save_private;
use crate::server::{Failure, Shared, blocking};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hours {
    /// The days it is started on, or shut down if it is not started; 0 is Sunday.
    days: BTreeSet<i32>,
    /// As "08:00".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    start: Option<String>,
    /// On the next day if it is not later than the start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stop: Option<String>,
}

fn time(text: &str) -> Option<(i32, i32)> {
    let (hour, minute) = text.split_once(':')?;
    let number = |t: &str| {
        let two = t.len() == 2 && t.bytes().all(|b| b.is_ascii_digit());
        two.then(|| t.parse::<i32>().ok()).flatten()
    };
    let (hour, minute) = (number(hour)?, number(minute)?);
    (hour < 24 && minute < 60).then_some((hour, minute))
}

impl Hours {
    fn check(&self) -> Result<()> {
        let good = |t: &Option<String>| t.as_deref().is_none_or(|t| time(t).is_some());
        ensure!(
            good(&self.start) && good(&self.stop),
            "That is not a time of day."
        );
        ensure!(
            self.start.is_some() || self.stop.is_some(),
            "Choose when to start it, or when to shut it down."
        );
        ensure!(
            self.start != self.stop,
            "It cannot be started and shut down at the same time."
        );
        ensure!(
            !self.days.is_empty() && self.days.iter().all(|d| (0..7).contains(d)),
            "Choose at least one day."
        );
        Ok(())
    }

    fn times(&self, at: &Option<String>, now: i64, next_day: bool) -> Vec<i64> {
        let Some((hour, minute)) = at.as_deref().and_then(time) else {
            return Vec::new();
        };
        let all = (-8..=8).map(|days| on_day(now, days, hour, minute));
        all.filter(|(_, weekday)| {
            self.days
                .contains(&((weekday + 7 - i32::from(next_day)) % 7))
        })
        .map(|(at, _)| at)
        .collect()
    }

    fn starts(&self, now: i64) -> Vec<i64> {
        self.times(&self.start, now, false)
    }

    fn stops(&self, now: i64) -> Vec<i64> {
        // Such times are in the order of their texts.
        let over_night = self.start.is_some() && self.stop < self.start;
        self.times(&self.stop, now, over_night)
    }
}

fn last(times: &[i64], now: i64) -> i64 {
    times
        .iter()
        .copied()
        .filter(|t| *t <= now)
        .max()
        .unwrap_or(0)
}

fn next(times: &[i64], now: i64) -> Option<i64> {
    times.iter().copied().filter(|t| *t > now).min()
}

#[derive(Debug, Serialize, Deserialize)]
struct Kept {
    #[serde(flatten)]
    hours: Hours,
    /// Up to when what was due is seen to.
    seen: i64,
}

type All = BTreeMap<String, Kept>;

/// By the VMs' ids, in `hours.toml` beside the keys.
pub struct AllHours {
    path: PathBuf,
    alone: Mutex<()>,
}

impl AllHours {
    pub fn at(path: PathBuf) -> Self {
        Self {
            path,
            alone: Mutex::default(),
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

    fn change(&self, with: impl FnOnce(&mut All)) -> Result<()> {
        let _alone = self.alone.lock().unwrap_or_else(PoisonError::into_inner);
        let mut all = self.read()?;
        with(&mut all);
        save_private(&self.path, toml::to_string(&all)?.as_bytes())
    }
}

/// Start and shut down what is due.
pub fn keep(app: &Arc<Shared>, now: i64) {
    let all = app.hours.read().unwrap_or_else(|e| {
        eprintln!("looking for VMs to start or shut down: {e:#}");
        All::new()
    });
    for (id, Kept { hours, seen }) in all {
        let start = last(&hours.starts(now), now);
        let stop = last(&hours.stops(now), now);
        // Of what was missed only the later counts.
        let due = start.max(stop);
        // A backup starts the VM again when it is made, and is waited for.
        if due <= seen || app.backups.is_making(&id) {
            continue;
        }
        let noted = app.hours.change(|all| {
            if let Some(kept) = all.get_mut(&id) {
                kept.seen = now;
            }
        });
        if let Err(e) = noted {
            // It would be done again and again.
            eprintln!("keeping what was started or shut down: {e:#}");
            continue;
        }
        let Ok(vm) = app.control.find(&id) else {
            continue;
        };
        let up = vm.pid.is_some();
        // A start that is late still has the rest of the hours, if they have an end; by a late
        // stop, whoever uses the VM now goes by the clock.
        let late = now - due > LATE;
        if (start > stop) == up || late && (up || hours.stop.is_none()) {
            continue;
        }
        let app = app.clone();
        // Each by itself: a start takes a while.
        std::thread::spawn(move || {
            let what = if up { "Shut down" } else { "Start" };
            app.tasks
                .carry_out("Running hours", what, &id, &vm.name, |_| {
                    let done = match up {
                        true => app.control.stop(&id, false),
                        false => (app.labels.ensure_no_template(&id))
                            .and_then(|()| app.control.start(&id)),
                    };
                    let error = done.err()?.to_string();
                    let how = if up { "shut down" } else { "started" };
                    let why = format!("It was not {how} at its time: {error}");
                    app.alerts.tell(Kind::Run, &vm.name, &why);
                    Some(error)
                });
        });
    }
}

#[derive(Serialize)]
pub struct Shown {
    /// None if it has no running hours.
    hours: Option<Hours>,
    /// In seconds since 1970.
    next_start: Option<i64>,
    next_stop: Option<i64>,
}

pub async fn show(
    State(app): State<Arc<Shared>>,
    At(id): At<String>,
) -> Result<Json<Shown>, Failure> {
    let there = app.clone();
    blocking(app, move |control| {
        control.find(&id)?;
        let hours = there.hours.read()?.remove(&id).map(|k| k.hours);
        let now = backups::now();
        let when = |times: fn(&Hours, i64) -> Vec<i64>| next(&times(hours.as_ref()?, now), now);
        Ok::<_, Refusal>(Shown {
            next_start: when(Hours::starts),
            next_stop: when(Hours::stops),
            hours,
        })
    })
    .await
    .map(Json)
}

#[derive(Deserialize)]
pub struct Set {
    /// None to have none.
    hours: Option<Hours>,
}

pub async fn set(
    State(app): State<Arc<Shared>>,
    At(id): At<String>,
    Json(Set { hours }): Json<Set>,
) -> Result<Json<Shown>, Failure> {
    let (there, vm) = (app.clone(), id.clone());
    blocking(app.clone(), move |control| {
        control.find(&vm)?;
        if let Some(hours) = &hours {
            hours.check()?;
            there.labels.ensure_no_template(&vm)?;
        }
        there.hours.change(|all| match hours {
            Some(hours) => {
                let seen = backups::now();
                all.insert(vm, Kept { hours, seen });
            }
            None => drop(all.remove(&vm)),
        })?;
        Ok::<_, Refusal>(())
    })
    .await?;
    show(State(app), At(id)).await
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
    use std::time::Duration;

    fn hours(days: &[i32], start: &str, stop: &str) -> Hours {
        let some = |t: &str| (!t.is_empty()).then(|| t.to_string());
        Hours {
            days: days.iter().copied().collect(),
            start: some(start),
            stop: some(stop),
        }
    }

    #[test]
    fn hours_that_make_no_sense_are_refused() {
        assert!(hours(&[1, 5], "08:00", "18:00").check().is_ok());
        assert!(hours(&[0], "", "18:00").check().is_ok());
        for (days, start, stop) in [
            (&[1][..], "", ""),
            (&[], "08:00", ""),
            (&[7], "08:00", ""),
            (&[1], "8:00", ""),
            (&[1], "24:00", ""),
            (&[1], "+8:00", ""),
            (&[1], "08:00", "08:00"),
        ] {
            assert!(hours(days, start, stop).check().is_err(), "{start} {stop}");
        }
    }

    #[test]
    fn a_stop_before_the_start_is_on_the_next_day() {
        // A Monday at noon, here.
        let monday = (0..7)
            .map(|d| on_day(1_800_000_000, d, 12, 0))
            .find(|(_, weekday)| *weekday == 1)
            .unwrap()
            .0;
        let at = |days, hour| Some(on_day(monday, days, hour, 0).0);
        let day = hours(&[1], "08:00", "18:00");
        assert_eq!(next(&day.starts(monday), monday), at(7, 8));
        assert_eq!(next(&day.stops(monday), monday), at(0, 18));
        let night = hours(&[1], "22:00", "06:00");
        assert_eq!(next(&night.starts(monday), monday), at(0, 22));
        assert_eq!(next(&night.stops(monday), monday), at(1, 6));
        assert_eq!(next(&hours(&[1], "08:00", "").stops(monday), monday), None);
    }

    #[test]
    fn a_vm_is_started_and_shut_down_at_its_times() {
        let dir = tempfile::tempdir().unwrap();
        let vm = bundle(dir.path(), "vm", "u");
        std::fs::write(vm.join("obliging"), "").unwrap();
        let app = Shared::new(
            fake(dir.path()),
            Keys::at(dir.path().join("keys.toml")),
            Servers::at(dir.path().join("servers.toml"), Secrets::Memory),
            Tasks::open(&dir.path().join("atrium.db")).unwrap(),
            "mac".into(),
        );
        let now = backups::now();
        let (eight, six) = (on_day(now, 0, 8, 0).0, on_day(now, 0, 18, 0).0);
        let set = |stop: &str, seen| {
            let hours = hours(&[0, 1, 2, 3, 4, 5, 6], "08:00", stop);
            let with = |all: &mut All| drop(all.insert("u".into(), Kept { hours, seen }));
            app.hours.change(with).unwrap();
        };
        let is = |want: Vm| {
            for _ in 0..100 {
                if app.control.find("u").unwrap().state == want {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            false
        };
        let stays = |want: Vm| {
            std::thread::sleep(Duration::from_millis(300));
            app.control.find("u").unwrap().state == want
        };
        set("18:00", eight - 60);
        keep(&app, eight - 1);
        assert!(stays(Vm::Stopped), "it is not time yet");
        keep(&app, eight + 5);
        assert!(is(Vm::Running));
        // Shut down by hand meanwhile, it stays so.
        app.control.stop("u", false).unwrap();
        assert!(is(Vm::Stopped));
        keep(&app, eight + 20);
        assert!(stays(Vm::Stopped));
        // The Mac slept in the morning.
        set("18:00", eight - 60);
        keep(&app, eight + 2 * 3600);
        assert!(is(Vm::Running));
        // And in the evening: it is in use.
        keep(&app, six + LATE + 1);
        assert!(stays(Vm::Running));
        set("18:00", eight);
        keep(&app, six + 5);
        assert!(is(Vm::Stopped));
        // Without an end to them there is nothing left of the hours.
        set("", eight - 60);
        keep(&app, eight + LATE + 1);
        assert!(stays(Vm::Stopped));
    }
}
