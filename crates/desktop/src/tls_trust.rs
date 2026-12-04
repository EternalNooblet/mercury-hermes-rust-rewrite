//! User-approved gateway certificates (trust on first use).
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

#[derive(Clone, Serialize, Deserialize)]
struct Pin {
    fingerprint: String,
    der: String,
}

#[derive(Default, Serialize, Deserialize)]
struct Pins {
    #[serde(default)]
    origins: BTreeMap<String, Pin>,
}

#[derive(Clone)]
pub(super) struct Pending {
    pub origin: String,
    pub fingerprint: String,
    pub der: Vec<u8>,
}

fn pins_path(root: &Path) -> PathBuf {
    root.join("gateway-certs.json")
}
fn pending_path(root: &Path) -> PathBuf {
    root.join("gateway-certs.pending.json")
}

fn read<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> T {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn write(path: &Path, value: &impl Serialize) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|error| error.to_string())?;
    let _lock = crate::credential_files::lock(path)?;
    crate::credential_files::replace(path, &bytes)
}

/// The accepted leaf certificate for this origin, if one was approved.
pub(super) fn pin(root: &Path, origin: &str) -> Option<Vec<u8>> {
    read::<Pins>(&pins_path(root))
        .origins
        .get(origin.trim_end_matches('/'))
        .and_then(|pin| STANDARD.decode(&pin.der).ok())
}

/// Remember the certificate the user accepted.
pub(super) fn trust(
    root: &Path,
    origin: &str,
    fingerprint: &str,
    der: &[u8],
) -> Result<(), String> {
    let origin = origin.trim_end_matches('/').to_owned();
    let path = pins_path(root);
    let mut pins = read::<Pins>(&path);
    pins.origins.insert(
        origin.clone(),
        Pin {
            fingerprint: fingerprint.to_owned(),
            der: STANDARD.encode(der),
        },
    );
    write(&path, &pins)?;
    let mut pending = read::<Pins>(&pending_path(root));
    pending.origins.remove(origin.as_str());
    let _ = write(&pending_path(root), &pending);
    Ok(())
}

pub(super) fn save_pending(
    root: &Path,
    origin: &str,
    fingerprint: &str,
    der: &[u8],
) -> Result<(), String> {
    let path = pending_path(root);
    let mut pending = read::<Pins>(&path);
    pending.origins.insert(
        origin.trim_end_matches('/').to_owned(),
        Pin {
            fingerprint: fingerprint.to_owned(),
            der: STANDARD.encode(der),
        },
    );
    write(&path, &pending)
}

/// Take a certificate that was presented during a failed connection attempt.
pub(super) fn take_pending(root: &Path, origin: &str) -> Option<Pending> {
    let path = pending_path(root);
    let mut pending = read::<Pins>(&path);
    let pin = pending.origins.remove(origin.trim_end_matches('/'))?;
    let _ = write(&path, &pending);
    Some(Pending {
        origin: origin.trim_end_matches('/').to_owned(),
        fingerprint: pin.fingerprint,
        der: STANDARD.decode(pin.der).ok()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pending_certificate_is_taken_once_and_becomes_a_pin() {
        let dir = tempfile::tempdir().unwrap();
        let der = [1_u8, 2, 3, 4];
        save_pending(dir.path(), "https://gateway.test:6969/", "ab:cd", &der).unwrap();
        let pending = take_pending(dir.path(), "https://gateway.test:6969").unwrap();
        assert_eq!(pending.origin, "https://gateway.test:6969");
        assert_eq!(pending.fingerprint, "ab:cd");
        assert_eq!(pending.der, der);
        assert!(take_pending(dir.path(), "https://gateway.test:6969").is_none());

        trust(dir.path(), "https://gateway.test:6969", "ab:cd", &der).unwrap();
        assert_eq!(pin(dir.path(), "https://gateway.test:6969"), Some(der.to_vec()));
    }
}
