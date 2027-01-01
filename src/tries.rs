// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! Slowing down whoever sends wrong keys.
//!
//! A key is too long to guess. This keeps someone trying from costing the Mac much, and makes a
//! key that was half seen no easier to complete.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Wrong keys in a row that cost nothing: a person mistyping.
const FREE: u32 = 5;
const LONGEST: Duration = Duration::from_secs(60);
const FORGET: Duration = Duration::from_secs(10 * 60);
/// How many senders are remembered.
const MOST: usize = 4096;

#[derive(Default)]
pub struct Tries(Mutex<HashMap<IpAddr, (u32, Instant)>>);

impl Tries {
    /// How long `from` has to wait before another key of theirs is looked at.
    pub fn wait(&self, from: IpAddr, now: Instant) -> Option<Duration> {
        let tries = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let (wrong, last) = tries.get(&sender(from))?;
        let over = wrong.checked_sub(FREE)?;
        let pause = LONGEST.min(Duration::from_secs(1 << over.min(6)));
        (*last + pause)
            .checked_duration_since(now)
            .filter(|d| !d.is_zero())
    }

    pub fn wrong(&self, from: IpAddr, now: Instant) {
        let mut tries = self.0.lock().unwrap_or_else(|p| p.into_inner());
        tries.retain(|_, (_, last)| now.saturating_duration_since(*last) < FORGET);
        let from = sender(from);
        if tries.len() >= MOST && !tries.contains_key(&from) {
            return;
        }
        let (wrong, last) = tries.entry(from).or_insert((0, now));
        *wrong = wrong.saturating_add(1);
        *last = now;
    }

    pub fn right(&self, from: IpAddr) {
        let mut tries = self.0.lock().unwrap_or_else(|p| p.into_inner());
        tries.remove(&sender(from));
    }
}

/// One machine has a whole /64 of IPv6 addresses to send from.
fn sender(from: IpAddr) -> IpAddr {
    match from.to_canonical() {
        IpAddr::V6(v6) => {
            let mut parts = v6.segments();
            parts[4..].fill(0);
            IpAddr::from(parts)
        }
        v4 => v4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wait_grows_ends_and_is_each_senders_own() {
        let tries = Tries::default();
        let (a, b): (IpAddr, IpAddr) = ("10.0.0.1".parse().unwrap(), "10.0.0.2".parse().unwrap());
        let t = Instant::now();
        for _ in 0..FREE - 1 {
            tries.wrong(a, t);
        }
        assert_eq!(tries.wait(a, t), None);
        tries.wrong(a, t);
        assert_eq!(tries.wait(a, t), Some(Duration::from_secs(1)));
        assert_eq!(tries.wait(a, t + Duration::from_secs(1)), None);
        assert_eq!(tries.wait(b, t), None);
        for _ in 0..40 {
            tries.wrong(a, t);
        }
        assert_eq!(tries.wait(a, t), Some(LONGEST));
        tries.right(a);
        assert_eq!(tries.wait(a, t), None);
    }

    #[test]
    fn an_ipv6_network_is_one_sender() {
        let tries = Tries::default();
        let t = Instant::now();
        for n in 0..FREE {
            tries.wrong(format!("2001:db8::{n}").parse().unwrap(), t);
        }
        assert!(tries.wait("2001:db8::ffff".parse().unwrap(), t).is_some());
        assert!(tries.wait("2001:db8:0:1::1".parse().unwrap(), t).is_none());
    }
}
