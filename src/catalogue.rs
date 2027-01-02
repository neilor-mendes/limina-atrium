// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! Systems a VM can be made with that need no installing: the distributions' own cloud images, and
//! the disc that tells one who is to sign in to it.
//!
//! An image is downloaded when it is first asked for and kept as a raw disk, which limina copies
//! for each VM. What says it is the right one is the checksum beside it, read over HTTPS each time;
//! so it is as trustworthy as the distribution's server.
//!
//! cloud-init, which all of them have, reads the disc ("NoCloud") the first time the VM starts.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, PoisonError, TryLockError};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha_crypt::{PasswordHasher, ShaCrypt};
use sha2::{Digest, Sha256, Sha512};

use crate::space::{self, Amount};

const GIB: u64 = 1 << 30;

/// limina's agent, and what installs it: from the disc, as limina has the one that suits it.
const AGENT: [&str; 3] = ["limina-agent", "limina-agent.service", "install.sh"];
/// The disc is read-only, so they are copied; not to /run, where nothing may be run.
const INSTALL_AGENT: &str = r#"set -e
disc=$(mktemp -d); to=$(mktemp -d -p /var/tmp)
mount -o ro "$(blkid -L cidata || blkid -L CIDATA)" "$disc"
cp "$disc"/limina-agent "$disc"/limina-agent.service "$disc"/install.sh "$to"
umount "$disc"
chmod +x "$to/limina-agent"
sh "$to/install.sh"
rm -r "$to" "$disc""#;

#[derive(Debug, Serialize)]
pub struct Image {
    pub id: &'static str,
    pub name: &'static str,
    /// The smallest disk it fits on, in bytes.
    pub least: u64,
    #[serde(skip)]
    folder: &'static str,
    #[serde(skip)]
    file: &'static str,
    #[serde(skip)]
    sums: &'static str,
}

pub const IMAGES: &[Image] = &[
    Image {
        id: "debian-13",
        name: "Debian 13",
        least: 3 * GIB,
        folder: "https://cloud.debian.org/images/cloud/trixie/latest/",
        file: "debian-13-genericcloud-arm64.qcow2",
        sums: "SHA512SUMS",
    },
    Image {
        id: "ubuntu-26.04",
        name: "Ubuntu 26.04 LTS",
        least: 4 * GIB,
        folder: "https://cloud-images.ubuntu.com/releases/26.04/release/",
        file: "ubuntu-26.04-server-cloudimg-arm64.img",
        sums: "SHA256SUMS",
    },
    Image {
        id: "fedora-45",
        name: "Fedora 45",
        least: 5 * GIB,
        folder: "https://dl.fedoraproject.org/pub/fedora/linux/releases/45/Cloud/aarch64/images/",
        file: "Fedora-Cloud-Base-Generic-45-1.4.aarch64.qcow2",
        sums: "Fedora-Cloud-45-1.4-aarch64-CHECKSUM",
    },
];

/// Who signs in to a new VM, and what it has from the start.
#[derive(Deserialize)]
pub struct Setup {
    /// One of [`IMAGES`], by its id.
    pub image: String,
    user: String,
    #[serde(default)]
    ssh_key: String,
    /// For its console: SSH takes the key only.
    #[serde(default)]
    password: String,
    /// Separated by spaces.
    #[serde(default)]
    packages: String,
}

impl Setup {
    pub fn check(&self) -> Result<&'static Image> {
        let image = IMAGES.iter().find(|i| i.id == self.image);
        let image = image.with_context(|| format!("There is no system {:?}.", self.image))?;
        let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "_-".contains(c);
        ensure!(
            self.user.len() <= 32
                && self
                    .user
                    .starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
                && self.user.chars().all(plain),
            "A user name has small letters, digits, - and _, and starts with a letter."
        );
        ensure!(self.user != "root", "Choose another user than root.");
        let key = self.ssh_key.trim();
        ensure!(
            !key.is_empty() || !self.password.is_empty(),
            "Give an SSH key or a password, or nobody can sign in."
        );
        let kind = key.split(' ').next().unwrap_or_default();
        ensure!(
            key.is_empty()
                || ["ssh-", "ecdsa-", "sk-"]
                    .iter()
                    .any(|k| kind.starts_with(k))
                    && key.split(' ').nth(1).is_some_and(|k| k.len() > 40)
                    && !key.contains(char::is_control),
            "That is not an SSH public key. It is one line, as in ~/.ssh/id_ed25519.pub."
        );
        for package in self.packages.split_whitespace() {
            let good = |c: char| c.is_ascii_alphanumeric() || ".+_-".contains(c);
            ensure!(
                package.starts_with(|c: char| c.is_ascii_alphanumeric())
                    && package.chars().all(good),
                "{package:?} is not a package's name."
            );
        }
        Ok(image)
    }

    /// What cloud-init is told. JSON is YAML too, and needs no care with what is in the strings.
    fn user_data(&self, agent: bool) -> Result<String> {
        let mut user = json!({
            "name": self.user,
            "shell": "/bin/bash",
            "sudo": "ALL=(ALL) NOPASSWD:ALL",
            "lock_passwd": self.password.is_empty(),
        });
        if !self.password.is_empty() {
            // 16 characters once written, the most there may be: with the library's own longer one,
            // Fedora's chpasswd refuses the hash and nobody can sign in.
            let mut salt = [0; 12];
            getrandom::fill(&mut salt).map_err(|e| anyhow::anyhow!("{e}"))?;
            let hash = ShaCrypt::default().hash_password_with_salt(self.password.as_bytes(), &salt);
            let hash = hash.map_err(|e| anyhow::anyhow!("hashing the password: {e}"))?;
            user["hashed_passwd"] = hash.as_str().into();
        }
        if !self.ssh_key.trim().is_empty() {
            user["ssh_authorized_keys"] = json!([self.ssh_key.trim()]);
        }
        let packages: Vec<&str> = self.packages.split_whitespace().collect();
        // Their kernels are not told of the serial line, so nothing offers a login on it.
        let getty = "serial-getty@ttyAMA0.service";
        let mut run = vec![json!(["systemctl", "enable", "--now", getty])];
        if agent {
            run.push(json!(["sh", "-c", INSTALL_AGENT]));
        }
        let all = json!({
            "users": [user],
            "ssh_pwauth": false,
            "package_update": !packages.is_empty(),
            "packages": packages,
            "runcmd": run,
        });
        Ok(format!("#cloud-config\n{all}\n"))
    }

    /// Make the disc for a VM of that name, with the agent if its files are in `tools`.
    pub fn write_disc(&self, vm: &str, tools: Option<&Path>, to: &Path) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let files = dir.path().join("files");
        std::fs::create_dir(&files)?;
        let mut id = [0; 16];
        getrandom::fill(&mut id).map_err(|e| anyhow::anyhow!("{e}"))?;
        let meta = json!({
            "instance-id": format!("atrium-{:x}", u128::from_be_bytes(id)),
            "local-hostname": host_name(vm),
        });
        std::fs::write(files.join("meta-data"), format!("{meta}\n"))?;
        let tools = tools.filter(|dir| AGENT.iter().all(|file| dir.join(file).is_file()));
        if let Some(dir) = tools {
            for file in AGENT {
                std::fs::copy(dir.join(file), files.join(file))?;
            }
        }
        std::fs::write(files.join("user-data"), self.user_data(tools.is_some())?)?;
        let disc = dir.path().join("setup.iso");
        let made = Command::new("/usr/bin/hdiutil")
            .args(["makehybrid", "-quiet", "-iso", "-joliet"])
            .args(["-default-volume-name", "cidata", "-o"])
            .args([&disc, &files])
            .output()?;
        let said = String::from_utf8_lossy(&made.stderr);
        ensure!(made.status.success(), "making the disc: {}", said.trim());
        let mut out = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(to)?;
        std::io::copy(&mut File::open(disc)?, &mut out)?;
        Ok(())
    }
}

fn host_name(vm: &str) -> String {
    let plain: String = vm
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(63)
        .collect();
    let words: Vec<&str> = plain.split('-').filter(|w| !w.is_empty()).collect();
    match words.join("-") {
        none if none.is_empty() => "vm".into(),
        name => name,
    }
}

fn cache() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("ATRIUM_CACHE") {
        return Ok(dir.into());
    }
    let home = std::env::var_os("HOME").context("there is no $HOME")?;
    Ok(Path::new(&home).join("Library/Caches/Limina Atrium"))
}

/// One at a time: the second of two that want the same image finds it there.
static ALONE: Mutex<()> = Mutex::new(());

/// Atrium's own in the cache: an image, or what is left of one that was being made.
fn is_ours(name: &str) -> bool {
    let end = |rest: &str| rest.ends_with(".raw") || [".download", ".part"].contains(&rest);
    let mut ids = IMAGES
        .iter()
        .filter_map(|image| name.strip_prefix(image.id));
    ids.any(end)
}

/// What the downloaded images take.
pub fn downloaded() -> Result<Amount> {
    Ok(space::files(&cache()?, is_ours))
}

/// Delete them. `false` if one is being downloaded.
pub fn forget() -> Result<bool> {
    let _alone = match ALONE.try_lock() {
        Ok(alone) => alone,
        Err(TryLockError::Poisoned(e)) => e.into_inner(),
        Err(TryLockError::WouldBlock) => return Ok(false),
    };
    let Ok(entries) = std::fs::read_dir(cache()?) else {
        return Ok(true);
    };
    for entry in entries.flatten() {
        if entry.file_name().to_str().is_some_and(is_ours) {
            std::fs::remove_file(entry.path())
                .with_context(|| format!("deleting {}", entry.path().display()))?;
        }
    }
    Ok(true)
}

/// An image as a raw disk, downloaded if the one there is not today's. `say` is told how it goes.
pub fn fetch(image: &Image, say: &dyn Fn(String)) -> Result<PathBuf> {
    let _alone = ALONE.lock().unwrap_or_else(PoisonError::into_inner);
    let dir = cache()?;
    std::fs::create_dir_all(&dir).with_context(|| format!("making {}", dir.display()))?;
    let kept = |name: &str| name.starts_with(&format!("{}-", image.id)) && name.ends_with(".raw");
    let there = || -> Result<Vec<PathBuf>> {
        let all = std::fs::read_dir(&dir)?.flatten();
        let ours = all.filter(|e| e.file_name().to_str().is_some_and(kept));
        Ok(ours.map(|e| e.path()).collect())
    };

    say("Looking for the image".into());
    let sums = curl(&[&format!("{}{}", image.folder, image.sums)]);
    let sum = match sums.and_then(|s| sum_of(&String::from_utf8_lossy(&s), image.file)) {
        Ok(sum) => sum,
        // Without a network, the last one will do.
        Err(e) => return there()?.pop().ok_or(e),
    };
    let raw = dir.join(format!("{}-{}.raw", image.id, &sum[..16]));
    if raw.is_file() {
        return Ok(raw);
    }
    let part = dir.join(format!("{}.download", image.id));
    let made = dir.join(format!("{}.part", image.id));
    let result = (|| {
        download(&format!("{}{}", image.folder, image.file), &part, say)?;
        say("Checking the download".into());
        let found = hash(&part, sum.len())?;
        ensure!(
            found == sum,
            "the download of {} is not what its checksum says. Try again.",
            image.name
        );
        say("Unpacking the image".into());
        to_raw(&part, &made)
    })();
    let _ = std::fs::remove_file(&part);
    if let Err(e) = result {
        let _ = std::fs::remove_file(&made);
        return Err(e);
    }
    for old in there()? {
        let _ = std::fs::remove_file(old);
    }
    std::fs::rename(&made, &raw)?;
    Ok(raw)
}

/// macOS's own, which has the system's certificates and proxies.
fn curl_command() -> Command {
    let mut command = Command::new("/usr/bin/curl");
    command
        .args([
            "-q",
            "-fsSL",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
        ])
        .args(["--connect-timeout", "20", "--speed-limit", "1000"])
        .args(["--speed-time", "60"])
        .stdin(Stdio::null());
    command
}

fn curl(args: &[&str]) -> Result<Vec<u8>> {
    let output = curl_command().args(args).output()?;
    let said = String::from_utf8_lossy(&output.stderr);
    ensure!(output.status.success(), "downloading: {}", said.trim());
    Ok(output.stdout)
}

fn download(url: &str, to: &Path, say: &dyn Fn(String)) -> Result<()> {
    let head = curl(&["-I", url]).unwrap_or_default();
    // The last is the one it was sent on to.
    let size = String::from_utf8_lossy(&head)
        .lines()
        .filter_map(|l| {
            let (name, value) = l.split_once(':')?;
            let ours = name.eq_ignore_ascii_case("content-length");
            value.trim().parse::<u64>().ok().filter(|n| ours && *n > 0)
        })
        .next_back();
    say("Downloading the image".into());
    let _ = std::fs::remove_file(to);
    let mut child = curl_command()
        .arg("-o")
        .args([to.as_os_str(), url.as_ref()])
        .stderr(Stdio::piped())
        .spawn()?;
    while child.try_wait()?.is_none() {
        std::thread::sleep(Duration::from_millis(250));
        if let (Some(size), Ok(now)) = (size, to.metadata()) {
            let percent = (now.len() * 100 / size).min(100);
            say(format!(
                "Downloading the image: {percent}% of {} MB",
                size / 1_000_000
            ));
        }
    }
    let output = child.wait_with_output()?;
    let said = String::from_utf8_lossy(&output.stderr);
    ensure!(output.status.success(), "downloading: {}", said.trim());
    Ok(())
}

/// The checksum of `file` in a list of them, as `sha256sum` writes it or as BSD's `sha256` does.
fn sum_of(list: &str, file: &str) -> Result<String> {
    let sum = list.lines().find_map(|line| {
        if let Some((name, sum)) = line.split_once(") = ") {
            return name.ends_with(&format!("({file}")).then_some(sum);
        }
        let (sum, name) = line.split_once(char::is_whitespace)?;
        (name.trim_start_matches([' ', '*']) == file).then_some(sum)
    });
    let sum = sum.with_context(|| format!("there is no checksum for {file}"))?;
    ensure!(
        [64, 128].contains(&sum.len()) && sum.chars().all(|c| c.is_ascii_hexdigit()),
        "the checksum for {file} is not one"
    );
    Ok(sum.to_lowercase())
}

fn hash(path: &Path, digits: usize) -> Result<String> {
    fn with<D: Digest + Write>(path: &Path) -> Result<Vec<u8>> {
        let mut hash = D::new();
        std::io::copy(&mut File::open(path)?, &mut hash)?;
        Ok(hash.finalize().to_vec())
    }
    let sum = match digits {
        64 => with::<Sha256>(path)?,
        _ => with::<Sha512>(path)?,
    };
    Ok(sum.iter().map(|b| format!("{b:02x}")).collect())
}

/// Write the disk in a qcow2 image out as it is, leaving holes where it is empty. limina grows only
/// a raw one. This reads what the distributions make: nothing encrypted, and no other file needed.
fn to_raw(from: &Path, to: &Path) -> Result<()> {
    let image = File::open(from)?;
    let mut head = [0; 104];
    image.read_exact_at(&mut head, 0)?;
    let u32_at = |at: usize| u32::from_be_bytes(head[at..at + 4].try_into().unwrap());
    let u64_at = |at: usize| u64::from_be_bytes(head[at..at + 8].try_into().unwrap());
    let version = u32_at(4);
    ensure!(
        &head[..4] == b"QFI\xfb" && (version == 2 || version == 3),
        "the image is not a qcow2 one"
    );
    let plain = u64_at(8) == 0 && u32_at(32) == 0 && (version == 2 || u64_at(72) == 0);
    ensure!(plain, "the image is of a kind Atrium cannot unpack");
    let (bits, size) = (u32_at(20), u64_at(24));
    ensure!(
        (9..=21).contains(&bits) && size <= 1 << 40,
        "the image's header is damaged"
    );
    let cluster = 1u64 << bits;
    let table = |at: u64, entries: u64| -> Result<Vec<u64>> {
        let mut bytes = vec![0; entries as usize * 8];
        image.read_exact_at(&mut bytes, at)?;
        let (entries, _) = bytes.as_chunks();
        Ok(entries.iter().map(|e| u64::from_be_bytes(*e)).collect())
    };
    const OFFSET: u64 = 0x00ff_ffff_ffff_fe00;
    let per_table = cluster / 8;
    let first = table(u64_at(40), size.div_ceil(cluster * per_table))?;

    let out = File::create(to)?;
    out.set_len(size)?;
    let mut data = vec![0; cluster as usize];
    let mut packed = Vec::new();
    for (i, entry) in first.iter().enumerate() {
        if entry & OFFSET == 0 {
            continue;
        }
        for (j, entry) in table(entry & OFFSET, per_table)?.into_iter().enumerate() {
            let at = (i as u64 * per_table + j as u64) * cluster;
            if at >= size {
                break;
            }
            if entry >> 62 & 1 == 1 {
                let split = 62 - (bits - 8);
                let start = entry & ((1 << split) - 1);
                let sectors = (entry >> split & ((1 << (bits - 8)) - 1)) + 1;
                packed.resize((sectors * 512 - start % 512) as usize, 0);
                // The last of the image may end before its sector does.
                let mut had = 0;
                while had < packed.len() {
                    match image.read_at(&mut packed[had..], start + had as u64)? {
                        0 => break,
                        n => had += n,
                    }
                }
                let mut unpack = flate2::Decompress::new(false);
                let how = flate2::FlushDecompress::Finish;
                let done = unpack.decompress(&packed[..had], &mut data, how);
                if done.is_err() || unpack.total_out() != cluster {
                    bail!("the image is damaged");
                }
            } else if entry & 1 == 1 || entry & OFFSET == 0 {
                continue;
            } else {
                image.read_exact_at(&mut data, entry & OFFSET)?;
            }
            if data.iter().any(|b| *b != 0) {
                let end = cluster.min(size - at) as usize;
                out.write_all_at(&data[..end], at)?;
            }
        }
    }
    out.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(json: serde_json::Value) -> Setup {
        let mut all = json!({"image": "debian-13", "user": "me", "password": "x"});
        for (name, value) in json.as_object().unwrap() {
            all[name] = value.clone();
        }
        serde_json::from_value(all).unwrap()
    }

    #[test]
    fn a_setup_nobody_could_use_is_refused() {
        let key = format!("ssh-ed25519 {} me@mac", "A".repeat(68));
        for good in [
            json!({}),
            json!({"password": "", "ssh_key": format!("{key}\n"), "packages": " git  g++ "}),
        ] {
            assert_eq!(setup(good).check().unwrap().id, "debian-13");
        }
        for wrong in [
            json!({"image": "x"}),
            json!({"user": ""}),
            json!({"user": "root"}),
            json!({"user": "Me"}),
            json!({"password": ""}),
            json!({"ssh_key": "-----BEGIN OPENSSH PRIVATE KEY-----"}),
            json!({"ssh_key": format!("{key}\nssh-rsa other")}),
            json!({"packages": "git --force-yes"}),
        ] {
            assert!(setup(wrong.clone()).check().is_err(), "{wrong}");
        }
    }

    #[test]
    fn cloud_init_is_told_what_was_asked_and_no_password() {
        let text = setup(json!({"password": "s3cret: '\"", "packages": "git curl"}))
            .user_data(false)
            .unwrap();
        let (head, told) = text.split_once('\n').unwrap();
        let told: serde_json::Value = serde_json::from_str(told).unwrap();
        assert_eq!(head, "#cloud-config");
        assert!(!text.contains("s3cret"));
        let user = &told["users"][0];
        let hash = user["hashed_passwd"].as_str().unwrap();
        let parts: Vec<&str> = hash.split('$').collect();
        assert_eq!((parts[1], parts[3].len(), parts[4].len()), ("6", 16, 86));
        assert_eq!(told["packages"], json!(["git", "curl"]));
        assert_eq!(told["ssh_pwauth"], false);
        for (vm, host) in [("My Box 2!", "my-box-2"), ("é", "vm"), ("a", "a")] {
            assert_eq!(host_name(vm), host);
        }
        let dir = tempfile::tempdir().unwrap();
        let disc = dir.path().join("setup.iso");
        setup(json!({})).write_disc("x", None, &disc).unwrap();
        let has = |disc: &Path, what: &[u8]| {
            let bytes = std::fs::read(disc).unwrap();
            bytes
                .windows(what.len())
                .any(|w| w.eq_ignore_ascii_case(what))
        };
        assert!(has(&disc, b"cidata") && !has(&disc, b"install.sh"));
        // With the agent only if all of it is there.
        for (i, file) in AGENT.iter().enumerate() {
            std::fs::write(dir.path().join(file), "the agent's").unwrap();
            let disc = dir.path().join(format!("{i}.iso"));
            let setup = setup(json!({}));
            setup.write_disc("x", Some(dir.path()), &disc).unwrap();
            assert_eq!(has(&disc, b"the agent's"), i == 2);
            assert_eq!(has(&disc, b"/install.sh"), i == 2);
        }
    }

    #[test]
    fn a_checksum_is_found_in_either_kind_of_list() {
        let sum = "AB".repeat(32);
        for list in [
            format!("{sum} *a.img"),
            format!("x y\n{sum}  a.img\n"),
            format!("# a.img: 5 bytes\nSHA256 (a.img) = {sum}"),
        ] {
            assert_eq!(sum_of(&list, "a.img").unwrap(), sum.to_lowercase());
            assert!(sum_of(&list, "img").is_err());
        }
        assert!(sum_of("zz  a.img", "a.img").is_err());
    }

    #[test]
    fn a_qcow2_image_is_unpacked() {
        const C: usize = 512;
        let packed = {
            let mut pack = flate2::write::DeflateEncoder::new(Vec::new(), Default::default());
            pack.write_all(&[7; C]).unwrap();
            pack.finish().unwrap()
        };
        // The header, the two tables, a plain cluster, and a packed one that ends the file.
        let mut image = vec![0; 4 * C];
        let mut put = |at: usize, bytes: &[u8]| image[at..at + bytes.len()].copy_from_slice(bytes);
        put(0, b"QFI\xfb\0\0\0\x03");
        put(20, &9u32.to_be_bytes());
        put(24, &(5 * C as u64 - 100).to_be_bytes());
        put(36, &1u32.to_be_bytes());
        put(40, &(C as u64).to_be_bytes());
        put(C, &((2 * C as u64) | (1 << 63)).to_be_bytes());
        put(2 * C + 8, &((3 * C as u64) | (1 << 63)).to_be_bytes());
        put(2 * C + 16, &((4 * C as u64) | (1 << 62)).to_be_bytes());
        put(2 * C + 24, &1u64.to_be_bytes());
        put(2 * C + 32, &((3 * C as u64) | (1 << 63)).to_be_bytes());
        put(3 * C, &[9; C]);
        image.extend(&packed);
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("q"), dir.path().join("r"));
        std::fs::write(&from, &image).unwrap();
        to_raw(&from, &to).unwrap();
        let want = [
            vec![0; C],
            vec![9; C],
            vec![7; C],
            vec![0; C],
            vec![9; C - 100],
        ]
        .concat();
        assert!(std::fs::read(&to).unwrap() == want);
        // One that needs another file.
        image[15] = 1;
        std::fs::write(&from, &image).unwrap();
        assert!(to_raw(&from, &to).is_err());
    }
}
