//! Launch-tuple digest computation and pre-invocation re-measurement,
//! mirroring quota observation's approval model for this contract's own
//! [`Registration`]: approval binds the executable, manifest and launch
//! tuple digests and the declared runtime files, and every invocation
//! re-measures them from disk and refuses on any mismatch.
//!
//! Stored digests are bare lower-case hex (the registration schema's
//! `sha256` form); `oneshot_runner::digest` returns `sha256:<hex>`, so the
//! prefix is dropped when a digest is stored or compared.
//!
//! Like quota observation, this reads files with ordinary `std::fs::read`,
//! so a race that replaces a file between measuring and executing it is
//! not defended against; the subject is the operator's own connector.

use std::path::{Path, PathBuf};

use oneshot_runner::digest::{self, canonical_digest, DigestError, MAX_DIGESTED_FILE_BYTES};

use crate::registration::Registration;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IdentityError {
    #[error("registration is not enabled")]
    Disabled,
    #[error("registration.approval.approved is false")]
    NotApproved,
    #[error("failed to read {0:?}: {1}")]
    Io(PathBuf, String),
    #[error("{0:?} exceeds the {MAX_DIGESTED_FILE_BYTES}-byte digest limit")]
    FileTooLarge(PathBuf),
    #[error("executable digest mismatch: approval expects {expected}, measured {measured}")]
    ExecutableDigestMismatch { expected: String, measured: String },
    #[error("manifest digest mismatch: approval expects {expected}, measured {measured}")]
    ManifestDigestMismatch { expected: String, measured: String },
    #[error("launch tuple digest mismatch: approval expects {expected}, measured {measured}")]
    LaunchTupleDigestMismatch { expected: String, measured: String },
    #[error("runtime file {path:?} digest mismatch: declared {declared}, measured {measured}")]
    RuntimeFileDigestMismatch {
        path: String,
        declared: String,
        measured: String,
    },
}

impl From<DigestError> for IdentityError {
    fn from(error: DigestError) -> Self {
        match error {
            DigestError::Io(path, message) => IdentityError::Io(path, message),
            DigestError::FileTooLarge(path) => IdentityError::FileTooLarge(path),
        }
    }
}

fn hex(prefixed: String) -> String {
    match prefixed.strip_prefix("sha256:") {
        Some(bare) => bare.to_owned(),
        None => prefixed,
    }
}

fn digest_file(path: &Path) -> Result<String, IdentityError> {
    Ok(digest::digest_file(path)?)
}

/// Canonical JSON of the registration without its `approval` block, so
/// editing the binding (or anything else but the approval) forces
/// reapproval. Contract s2: `endpoint_owner` and the consent are recorded
/// with the approval, not bound by its digests.
fn manifest_digest(registration: &Registration) -> String {
    let mut value = serde_json::to_value(registration).expect("Registration is always Serialize");
    if let Some(object) = value.as_object_mut() {
        object.remove("approval");
    }
    hex(canonical_digest(value))
}

fn launch_tuple_digest(
    registration: &Registration,
    executable_digest: &str,
    runtime_file_digests: &[(String, String)],
) -> String {
    let transport = &registration.transport;
    hex(canonical_digest(serde_json::json!({
        "executable": transport.executable,
        "executable_digest": executable_digest,
        "argv": transport.args,
        "environment": {
            "LANG": transport.environment.lang,
            "LC_ALL": transport.environment.lc_all,
        },
        "runtime_files": runtime_file_digests
            .iter()
            .map(|(path, digest)| serde_json::json!({"path": path, "digest": digest}))
            .collect::<Vec<_>>(),
    })))
}

/// Re-measures every digest the approval binds from disk right now and
/// refuses on any mismatch. Callers must call it before every invocation;
/// nothing is cached.
pub fn verify_identity(registration: &Registration) -> Result<(), IdentityError> {
    if !registration.enabled {
        return Err(IdentityError::Disabled);
    }
    let approval = &registration.approval;
    if !approval.approved {
        return Err(IdentityError::NotApproved);
    }

    let measured = measure_identity(registration)?;
    if measured.executable_sha256 != approval.executable_sha256 {
        return Err(IdentityError::ExecutableDigestMismatch {
            expected: approval.executable_sha256.clone(),
            measured: measured.executable_sha256,
        });
    }
    if measured.manifest_sha256 != approval.manifest_sha256 {
        return Err(IdentityError::ManifestDigestMismatch {
            expected: approval.manifest_sha256.clone(),
            measured: measured.manifest_sha256,
        });
    }
    for (declared, (_, measured_digest)) in approval
        .runtime_files
        .iter()
        .zip(&measured.runtime_file_digests)
    {
        if *measured_digest != declared.sha256 {
            return Err(IdentityError::RuntimeFileDigestMismatch {
                path: declared.path.clone(),
                declared: declared.sha256.clone(),
                measured: measured_digest.clone(),
            });
        }
    }
    if measured.launch_tuple_sha256 != approval.launch_tuple_sha256 {
        return Err(IdentityError::LaunchTupleDigestMismatch {
            expected: approval.launch_tuple_sha256.clone(),
            measured: measured.launch_tuple_sha256,
        });
    }
    Ok(())
}

/// The digests an approval binds, measured fresh from disk.
/// `runtime_file_digests` is `(path, sha256)` in the declared order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeasuredIdentity {
    pub executable_sha256: String,
    pub manifest_sha256: String,
    pub launch_tuple_sha256: String,
    pub runtime_file_digests: Vec<(String, String)>,
}

/// Measures without comparing: "what is on disk right now", which is what
/// an `approve` operation binds.
pub fn measure_identity(registration: &Registration) -> Result<MeasuredIdentity, IdentityError> {
    let executable_digest = digest_file(Path::new(&registration.transport.executable))?;
    let mut runtime_file_digests = Vec::with_capacity(registration.approval.runtime_files.len());
    for declared in &registration.approval.runtime_files {
        runtime_file_digests.push((
            declared.path.clone(),
            digest_file(Path::new(&declared.path))?,
        ));
    }
    Ok(MeasuredIdentity {
        manifest_sha256: manifest_digest(registration),
        launch_tuple_sha256: launch_tuple_digest(
            registration,
            &executable_digest,
            &runtime_file_digests,
        ),
        executable_sha256: hex(executable_digest),
        runtime_file_digests: runtime_file_digests
            .into_iter()
            .map(|(path, digest)| (path, hex(digest)))
            .collect(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ApprovalError {
    #[error("failed to measure identity before approval: {0}")]
    Measurement(#[from] IdentityError),
    #[error(
        "measured runtime file digests do not match the registration's declared runtime files"
    )]
    RuntimeFilesMismatch,
}

/// Binds `measured` into `registration.approval` and sets `approved`.
/// Touches nothing else. The caller measured against this same
/// registration; only the runtime-file path order is re-checked here.
pub fn approve(
    mut registration: Registration,
    measured: MeasuredIdentity,
) -> Result<Registration, ApprovalError> {
    let declared_files = &mut registration.approval.runtime_files;
    if measured.runtime_file_digests.len() != declared_files.len() {
        return Err(ApprovalError::RuntimeFilesMismatch);
    }
    for (declared, (path, digest)) in declared_files.iter_mut().zip(measured.runtime_file_digests) {
        if declared.path != path {
            return Err(ApprovalError::RuntimeFilesMismatch);
        }
        declared.sha256 = digest;
    }
    let approval = &mut registration.approval;
    approval.approved = true;
    approval.executable_sha256 = measured.executable_sha256;
    approval.manifest_sha256 = measured.manifest_sha256;
    approval.launch_tuple_sha256 = measured.launch_tuple_sha256;
    Ok(registration)
}
