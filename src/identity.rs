// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! Who this Atrium is on a network: a certificate it makes for itself, once.
//!
//! No authority vouches for it. Whoever connects compares its fingerprint with the one shown on
//! this Mac, and from then on knows it by that; so it stays the same whatever address the Mac has.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use rcgen::{CertificateParams, DnType, ExtendedKeyUsagePurpose, KeyPair};
use rustls::ServerConfig;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use sha2::{Digest, Sha256};

use crate::keys::save_private;

const YEARS: i64 = 10;

pub struct Identity {
    certificate: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
}

/// Beside the keys.
pub fn path(keys: &Path) -> PathBuf {
    keys.with_file_name("identity.pem")
}

impl Identity {
    /// The identity kept at `path`, made now if there is none. `name` is the Mac's.
    pub fn at(path: &Path, name: &str) -> Result<Self> {
        let pem = match std::fs::read(path) {
            Ok(pem) => pem,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let pem = make(name)?;
                save_private(path, pem.as_bytes())?;
                pem.into_bytes()
            }
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        // Not replaced when it is damaged: those who know this Mac by it would be alarmed.
        let damaged = || format!("{} is damaged", path.display());
        Ok(Self {
            certificate: CertificateDer::from_pem_slice(&pem).with_context(damaged)?,
            key: PrivateKeyDer::from_pem_slice(&pem).with_context(damaged)?,
        })
    }

    pub fn fingerprint(&self) -> String {
        fingerprint(&self.certificate)
    }

    pub fn server_config(&self) -> Result<Arc<ServerConfig>> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(vec![self.certificate.clone()], self.key.clone_key())?;
        // Over HTTP/2 a browser cannot open the console's WebSocket here.
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(config))
    }
}

/// SHA-256 of a certificate, written as browsers show it.
pub fn fingerprint(certificate: &[u8]) -> String {
    let bytes = Sha256::digest(certificate);
    let hex: Vec<String> = bytes.iter().map(|b| format!("{b:02X}")).collect();
    hex.join(":")
}

fn make(name: &str) -> Result<String> {
    // A host name is letters, digits and hyphens; a Mac can be called anything.
    let host: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(60)
        .collect();
    let mut names = vec!["atrium.local".to_string()];
    if !host.is_empty() {
        names.insert(0, format!("{host}.local"));
    }
    let mut params = CertificateParams::new(names)?;
    params
        .distinguished_name
        .push(DnType::CommonName, format!("Atrium on {host}"));
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let now = time::OffsetDateTime::now_utc();
    params.not_before = now - time::Duration::days(1);
    params.not_after = now + time::Duration::days(365 * YEARS);
    let key = KeyPair::generate()?;
    let certificate = params.self_signed(&key)?;
    Ok(format!("{}{}", certificate.pem(), key.serialize_pem()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn it_is_made_once_kept_private_and_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = path(&dir.path().join("keys.toml"));
        let first = Identity::at(&path, "Ana's Mac é").unwrap().fingerprint();
        assert_eq!(first.len(), 32 * 3 - 1);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let again = Identity::at(&path, "another name").unwrap();
        assert_eq!(again.fingerprint(), first);
        again.server_config().unwrap();

        std::fs::write(&path, "junk").unwrap();
        assert!(Identity::at(&path, "x").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"junk");
    }
}
