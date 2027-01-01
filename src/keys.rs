// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! The keys that open the HTTP endpoint.
//!
//! A key is 32 random bytes, shown once when it is made. The file keeps its SHA-256, so reading
//! the file does not give a key away; a plain hash is enough for a secret nobody could guess. The
//! file is read at each request, so a key made or revoked in a terminal counts at once.

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// What every key starts with, so one that leaks into a log or a repository can be recognised.
const PREFIX: &str = "atrium_";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Key {
    pub name: String,
    pub created: String,
    hash: String,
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
    pub fn create(&self, name: &str) -> Result<String> {
        let name = name.trim();
        anyhow::ensure!(!name.is_empty(), "a key needs a name");
        let mut keys = self.list()?;
        anyhow::ensure!(
            keys.iter().all(|k| k.name != name),
            "there is already a key named {name:?}: revoke it first, or use another name"
        );
        let secret = format!("{PREFIX}{}", random_token()?);
        keys.push(Key {
            name: name.to_string(),
            created: humantime::format_rfc3339_seconds(SystemTime::now()).to_string(),
            hash: hash(&secret),
        });
        self.save(keys)?;
        Ok(secret)
    }

    pub fn revoke(&self, name: &str) -> Result<()> {
        let mut keys = self.list()?;
        let before = keys.len();
        keys.retain(|k| k.name != name);
        anyhow::ensure!(keys.len() < before, "there is no key named {name:?}");
        self.save(keys)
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

/// Write a file only this user can read, in a folder only they can open.
pub fn save_private(path: &Path, contents: &[u8]) -> Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))?;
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
        let laptop = keys.create("laptop").unwrap();
        let phone = keys.create("phone").unwrap();
        assert_ne!(laptop, phone);
        let key = keys.find(&laptop).unwrap().unwrap();
        assert_eq!(key.name, "laptop");
        assert!(keys.find(&laptop[..laptop.len() - 1]).unwrap().is_none());
        assert!(keys.find(&key.hash).unwrap().is_none(), "the hash opens");

        let text = std::fs::read_to_string(&keys.path).unwrap();
        assert!(!text.contains(&laptop[PREFIX.len()..]));
        let mode = std::fs::metadata(&keys.path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        assert!(keys.create("laptop").is_err(), "a name is one key's");
        keys.revoke("laptop").unwrap();
        assert!(keys.revoke("laptop").is_err());
        assert!(keys.find(&laptop).unwrap().is_none());
        assert!(keys.find(&phone).unwrap().is_some());
        keys.create("laptop").unwrap();
        assert!(!keys.holds(&key).unwrap(), "another key of the same name");
    }

    #[test]
    fn a_damaged_file_is_an_error_and_not_an_empty_one() {
        let dir = tempfile::tempdir().unwrap();
        let keys = Keys::at(dir.path().join("keys.toml"));
        std::fs::write(&keys.path, "key = nonsense").unwrap();
        assert!(keys.find("x").is_err());
        assert!(keys.create("x").is_err(), "it would be written over");
    }
}
