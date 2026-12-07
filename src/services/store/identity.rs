//! The client's two certificate/key pairs, P-256 and ML-DSA-87, kept as PEMs next to the document.
//!
//! Outside `settings.json` on purpose: a document that fails to parse can fall back to defaults
//! without silently discarding the identity every host has pinned.
use std::path::Path;
use std::sync::{Mutex, OnceLock, PoisonError};

use anyhow::{Context, Result};
use punktfunk_core::quic::endpoint;

/// Loads the P-256 identity, generating and writing one on first run, or when the pair on disk
/// cannot be used at all. A file that exists but can't be read is an error, and the pair
/// stays: a new one would need pairing again on every host.
pub fn load_or_create_identity() -> Result<(String, String)> {
    identity_in(&super::app_dir(), P256)
}

/// This TV's ML-DSA-87 identity, made and kept beside the P-256 one by the same rules. A host
/// holds it as this TV's pin once it answered the offer. Read once a process: a failure is
/// asked again next time.
pub fn load_or_create_pq_identity() -> Result<&'static (String, String)> {
    if let Some(pq) = PQ.get() {
        return Ok(pq);
    }
    let pq = identity_in(&super::app_dir(), MLDSA87)?;
    Ok(PQ.get_or_init(|| pq))
}

static PQ: OnceLock<(String, String)> = OnceLock::new();

/// The ML-DSA-87 identity if this process already holds it. Never reads or makes the files, so a
/// menu-thread caller doesn't stall after a failed load.
pub fn pq_identity_loaded() -> Option<&'static (String, String)> {
    PQ.get()
}

/// [`load_or_create_pq_identity`], with a failure logged and read as no identity.
pub fn pq_identity() -> Option<&'static (String, String)> {
    load_or_create_pq_identity()
        .inspect_err(|e| tracing::warn!(error = %format!("{e:#}"), "ML-DSA-87 identity unavailable"))
        .ok()
}

/// An identity's certificate file, key file, and how a missing pair is made.
type Pair = (
    &'static str,
    &'static str,
    fn() -> endpoint::anyhow_result::Result<(String, String)>,
);
const P256: Pair = ("client-cert.pem", "client-key.pem", endpoint::generate_identity);
const MLDSA87: Pair = (
    "client-mldsa87-cert.pem",
    "client-mldsa87-key.pem",
    endpoint::generate_identity_mldsa87,
);

/// One process at a time reads or writes a pair, so no thread sees another's half-written key.
fn identity_in(dir: &Path, (cert, key, generate): Pair) -> Result<(String, String)> {
    static MAKING: Mutex<()> = Mutex::new(());
    let _making = MAKING.lock().unwrap_or_else(PoisonError::into_inner);
    let (cert_path, key_path) = (dir.join(cert), dir.join(key));
    if let (Some(cert), Some(key)) = (read_pem(&cert_path)?, read_pem(&key_path)?) {
        if usable(&cert, &key) {
            return Ok((cert, key));
        }
        // A first-run write torn by a power cut, say: it could never have connected.
        tracing::warn!(cert = %cert_path.display(), "client identity on disk is unusable — generating a new one; hosts will need pairing again");
    }
    let (new_cert, new_key) = generate().context("generate identity")?;
    // Write-then-rename, as the document is: a cut mid-write must not leave a half PEM.
    crate::services::atomic::write(&cert_path, &new_cert, cert)?;
    crate::services::atomic::write(&key_path, &new_key, key)?;
    Ok((new_cert, new_key))
}

/// A PEM file's text, or `None` when it is missing or not text: a pair that can't connect.
fn read_pem(path: &Path) -> Result<Option<String>> {
    use std::io::ErrorKind::{InvalidData, NotFound};
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if matches!(e.kind(), NotFound | InvalidData) => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

/// Whether the pair parses the way every consumer (the mTLS agent, the QUIC endpoint) reads it,
/// and the key is the certificate's: a pair made of two runs' files can't connect. A key whose
/// match can't be told counts as usable: replacing a pinned pair costs a pairing on every host.
/// Nothing here can tell a valid pair this host never pinned from one it did.
fn usable(cert: &str, key: &str) -> bool {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    let (Ok(cert), Ok(key)) = (
        CertificateDer::from_pem_slice(cert.as_bytes()),
        PrivateKeyDer::from_pem_slice(key.as_bytes()),
    ) else {
        return false;
    };
    rustls::sign::CertifiedKey::from_der(vec![cert], key, &punktfunk_core::tls::peer_provider()).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("pf-webos-identity-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A key that exists but can't be read is an error, and the cert beside it stays.
    #[test]
    fn an_unreadable_key_keeps_the_pair() {
        let dir = temp_dir("unreadable");
        for (cert, key, _) in [P256, MLDSA87] {
            std::fs::create_dir_all(dir.join(key)).unwrap();
            std::fs::write(dir.join(cert), "cert").unwrap();
        }
        for pair in [P256, MLDSA87] {
            assert!(identity_in(&dir, pair).is_err());
            assert_eq!(std::fs::read_to_string(dir.join(pair.0)).unwrap(), "cert");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Each pair is made once and kept. A torn key, or a key from another run's pair, is
    /// replaced by a whole new pair.
    #[test]
    fn a_pair_is_kept_and_a_torn_or_mismatched_one_replaced() {
        let dir = temp_dir("kept");
        for pair in [P256, MLDSA87] {
            let first = identity_in(&dir, pair).unwrap();
            assert_eq!(identity_in(&dir, pair).unwrap(), first, "kept");

            std::fs::write(dir.join(pair.1), &first.1[..first.1.len() / 2]).unwrap();
            let torn = identity_in(&dir, pair).unwrap();
            assert_ne!(torn.0, first.0, "a torn key is replaced");

            let (_, other_key) = (pair.2)().unwrap();
            std::fs::write(dir.join(pair.1), &other_key).unwrap();
            let mixed = identity_in(&dir, pair).unwrap();
            assert_ne!(mixed.1, other_key, "a key from another pair is replaced");
            assert!(usable(&mixed.0, &mixed.1));
        }
        assert!(!usable(
            &identity_in(&dir, P256).unwrap().0,
            &identity_in(&dir, MLDSA87).unwrap().1
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
