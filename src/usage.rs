// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! What VMs cost the Mac over the last hour or day. limina's supervisor writes it, a line per 30
//! seconds of running, to `run/usage` in the VM's bundle (limina's `vmlib/usage.rs`): `<when it
//! ended, Unix seconds> <seconds covered> <MiB held, the highest> <CPU, thousandths of the Mac>`.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Span {
    Hour,
    Day,
}

impl Span {
    /// How many seconds it is, and how many a point of it covers.
    fn sizes(self) -> (i64, i64) {
        match self {
            Span::Hour => (3600, 60),
            Span::Day => (24 * 3600, 300),
        }
    }
}

/// A line over time. Where nothing ran there is no point.
#[derive(Debug, Serialize, PartialEq)]
pub struct Series {
    now: i64,
    span: i64,
    step: i64,
    /// `[when it begins, MiB held, thousandths of the Mac's CPU]`
    points: Vec<(i64, u64, u64)>,
}

struct Sample {
    at: i64,
    secs: i64,
    held_mib: u64,
    cpu_permille: u64,
}

/// `None` for a line cut short, or a newer limina's.
fn parse(line: &str) -> Option<Sample> {
    let fields: Vec<&str> = line.split(' ').collect();
    let &[at, secs, held, cpu] = fields.as_slice() else {
        return None;
    };
    let sample = Sample {
        at: at.parse().ok()?,
        secs: secs.parse().ok()?,
        held_mib: held.parse().ok()?,
        cpu_permille: cpu.parse().ok()?,
    };
    (sample.at > 0 && (1..=3600).contains(&sample.secs)).then_some(sample)
}

/// What the VMs in `bundles` used together up to `now`.
pub fn series<'a>(bundles: impl Iterator<Item = &'a Path>, span: Span, now: i64) -> Series {
    let (span, step) = span.sizes();
    let from = (now - span).div_euclid(step) * step;
    let mut sums: BTreeMap<i64, (u64, u64)> = BTreeMap::new();
    for bundle in bundles {
        let bytes = std::fs::read(bundle.join("run/usage")).unwrap_or_default();
        // For each point: the most held, and the CPU by how long it was that.
        let mut own: BTreeMap<i64, (u64, u64, u64)> = BTreeMap::new();
        for s in String::from_utf8_lossy(&bytes).lines().filter_map(parse) {
            if s.at > now || s.at <= from {
                continue;
            }
            let begun = (s.at - s.secs).max(from);
            let mut point = begun.div_euclid(step) * step;
            while point < s.at {
                let covered = (s.at.min(point + step) - begun.max(point)).max(0) as u64;
                let sum = own.entry(point).or_default();
                sum.0 = sum.0.max(s.held_mib);
                sum.1 += s.cpu_permille * covered;
                sum.2 += covered;
                point += step;
            }
        }
        for (point, (held, cpu, covered)) in own {
            let sum = sums.entry(point).or_default();
            sum.0 += held;
            sum.1 += cpu / covered.max(1);
        }
    }
    Series {
        now,
        span,
        step,
        points: sums.into_iter().map(|(at, (h, c))| (at, h, c)).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vms_are_added_up_by_the_time_they_ran() {
        let dir = tempfile::tempdir().unwrap();
        let vm = |name: &str, usage: &str| {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.join("run")).unwrap();
            std::fs::write(path.join("run/usage"), usage).unwrap();
            path
        };
        // Two halves of a minute, one over its edge, and lines that are not to be counted: older,
        // of the future, another format's, and one still being written.
        let a = vm(
            "a",
            "1 30 9 9\n6030 30 100 200\n6060 30 300 400\n6090 60 50 90\n9999999 30 1 1\n6060 30 1 1 1\n6060 3",
        );
        let b = vm("b", "6060 60 1000 10\n");
        let none = dir.path().join("never-ran");
        let one = series([a.as_path()].into_iter(), Span::Hour, 7200);
        assert_eq!((one.span, one.step), (3600, 60));
        // 200 and 400 for 30 s each, and 90 for the 30 s of the third line that are in it.
        assert_eq!(one.points, [(6000, 300, 230), (6060, 50, 90)]);
        let paths = [a, b, none];
        let all = series(paths.iter().map(|p| p.as_path()), Span::Hour, 7200);
        assert_eq!(all.points, [(6000, 1300, 240), (6060, 50, 90)]);
        let day = series(paths.iter().map(|p| p.as_path()), Span::Day, 7200);
        // (200 * 30 + 400 * 30 + 90 * 60) / 120, and the other's 10.
        assert_eq!(day.points.last(), Some(&(6000, 1300, 205)));
    }
}
