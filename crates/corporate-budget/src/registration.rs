//! Host-local registration for the corporate budget authority connector
//! (operator-authored, never sent over the wire). Schema:
//! `schemas/corporate-budget/0.1/registration.schema.json`.
//!
//! The fixed `capability` and `trust_mode` discriminators plus
//! `deny_unknown_fields` make this loader reject a quota-observation
//! registration, and the reverse.

use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::wire::{Id, Pool, Unit};

const TIMEOUT_MS_RANGE: std::ops::RangeInclusive<u64> = 100..=1_500;
const MAX_STALENESS_RANGE: std::ops::RangeInclusive<u64> = 1..=3_600;
/// At least the local hold TTL (3600 s), at most 31 days.
const LEASE_SECS_RANGE: std::ops::RangeInclusive<u64> = 3_600..=2_678_400;
const MAX_PATH_CHARS: usize = 4_096;
const MAX_ARGS: usize = 32;
const MAX_RUNTIME_FILES: usize = 64;
const MAX_TEXT_CHARS: usize = 256;
/// A real registration is well under 8 KiB; the cap keeps a hostile or
/// corrupt file from being slurped into memory on every call.
pub const MAX_REGISTRATION_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Capability {
    #[serde(rename = "corporate_budget_authority")]
    CorporateBudgetAuthority,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContractVersion {
    #[serde(rename = "libra.corporate-budget/0.1")]
    V0_1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustMode {
    BudgetAuthority,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportKind {
    OneshotStdio,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixedEnvironment {
    #[serde(rename = "LANG")]
    pub lang: String,
    #[serde(rename = "LC_ALL")]
    pub lc_all: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Transport {
    pub kind: TransportKind,
    pub executable: String,
    pub args: Vec<String>,
    pub environment: FixedEnvironment,
}

/// What the approved connector is allowed to speak for. Responses are
/// checked against it field by field (see [`crate::binding`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub authority_id: Id,
    pub pool: Pool,
    pub unit: Unit,
    pub amount_basis: Id,
    pub max_staleness_secs: u64,
    pub lease_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeFileDigest {
    pub path: String,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Consent {
    pub consented_by: String,
    pub recorded_at_reference: String,
}

/// Digests are lower-case 64-hex without a prefix, or empty before
/// approval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Approval {
    pub approved: bool,
    pub revision: Id,
    pub executable_sha256: String,
    pub manifest_sha256: String,
    pub launch_tuple_sha256: String,
    pub runtime_files: Vec<RuntimeFileDigest>,
    pub endpoint_owner: String,
    pub consent: Consent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Registration {
    pub capability: Capability,
    pub contract_version: ContractVersion,
    pub registration_id: Id,
    pub connector_id: Id,
    pub connector_version: Id,
    pub enabled: bool,
    pub transport: Transport,
    pub timeout_ms: u64,
    pub binding: Binding,
    pub trust_mode: TrustMode,
    pub approval: Approval,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RegistrationError {
    #[error("transport.environment must be exactly LANG=C.UTF-8, LC_ALL=C.UTF-8")]
    InvalidEnvironment,
    #[error("{0} must be an absolute path of at most 4096 characters")]
    InvalidPath(&'static str),
    #[error("transport.args must have at most 32 entries of at most 4096 characters")]
    InvalidArgs,
    #[error("timeout_ms must be within 100..=1500")]
    TimeoutOutOfRange,
    #[error("binding.max_staleness_secs must be within 1..=3600")]
    MaxStalenessOutOfRange,
    #[error("binding.lease_secs must be within 3600..=2678400")]
    LeaseOutOfRange,
    #[error("binding.pool components must not contain '/'")]
    PoolComponentContainsSlash,
    #[error("{0} must be 1..=256 characters")]
    InvalidText(&'static str),
    #[error("approval.runtime_files must have at most 64 entries")]
    TooManyRuntimeFiles,
    #[error("{0} must be empty or lower-case 64-hex")]
    InvalidDigest(&'static str),
    #[error("an approved registration requires all three digests")]
    ApprovedWithoutDigests,
    #[error("duplicate registration_id {0:?}")]
    DuplicateRegistrationId(String),
    #[error("registrations {first:?} and {second:?} are both enabled for pool {pool}")]
    DuplicatePoolBinding {
        pool: String,
        first: String,
        second: String,
    },
    #[error("failed to read registration directory {0:?}: {1}")]
    DirectoryRead(PathBuf, String),
    #[error("failed to read registration file {0:?}: {1}")]
    FileRead(PathBuf, String),
    #[error("failed to parse registration file {0:?}: {1}")]
    Parse(PathBuf, String),
    #[error("registration file {0:?} exceeds the 65536-byte cap")]
    FileTooLarge(PathBuf),
}

fn is_hex64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn check_digest(field: &'static str, value: &str) -> Result<(), RegistrationError> {
    if value.is_empty() || is_hex64(value) {
        Ok(())
    } else {
        Err(RegistrationError::InvalidDigest(field))
    }
}

fn check_path(field: &'static str, path: &str) -> Result<(), RegistrationError> {
    if path.starts_with('/') && path.chars().count() <= MAX_PATH_CHARS {
        Ok(())
    } else {
        Err(RegistrationError::InvalidPath(field))
    }
}

fn check_text(field: &'static str, text: &str) -> Result<(), RegistrationError> {
    if text.is_empty() || text.chars().count() > MAX_TEXT_CHARS {
        return Err(RegistrationError::InvalidText(field));
    }
    Ok(())
}

impl Registration {
    /// Checks the rules the JSON schema expresses but serde cannot, plus
    /// the pool-identity rule shared with quota observation.
    pub fn validate(&self) -> Result<(), RegistrationError> {
        let transport = &self.transport;
        if transport.environment.lang != "C.UTF-8" || transport.environment.lc_all != "C.UTF-8" {
            return Err(RegistrationError::InvalidEnvironment);
        }
        check_path("transport.executable", &transport.executable)?;
        if transport.args.len() > MAX_ARGS
            || transport
                .args
                .iter()
                .any(|a| a.chars().count() > MAX_PATH_CHARS)
        {
            return Err(RegistrationError::InvalidArgs);
        }
        if !TIMEOUT_MS_RANGE.contains(&self.timeout_ms) {
            return Err(RegistrationError::TimeoutOutOfRange);
        }
        let binding = &self.binding;
        if !MAX_STALENESS_RANGE.contains(&binding.max_staleness_secs) {
            return Err(RegistrationError::MaxStalenessOutOfRange);
        }
        if !LEASE_SECS_RANGE.contains(&binding.lease_secs) {
            return Err(RegistrationError::LeaseOutOfRange);
        }
        if binding.pool.account_fingerprint.as_str().contains('/')
            || binding.pool.pool_alias.as_str().contains('/')
        {
            return Err(RegistrationError::PoolComponentContainsSlash);
        }

        let approval = &self.approval;
        check_text("approval.endpoint_owner", &approval.endpoint_owner)?;
        check_text(
            "approval.consent.consented_by",
            &approval.consent.consented_by,
        )?;
        check_text(
            "approval.consent.recorded_at_reference",
            &approval.consent.recorded_at_reference,
        )?;
        if approval.runtime_files.len() > MAX_RUNTIME_FILES {
            return Err(RegistrationError::TooManyRuntimeFiles);
        }
        for file in &approval.runtime_files {
            check_path("approval.runtime_files.path", &file.path)?;
            check_digest("approval.runtime_files.sha256", &file.sha256)?;
        }
        let digests = [
            ("approval.executable_sha256", &approval.executable_sha256),
            ("approval.manifest_sha256", &approval.manifest_sha256),
            (
                "approval.launch_tuple_sha256",
                &approval.launch_tuple_sha256,
            ),
        ];
        for (field, value) in digests {
            check_digest(field, value)?;
        }
        if approval.approved && digests.iter().any(|(_, value)| value.is_empty()) {
            return Err(RegistrationError::ApprovedWithoutDigests);
        }
        Ok(())
    }
}

/// At most one **enabled** registration per pool, and unique ids across
/// all of them.
pub fn check_uniqueness(registrations: &[Registration]) -> Result<(), RegistrationError> {
    for (index, registration) in registrations.iter().enumerate() {
        for other in &registrations[..index] {
            if other.registration_id == registration.registration_id {
                return Err(RegistrationError::DuplicateRegistrationId(
                    registration.registration_id.as_str().to_owned(),
                ));
            }
            if other.enabled
                && registration.enabled
                && other.binding.pool == registration.binding.pool
            {
                let pool = &registration.binding.pool;
                return Err(RegistrationError::DuplicatePoolBinding {
                    pool: format!(
                        "{}/{}",
                        pool.account_fingerprint.as_str(),
                        pool.pool_alias.as_str()
                    ),
                    first: other.registration_id.as_str().to_owned(),
                    second: registration.registration_id.as_str().to_owned(),
                });
            }
        }
    }
    Ok(())
}

/// Loads and validates every `*.json` file in `directory`, fail-closed:
/// an unparseable or invalid file is an error, never skipped (a skipped
/// file could hide a duplicate enabled binding). Files are processed in
/// filename order.
pub fn load_registrations(directory: &Path) -> Result<Vec<Registration>, RegistrationError> {
    let read_error =
        |e: std::io::Error| RegistrationError::DirectoryRead(directory.to_owned(), e.to_string());
    let mut paths = Vec::new();
    for entry in fs::read_dir(directory).map_err(read_error)? {
        let path = entry.map_err(read_error)?.path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("json") {
            paths.push(path);
        }
    }
    paths.sort();

    let mut loaded = Vec::with_capacity(paths.len());
    for path in paths {
        loaded.push(load_registration_file(&path)?);
    }
    check_uniqueness(&loaded)?;
    Ok(loaded)
}

/// Reads, parses and validates one registration file, refusing more than
/// [`MAX_REGISTRATION_BYTES`].
pub fn load_registration_file(path: &Path) -> Result<Registration, RegistrationError> {
    let read_error =
        |e: std::io::Error| RegistrationError::FileRead(path.to_owned(), e.to_string());
    // NOFOLLOW: a symlink in place of the file is refused, and NONBLOCK keeps
    // a FIFO from hanging the open; only a regular file is read.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(read_error)?;
    if !file.metadata().map_err(read_error)?.is_file() {
        return Err(RegistrationError::FileRead(
            path.to_owned(),
            "not a regular file".to_owned(),
        ));
    }
    let mut raw = Vec::new();
    file.take(MAX_REGISTRATION_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(read_error)?;
    if raw.len() as u64 > MAX_REGISTRATION_BYTES {
        return Err(RegistrationError::FileTooLarge(path.to_owned()));
    }
    let registration: Registration = serde_json::from_slice(&raw)
        .map_err(|e| RegistrationError::Parse(path.to_owned(), e.to_string()))?;
    registration.validate()?;
    Ok(registration)
}
