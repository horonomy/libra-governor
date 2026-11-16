//! The quota-observation entry point over the shared one-shot runner
//! (HORO-1853 design-v2 transport). The process mechanism itself lives in
//! the contract-neutral `oneshot-runner` crate (HORO-2570); this module
//! keeps the registration and identity gate that makes [`invoke`] the only
//! way into it from this crate's public API.

use std::sync::atomic::AtomicBool;
use std::time::Duration;

use oneshot_runner::run_one_shot;
pub use oneshot_runner::{
    parse_single_frame, FrameError, RunError, MAX_REQUEST_BYTES, MAX_RESPONSE_BYTES,
};

use crate::identity::{self, IdentityError};
use crate::registration::{Registration, RegistrationError};

/// Error from the crate's one public entry point, [`invoke`].
#[derive(Debug, thiserror::Error)]
pub enum InvokeError {
    #[error("registration is invalid: {0}")]
    Registration(#[from] RegistrationError),
    #[error("identity verification failed: {0}")]
    Identity(#[from] IdentityError),
    #[error("run failed: {0}")]
    Run(#[from] RunError),
}

/// The crate's sole public entry point for executing a registered
/// extension. In order, every call: (1) re-validates the registration's
/// own structural/semantic invariants, (2) re-measures and verifies its
/// code identity against the bound approval digests
/// ([`identity::verify_identity`]), and only then (3) runs the one-shot
/// stdio transport. `run_one_shot` is imported privately here and never re-exported,
/// so there is no way to reach it through this crate without going
/// through steps (1) and (2) first — the
/// re-measure-before-every-invocation guarantee is enforced by this
/// function being the only path in, not by caller discipline.
///
/// # Precondition this function does not itself check
///
/// Cross-registration `(account_fingerprint, pool_alias)` uniqueness
/// ([`crate::registration::load_registrations`]'s
/// `check_pool_uniqueness`) is the *loader's* responsibility, not this
/// function's: `invoke` only ever sees the one [`Registration`] it was
/// called with, so it has no way to detect a duplicate pool binding
/// declared in a sibling registration file. Callers must go through
/// `load_registrations` (or re-run the same uniqueness check
/// themselves) before calling `invoke` on registrations assembled any
/// other way.
pub fn invoke(
    registration: &Registration,
    request: &[u8],
    cancel: &AtomicBool,
) -> Result<Vec<u8>, InvokeError> {
    registration.validate()?;
    identity::verify_identity(registration)?;
    let deadline = Duration::from_millis(registration.timeout_ms);
    let frame = run_one_shot(
        &registration.transport.executable,
        &registration.transport.args,
        request,
        deadline,
        cancel,
    )?;
    Ok(frame)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Mutex;

    static SUBPROCESS_SERIAL: Mutex<()> = Mutex::new(());

    /// Uses only absolute paths, since the runner clears `PATH`.
    fn fixture_script(dir: &std::path::Path) -> std::path::PathBuf {
        let path = dir.join("fixture.sh");
        let script = "#!/bin/sh\n/bin/cat >/dev/null\nprintf '%s' '{\"ok\":true}'\n";
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn minimal_approved_registration(executable: &std::path::Path) -> Registration {
        use crate::registration::{
            Approval, Consent, ExpectedConstraint, FixedEnvironment, ObservationConfidence,
            RegisteredContext, RuntimeFileDigest, Transport, TransportKind, TrustMode,
        };
        use crate::wire::{Metric, Scope, Unit};
        let mut registration = Registration {
            registration_id: "reg-a".into(),
            extension_id: "ext.example".into(),
            extension_version: "1.0.0".into(),
            enabled: true,
            transport: Transport {
                kind: TransportKind::OneshotStdio,
                executable: executable.to_str().unwrap().to_owned(),
                args: vec!["ok".into()],
                environment: FixedEnvironment {
                    lang: "C.UTF-8".into(),
                    lc_all: "C.UTF-8".into(),
                },
            },
            context: RegisteredContext {
                selector: "sel".into(),
                handle: "handle".into(),
                principal: "principal".into(),
                authority: "authority".into(),
            },
            expected: vec![ExpectedConstraint {
                id: "c1".into(),
                scope: Scope::Account {
                    handle: "acct".into(),
                },
                metric: Metric::TotalTokens,
                unit: Unit::Tokens,
                window_uuid: "win-1".into(),
                provider: "anthropic".into(),
                account_fingerprint: "fp".into(),
                pool_alias: "alias".into(),
                max_staleness_secs: 60,
                window_length_secs: 3600,
                capacity_ceiling: None,
            }],
            binding_revision: "1".into(),
            binding_verified_at: "2026-10-12T00:00:00Z".into(),
            scope_configured_at: "2026-10-12T00:00:00Z".into(),
            timeout_ms: 10_000,
            trust_mode: TrustMode::ObservationOnly,
            observation_confidence: ObservationConfidence::Low,
            approval: Approval {
                approved: true,
                revision: "1".into(),
                executable_sha256: String::new(),
                manifest_sha256: String::new(),
                launch_tuple_sha256: String::new(),
                runtime_files: Vec::<RuntimeFileDigest>::new(),
                endpoint_owner: "owner".into(),
                consent: Consent {
                    consented_by: "operator".into(),
                    recorded_at_reference: "ref-1".into(),
                },
            },
        };
        // Approve: fill in the three bound digests from current disk
        // state, exactly as an approval workflow would, reusing
        // `identity`'s own digest functions (now `pub(crate)`) rather
        // than re-deriving the same canonical-JSON math here — that
        // duplication previously skipped `identity`'s defensive
        // `sort_all_objects()` call and would have silently diverged
        // under Cargo feature unification (e.g. some other workspace
        // member enabling `serde_json/preserve_order`).
        let executable_digest = identity::digest_file(executable).unwrap();
        registration.approval.executable_sha256 = executable_digest.clone();
        registration.approval.manifest_sha256 = identity::manifest_digest(&registration);
        registration.approval.launch_tuple_sha256 =
            identity::launch_tuple_digest(&registration, &executable_digest, &[]);
        registration
    }

    #[test]
    fn invoke_runs_the_transport_after_registration_and_identity_checks_pass() {
        let _guard = SUBPROCESS_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let script = fixture_script(dir.path());
        let registration = minimal_approved_registration(&script);
        let cancel = AtomicBool::new(false);
        let frame = invoke(&registration, b"{}", &cancel).unwrap();
        assert_eq!(frame, br#"{"ok":true}"#);
    }

    #[test]
    fn invoke_refuses_a_disabled_registration_before_ever_spawning() {
        let dir = tempfile::tempdir().unwrap();
        let script = fixture_script(dir.path());
        let mut registration = minimal_approved_registration(&script);
        registration.enabled = false;
        let cancel = AtomicBool::new(false);
        let error = invoke(&registration, b"{}", &cancel).unwrap_err();
        assert!(matches!(
            error,
            InvokeError::Identity(IdentityError::Disabled)
        ));
    }

    #[test]
    fn invoke_refuses_when_the_executable_was_edited_after_approval() {
        let dir = tempfile::tempdir().unwrap();
        let script = fixture_script(dir.path());
        let registration = minimal_approved_registration(&script);
        // Re-approve, then tamper with the file afterward.
        fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
        let cancel = AtomicBool::new(false);
        let error = invoke(&registration, b"{}", &cancel).unwrap_err();
        assert!(matches!(
            error,
            InvokeError::Identity(IdentityError::ExecutableDigestMismatch { .. })
        ));
    }

    #[test]
    fn reexported_frame_parser_and_caps_behave_as_before() {
        assert_eq!(MAX_REQUEST_BYTES, 16 * 1024);
        assert_eq!(MAX_RESPONSE_BYTES, 64 * 1024);
        let value: serde_json::Value = parse_single_frame(b"{\"a\":1}\n").unwrap();
        assert_eq!(value, serde_json::json!({"a":1}));
        assert!(matches!(
            parse_single_frame::<serde_json::Value>(br#"{"a":1}x"#).unwrap_err(),
            FrameError::TrailingOutput
        ));
        assert_eq!(
            RunError::RequestTooLarge(1).to_string(),
            "request frame of 1 bytes exceeds the 16384-byte cap"
        );
    }
}
