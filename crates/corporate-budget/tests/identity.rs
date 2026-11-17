//! Approval binding, re-measurement and digest-drift refusal.

mod common;

use std::path::Path;

use common::*;
use corporate_budget::identity::{
    approve, measure_identity, verify_identity, ApprovalError, IdentityError,
};
use corporate_budget::registration::{Registration, RuntimeFileDigest};

struct Fixture {
    dir: tempfile::TempDir,
    exe: String,
    lib: String,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("connector");
    let lib = dir.path().join("connector.toml");
    std::fs::write(&exe, b"#!/bin/sh\nexit 0\n").unwrap();
    std::fs::write(&lib, b"endpoint = \"fictional\"\n").unwrap();
    Fixture {
        exe: exe.to_str().unwrap().into(),
        lib: lib.to_str().unwrap().into(),
        dir,
    }
}

fn approved(fixture: &Fixture) -> Registration {
    let mut registration = registration(&fixture.exe);
    registration.approval.runtime_files = vec![RuntimeFileDigest {
        path: fixture.lib.clone(),
        sha256: String::new(),
    }];
    let measured = measure_identity(&registration).unwrap();
    approve(registration, measured).unwrap()
}

#[test]
fn an_approved_registration_verifies_and_stores_bare_hex_digests() {
    let fixture = fixture();
    let registration = approved(&fixture);
    assert_eq!(registration.validate(), Ok(()));
    assert_eq!(verify_identity(&registration), Ok(()));
    let approval = &registration.approval;
    assert!(approval.approved);
    for digest in [
        &approval.executable_sha256,
        &approval.manifest_sha256,
        &approval.launch_tuple_sha256,
        &approval.runtime_files[0].sha256,
    ] {
        assert_eq!(digest.len(), 64);
        assert!(!digest.contains(':'));
    }
}

#[test]
fn approval_does_not_change_the_manifest_digest() {
    let fixture = fixture();
    let registration = approved(&fixture);
    let remeasured = measure_identity(&registration).unwrap();
    assert_eq!(
        remeasured.manifest_sha256,
        registration.approval.manifest_sha256
    );
}

#[test]
fn an_unapproved_or_disabled_registration_is_refused() {
    let fixture = fixture();
    assert_eq!(
        verify_identity(&registration(&fixture.exe)),
        Err(IdentityError::NotApproved)
    );
    let mut disabled = approved(&fixture);
    disabled.enabled = false;
    assert_eq!(verify_identity(&disabled), Err(IdentityError::Disabled));
}

#[test]
fn executable_drift_is_refused_until_reapproved() {
    let fixture = fixture();
    let registration = approved(&fixture);
    std::fs::write(&fixture.exe, b"#!/bin/sh\nexit 1\n").unwrap();
    assert!(matches!(
        verify_identity(&registration),
        Err(IdentityError::ExecutableDigestMismatch { .. })
    ));
    let measured = measure_identity(&registration).unwrap();
    let reapproved = approve(registration, measured).unwrap();
    assert_eq!(verify_identity(&reapproved), Ok(()));
}

#[test]
fn runtime_file_drift_is_refused() {
    let fixture = fixture();
    let registration = approved(&fixture);
    std::fs::write(&fixture.lib, b"endpoint = \"changed\"\n").unwrap();
    assert!(matches!(
        verify_identity(&registration),
        Err(IdentityError::RuntimeFileDigestMismatch { .. })
    ));
}

#[test]
fn editing_the_binding_after_approval_forces_reapproval() {
    let fixture = fixture();
    let mut registration = approved(&fixture);
    registration.binding.lease_secs += 1;
    assert!(matches!(
        verify_identity(&registration),
        Err(IdentityError::ManifestDigestMismatch { .. })
    ));
}

#[test]
fn a_tampered_launch_tuple_digest_is_refused() {
    let fixture = fixture();
    let mut registration = approved(&fixture);
    registration.approval.launch_tuple_sha256 = "0".repeat(64);
    assert!(matches!(
        verify_identity(&registration),
        Err(IdentityError::LaunchTupleDigestMismatch { .. })
    ));
}

#[test]
fn a_missing_executable_is_an_io_error() {
    let fixture = fixture();
    let registration = approved(&fixture);
    std::fs::remove_file(Path::new(&fixture.exe)).unwrap();
    assert!(matches!(
        verify_identity(&registration),
        Err(IdentityError::Io(..))
    ));
    drop(fixture.dir);
}

#[test]
fn approving_against_other_runtime_files_is_refused() {
    let fixture = fixture();
    let mut registration = registration(&fixture.exe);
    let measured = measure_identity(&registration).unwrap();
    registration.approval.runtime_files = vec![RuntimeFileDigest {
        path: fixture.lib.clone(),
        sha256: String::new(),
    }];
    assert_eq!(
        approve(registration, measured),
        Err(ApprovalError::RuntimeFilesMismatch)
    );
}
