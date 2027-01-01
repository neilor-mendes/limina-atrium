// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! The keys that open the HTTP endpoint.
//!
//! A key is 32 random bytes, shown once when it is made. The file keeps its SHA-256, so reading
//! the file does not give a key away; a plain hash is enough for a secret nobody could guess. The
//! file is read at each request, so a key made or revoked in a terminal counts at once.

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::access::Role;

/// What every key starts with, so one that leaks into a log or a repository can be recognised.
const PREFIX: &str = "atrium_";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Key {
    pub name: String,
    pub created: String,
    /// Those made before there were roles could do everything.
    #[serde(default = "everything")]
    pub role: Role,
    hash: String,
}

fn everything() -> Role {
    Role::Administrator
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Contents {
    #[serde(default, rename = "key")]
    keys: Vec<Key>,
}

#[derive(Debug, Clone)]
pub struct Keys {
    path: PathBuf,
}

/// 32 random bytes, as text that can go in a header or a cookie.
pub fn random_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("no random bytes: {e}"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

pub fn hash(secret: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(secret))
}

impl Keys {
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// `$ATRIUM_KEYS`, or beside Atrium's other files.
    pub fn default_path() -> PathBuf {
        std::env::var_os("ATRIUM_KEYS").map_or_else(
            || {
                let home = std::env::var_os("HOME").map(PathBuf::from);
                home.unwrap_or_default()
                    .join("Library/Application Support/Limina Atrium/keys.toml")
            },
            PathBuf::from,
        )
    }

    pub fn list(&self) -> Result<Vec<Key>> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", self.path.display())),
        };
        let contents: Contents =
            toml::from_str(&text).with_context(|| format!("reading {}", self.path.display()))?;
        Ok(contents.keys)
    }

    /// Make a key called `name` and return it: the only time it can be seen.
    pub fn create(&self, name: &str, role: Role) -> Result<String> {
        let name = name.trim();
        anyhow::ensure!(!name.is_empty(), "a key needs a name");
        anyhow::ensure!(
            name.len() <= 100 && !name.chars().any(char::is_control),
            "a key's name is one line of up to 100 characters"
        );
        let _alone = self.alone()?;
        let mut keys = self.list()?;
        anyhow::ensure!(
            keys.iter().all(|k| k.name != name),
            "there is already a key named {name:?}: revoke it first, or use another name"
        );
        let secret = format!("{PREFIX}{}", random_token()?);
        keys.push(Key {
            name: name.to_string(),
            created: humantime::format_rfc3339_seconds(SystemTime::now()).to_string(),
            role,
            hash: hash(&secret),
        });
        self.save(keys)?;
        Ok(secret)
    }

    /// Take a key back. With `keep`, not the last administrator's: nobody could then make another
    /// but in a terminal on this Mac.
    pub fn revoke(&self, name: &str, keep: bool) -> Result<()> {
        self.change(name, keep, |keys| keys.retain(|k| k.name != name))
    }

    /// Give a key another role, which signs out the browsers that use it. `keep` as in
    /// [`Self::revoke`].
    pub fn set_role(&self, name: &str, role: Role, keep: bool) -> Result<()> {
        self.change(name, keep, |keys| {
            let named = keys.iter_mut().filter(|k| k.name == name);
            named.for_each(|k| k.role = role);
        })
    }

    fn change(&self, name: &str, keep: bool, with: impl FnOnce(&mut Vec<Key>)) -> Result<()> {
        let _alone = self.alone()?;
        let mut keys = self.list()?;
        let known = keys.iter().any(|k| k.name == name);
        anyhow::ensure!(known, "there is no key named {name:?}");
        with(&mut keys);
        anyhow::ensure!(
            !keep || keys.iter().any(|k| k.role == Role::Administrator),
            "{name} is the only administrator's key. Make another one first."
        );
        self.save(keys)
    }

    /// Hold off other changes, this process's and a terminal's, for as long as the answer lives:
    /// two at once would otherwise lose one, as a key that was just revoked.
    fn alone(&self) -> Result<std::fs::File> {
        let path = self.path.with_extension("lock");
        make_private_dir(&path)?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        file.lock()?;
        Ok(file)
    }

    /// The key `secret` is, if it is one.
    pub fn find(&self, secret: &str) -> Result<Option<Key>> {
        let given = hash(secret);
        Ok(self
            .list()?
            .into_iter()
            .find(|k| bool::from(k.hash.as_bytes().ct_eq(given.as_bytes()))))
    }

    /// Whether `key` is still one: neither revoked nor replaced under the same name.
    pub fn holds(&self, key: &Key) -> Result<bool> {
        Ok(self.list()?.contains(key))
    }

    fn save(&self, keys: Vec<Key>) -> Result<()> {
        save_private(&self.path, toml::to_string(&Contents { keys })?.as_bytes())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Make the folder `path` is in, for this user only, and answer it.
fn make_private_dir(path: &Path) -> Result<&Path> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

/// Write a file only this user can read, in a folder only they can open.
pub fn save_private(path: &Path, contents: &[u8]) -> Result<()> {
    let dir = make_private_dir(path)?;
    // Beside it and renamed over it, so a reader never meets half a file. Private from the
    // moment it is made: `tempfile` creates with mode 0600.
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(contents)?;
    file.as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.persist(path)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_opens_until_it_is_revoked_and_is_not_in_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let keys = Keys::at(dir.path().join("new/keys.toml"));
        assert!(keys.find("").unwrap().is_none());
        let laptop = keys.create("laptop", Role::Administrator).unwrap();
        let phone = keys.create("phone", Role::Administrator).unwrap();
        assert_ne!(laptop, phone);
        let key = keys.find(&laptop).unwrap().unwrap();
        assert_eq!(key.name, "laptop");
        assert!(keys.find(&laptop[..laptop.len() - 1]).unwrap().is_none());
        assert!(keys.find(&key.hash).unwrap().is_none(), "the hash opens");

        let text = std::fs::read_to_string(&keys.path).unwrap();
        assert!(!text.contains(&laptop[PREFIX.len()..]));
        let mode = std::fs::metadata(&keys.path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        assert!(
            keys.create("laptop", Role::Administrator).is_err(),
            "a name is one key's"
        );
        keys.revoke("laptop", false).unwrap();
        assert!(keys.revoke("laptop", false).is_err());
        assert!(keys.find(&laptop).unwrap().is_none());
        assert!(keys.find(&phone).unwrap().is_some());
        keys.create("laptop", Role::Administrator).unwrap();
        assert!(!keys.holds(&key).unwrap(), "another key of the same name");
    }

    #[test]
    fn a_damaged_file_is_an_error_and_not_an_empty_one() {
        let dir = tempfile::tempdir().unwrap();
        let keys = Keys::at(dir.path().join("keys.toml"));
        std::fs::write(&keys.path, "key = nonsense").unwrap();
        assert!(keys.find("x").is_err());
        assert!(
            keys.create("x", Role::Administrator).is_err(),
            "it would be written over"
        );
    }

    #[test]
    fn a_key_from_before_roles_is_an_administrators() {
        let dir = tempfile::tempdir().unwrap();
        let keys = Keys::at(dir.path().join("keys.toml"));
        let old = format!(
            "[[key]]\nname = \"old\"\ncreated = \"x\"\nhash = \"{}\"\n",
            hash("s")
        );
        std::fs::write(&keys.path, old).unwrap();
        let key = keys.find("s").unwrap().unwrap();
        assert_eq!(key.role, Role::Administrator);
        keys.create("new", Role::Viewer).unwrap();
        assert!(keys.holds(&key).unwrap(), "its browsers stay signed in");
    }

    #[test]
    fn the_last_administrator_stays_one() {
        let dir = tempfile::tempdir().unwrap();
        let keys = Keys::at(dir.path().join("keys.toml"));
        keys.create("a", Role::Administrator).unwrap();
        let secret = keys.create("b", Role::Viewer).unwrap();
        assert!(keys.revoke("a", true).is_err());
        assert!(keys.set_role("a", Role::Operator, true).is_err());
        let b = keys.find(&secret).unwrap().unwrap();
        keys.set_role("b", Role::Administrator, true).unwrap();
        assert!(!keys.holds(&b).unwrap(), "it signs in anew");
        keys.revoke("a", true).unwrap();
        // In a terminal, where another can always be made.
        keys.revoke("b", false).unwrap();
        assert!(keys.set_role("b", Role::Viewer, false).is_err());
    }

    #[test]
    fn changes_made_at_once_are_all_kept() {
        let dir = tempfile::tempdir().unwrap();
        let keys = Keys::at(dir.path().join("keys.toml"));
        std::thread::scope(|s| {
            for i in 0..16 {
                let keys = &keys;
                s.spawn(move || keys.create(&i.to_string(), Role::Viewer).unwrap());
            }
        });
        assert_eq!(keys.list().unwrap().len(), 16);
    }
}
