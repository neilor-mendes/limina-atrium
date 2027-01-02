// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva
// Carried over from limina and cut down for Atrium.

//! The limina VMs on this Mac: which there are and what each is doing.
//!
//! limina's own code for this is in a binary, so it cannot be depended on. This is the part of it
//! Atrium needs, from `crates/limina/src/vmlib/{bundle,runtime,resume}.rs`,
//! `crates/limina/src/runtime_ctl.rs` and `crates/limina-debug/src/wire.rs` at b0f2aa44. It only
//! reads; `crate::control` starts and stops, and `crate::settings` changes a definition.

use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

const BUNDLE_EXT: &str = "liminavm";

/// How long a supervisor gets to say what its VM is doing. It answers in milliseconds.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(1);

fn app_support_dir() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    home.unwrap_or_default()
        .join("Library/Application Support/Limina")
}

/// Where limina keeps its VMs: `$LIMINA_VM_LIBRARY`, else `[library] path` in its config, else
/// the default. Read each time, since the config can change while Atrium runs.
pub fn library_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("LIMINA_VM_LIBRARY") {
        return PathBuf::from(dir);
    }
    let config = std::env::var_os("LIMINA_CONFIG")
        .map_or_else(|| app_support_dir().join("config.toml"), PathBuf::from);
    configured_library(&config).unwrap_or_else(|| app_support_dir().join("VMs"))
}

/// Where limina keeps what the user agreed to, by VM: with a library that is its own.
pub fn approvals() -> PathBuf {
    match std::env::var_os("LIMINA_VM_LIBRARY") {
        Some(library) => PathBuf::from(library).join(".approvals.toml"),
        None => app_support_dir().join("approvals.toml"),
    }
}

fn configured_library(config: &Path) -> Option<PathBuf> {
    let table: toml::Table = std::fs::read_to_string(config).ok()?.parse().ok()?;
    let path = PathBuf::from(table.get("library")?.get("path")?.as_str()?);
    path.is_absolute().then_some(path)
}

/// The settings of `vm.toml` Atrium shows. What else is in it is limina's business.
#[derive(Debug, Deserialize)]
struct Definition {
    identity: Identity,
    hardware: Hardware,
}

#[derive(Debug, Deserialize)]
struct Identity {
    name: Option<String>,
    uuid: String,
}

#[derive(Debug, Deserialize)]
struct Hardware {
    cpus: u32,
    memory: String,
}

/// What a VM is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum State {
    Stopped,
    /// Stopped, with a session its next start resumes.
    Suspended,
    Running,
    /// The Mac has no room for what the guest writes to its disk.
    PausedDiskFull,
    /// Suspended, with its window still waiting on the Mac.
    Parked,
    Stopping,
    /// Its session is being written, or its guest asked to go quiet for that.
    Suspending,
}

/// What a running VM costs the Mac.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Usage {
    /// Memory of the Mac: the guest's, and what it takes to run it. It can be more than the VM's.
    pub held_mib: u64,
    /// Memory the guest says its programs use, out of the VM's.
    pub in_use_mib: Option<u64>,
    /// Thousandths of the whole Mac.
    pub cpu_permille: u32,
}

/// What the agent in a VM says of its guest.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Guest {
    /// `None` while none is connected.
    pub agent: Option<Agent>,
    pub hostname: Option<String>,
    pub kernel: Option<String>,
    pub disks: Vec<GuestDisk>,
    pub nics: Vec<GuestNic>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Agent {
    /// As `limina-agent/0.7.0`.
    pub name: String,
    /// Beside the one that limina has: `current`, `other`, which limina can replace, `old`, which it
    /// cannot, or `unknown`.
    pub standing: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GuestDisk {
    pub mount: String,
    pub used_mib: u64,
    pub total_mib: u64,
    /// How much of its disk, beside it, it could grow into.
    pub room_mib: Option<u64>,
    /// Why it cannot be grown into that from here.
    pub stuck: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GuestNic {
    pub name: String,
    pub addresses: Vec<String>,
}

impl Guest {
    /// Fold in one line of limina's, if it is about the guest.
    fn apply(guest: &mut Option<Self>, key: &str, value: &str) {
        if !matches!(
            key,
            "agent"
                | "guest-hostname"
                | "guest-kernel"
                | "guest-disks"
                | "guest-room"
                | "guest-nics"
        ) {
            return;
        }
        let guest = guest.get_or_insert_default();
        let text = || Some(value.to_string()).filter(|v| v != "none");
        let items = || value.split('\t').filter(|v| *v != "none");
        match key {
            "agent" => {
                guest.agent = value.split_once(' ').map(|(standing, name)| Agent {
                    name: name.into(),
                    standing: standing.into(),
                });
            }
            "guest-hostname" => guest.hostname = text(),
            "guest-kernel" => guest.kernel = text(),
            "guest-disks" => {
                let disk = |item: &str| {
                    let mut parts = item.splitn(3, ' ');
                    Some(GuestDisk {
                        used_mib: parts.next()?.parse().ok()?,
                        total_mib: parts.next()?.parse().ok()?,
                        mount: parts.next()?.into(),
                        room_mib: None,
                        stuck: None,
                    })
                };
                guest.disks = items().filter_map(disk).collect();
            }
            // By a disk's place in the line before.
            "guest-room" => {
                for item in items() {
                    let mut parts = item.splitn(3, ' ');
                    let mut next = || parts.next().unwrap_or_default();
                    let (n, mib, why) = (next().parse::<usize>(), next().parse(), next());
                    if let (Ok(n), Ok(mib)) = (n, mib)
                        && let Some(disk) = guest.disks.get_mut(n)
                    {
                        disk.room_mib = Some(mib);
                        disk.stuck = Some(why.to_string()).filter(|w| !w.is_empty());
                    }
                }
            }
            _ => {
                let nic = |item: &str| {
                    let (name, all) = item.split_once('=')?;
                    let addresses = all.split(',').filter(|a| !a.is_empty());
                    Some(GuestNic {
                        name: name.into(),
                        addresses: addresses.map(Into::into).collect(),
                    })
                };
                guest.nics = items().filter_map(nic).collect();
            }
        }
    }
}

/// What a supervisor says of its VM.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Told {
    parked: bool,
    stopping: bool,
    disk_full: bool,
    suspending: bool,
    display: bool,
    ssh_port: Option<u16>,
    address: Option<String>,
    more_addresses: Vec<Option<String>>,
    usage: Option<Usage>,
    guest: Option<Guest>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Vm {
    /// The definition's UUID, the same whatever the VM is called or wherever it is moved. `None`
    /// when the definition cannot be read, and then nothing can be asked of the VM.
    pub id: Option<String>,
    pub name: String,
    pub state: State,
    /// Which Linux it runs, as "Debian 13". limina learns it from the guest and keeps it with the
    /// VM; `None` until it has, or from a limina that does not.
    pub system: Option<String>,
    /// It is up and has a display to show.
    pub screen: bool,
    pub cpus: Option<u32>,
    pub memory: Option<String>,
    pub ssh_port: Option<u16>,
    pub address: Option<String>,
    /// On the networks after the first, in their order.
    pub more_addresses: Vec<Option<String>>,
    pub usage: Option<Usage>,
    /// `None` when it is not up, or from a limina that does not say.
    pub guest: Option<Guest>,
    /// Why the definition cannot be read.
    pub problem: Option<String>,
    #[serde(skip)]
    pub path: PathBuf,
    /// Its supervisor, while it has one; 0 when the pidfile does not say.
    #[serde(skip)]
    pub pid: Option<i32>,
}

/// Every VM in `library`, by name. No library is one with nothing in it yet.
pub fn list(library: &Path) -> Result<Vec<Vm>> {
    let entries = match std::fs::read_dir(library) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", library.display())),
    };
    let mut vms: Vec<Vm> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir() && p.extension().is_some_and(|e| e == BUNDLE_EXT))
        .map(|p| read(&p))
        .collect();
    vms.sort_by_key(|vm| vm.name.to_lowercase());
    Ok(vms)
}

/// The VM in the bundle at `path`, as it is now.
pub fn read(path: &Path) -> Vm {
    let definition = std::fs::read_to_string(path.join("vm.toml"))
        .context("vm.toml cannot be read")
        .and_then(|t| toml::from_str::<Definition>(&t).context("vm.toml does not parse"));
    let folder = path.file_stem().unwrap_or_default().to_string_lossy();
    let pid = supervisor(path);
    let told = pid.map(|pid| ask(pid).unwrap_or_default());
    let state = state(told.as_ref(), has_session(path));
    let told = told.unwrap_or_default();
    let mut vm = Vm {
        id: None,
        name: folder.into_owned(),
        state,
        system: system(path),
        screen: told.display,
        cpus: None,
        memory: None,
        ssh_port: told.ssh_port,
        address: told.address,
        more_addresses: told.more_addresses,
        usage: told.usage,
        guest: told.guest,
        problem: None,
        path: path.to_path_buf(),
        pid,
    };
    match definition {
        Ok(d) => {
            vm.id = Some(d.identity.uuid);
            if let Some(name) = d.identity.name.filter(|n| !n.is_empty()) {
                vm.name = name;
            }
            vm.cpus = Some(d.hardware.cpus);
            vm.memory = Some(d.hardware.memory);
        }
        Err(e) => vm.problem = Some(format!("{e:#}")),
    }
    vm
}

/// What limina learned the VM in `bundle` runs.
pub fn system(bundle: &Path) -> Option<String> {
    #[derive(Deserialize)]
    struct Learned {
        system: Option<String>,
    }
    let text = std::fs::read_to_string(bundle.join("state.toml")).ok()?;
    let system = toml::from_str::<Learned>(&text).ok()?.system?;
    (!system.trim().is_empty()).then_some(system)
}

fn state(up: Option<&Told>, session: bool) -> State {
    match up {
        Some(t) if t.stopping => State::Stopping,
        Some(t) if t.parked => State::Parked,
        Some(t) if t.disk_full => State::PausedDiskFull,
        Some(t) if t.suspending => State::Suspending,
        // A session on disk under a live supervisor is one it is writing, or has just resumed.
        Some(_) => State::Running,
        None if session => State::Suspended,
        None => State::Stopped,
    }
}

/// Whether there is a suspended session: its snapshot, or one that has not got its name yet.
pub fn has_session(bundle: &Path) -> bool {
    let run = bundle.join("run");
    ["snapshot.bin", "snapshot.bin.new"]
        .iter()
        .any(|n| run.join(n).exists())
}

/// Who holds the VM's run lock. The lock is what says a VM is up: the kernel lets go of it
/// however its supervisor ends. The pidfile only says who that is.
fn supervisor(bundle: &Path) -> Option<i32> {
    let run = bundle.join("run");
    // No lock file: never started.
    let lock = File::open(run.join("lock")).ok()?;
    // SAFETY: the descriptor is open for as long as `lock` lives. A lock taken here is let go of
    // when it is closed, at the end of this function.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0 {
        return None;
    }
    let pid = std::fs::read_to_string(run.join("supervisor.pid")).ok();
    Some(pid.and_then(|p| p.trim().parse().ok()).unwrap_or(0))
}

/// Ask the supervisor `pid` about its VM, on the socket it answers other processes of this user.
fn ask(pid: i32) -> Result<Told> {
    anyhow::ensure!(pid > 0, "no pid to ask");
    let mut told = Told::default();
    for line in request(&socket(pid), "info")? {
        told.apply(&line);
    }
    Ok(told)
}

/// Where the supervisor `pid` answers about its VM, and hands out its serial line.
pub fn socket(pid: i32) -> PathBuf {
    std::env::temp_dir().join(format!("limina-vm-{pid}.sock"))
}

/// Where it takes `limina debug`'s requests.
pub fn debug_socket(pid: i32) -> PathBuf {
    std::env::temp_dir().join(format!("limina-debug-{pid}.sock"))
}

/// Ask what `limina debug` would of the supervisor `pid`.
pub fn debug(pid: i32, what: &str) -> Result<Vec<String>> {
    request(&debug_socket(pid), what)
}

/// One request, and the lines of its answer: they end with `ok`, or with why not.
fn request(socket: &Path, what: &str) -> Result<Vec<String>> {
    let mut stream = UnixStream::connect(socket).context("the VM does not answer")?;
    stream.set_read_timeout(Some(ANSWER_TIMEOUT))?;
    stream.set_write_timeout(Some(ANSWER_TIMEOUT))?;
    stream.write_all(format!("{what}\n").as_bytes())?;
    let mut answer = Vec::new();
    for line in BufReader::new(stream).lines() {
        let line = line?;
        if line == "ok" {
            return Ok(answer);
        }
        if let Some(why) = line.strip_prefix("err ") {
            anyhow::bail!("{why}");
        }
        answer.push(line);
    }
    anyhow::bail!("the answer ended early")
}

/// An address, where the value is one and not why there is none.
fn address(value: &str) -> Option<String> {
    let address = value.parse::<std::net::Ipv4Addr>().ok();
    address.map(|a| a.to_string())
}

impl Told {
    /// Fold in one line of the answer. One this build does not know is a newer limina's.
    fn apply(&mut self, line: &str) {
        let Some((key, value)) = line.split_once(' ') else {
            return;
        };
        let value = value.trim();
        match key {
            // A limina from before `display` shows only what is in a window.
            "window" | "display" => self.display |= value == "yes",
            "parked" => self.parked = value == "yes",
            "stopping" => self.stopping = value == "yes",
            "suspending" => self.suspending = value == "yes",
            "disk-full" => self.disk_full = value == "yes",
            "ssh-port" => self.ssh_port = value.parse().ok(),
            "address" => self.address = address(value),
            _ if key.starts_with("address-") => {
                let nic = key["address-".len()..].parse::<usize>().unwrap_or(0);
                if (2..=64).contains(&nic) {
                    let len = self.more_addresses.len().max(nic - 1);
                    self.more_addresses.resize(len, None);
                    self.more_addresses[nic - 2] = address(value);
                }
            }
            "mem-held-mib" => {
                if let Ok(held) = value.parse() {
                    self.usage.get_or_insert_default().held_mib = held;
                }
            }
            "mem-in-use-mib" => {
                if let Some(usage) = &mut self.usage {
                    usage.in_use_mib = value.parse().ok();
                }
            }
            "cpu-permille" => {
                self.usage.get_or_insert_default().cpu_permille = value.parse().unwrap_or(0);
            }
            _ => Guest::apply(&mut self.guest, key, value),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn what_an_agent_says_of_its_guest_is_read() {
        let mut told = Told::default();
        told.apply("ssh-port 2222");
        assert_eq!(told.guest, None, "a limina from before says nothing");
        for line in [
            "agent none",
            "guest-hostname none",
            "guest-disks none",
            "guest-nics none",
        ] {
            told.apply(line);
        }
        assert_eq!(told.guest, Some(Guest::default()));
        for line in [
            "agent other limina-agent/0.7.0",
            "guest-hostname web",
            "guest-kernel 6.12.1",
            "guest-disks 700 8000 /\t5 bad /x\t1 2 /my data",
            "guest-room 1 9 swap is in between\t0 24000 \t7 1 \tx",
            "guest-nics eth0=10.0.2.15,fd00::1\teth1=",
        ] {
            told.apply(line);
        }
        let guest = told.guest.unwrap();
        let agent = guest.agent.unwrap();
        assert_eq!(
            (agent.name.as_str(), agent.standing.as_str()),
            ("limina-agent/0.7.0", "other")
        );
        let disks: Vec<_> = (guest.disks.iter())
            .map(|d| (d.mount.as_str(), d.used_mib, d.total_mib))
            .collect();
        assert_eq!(disks, [("/", 700, 8000), ("/my data", 1, 2)]);
        let room: Vec<_> = (guest.disks.iter())
            .map(|d| (d.room_mib, d.stuck.as_deref()))
            .collect();
        let swap = Some("swap is in between");
        assert_eq!(room, [(Some(24000), None), (Some(9), swap)]);
        assert_eq!(guest.nics[0].addresses, ["10.0.2.15", "fd00::1"]);
        assert!(guest.nics[1].addresses.is_empty());
    }

    #[test]
    fn a_vm_has_a_screen_in_a_window_or_when_limina_says_it_has_a_display() {
        for (answer, screen) in [
            (&["window yes"][..], true),
            (&["window no"], false),
            (&["window yes", "display yes"], true),
            (&["window no", "display yes"], true),
            (&["window no", "display no"], false),
        ] {
            let mut told = Told::default();
            answer.iter().for_each(|line| told.apply(line));
            assert_eq!(told.display, screen, "{answer:?}");
        }
    }

    /// A bundle named `folder` in `library`, with a definition limina would write.
    pub(crate) fn bundle(library: &Path, folder: &str, uuid: &str) -> PathBuf {
        let path = library.join(format!("{folder}.liminavm"));
        std::fs::create_dir_all(path.join("run")).unwrap();
        let toml = format!(
            "config_version = 1\n[identity]\nuuid = \"{uuid}\"\n[hardware]\ncpus = 4\n\
             memory = \"8G\"\nsnd = true\n"
        );
        std::fs::write(path.join("vm.toml"), toml).unwrap();
        path
    }

    #[test]
    fn a_vm_runs_what_limina_learned_it_does() {
        let lib = tempfile::tempdir().unwrap();
        let path = bundle(lib.path(), "a", "u-a");
        assert_eq!(read(&path).system, None);
        let state = path.join("state.toml");
        std::fs::write(&state, "guest_pointer = true\n").unwrap();
        assert_eq!(read(&path).system, None);
        std::fs::write(&state, "system = \"Debian 13\"\n[window]\nframe = [1.0]\n").unwrap();
        assert_eq!(read(&path).system.as_deref(), Some("Debian 13"));
        std::fs::write(&state, "system = ").unwrap();
        assert_eq!(read(&path).system, None);
    }

    #[test]
    fn the_library_is_read_by_name_and_a_broken_definition_is_still_a_vm() {
        let lib = tempfile::tempdir().unwrap();
        bundle(lib.path(), "zeta", "u-z");
        let named = bundle(lib.path(), "one", "u-1");
        let text = std::fs::read_to_string(named.join("vm.toml")).unwrap();
        let text = text.replace("[identity]", "[identity]\nname = \"Alpha\"");
        std::fs::write(named.join("vm.toml"), text).unwrap();
        std::fs::create_dir(lib.path().join("middle.liminavm")).unwrap();
        std::fs::create_dir(lib.path().join("not-a-vm")).unwrap();

        let vms = list(lib.path()).unwrap();
        let names: Vec<&str> = vms.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(names, ["Alpha", "middle", "zeta"]);
        assert_eq!(vms[0].id.as_deref(), Some("u-1"));
        assert_eq!(vms[0].memory.as_deref(), Some("8G"));
        assert!(vms[1].id.is_none() && vms[1].problem.is_some());
        assert!(list(&lib.path().join("nowhere")).unwrap().is_empty());
    }

    #[test]
    fn the_lock_says_a_vm_is_up_and_not_the_pidfile() {
        let lib = tempfile::tempdir().unwrap();
        let path = bundle(lib.path(), "vm", "u");
        std::fs::write(path.join("run/supervisor.pid"), "999999\n").unwrap();
        assert_eq!(read(&path).state, State::Stopped);
        let lock = File::create(path.join("run/lock")).unwrap();
        assert_eq!(read(&path).state, State::Stopped, "a lock nobody holds");
        std::fs::write(path.join("run/snapshot.bin"), "").unwrap();
        assert_eq!(read(&path).state, State::Suspended);
        lock.lock().unwrap();
        let vm = read(&path);
        assert_eq!((vm.state, vm.pid), (State::Running, Some(999999)));
    }

    #[test]
    fn a_supervisors_answer_is_folded_in_and_unknown_lines_are_passed_over() {
        let mut told = Told::default();
        for line in [
            "ssh-port 2223",
            "parked no",
            "stopping yes",
            "address 192.168.64.7",
            "address-3 10.0.0.7",
            "address-2 failed no such interface",
            "address-1 10.0.0.1",
            "address-999999999 10.0.0.1",
            "mem-held-mib 512",
            "mem-in-use-mib 300",
            "cpu-permille 40",
            "something-new 1",
            "oneword",
        ] {
            told.apply(line);
        }
        assert_eq!(told.ssh_port, Some(2223));
        assert_eq!(told.address.as_deref(), Some("192.168.64.7"));
        assert_eq!(told.more_addresses, [None, Some("10.0.0.7".to_string())]);
        assert_eq!(
            told.usage,
            Some(Usage {
                held_mib: 512,
                in_use_mib: Some(300),
                cpu_permille: 40
            })
        );
        // A guest that does not say, or no longer does.
        told.apply("mem-in-use-mib none");
        assert_eq!(told.usage.as_ref().unwrap().in_use_mib, None);
        assert_eq!(state(Some(&told), false), State::Stopping);
        let mut idle = Told::default();
        idle.apply("mem-held-mib none");
        idle.apply("mem-in-use-mib none");
        idle.apply("address none");
        assert_eq!(idle, Told::default());
    }
}
