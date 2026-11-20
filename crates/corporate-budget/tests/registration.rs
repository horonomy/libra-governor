//! Registration closed-schema, range and loader behaviour, and the
//! separation from quota observation.

mod common;

use common::*;
use corporate_budget::registration::{
    check_uniqueness, load_registrations, Registration, RegistrationError,
};
use serde_json::{json, Value};

fn parse(value: Value) -> Result<Registration, serde_json::Error> {
    serde_json::from_value(value)
}

fn mutated(path: &[&str], value: Value) -> Value {
    let mut registration = registration_json("/opt/example/connector");
    let mut node = &mut registration;
    for key in &path[..path.len() - 1] {
        node = &mut node[*key];
    }
    node[path[path.len() - 1]] = value;
    registration
}

fn invalid(path: &[&str], value: Value) -> RegistrationError {
    parse(mutated(path, value)).unwrap().validate().unwrap_err()
}

#[test]
fn a_valid_registration_loads_and_validates() {
    assert_eq!(registration("/opt/example/connector").validate(), Ok(()));
}

#[test]
fn unknown_fields_and_enums_are_rejected() {
    for path in [
        vec!["surprise"],
        vec!["transport", "surprise"],
        vec!["transport", "environment", "HOME"],
        vec!["binding", "surprise"],
        vec!["binding", "pool", "surprise"],
        vec!["approval", "surprise"],
        vec!["approval", "consent", "surprise"],
    ] {
        assert!(
            parse(mutated(&path, json!(1))).is_err(),
            "accepted at {path:?}"
        );
    }
    for (path, value) in [
        (vec!["capability"], "observation"),
        (vec!["contract_version"], "libra.corporate-budget/0.2"),
        (vec!["trust_mode"], "observation_only"),
        (vec!["transport", "kind"], "http"),
        (vec!["binding", "unit"], "tokens"),
    ] {
        assert!(
            parse(mutated(&path, json!(value))).is_err(),
            "accepted at {path:?}"
        );
    }
}

#[test]
fn enabled_has_no_default() {
    let mut value = registration_json("/opt/example/connector");
    value.as_object_mut().unwrap().remove("enabled");
    assert!(parse(value).is_err());
}

#[test]
fn numeric_ranges_are_enforced_at_their_edges() {
    for (path, ok, bad, error) in [
        (
            vec!["timeout_ms"],
            vec![100, 1500],
            vec![99, 1501],
            RegistrationError::TimeoutOutOfRange,
        ),
        (
            vec!["binding", "max_staleness_secs"],
            vec![1, 3600],
            vec![0, 3601],
            RegistrationError::MaxStalenessOutOfRange,
        ),
        (
            vec!["binding", "lease_secs"],
            vec![3600, 2_678_400],
            vec![3599, 2_678_401],
            RegistrationError::LeaseOutOfRange,
        ),
    ] {
        for value in ok {
            assert_eq!(
                parse(mutated(&path, json!(value))).unwrap().validate(),
                Ok(()),
                "{path:?}={value}"
            );
        }
        for value in bad {
            assert_eq!(invalid(&path, json!(value)), error, "{path:?}={value}");
        }
    }
}

#[test]
fn transport_and_pool_shape_rules() {
    assert_eq!(
        invalid(&["transport", "executable"], json!("relative/connector")),
        RegistrationError::InvalidPath("transport.executable")
    );
    assert_eq!(
        invalid(&["transport", "environment", "LANG"], json!("en_US.UTF-8")),
        RegistrationError::InvalidEnvironment
    );
    assert_eq!(
        invalid(&["transport", "args"], json!(vec!["a"; 33])),
        RegistrationError::InvalidArgs
    );
    assert_eq!(
        invalid(&["binding", "pool", "pool_alias"], json!("a/b")),
        RegistrationError::PoolComponentContainsSlash
    );
    assert!(parse(mutated(&["binding", "authority_id"], json!(""))).is_err());
}

#[test]
fn digest_shapes_and_the_approved_gate() {
    assert_eq!(
        invalid(&["approval", "manifest_sha256"], json!("sha256:abc")),
        RegistrationError::InvalidDigest("approval.manifest_sha256")
    );
    assert_eq!(
        invalid(&["approval", "executable_sha256"], json!("A".repeat(64))),
        RegistrationError::InvalidDigest("approval.executable_sha256")
    );
    assert_eq!(
        invalid(&["approval", "approved"], json!(true)),
        RegistrationError::ApprovedWithoutDigests
    );
    assert_eq!(
        invalid(&["approval", "endpoint_owner"], json!("")),
        RegistrationError::InvalidText("approval.endpoint_owner")
    );
}

fn quota_observation_registration() -> Value {
    json!({
        "registration_id": "qo-1",
        "extension_id": "com.example.quota",
        "extension_version": "1.0.0",
        "enabled": true,
        "transport": {
            "kind": "oneshot_stdio",
            "executable": "/opt/example/quota",
            "args": [],
            "environment": {"LANG": "C.UTF-8", "LC_ALL": "C.UTF-8"}
        },
        "context": {"selector": "s", "handle": "h", "principal": "p", "authority": "a"},
        "expected": [{
            "id": "c1",
            "scope": {"kind": "account", "handle": "acct"},
            "metric": "total_tokens",
            "unit": {"kind": "tokens"},
            "window_uuid": "w", "provider": "prov",
            "account_fingerprint": "fp", "pool_alias": "alias",
            "max_staleness_secs": 60, "window_length_secs": 3600
        }],
        "binding_revision": "1",
        "binding_verified_at": "2026-01-01T00:00:00Z",
        "scope_configured_at": "2026-01-01T00:00:00Z",
        "timeout_ms": 1000,
        "trust_mode": "observation_only",
        "observation_confidence": "low",
        "approval": {
            "approved": false, "revision": "1", "executable_sha256": "",
            "manifest_sha256": "", "launch_tuple_sha256": "", "runtime_files": [],
            "endpoint_owner": "owner",
            "consent": {"consented_by": "operator", "recorded_at_reference": "r"}
        }
    })
}

#[test]
fn the_two_registration_kinds_reject_each_other() {
    use libra_governor_quota_observation::registration::Registration as QuotaRegistration;

    // Positive controls: each fixture is valid for its own loader.
    assert!(serde_json::from_value::<QuotaRegistration>(quota_observation_registration()).is_ok());
    assert!(parse(registration_json("/opt/example/connector")).is_ok());

    assert!(parse(quota_observation_registration()).is_err());
    assert!(
        serde_json::from_value::<QuotaRegistration>(registration_json("/opt/example/connector"))
            .is_err()
    );
}

fn write(dir: &std::path::Path, name: &str, value: &Value) {
    std::fs::write(dir.join(name), serde_json::to_vec(value).unwrap()).unwrap();
}

fn named(id: &str, alias: &str, enabled: bool) -> Value {
    let mut value = registration_json("/opt/example/connector");
    value["registration_id"] = json!(id);
    value["binding"]["pool"]["pool_alias"] = json!(alias);
    value["enabled"] = json!(enabled);
    value
}

#[test]
fn the_loader_reads_json_files_in_name_order_and_ignores_others() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "b.json", &named("second", "pool-b", true));
    write(dir.path(), "a.json", &named("first", "pool-a", true));
    std::fs::write(dir.path().join("notes.txt"), "not json").unwrap();
    let loaded = load_registrations(dir.path()).unwrap();
    let ids: Vec<_> = loaded.iter().map(|r| r.registration_id.as_str()).collect();
    assert_eq!(ids, ["first", "second"]);
}

#[test]
fn the_loader_fails_closed_on_a_bad_file() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.json", &named("first", "pool-a", true));
    std::fs::write(dir.path().join("b.json"), "{").unwrap();
    assert!(matches!(
        load_registrations(dir.path()),
        Err(RegistrationError::Parse(..))
    ));
    assert!(matches!(
        load_registrations(&dir.path().join("absent")),
        Err(RegistrationError::DirectoryRead(..))
    ));
}

#[test]
fn only_one_enabled_registration_may_own_a_pool() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.json", &named("first", "same-pool", true));
    write(dir.path(), "b.json", &named("second", "same-pool", true));
    assert!(matches!(
        load_registrations(dir.path()),
        Err(RegistrationError::DuplicatePoolBinding { .. })
    ));

    write(dir.path(), "b.json", &named("second", "same-pool", false));
    assert_eq!(load_registrations(dir.path()).unwrap().len(), 2);

    write(dir.path(), "b.json", &named("first", "other-pool", true));
    assert_eq!(
        check_uniqueness(&load_registrations_unchecked(dir.path())),
        Err(RegistrationError::DuplicateRegistrationId("first".into()))
    );
}

fn load_registrations_unchecked(dir: &std::path::Path) -> Vec<Registration> {
    ["a.json", "b.json"]
        .iter()
        .map(|name| serde_json::from_slice(&std::fs::read(dir.join(name)).unwrap()).unwrap())
        .collect()
}

#[test]
fn the_loader_refuses_an_oversized_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big.json");
    std::fs::write(&path, vec![b' '; 70_000]).unwrap();
    assert!(matches!(
        load_registrations(dir.path()),
        Err(RegistrationError::FileTooLarge(_))
    ));
}

#[test]
fn the_loader_refuses_a_symlinked_or_non_regular_file() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real.txt");
    write(dir.path(), "real.txt", &named("first", "pool-a", true));
    let link = dir.path().join("link.json");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert!(matches!(
        corporate_budget::registration::load_registration_file(&link),
        Err(RegistrationError::FileRead(..))
    ));
    assert!(matches!(
        corporate_budget::registration::load_registration_file(dir.path()),
        Err(RegistrationError::FileRead(..))
    ));
}
