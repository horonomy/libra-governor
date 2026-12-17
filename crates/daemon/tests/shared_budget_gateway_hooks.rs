//! HORO-2274 (S11f): the hook side of `enforcement = "gateway"` (replace
//! mode) -- `Admit`, `Stop`, `SubagentStop`, `SessionEnd`, the subagent sweep
//! and the readiness probe -- driven through the real request dispatch
//! (`handle_connection` over a socket pair) with an injected clock.
//!
//! In replace mode the gateway is the only writer of spend, so every hook path
//! must book nothing. "Nothing" is asserted as a whole-ledger diff, not as a
//! counter. A hold admitted before a flip to gateway mode still settles by
//! transcript (settlement follows the row, not the mode).
//!
//! Evidence class: **TestOwnedLive** (synthetic clients and SYNTHETIC
//! transcripts that mirror the documented Claude Code JSONL shape).

mod common;

use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;

use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use libra_governor_daemon::recon::ReconBudget;
use libra_governor_daemon::shared_budget::{
    gateway_key, gateway_orphans_at_start, gateway_reserve, GatewayReserveOutcome,
    GatewayReserveRequest, GatewayRun, ManualClock, SharedBudgetRuntime,
};
use libra_governor_daemon::shared_budget_file::SHARED_BUDGET_FILE_NAME;
use libra_governor_daemon::DaemonConfig;
use libra_governor_protocol::{
    wire, FinalizeOutcome, Request, RequestEnvelope, Response, ResponseEnvelope,
    SharedBudgetCheckState, SharedBudgetDenyReason, SharedBudgetOutcome, SharedBudgetRefusal,
    SharedBudgetRequest, SharedBudgetStatus, PROTOCOL_VERSION, SHARED_BUDGET_GUARANTEE,
    SHARED_BUDGET_GUARANTEE_GATEWAY,
};

const BASE: &str = "2027-01-15T12:00:00Z";
const SONNET: &str = "claude-sonnet-4-5";
const CAP: u64 = 100_000;
const HOLD: u64 = 1_000;

fn t(s: &str) -> OffsetDateTime {
    OffsetDateTime::parse(s, &Rfc3339).unwrap()
}

fn at(secs: i64) -> OffsetDateTime {
    t(BASE) + time::Duration::seconds(secs)
}

/// A valid file for the given mode, with one flat override so a gateway
/// reservation has an exact worst case (1000 tool-prompt tokens at 10 cents
/// plus 10 output tokens at 5 cents = 10_050).
fn file(enforcement: &str) -> String {
    file_with_hold(enforcement, HOLD)
}

fn file_with_hold(enforcement: &str, hold: u64) -> String {
    format!(
        r#"{{"schema_version":1,"monthly_cap_usd_cents":{CAP},"time_zone":"UTC",
        "turn_hold_usd_cents":{hold},"enforcement":"{enforcement}",
        "pricing_overrides":{{"flat-model":{{
        "input_usd_per_mtok":100000,"cache_creation_input_usd_per_mtok":100000,
        "cache_read_input_usd_per_mtok":10000,"output_usd_per_mtok":50000}}}}}}"#
    )
}

fn daemon_config(dir: &Path, shared_budget: SharedBudgetRuntime) -> DaemonConfig {
    DaemonConfig {
        socket_path: dir.join("d.sock"),
        ledger_path: dir.join("ledger.sqlite3"),
        log_path: dir.join("daemon.log"),
        recon_budget: ReconBudget::default(),
        replan_hysteresis: libra_governor_domain::ReplanHysteresisConfig::default(),
        policy: libra_governor_daemon::default_admission_policy(),
        lifetime_scope: libra_governor_domain::LifetimeScope::LifetimeBounded,
        reservation_ttl_secs: 900,
        gateway: None,
        gateway_stats: Arc::new(Default::default()),
        gateway_session_header: libra_governor_gateway::proxy::DEFAULT_SESSION_HEADER.to_string(),
        extensions: None,
        extension_runtime: std::sync::OnceLock::new(),
        outcome_authority: None,
        progressive_interval_secs: libra_governor_daemon::DEFAULT_PROGRESSIVE_INTERVAL_SECS,
        launch_gate: None,
        shared_budget: Arc::new(shared_budget),
    }
}

struct Fx {
    dir: tempfile::TempDir,
    clock: Arc<ManualClock>,
    config: DaemonConfig,
    ledger: libra_governor_ledger::LedgerStore,
}

impl Fx {
    fn new(enforcement: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(SHARED_BUDGET_FILE_NAME), file(enforcement)).unwrap();
        let clock = Arc::new(ManualClock::new(t(BASE)));
        let runtime = SharedBudgetRuntime::load(dir.path()).with_clock(clock.clone());
        let config = daemon_config(dir.path(), runtime);
        let ledger = libra_governor_ledger::LedgerStore::open(&config.ledger_path).unwrap();
        Self {
            dir,
            clock,
            config,
            ledger,
        }
    }

    /// Gateway mode with a `governor_held` gateway reported running.
    fn gateway() -> Self {
        let fx = Self::new("gateway");
        fx.config
            .shared_budget
            .set_gateway_run(GatewayRun::GovernorHeld);
        fx
    }

    /// Every table's rows, except the zero-amount settled charge rows (the
    /// watermark and offset rows) that a gateway-mode hook may leave behind.
    fn spend_fingerprint(&self) -> String {
        let conn = rusqlite::Connection::open_with_flags(
            &self.config.ledger_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let tables: Vec<String> = {
            let mut stmt = conn
                .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
                .unwrap();
            let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
            rows.map(Result::unwrap).collect()
        };
        let mut out = String::new();
        for table in tables {
            let filter = if table == "shared_pool_reservations" {
                " WHERE NOT (is_charge = 1 AND settled_amount = 0)"
            } else {
                ""
            };
            let mut stmt = conn
                .prepare(&format!("SELECT * FROM \"{table}\"{filter}"))
                .unwrap();
            let columns = stmt.column_count();
            let mut rows = stmt.query([]).unwrap();
            out.push_str(&format!("[{table}]\n"));
            while let Some(row) = rows.next().unwrap() {
                for i in 0..columns {
                    out.push_str(&format!("{:?}|", row.get_ref(i).unwrap()));
                }
                out.push('\n');
            }
        }
        out
    }

    /// Zero-amount settled `gateway-mark:` watermark rows (not offset rows).
    fn mark_rows(&self) -> i64 {
        let conn = rusqlite::Connection::open_with_flags(
            &self.config.ledger_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        conn.query_row(
            "SELECT COUNT(*) FROM shared_pool_reservations WHERE is_charge = 1 AND settled_amount = 0 AND idempotency_key LIKE 'gateway-mark:%'",
            [],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn call_versioned(&mut self, version: u32, request: Request) -> Response {
        let (client, server) = UnixStream::pair().unwrap();
        wire::write_message(
            &client,
            &RequestEnvelope {
                protocol_version: version,
                request,
            },
        )
        .unwrap();
        let mut current_task = None;
        libra_governor_daemon::handle_connection(
            server,
            &mut self.ledger,
            &mut current_task,
            &self.config,
        )
        .unwrap();
        let envelope: ResponseEnvelope = wire::read_message(BufReader::new(client)).unwrap();
        envelope.response
    }

    fn call(&mut self, request: Request) -> Response {
        self.call_versioned(PROTOCOL_VERSION, request)
    }

    fn sb(&mut self, request: SharedBudgetRequest) -> SharedBudgetOutcome {
        match self.call(Request::SharedBudget {
            shared_budget: request,
        }) {
            Response::SharedBudget(outcome) => *outcome,
            other => panic!("expected a SharedBudget response, got {other:?}"),
        }
    }

    fn admit(&mut self, session: &str) -> SharedBudgetOutcome {
        self.sb(SharedBudgetRequest::Admit {
            session_id: session.to_string(),
            agent_id: None,
            prompt_id: None,
            provider: None,
        })
    }

    fn status(&mut self) -> SharedBudgetStatus {
        match self.sb(SharedBudgetRequest::Status {}) {
            SharedBudgetOutcome::Status(s) => *s,
            other => panic!("expected Status, got {other:?}"),
        }
    }

    fn finalize(&mut self, session: &str, transcript: Option<&str>) {
        match self.call(Request::Finalize {
            agent_id: None,
            prompt_id: None,
            session_id: session.to_string(),
            model: None,
            provider: Some("claude-code".to_string()),
            transcript_path: transcript.map(String::from),
        }) {
            Response::Finalize(FinalizeOutcome::NoActiveTask) => {}
            other => panic!("expected Finalize(NoActiveTask), got {other:?}"),
        }
    }

    fn fingerprint(&self) -> String {
        common::ledger_fingerprint(&self.config.ledger_path)
    }

    /// Reserves and returns one gateway hold for `session` (left active).
    fn gateway_hold(&mut self, session: &str, request_id: &str) {
        let key = gateway_key("boot-1", request_id).unwrap();
        let req = GatewayReserveRequest {
            session_id: session,
            model: "flat-model",
            body_bytes: 0,
            max_tokens: Some(10),
            image_count: 0,
            fast_requested: false,
            key: &key,
            ttl_secs: 600,
        };
        match gateway_reserve(&mut self.ledger, &self.config.shared_budget, &req).unwrap() {
            GatewayReserveOutcome::Granted(_) => {}
            other => panic!("expected a grant, got {other:?}"),
        }
    }

    fn set_mode(&self, enforcement: &str) {
        self.set_file(&file(enforcement));
    }

    fn set_file(&self, json: &str) {
        std::fs::write(self.dir.path().join(SHARED_BUDGET_FILE_NAME), json).unwrap();
    }
}

fn rec(secs: i64, id: &str, session: &str, agent: Option<&str>, input_millions: u64) -> String {
    use libra_governor_daemon::usage::priced::TRANSCRIPT_SESSION_FIELD;
    let agent = agent
        .map(|a| format!(r#""agentId":"{a}","#))
        .unwrap_or_default();
    format!(
        r#"{{"type":"assistant","timestamp":"{}","{TRANSCRIPT_SESSION_FIELD}":"{session}",{agent}"message":{{"id":"{id}","model":"{SONNET}","usage":{{"input_tokens":{},"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":0}}}}}}"#,
        at(secs).format(&Rfc3339).unwrap(),
        input_millions * 1_000_000,
    )
}

/// A main transcript with one million input tokens (300 cents) and, next to
/// it, a subagent file with another million.
fn transcripts(dir: &Path, session: &str) -> (String, String) {
    let main = dir.join(format!("{session}.jsonl"));
    std::fs::write(&main, rec(5, "m1", session, None, 1) + "\n").unwrap();
    let subdir = dir.join(session).join("subagents");
    std::fs::create_dir_all(&subdir).unwrap();
    let sub = subdir.join("agent-a1.jsonl");
    std::fs::write(&sub, rec(6, "s1", session, Some("a1"), 1) + "\n").unwrap();
    (
        main.to_str().unwrap().to_string(),
        sub.to_str().unwrap().to_string(),
    )
}

// ---- Admit ----

#[test]
fn admit_in_gateway_mode_reserves_nothing_and_writes_nothing() {
    let mut fx = Fx::gateway();
    let before = fx.fingerprint();
    for _ in 0..2 {
        match fx.admit("sess-1") {
            SharedBudgetOutcome::GatewayMetered {
                remaining_usd_cents,
                period_end,
            } => {
                assert_eq!(remaining_usd_cents, CAP as i64);
                assert!(period_end.starts_with("2027-02-01"));
            }
            other => panic!("expected GatewayMetered, got {other:?}"),
        }
    }
    assert_eq!(fx.fingerprint(), before, "an Admit wrote to the ledger");
    assert!(
        fx.ledger
            .shared_pool_ids_with_prefix("metered:")
            .unwrap()
            .is_empty(),
        "an Admit must not even create the period's pool"
    );
}

#[test]
fn admit_in_gateway_mode_denies_when_remaining_is_below_the_hold() {
    let mut fx = Fx::gateway();
    // Nine worst-case reservations of 10_050 leave 9_550.
    for n in 0..9 {
        fx.gateway_hold("routed", &format!("r{n}"));
    }
    fx.set_file(&file_with_hold("gateway", 9_600));
    let before = fx.fingerprint();
    match fx.admit("sess-2") {
        SharedBudgetOutcome::Denied {
            reason: SharedBudgetDenyReason::CapExhausted,
            remaining_usd_cents,
            period_end,
            ..
        } => {
            assert_eq!(remaining_usd_cents, Some(9_550));
            assert!(period_end.is_some());
        }
        other => panic!("expected Denied cap_exhausted, got {other:?}"),
    }
    assert_eq!(fx.fingerprint(), before, "a denial wrote to the ledger");
}

#[test]
fn admit_in_gateway_mode_fails_closed_without_a_governor_held_gateway() {
    // No gateway configured at all.
    let mut none = Fx::new("gateway");
    let before = none.fingerprint();
    assert!(matches!(
        none.admit("s"),
        SharedBudgetOutcome::Denied {
            reason: SharedBudgetDenyReason::GatewayUnavailable,
            ..
        }
    ));
    assert_eq!(none.fingerprint(), before, "the denial wrote a row");

    // A pass-through (subscription) gateway is not governor_held.
    let mut passthrough = Fx::new("gateway");
    passthrough
        .config
        .shared_budget
        .set_gateway_run(GatewayRun::PassThrough);
    assert!(matches!(
        passthrough.admit("s"),
        SharedBudgetOutcome::Denied {
            reason: SharedBudgetDenyReason::GatewayUnavailable,
            ..
        }
    ));

    // With a governor_held gateway the same prompt is metered.
    let mut held = Fx::gateway();
    assert!(matches!(
        held.admit("s"),
        SharedBudgetOutcome::GatewayMetered { .. }
    ));

    // Hooks mode never needs a gateway.
    let mut hooks = Fx::new("hooks");
    assert!(matches!(
        hooks.admit("s"),
        SharedBudgetOutcome::Allowed { .. }
    ));

    // An invalid file is reported as such, before the gateway question.
    let mut invalid = Fx::new("gateway");
    invalid.set_file("{not json");
    assert!(matches!(
        invalid.admit("s"),
        SharedBudgetOutcome::Denied {
            reason: SharedBudgetDenyReason::ConfigInvalid,
            ..
        }
    ));
}

#[test]
fn a_tool_check_in_gateway_mode_never_denies_on_the_turn_hold_test() {
    let mut fx = Fx::gateway();
    for n in 0..9 {
        fx.gateway_hold("routed", &format!("r{n}"));
    }
    // Remaining (9_550) is below the hold (9_600): hooks mode would say
    // exhausted, gateway mode must not wedge an admitted turn.
    fx.set_file(&file_with_hold("gateway", 9_600));
    let before = fx.fingerprint();
    match fx.sb(SharedBudgetRequest::Check {
        session_id: "sess-1".into(),
        agent_id: None,
        provider: None,
    }) {
        SharedBudgetOutcome::Checked {
            state,
            remaining_usd_cents,
            ..
        } => {
            assert_eq!(state, SharedBudgetCheckState::Available);
            assert_eq!(remaining_usd_cents, 9_550);
        }
        other => panic!("expected Checked, got {other:?}"),
    }
    assert_eq!(fx.fingerprint(), before);
    // An invalid file still denies.
    fx.set_file("{not json");
    assert!(matches!(
        fx.sb(SharedBudgetRequest::Check {
            session_id: "sess-1".into(),
            agent_id: None,
            provider: None,
        }),
        SharedBudgetOutcome::Denied {
            reason: SharedBudgetDenyReason::ConfigInvalid,
            ..
        }
    ));
    // With no running governor_held gateway the same Check denies like Admit.
    let mut down = Fx::new("gateway");
    assert!(matches!(
        down.sb(SharedBudgetRequest::Check {
            session_id: "s".into(),
            agent_id: None,
            provider: None,
        }),
        SharedBudgetOutcome::Denied {
            reason: SharedBudgetDenyReason::GatewayUnavailable,
            ..
        }
    ));
    // Hooks mode keeps the exhausted answer.
    let mut hooks = Fx::new("hooks");
    hooks.set_file(&file_with_hold("hooks", 60_000));
    assert!(matches!(
        hooks.admit("holder"),
        SharedBudgetOutcome::Allowed { .. }
    ));
    assert!(matches!(
        hooks.sb(SharedBudgetRequest::Check {
            session_id: "s".into(),
            agent_id: None,
            provider: None,
        }),
        SharedBudgetOutcome::Checked {
            state: SharedBudgetCheckState::Exhausted,
            ..
        }
    ));
}

// ---- the charge paths book zero ----

#[test]
fn stop_subagent_stop_session_end_and_the_sweep_book_zero() {
    let mut fx = Fx::gateway();
    // A routed session gives the ledger real content to diff.
    fx.gateway_hold("sess-1", "r1");
    let (main, sub) = transcripts(fx.dir.path(), "sess-1");
    let before = fx.spend_fingerprint();

    // Stop: settle_turn plus the subagent sweep over sess-1/subagents.
    fx.finalize("sess-1", Some(&main));
    assert_eq!(fx.spend_fingerprint(), before, "Stop booked something");
    assert!(fx.mark_rows() >= 1, "Stop moved the lane watermark");

    // SubagentStop.
    let out = fx.sb(SharedBudgetRequest::ChargeAgentTranscript {
        session_id: "sess-1".into(),
        agent_id: Some("a1".into()),
        agent_transcript_path: sub,
    });
    assert_eq!(out, gateway_metered_refusal());
    assert_eq!(
        fx.spend_fingerprint(),
        before,
        "SubagentStop booked something"
    );

    // SessionEnd.
    let out = fx.sb(SharedBudgetRequest::SettleTail {
        session_id: "sess-1".into(),
        transcript_path: main.clone(),
        provider: None,
    });
    assert_eq!(out, gateway_metered_refusal());
    assert_eq!(
        fx.spend_fingerprint(),
        before,
        "SessionEnd booked something"
    );

    // Again: idempotent, still nothing.
    fx.finalize("sess-1", Some(&main));
    assert_eq!(fx.spend_fingerprint(), before);
    let st = fx.status();
    assert_eq!(st.used_usd_cents, 0);
}

fn gateway_metered_refusal() -> SharedBudgetOutcome {
    SharedBudgetOutcome::Refused {
        reason: SharedBudgetRefusal::GatewayMetered,
    }
}

#[test]
fn an_absent_or_invalid_file_leaves_the_gateway_mode_paths_on_their_old_answers() {
    // Absent: nothing is consulted or written.
    let mut absent = Fx::gateway();
    std::fs::remove_file(absent.dir.path().join(SHARED_BUDGET_FILE_NAME)).unwrap();
    absent.clock.set(at(1));
    let (main, sub) = transcripts(absent.dir.path(), "sess-1");
    let before = absent.fingerprint();
    absent.finalize("sess-1", Some(&main));
    assert_eq!(
        absent.sb(SharedBudgetRequest::ChargeAgentTranscript {
            session_id: "sess-1".into(),
            agent_id: Some("a1".into()),
            agent_transcript_path: sub.clone(),
        }),
        SharedBudgetOutcome::NotConfigured
    );
    assert_eq!(
        absent.sb(SharedBudgetRequest::SettleTail {
            session_id: "sess-1".into(),
            transcript_path: main.clone(),
            provider: None,
        }),
        SharedBudgetOutcome::NotConfigured
    );
    assert_eq!(absent.fingerprint(), before);

    // Invalid: denied config_invalid, nothing written.
    let mut invalid = Fx::gateway();
    invalid.set_file("{not json");
    invalid.clock.set(at(1));
    let (main, sub) = transcripts(invalid.dir.path(), "sess-1");
    let before = invalid.fingerprint();
    invalid.finalize("sess-1", Some(&main));
    for out in [
        invalid.sb(SharedBudgetRequest::ChargeAgentTranscript {
            session_id: "sess-1".into(),
            agent_id: Some("a1".into()),
            agent_transcript_path: sub,
        }),
        invalid.sb(SharedBudgetRequest::SettleTail {
            session_id: "sess-1".into(),
            transcript_path: main,
            provider: None,
        }),
    ] {
        assert!(
            matches!(
                out,
                SharedBudgetOutcome::Denied {
                    reason: SharedBudgetDenyReason::ConfigInvalid,
                    ..
                }
            ),
            "{out:?}"
        );
    }
    assert_eq!(invalid.fingerprint(), before);
}

#[test]
fn a_codex_lane_in_gateway_mode_keeps_hooks_semantics_and_is_never_counted_unrouted() {
    let mut fx = Fx::gateway();
    let before = fx.fingerprint();
    // Codex without the enrolment marker is inert: nothing is written.
    let out = fx.sb(SharedBudgetRequest::Admit {
        session_id: "cx-1".into(),
        agent_id: None,
        prompt_id: Some("t1".into()),
        provider: Some("codex".into()),
    });
    assert!(
        !matches!(out, SharedBudgetOutcome::GatewayMetered { .. }),
        "the gateway never sees Codex traffic: {out:?}"
    );
    assert_eq!(fx.fingerprint(), before);
    assert_eq!(fx.status().unrouted_sessions, 0);
}

#[test]
fn charge_agent_is_refused_in_gateway_mode_and_still_books_in_hooks_mode() {
    let charge = |fx: &mut Fx| {
        fx.sb(SharedBudgetRequest::ChargeAgent {
            session_id: "s".into(),
            agent_id: None,
            amount_usd_cents: 5,
            idempotency_key: "k".into(),
            charge_source: libra_governor_domain::ChargeSource::SubagentTranscript,
            event_time: None,
            provider: None,
        })
    };
    let mut fx = Fx::gateway();
    let before = fx.fingerprint();
    assert_eq!(charge(&mut fx), gateway_metered_refusal());
    assert_eq!(fx.fingerprint(), before);
    let mut hooks = Fx::new("hooks");
    assert!(matches!(
        charge(&mut hooks),
        SharedBudgetOutcome::Charged { .. }
    ));
}

#[test]
fn in_hooks_mode_the_same_paths_still_book() {
    let mut fx = Fx::new("hooks");
    let granted = fx.admit("sess-1");
    assert!(matches!(granted, SharedBudgetOutcome::Allowed { .. }));
    let (main, sub) = transcripts(fx.dir.path(), "sess-1");
    fx.finalize("sess-1", Some(&main));
    let st = fx.status();
    assert!(
        st.used_usd_cents >= 300,
        "the Stop and the sweep must still book in hooks mode"
    );
    let _ = sub;
}

// ---- mode flips ----

#[test]
fn a_hold_admitted_before_the_flip_still_settles_by_transcript() {
    let mut fx = Fx::new("hooks");
    let granted = fx.admit("sess-1");
    assert!(matches!(
        granted,
        SharedBudgetOutcome::Allowed {
            hold_usd_cents: HOLD,
            ..
        }
    ));
    let (main, _) = transcripts(fx.dir.path(), "sess-1");
    fx.set_mode("gateway");
    fx.clock.set(at(10));

    fx.finalize("sess-1", Some(&main));
    let st = fx.status();
    assert_eq!(st.enforcement, "gateway");
    assert_eq!(
        (st.used_usd_cents, st.reserved_usd_cents),
        (300, 0),
        "the pre-flip hold settled at the measured transcript spend"
    );

    // A second Stop adds nothing: the hold is final.
    fx.finalize("sess-1", Some(&main));
    assert_eq!(fx.status().used_usd_cents, 300);
}

// ---- unrouted sessions ----

#[test]
fn an_unrouted_session_is_counted_once_and_a_routed_one_is_not() {
    let mut fx = Fx::gateway();
    fx.gateway_hold("routed", "r1");
    let (routed, _) = transcripts(fx.dir.path(), "routed");
    let (bypass, _) = transcripts(fx.dir.path(), "bypass");
    assert_eq!(fx.mark_rows(), 0);

    fx.finalize("bypass", Some(&bypass));
    fx.finalize("bypass", Some(&bypass));
    let st = fx.status();
    assert_eq!(st.unrouted_sessions, 1, "distinct sessions, not Stops");
    assert_eq!(st.used_usd_cents, 0, "detection never charges");
    assert_eq!(
        fx.mark_rows(),
        0,
        "an unrouted Stop writes no watermark row"
    );

    fx.finalize("routed", Some(&routed));
    assert_eq!(
        fx.status().unrouted_sessions,
        1,
        "a routed session is not counted"
    );
    assert_eq!(fx.mark_rows(), 1, "a routed Stop writes one");
}

#[test]
fn hooks_mode_never_counts_unrouted_sessions() {
    let mut fx = Fx::new("hooks");
    let (main, _) = transcripts(fx.dir.path(), "bypass");
    fx.admit("bypass");
    fx.finalize("bypass", Some(&main));
    assert_eq!(fx.status().unrouted_sessions, 0);
}

// ---- readiness ----

#[test]
fn a_subagent_file_is_ready_at_once_in_gateway_mode_only() {
    let mut fx = Fx::gateway();
    let missing = fx
        .dir
        .path()
        .join("s/subagents/agent-a1.jsonl")
        .to_str()
        .unwrap()
        .to_string();
    let probe = |fx: &mut Fx| {
        fx.sb(SharedBudgetRequest::TranscriptReady {
            session_id: "s".into(),
            transcript_path: missing.clone(),
            provider: None,
        })
    };
    assert_eq!(
        probe(&mut fx),
        SharedBudgetOutcome::TranscriptReadiness { ready: true }
    );
    fx.set_mode("hooks");
    fx.clock.set(at(1));
    assert_eq!(
        probe(&mut fx),
        SharedBudgetOutcome::TranscriptReadiness { ready: false },
        "control: hooks mode still waits for a file that does not exist yet"
    );
}

// ---- Status ----

#[test]
fn status_reports_the_mode_its_label_and_the_gateway_counters() {
    let mut fx = Fx::gateway();
    fx.config.gateway_stats.record_truncated_settle();
    fx.config.gateway_stats.record_truncated_settle();
    fx.config.gateway_stats.record_input_bound_violation();
    fx.gateway_hold("routed", "r1");
    fx.gateway_hold("routed", "r2");
    let st = fx.status();
    assert_eq!(st.enforcement, "gateway");
    assert_eq!(st.guarantee, SHARED_BUDGET_GUARANTEE_GATEWAY);
    assert_eq!(st.gateway_in_flight, 2);
    assert_eq!(st.truncated_settles, 2);
    assert_eq!(st.input_bound_violations, 1);

    let mut hooks = Fx::new("hooks");
    let st = hooks.status();
    assert_eq!(st.enforcement, "hooks");
    assert_eq!(st.guarantee, SHARED_BUDGET_GUARANTEE);
    assert_eq!(
        (
            st.gateway_in_flight,
            st.truncated_settles,
            st.input_bound_violations
        ),
        (0, 0, 0)
    );
}

#[test]
fn status_counts_the_orphans_the_startup_sweep_booked() {
    let mut fx = Fx::gateway();
    fx.gateway_hold("routed", "r1");
    // A new process (a new boot id) books the previous process's hold.
    let booked =
        gateway_orphans_at_start(&mut fx.ledger, &fx.config.shared_budget, "boot-2").unwrap();
    assert_eq!(booked.len(), 1);
    let st = fx.status();
    assert_eq!(st.orphans_booked, 1);
    assert_eq!(st.gateway_in_flight, 0);
}

// ---- version skew ----

#[test]
fn a_v24_hook_is_refused_before_it_can_be_admitted_in_gateway_mode() {
    let mut fx = Fx::gateway();
    let before = fx.fingerprint();
    let response = fx.call_versioned(
        PROTOCOL_VERSION - 1,
        Request::SharedBudget {
            shared_budget: SharedBudgetRequest::Admit {
                session_id: "sess-1".into(),
                agent_id: None,
                prompt_id: None,
                provider: None,
            },
        },
    );
    match response {
        Response::Error { message } => {
            assert!(
                message.starts_with("protocol version mismatch"),
                "{message}"
            )
        }
        other => panic!("expected an error, got {other:?}"),
    }
    assert_eq!(fx.fingerprint(), before);
}

// ---- mode flips (both directions) ----

#[test]
fn a_flip_back_to_hooks_books_only_the_usage_after_the_gateway_turns() {
    let mut fx = Fx::new("hooks");
    let dir = fx.dir.path().to_path_buf();
    let main = dir.join("sess-1.jsonl");
    let path = main.to_str().unwrap().to_string();
    let lines = |ids: &[(i64, &str)]| {
        ids.iter()
            .map(|(secs, id)| rec(*secs, id, "sess-1", None, 1))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"
    };

    // 1. A hooks turn: 300 cents.
    fx.admit("sess-1");
    std::fs::write(&main, lines(&[(5, "h1")])).unwrap();
    fx.clock.set(at(10));
    fx.finalize("sess-1", Some(&path));
    assert_eq!(fx.status().used_usd_cents, 300);

    // 2. Gateway turns: the gateway meters them; the hooks book nothing.
    fx.set_mode("gateway");
    fx.config
        .shared_budget
        .set_gateway_run(GatewayRun::GovernorHeld);
    fx.clock.set(at(20));
    fx.gateway_hold("sess-1", "r1");
    std::fs::write(&main, lines(&[(5, "h1"), (25, "g1"), (30, "g2")])).unwrap();
    fx.clock.set(at(40));
    let before = fx.spend_fingerprint();
    fx.finalize("sess-1", Some(&path));
    assert_eq!(fx.spend_fingerprint(), before, "a gateway Stop booked");
    assert_eq!(fx.status().used_usd_cents, 300);

    // 3. Flip back to hooks: only the new turn is measured.
    fx.set_mode("hooks");
    fx.clock.set(at(50));
    fx.admit("sess-1");
    std::fs::write(
        &main,
        lines(&[(5, "h1"), (25, "g1"), (30, "g2"), (60, "h2")]),
    )
    .unwrap();
    fx.clock.set(at(70));
    fx.finalize("sess-1", Some(&path));
    assert_eq!(
        fx.status().used_usd_cents,
        600,
        "the two gateway-metered records must not be booked again"
    );
}

#[test]
fn a_flip_back_to_hooks_does_not_recharge_a_subagent_file_the_gateway_metered() {
    let mut fx = Fx::gateway();
    let dir = fx.dir.path().to_path_buf();
    fx.gateway_hold("sess-1", "r1");
    let sub_dir = dir.join("sess-1").join("subagents");
    std::fs::create_dir_all(&sub_dir).unwrap();
    let sub = sub_dir.join("agent-a1.jsonl");
    let path = sub.to_str().unwrap().to_string();
    std::fs::write(&sub, rec(5, "s1", "sess-1", Some("a1"), 1) + "\n").unwrap();
    let before = fx.spend_fingerprint();
    let charge = |fx: &mut Fx| {
        fx.sb(SharedBudgetRequest::ChargeAgentTranscript {
            session_id: "sess-1".into(),
            agent_id: Some("a1".into()),
            agent_transcript_path: path.clone(),
        })
    };
    assert_eq!(charge(&mut fx), gateway_metered_refusal());
    assert_eq!(fx.spend_fingerprint(), before);
    assert_eq!(fx.status().used_usd_cents, 0);

    // Flip back; the file grows by one record; only that one is charged.
    fx.set_mode("hooks");
    std::fs::write(
        &sub,
        rec(5, "s1", "sess-1", Some("a1"), 1)
            + "\n"
            + &rec(9, "s2", "sess-1", Some("a1"), 1)
            + "\n",
    )
    .unwrap();
    fx.clock.set(at(20));
    match charge(&mut fx) {
        SharedBudgetOutcome::TranscriptCharged {
            amount_charged_usd_cents,
            ..
        } => assert_eq!(amount_charged_usd_cents, 300),
        other => panic!("expected TranscriptCharged, got {other:?}"),
    }
    assert_eq!(fx.status().used_usd_cents, 300);
}

#[test]
fn session_end_settles_a_pre_flip_hold_and_books_nothing_else() {
    let mut fx = Fx::new("hooks");
    fx.admit("sess-1");
    let (main, _) = transcripts(fx.dir.path(), "sess-1");
    fx.set_mode("gateway");
    fx.config
        .shared_budget
        .set_gateway_run(GatewayRun::GovernorHeld);
    fx.clock.set(at(10));
    match fx.sb(SharedBudgetRequest::SettleTail {
        session_id: "sess-1".into(),
        transcript_path: main.clone(),
        provider: None,
    }) {
        SharedBudgetOutcome::TailSettled {
            amount_charged_usd_cents,
            ..
        } => assert_eq!(amount_charged_usd_cents, 300),
        other => panic!("expected TailSettled, got {other:?}"),
    }
    let st = fx.status();
    assert_eq!((st.used_usd_cents, st.reserved_usd_cents), (300, 0));
    // A second SessionEnd books nothing more.
    assert_eq!(
        fx.sb(SharedBudgetRequest::SettleTail {
            session_id: "sess-1".into(),
            transcript_path: main,
            provider: None,
        }),
        gateway_metered_refusal()
    );
    assert_eq!(fx.status().used_usd_cents, 300);
}

#[test]
fn a_flip_back_forgives_spend_the_gateway_did_not_meter() {
    // Documented residual: the watermark moves to the gateway Stop's time, so
    // transcript usage the gateway metered LESS than (here, none was settled)
    // is forgiven after a flip back rather than recovered by the hooks.
    let mut fx = Fx::gateway();
    let dir = fx.dir.path().to_path_buf();
    let main = dir.join("sess-1.jsonl");
    let path = main.to_str().unwrap().to_string();
    fx.gateway_hold("sess-1", "r1");
    std::fs::write(
        &main,
        rec(5, "u1", "sess-1", None, 1) + "\n" + &rec(6, "u2", "sess-1", None, 1) + "\n",
    )
    .unwrap();
    fx.clock.set(at(10));
    fx.finalize("sess-1", Some(&path));

    fx.set_mode("hooks");
    fx.clock.set(at(20));
    fx.admit("sess-1");
    std::fs::write(
        &main,
        rec(5, "u1", "sess-1", None, 1)
            + "\n"
            + &rec(6, "u2", "sess-1", None, 1)
            + "\n"
            + &rec(30, "h1", "sess-1", None, 1)
            + "\n",
    )
    .unwrap();
    fx.clock.set(at(40));
    fx.finalize("sess-1", Some(&path));
    assert_eq!(
        fx.status().used_usd_cents,
        300,
        "the two pre-flip records (600) are forgiven; only the hooks turn is booked"
    );
}

// ---- sync record guarantee (ADR-0028 D10, G0) ----

mod sync_guarantee {
    use super::*;
    use libra_governor_daemon::shared_budget::running_sync_guarantee;
    use libra_governor_domain::sync_record::SyncGuarantee as G;

    fn label(fx: &Fx, session: &str, provider: Option<&str>) -> G {
        running_sync_guarantee(&fx.ledger, &fx.config.shared_budget, session, provider)
    }

    #[test]
    fn hooks_mode_is_cooperative_for_both_claude_spellings_and_unknown_for_codex() {
        let mut fx = Fx::new("hooks");
        assert!(matches!(
            fx.admit("s1"),
            SharedBudgetOutcome::Allowed { .. }
        ));
        for provider in [None, Some("claude-code"), Some("claude_code")] {
            assert_eq!(label(&fx, "s1", provider), G::AdmissionBoundedCooperative);
        }
        // No evidence a Codex lane was cooperatively admitted for the task.
        assert_eq!(label(&fx, "s1", Some("codex")), G::Unknown);
    }

    #[test]
    fn a_hooks_task_no_hook_admitted_is_unknown_never_cooperative() {
        let mut fx = Fx::new("hooks");
        // No Admit ever reached the daemon for this lane: nothing shows the
        // task was cooperatively admitted.
        assert_eq!(
            label(&fx, "never-admitted", Some("claude-code")),
            G::Unknown
        );
        // Admitting a different lane is not evidence for this one.
        assert!(matches!(
            fx.admit("other"),
            SharedBudgetOutcome::Allowed { .. }
        ));
        assert_eq!(
            label(&fx, "never-admitted", Some("claude-code")),
            G::Unknown
        );
        assert_eq!(
            label(&fx, "other", Some("claude-code")),
            G::AdmissionBoundedCooperative
        );
    }

    fn set_hold_state(fx: &Fx, session: &str, state: &str) {
        let conn = rusqlite::Connection::open(&fx.config.ledger_path).unwrap();
        let n = conn
            .execute(
                "UPDATE shared_pool_reservations SET state = ?1 WHERE session_id = ?2 AND is_charge = 0",
                rusqlite::params![state, session],
            )
            .unwrap();
        assert_eq!(n, 1, "exactly one hold row for the lane");
    }

    #[test]
    fn a_subagent_only_hold_does_not_label_the_main_task_cooperative() {
        let mut fx = Fx::new("hooks");
        let outcome = fx.sb(SharedBudgetRequest::Admit {
            session_id: "s1".to_string(),
            agent_id: Some("sub-1".to_string()),
            prompt_id: None,
            provider: None,
        });
        assert!(matches!(outcome, SharedBudgetOutcome::Allowed { .. }));
        assert_eq!(label(&fx, "s1", Some("claude-code")), G::Unknown);
        // The main executor's own admission does count.
        assert!(matches!(
            fx.admit("s1"),
            SharedBudgetOutcome::Allowed { .. }
        ));
        assert_eq!(
            label(&fx, "s1", Some("claude-code")),
            G::AdmissionBoundedCooperative
        );
    }

    #[test]
    fn a_hooks_style_hold_does_not_make_a_gateway_mode_session_routed() {
        let mut fx = Fx::new("hooks");
        assert!(matches!(
            fx.admit("s1"),
            SharedBudgetOutcome::Allowed { .. }
        ));
        fx.set_mode("gateway");
        let rt = SharedBudgetRuntime::load(fx.dir.path()).with_clock(fx.clock.clone());
        rt.set_gateway_run(GatewayRun::GovernorHeld);
        assert_eq!(
            running_sync_guarantee(&fx.ledger, &rt, "s1", Some("claude-code")),
            G::Unknown
        );
    }

    #[test]
    fn a_hooks_hold_from_a_prior_period_still_counts() {
        let mut fx = Fx::new("hooks");
        assert!(matches!(
            fx.admit("s1"),
            SharedBudgetOutcome::Allowed { .. }
        ));
        fx.clock.set(t("2027-02-20T12:00:00Z"));
        assert_eq!(
            label(&fx, "s1", Some("claude-code")),
            G::AdmissionBoundedCooperative
        );
    }

    #[test]
    fn only_an_active_or_settled_hold_counts_not_a_released_or_expired_one() {
        let mut fx = Fx::new("hooks");
        assert!(matches!(
            fx.admit("s1"),
            SharedBudgetOutcome::Allowed { .. }
        ));
        for (state, counts) in [
            ("settled", true),
            ("released", false),
            ("expired", false),
            ("active", true),
        ] {
            set_hold_state(&fx, "s1", state);
            let expected = if counts {
                G::AdmissionBoundedCooperative
            } else {
                G::Unknown
            };
            assert_eq!(label(&fx, "s1", Some("claude-code")), expected, "{state}");
        }
    }

    #[test]
    fn a_routed_gateway_session_stays_routed_after_a_budget_period_rollover() {
        let mut fx = Fx::gateway();
        fx.gateway_hold("routed", "r1");
        assert_eq!(
            label(&fx, "routed", Some("claude-code")),
            G::GatewayReservedModelledWorstCase
        );
        // The task finalizes in the next monthly period: the gateway row lives
        // in the previous period's pool, yet the session was routed.
        fx.clock.set(t("2027-02-20T12:00:00Z"));
        assert_eq!(
            label(&fx, "routed", Some("claude-code")),
            G::GatewayReservedModelledWorstCase
        );
    }

    #[test]
    fn a_routed_gateway_session_gets_the_gateway_slug_for_both_spellings() {
        let mut fx = Fx::gateway();
        fx.gateway_hold("routed", "r1");
        for provider in [Some("claude-code"), Some("claude_code")] {
            assert_eq!(
                label(&fx, "routed", provider),
                G::GatewayReservedModelledWorstCase
            );
        }
    }

    #[test]
    fn a_gateway_session_that_bypassed_the_gateway_is_unknown_never_the_gateway_slug() {
        let mut fx = Fx::gateway();
        fx.gateway_hold("routed", "r1");
        let (bypass, _) = transcripts(fx.dir.path(), "bypass");
        fx.finalize("bypass", Some(&bypass));
        assert_eq!(fx.status().unrouted_sessions, 1);
        assert_eq!(label(&fx, "bypass", Some("claude-code")), G::Unknown);
        assert_eq!(label(&fx, "bypass", Some("claude_code")), G::Unknown);
        // The routed session is unaffected.
        assert_eq!(
            label(&fx, "routed", Some("claude-code")),
            G::GatewayReservedModelledWorstCase
        );
    }

    #[test]
    fn a_gateway_that_is_not_held_is_unknown_even_for_a_routed_session() {
        let mut fx = Fx::gateway();
        fx.gateway_hold("routed", "r1");
        for run in [GatewayRun::Stopped, GatewayRun::PassThrough] {
            fx.config.shared_budget.set_gateway_run(run);
            assert_eq!(label(&fx, "routed", Some("claude-code")), G::Unknown);
        }
    }

    #[test]
    fn a_codex_task_is_unknown_in_gateway_mode() {
        let mut fx = Fx::gateway();
        fx.gateway_hold("routed", "r1");
        assert_eq!(label(&fx, "routed", Some("codex")), G::Unknown);
    }

    #[test]
    fn a_hooks_to_gateway_flip_never_becomes_the_gateway_slug() {
        let mut fx = Fx::new("hooks");
        fx.set_mode("gateway");
        fx.config
            .shared_budget
            .set_gateway_run(GatewayRun::GovernorHeld);
        fx.gateway_hold("s1", "r1");
        assert_eq!(label(&fx, "s1", Some("claude-code")), G::Unknown);
    }

    #[test]
    fn a_gateway_to_hooks_flip_is_unknown() {
        let mut fx = Fx::gateway();
        fx.gateway_hold("s1", "r1");
        assert_eq!(
            label(&fx, "s1", Some("claude-code")),
            G::GatewayReservedModelledWorstCase
        );
        fx.set_mode("hooks");
        assert_eq!(label(&fx, "s1", Some("claude-code")), G::Unknown);
    }

    #[test]
    fn no_budget_file_is_none_and_an_invalid_one_is_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let ledger =
            libra_governor_ledger::LedgerStore::open(dir.path().join("l.sqlite3")).unwrap();
        let absent = SharedBudgetRuntime::absent();
        assert_eq!(
            running_sync_guarantee(&ledger, &absent, "s1", Some("claude-code")),
            G::None
        );

        let bad = tempfile::tempdir().unwrap();
        std::fs::write(bad.path().join(SHARED_BUDGET_FILE_NAME), "{not json").unwrap();
        let invalid = SharedBudgetRuntime::load(bad.path());
        assert_eq!(
            running_sync_guarantee(&ledger, &invalid, "s1", Some("claude-code")),
            G::Unknown
        );
    }
}
