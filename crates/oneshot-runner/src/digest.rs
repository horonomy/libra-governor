//! File and canonical-JSON digests used to bind an approval to the exact
//! bytes of an executable, manifest and launch tuple.

use std::path::{Path, PathBuf};

use serde_json::Value;
use sha2::{Digest, Sha256};

/// Caps how much of any one file this module will hash, so a malicious
/// or misconfigured registration cannot force an unbounded read.
pub const MAX_DIGESTED_FILE_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DigestError {
    #[error("failed to read {0:?}: {1}")]
    Io(PathBuf, String),
    #[error("{0:?} exceeds the {MAX_DIGESTED_FILE_BYTES}-byte digest limit")]
    FileTooLarge(PathBuf),
}

fn digest_string(bytes: &[u8]) -> String {
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256:{hex}")
}

pub fn digest_file(path: &Path) -> Result<String, DigestError> {
    let metadata = std::fs::metadata(path)
        .map_err(|error| DigestError::Io(path.to_owned(), error.to_string()))?;
    if metadata.len() > MAX_DIGESTED_FILE_BYTES {
        return Err(DigestError::FileTooLarge(path.to_owned()));
    }
    let bytes =
        std::fs::read(path).map_err(|error| DigestError::Io(path.to_owned(), error.to_string()))?;
    Ok(digest_string(&Sha256::digest(&bytes)))
}

/// Canonicalizes a JSON value (recursively sorted object keys) and
/// returns `"sha256:<hex>"` over its serialized bytes. `serde_json`'s
/// default `Map` is a `BTreeMap`, already key-sorted, unless some crate
/// in the final build enables the `preserve_order` feature — Cargo
/// feature unification means that is a workspace-wide decision this
/// crate does not control, so this call is not optional defensiveness:
/// it is what keeps this digest identical regardless of what any other
/// workspace member turns on, matching `host_runtime::identity`'s own
/// pattern.
pub fn canonical_digest(mut value: Value) -> String {
    value.sort_all_objects();
    let bytes = serde_json::to_vec(&value).expect("Value::to_vec never fails for a Value");
    digest_string(&Sha256::digest(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_digest_is_sha256_of_the_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        std::fs::write(&path, b"abc").unwrap();
        assert_eq!(
            digest_file(&path).unwrap(),
            "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn missing_file_is_an_io_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            digest_file(&dir.path().join("absent")),
            Err(DigestError::Io(..))
        ));
    }

    #[test]
    fn canonical_digest_ignores_object_key_order() {
        let a = serde_json::json!({"a": 1, "b": {"x": 1, "y": 2}});
        let b = serde_json::json!({"b": {"y": 2, "x": 1}, "a": 1});
        assert_eq!(canonical_digest(a), canonical_digest(b));
    }
}
