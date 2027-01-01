// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! Atrium from login on, and the VMs it starts then.
//!
//! macOS starts it as a launch agent of this user's: a file in `~/Library/LaunchAgents` with the
//! command to run. launchd starts it again if it fails, which must not start VMs that were stopped
//! since; so they are started once for each login, which [`this_login`] tells apart.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, PoisonError};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::keys::save_private;

const PORT: u16 = 7345;

/// An Atrium on another port is another one.
fn label(port: u16) -> String {
    match port {
        PORT => "app.limina.atrium".into(),
        port => format!("app.limina.atrium.{port}"),
    }
}

fn home() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").context("there is no $HOME")?;
    Ok(home.into())
}

fn agent(port: u16) -> Result<PathBuf> {
    Ok(home()?.join(format!("Library/LaunchAgents/{}.plist", label(port))))
}

fn escaped(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn definition(label: &str, command: &[String], set: &[(String, String)], log: &str) -> String {
    let string = |text: &str| format!("<string>{}</string>", escaped(text));
    let command: String = command.iter().map(|c| string(c)).collect();
    let set: String = set
        .iter()
        .map(|(name, value)| format!("<key>{}</key>{}", escaped(name), string(value)))
        .collect();
    let (label, log) = (string(label), string(log));
    // The VMs it starts are not its own to end, and launchd's 256 open files are few.
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key>{label}
<key>ProgramArguments</key><array>{command}</array>
<key>EnvironmentVariables</key><dict>{set}</dict>
<key>RunAtLoad</key><true/>
<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
<key>AbandonProcessGroup</key><true/>
<key>SoftResourceLimits</key><dict><key>NumberOfFiles</key><integer>8192</integer></dict>
<key>StandardOutPath</key>{log}
<key>StandardErrorPath</key>{log}
</dict></plist>
"#
    )
}

fn launchctl(args: &[&str]) -> Result<()> {
    let output = Command::new("/bin/launchctl").args(args).output()?;
    let said = String::from_utf8_lossy(&output.stderr);
    ensure!(output.status.success(), "launchctl: {}", said.trim());
    Ok(())
}

fn domain() -> String {
    // SAFETY: it has no preconditions and cannot fail.
    format!("gui/{}", unsafe { libc::getuid() })
}

pub fn is_on(port: u16) -> bool {
    agent(port).is_ok_and(|a| a.is_file())
}

/// Have macOS run `atrium serve` with `args` from now on, and at each login. Answers its log.
pub fn on(port: u16, args: Vec<String>) -> Result<PathBuf> {
    // Of one that is on already, in case it is to be another.
    let _ = off(port);
    let free = (0..50).any(|_| {
        let free = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).is_ok();
        if !free {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        free
    });
    ensure!(
        free,
        "something is using port {port} now. If it is Atrium in a terminal, end it first."
    );
    let program = std::env::current_exe()?.canonicalize()?;
    let program = program.to_str().context("Atrium's path is not text")?;
    let mut command = vec![program.to_string(), "serve".into(), "--at-login".into()];
    command.extend(args);
    let set = ["ATRIUM_KEYS", "LIMINA_VM_LIBRARY"]
        .iter()
        .filter_map(|name| Some((name.to_string(), std::env::var(name).ok()?)))
        .collect::<Vec<_>>();
    let log = home()?.join(format!("Library/Logs/{}.log", label(port)));
    let text = definition(&label(port), &command, &set, &log.to_string_lossy());
    let agent = agent(port)?;
    save_agent(&agent, &text)?;
    if let Err(e) = launchctl(&["bootstrap", &domain(), &agent.to_string_lossy()]) {
        let _ = std::fs::remove_file(&agent);
        return Err(e);
    }
    Ok(log)
}

fn save_agent(path: &Path, text: &str) -> Result<()> {
    // The folder is the system's, and keeps its own permissions.
    let dir = path.parent().context("no folder")?;
    std::fs::create_dir_all(dir)?;
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))
}

/// End it, and no longer start it at login. Answers whether it was on.
pub fn off(port: u16) -> Result<bool> {
    let agent = agent(port)?;
    let was = agent.is_file();
    if was {
        // It may have been ended by hand.
        let _ = launchctl(&["bootout", &format!("{}/{}", domain(), label(port))]);
        std::fs::remove_file(&agent)?;
    }
    Ok(was)
}

/// Another text at each login, and the same until the next.
fn this_login() -> String {
    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        fn SessionGetInfo(session: u32, id: *mut u32, attributes: *mut u32) -> i32;
    }
    let (mut id, mut attributes) = (0, 0);
    // SAFETY: both are written to during the call only; -1 is the session of the caller.
    unsafe { SessionGetInfo(u32::MAX, &mut id, &mut attributes) };
    let mut boot = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut size = size_of::<libc::timeval>();
    // SAFETY: the name is a C string, and `boot` is as large as `size` says.
    unsafe {
        libc::sysctlbyname(
            c"kern.boottime".as_ptr(),
            (&raw mut boot).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    format!("{}/{id}", boot.tv_sec)
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Contents {
    /// The login the VMs were last started at.
    #[serde(default)]
    started: String,
    #[serde(default)]
    vms: BTreeSet<String>,
}

/// The VMs to start at login, by their ids, in `login.toml` beside the keys.
pub struct Chosen {
    path: PathBuf,
    alone: Mutex<()>,
}

impl Chosen {
    pub fn at(path: PathBuf) -> Self {
        Self {
            path,
            alone: Mutex::default(),
        }
    }

    fn read(&self) -> Result<Contents> {
        let reading = || format!("reading {}", self.path.display());
        match std::fs::read_to_string(&self.path) {
            Ok(text) => toml::from_str(&text).with_context(reading),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Contents::default()),
            Err(e) => Err(e).with_context(reading),
        }
    }

    fn change<T>(&self, with: impl FnOnce(&mut Contents) -> T) -> Result<T> {
        let _alone = self.alone.lock().unwrap_or_else(PoisonError::into_inner);
        let mut contents = self.read()?;
        let answer = with(&mut contents);
        save_private(&self.path, toml::to_string(&contents)?.as_bytes())?;
        Ok(answer)
    }

    pub fn has(&self, vm: &str) -> Result<bool> {
        Ok(self.read()?.vms.contains(vm))
    }

    pub fn set(&self, vm: &str, on: bool) -> Result<()> {
        self.change(|c| match on {
            true => c.vms.insert(vm.to_string()),
            false => c.vms.remove(vm),
        })?;
        Ok(())
    }

    /// Those to start now: none if they were at this login already.
    pub fn due(&self) -> Result<BTreeSet<String>> {
        self.due_at(this_login())
    }

    fn due_at(&self, login: String) -> Result<BTreeSet<String>> {
        // Kept before they are started, so that one that brings Atrium down does not do so again.
        self.change(|c| match c.started == login {
            true => BTreeSet::new(),
            false => {
                c.started = login;
                c.vms.clone()
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vms_are_due_once_a_login() {
        let dir = tempfile::tempdir().unwrap();
        let chosen = Chosen::at(dir.path().join("login.toml"));
        for vm in ["a", "b", "c"] {
            chosen.set(vm, true).unwrap();
        }
        chosen.set("b", false).unwrap();
        assert!(chosen.has("a").unwrap() && !chosen.has("b").unwrap());
        let due = |login: &str| Vec::from_iter(chosen.due_at(login.into()).unwrap());
        assert_eq!(due("1/1"), ["a", "c"]);
        assert!(due("1/1").is_empty(), "it was only started again");
        assert_eq!(due("1/2"), ["a", "c"]);
        assert_eq!(this_login(), this_login());
        assert!(!this_login().starts_with("0/"));
    }

    #[test]
    fn what_launchd_is_given_is_what_was_asked() {
        let command = ["/a b/atrium", "serve", "--images", "/R&D <x>"].map(String::from);
        let set = [("ATRIUM_KEYS".to_string(), "/k&k".to_string())];
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().join("x.plist");
        std::fs::write(&at, definition("l", &command, &set, "/log")).unwrap();
        let read = |key: &str| {
            let read = Command::new("/usr/bin/plutil")
                .args(["-extract", key, "raw", "-o", "-"])
                .arg(&at)
                .output()
                .unwrap();
            String::from_utf8(read.stdout).unwrap().trim().to_string()
        };
        assert_eq!(read("ProgramArguments.0"), "/a b/atrium");
        assert_eq!(read("ProgramArguments.3"), "/R&D <x>");
        assert_eq!(read("EnvironmentVariables.ATRIUM_KEYS"), "/k&k");
        assert_eq!(read("KeepAlive.SuccessfulExit"), "false");
        assert_ne!(label(7345), label(7346));
    }
}
