//! HORO-2282 (C2): Codex turn settlement, turn-scoped from the rollout, dark.
//!
//! Evidence class: **TestOwnedLive** -- synthetic rollouts that reproduce the
//! shape of `fixtures/codex-rollout-token-usage.jsonl` (the shared fixture has
//! no `task_started` line, so a turn-scoped reader cannot start from it; the
//! numbers below are its turn 2 and turn 1, with the start markers added). No
//! real Codex host runs.
//!
//! `settle_codex_turn` is exercised directly against a `LedgerStore` and a
//! `ManualClock` runtime. The holds come from the real `admit` on the derived
//! Codex lane (honoured since C3, HORO-2283, because every fixture that admits
//! writes the marker); the `SettleTurn` wire request and the hooks are tested
//! in `shared_budget_core.rs` and `crates/cli/tests/shared_budget_hooks.rs`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use libra_governor_daemon::shared_budget::{
    admit, budget_lane, settle_codex_turn, status, Clock, CodexSettlement, ManualClock,
    SharedBudgetRuntime,
};
use libra_governor_daemon::shared_budget_file::SHARED_BUDGET_FILE_NAME;
use libra_governor_daemon::usage::codex_priced::price_codex_turn;
use libra_governor_daemon::usage::TurnUsage;
use libra_governor_domain::{
    ChargeSource, ExecutorKind, IanaTimeZone, PoolId, PrincipalId, QuotaUnit, ReservationState,
    SharedPoolReservation, SharedPoolReservationId, LOCAL_BUDGET_OWNER,
};
use libra_governor_ledger::{
    CapacitySource, ExecutorAttribution, LedgerStore, MeteredReserveRequest, PruneRequest,
    SharedPoolReserveRequest,
};
use libra_governor_protocol::SharedBudgetOutcome;

const BASE: &str = "2027-01-15T12:00:00Z";
const OWNER_PREFIX: &str = "metered:local-budget/";
const POOL_JAN: &str = "metered:local-budget/monthly-2027-01";
const SESSION: &str = "codex-sess-1";
const MODEL: &str = "gpt-test-1";
const HOLD: u64 = 1_000;
const CAP: u64 = 100_000;

/// $/Mtok chosen so that fixture turn 2 (fresh 100, cache-write 400,
/// cache-read 1500, output 80) is 2,750,080 micro-dollars = 275.008 cents ->
/// 276 after one round-up, and 351 if the 30 reasoning tokens were added on
/// top of output (3,500,110 micro-dollars = 350.011 cents).
const OVERRIDES: &str = r#","pricing_overrides":{"gpt-test-1":{"input_usd_per_mtok":1000.0,
    "cache_creation_input_usd_per_mtok":1250.0,"cache_read_input_usd_per_mtok":100.0,
    "output_usd_per_mtok":25001.0}}"#;

fn t(s: &str) -> OffsetDateTime {
    OffsetDateTime::parse(s, &Rfc3339).unwrap()
}

fn cfg_json(hold: u64, overrides: bool) -> String {
    format!(
        r#"{{"schema_version":1,"monthly_cap_usd_cents":{CAP},"time_zone":"UTC","turn_hold_usd_cents":{hold}{}}}"#,
        if overrides { OVERRIDES } else { "" }
    )
}

fn principal() -> PrincipalId {
    PrincipalId(LOCAL_BUDGET_OWNER.to_string())
}

fn lp(s: &str) -> String {
    format!("{}:{s}", s.len())
}

fn lane() -> String {
    budget_lane(SESSION, Some("codex")).unwrap()
}

struct Fx {
    /// The configured per-turn hold, for helpers that reserve directly.
    hold: u64,
    dir: tempfile::TempDir,
    clock: Arc<ManualClock>,
    rt: SharedBudgetRuntime,
    ledger: Option<LedgerStore>,
}

impl Fx {
    fn new(config: &str, marker: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(SHARED_BUDGET_FILE_NAME), config).unwrap();
        if marker {
            std::fs::write(dir.path().join("shared-budget.codex"), b"").unwrap();
        }
        let clock = Arc::new(ManualClock::new(t(BASE)));
        let rt = SharedBudgetRuntime::load(dir.path()).with_clock(clock.clone());
        let ledger = Some(LedgerStore::open(dir.path().join("ledger.sqlite3")).unwrap());
        Self {
            hold: HOLD,
            dir,
            clock,
            rt,
            ledger,
        }
    }

    fn ledger(&mut self) -> &mut LedgerStore {
        self.ledger.as_mut().unwrap()
    }

    /// A daemon restart: the ledger connection and the runtime are rebuilt
    /// from disk.
    fn restart(&mut self) {
        self.ledger = None;
        self.rt = SharedBudgetRuntime::load(self.dir.path()).with_clock(self.clock.clone());
        self.ledger = Some(LedgerStore::open(self.dir.path().join("ledger.sqlite3")).unwrap());
    }

    /// The real `Admit` for a Codex main-lane turn (the marker is present in
    /// every fixture that admits).
    fn admit(&mut self, turn: &str) -> SharedPoolReservationId {
        let rt = &self.rt;
        let ledger = self.ledger.as_mut().unwrap();
        match admit(ledger, rt, SESSION, None, Some(turn), Some("codex")).unwrap() {
            SharedBudgetOutcome::Allowed { reservation_id, .. } => reservation_id,
            other => panic!("expected a grant, got {other:?}"),
        }
    }

    fn settle(&mut self, turn: &str, model: Option<&str>, path: Option<&Path>) -> CodexSettlement {
        let path = path.map(|p| p.to_str().unwrap().to_string());
        let rt = &self.rt;
        let ledger = self.ledger.as_mut().unwrap();
        settle_codex_turn(ledger, rt, SESSION, turn, model, path.as_deref()).unwrap()
    }

    fn holds(&self) -> Vec<SharedPoolReservation> {
        self.ledger
            .as_ref()
            .unwrap()
            .shared_lane_holds(
                &principal(),
                &lane(),
                None,
                ExecutorKind::AgentAbsent,
                OWNER_PREFIX,
            )
            .unwrap()
    }

    fn post_hoc(&self, turn: &str) -> Option<SharedPoolReservation> {
        let key = format!("codex-turn:{}|{}", lp(&lane()), lp(turn));
        self.ledger
            .as_ref()
            .unwrap()
            .find_shared_reservation_by_key(&principal(), &key, OWNER_PREFIX)
            .unwrap()
    }

    fn used_reserved(&self) -> (u64, u64) {
        let s = status(self.ledger.as_ref().unwrap(), &self.rt).unwrap();
        (s.used_usd_cents, s.reserved_usd_cents)
    }

    /// Every table's rows as text, read through a separate connection.
    fn fingerprint(&self) -> String {
        let conn = rusqlite::Connection::open_with_flags(
            self.dir.path().join("ledger.sqlite3"),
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
            let mut stmt = conn.prepare(&format!("SELECT * FROM \"{table}\"")).unwrap();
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

    fn rollout(&self, name: &str, lines: &[String]) -> PathBuf {
        let path = self.dir.path().join(name);
        let mut body = lines.join("\n");
        body.push('\n');
        std::fs::write(&path, body).unwrap();
        path
    }
}

fn fx_with_hold(hold: u64, overrides: bool, marker: bool) -> Fx {
    let mut fx = Fx::new(&cfg_json(hold, overrides), marker);
    fx.hold = hold;
    fx
}

fn fx() -> Fx {
    fx_with_hold(HOLD, true, true)
}

// ---------------------------------------------------------------------
// Synthetic rollout lines (shapes from codex_turn.rs's own tests)
// ---------------------------------------------------------------------

fn task_started(turn: &str) -> String {
    format!(r#"{{"type":"event_msg","payload":{{"type":"task_started","turn_id":"{turn}"}}}}"#)
}

fn task_complete(turn: &str) -> String {
    format!(r#"{{"type":"event_msg","payload":{{"type":"task_complete","turn_id":"{turn}"}}}}"#)
}

/// `usage` = `[input, cached, cache_write, output, reasoning]`; the turn's
/// running total is `turn_total` (the same as `usage` for a one-record turn).
fn usage_record(turn: &str, session: &str, usage: [i64; 5], turn_total: [i64; 5]) -> String {
    let fields = |u: [i64; 5]| {
        format!(
            r#"{{"input_tokens":{},"cached_input_tokens":{},"cache_write_input_tokens":{},"output_tokens":{},"reasoning_output_tokens":{},"total_tokens":{}}}"#,
            u[0],
            u[1],
            u[2],
            u[3],
            u[4],
            u[0] + u[3]
        )
    };
    format!(
        r#"{{"type":"token_usage_record","payload":{{"turn_id":"{turn}","thread_id":"{SESSION}","session_id":"{session}","root_turn_id":"{turn}","response_id":"resp","usage":{},"turn_token_usage":{},"thread_token_usage":{}}}}}"#,
        fields(usage),
        fields(turn_total),
        fields(turn_total),
    )
}

/// Fixture turn 2: fresh 100, cache-write 400, cache-read 1500, output 80
/// (reasoning 30 is inside the 80). Priced at 276 cents by [`OVERRIDES`].
const TURN_BIG: [i64; 5] = [2000, 1500, 400, 80, 30];
const BIG_CENTS: u64 = 276;
/// Fixture turn 1: fresh 100, cache-write 300, cache-read 600, output 50.
/// 1,785,050 micro-dollars = 178.505 cents -> 179.
const TURN_SMALL: [i64; 5] = [1000, 600, 300, 50, 20];
const SMALL_CENTS: u64 = 179;

fn turn_lines(turn: &str, usage: [i64; 5]) -> Vec<String> {
    vec![
        task_started(turn),
        usage_record(turn, SESSION, usage, usage),
        task_complete(turn),
    ]
}

fn settled(o: &CodexSettlement) -> (u64, bool, Option<&'static str>) {
    match o {
        CodexSettlement::Settled {
            settled_usd_cents,
            usage_known,
            unmeasured_reason,
            ..
        } => (*settled_usd_cents, *usage_known, *unmeasured_reason),
        other => panic!("expected Settled, got {other:?}"),
    }
}

// ---------------------------------------------------------------------
// Pricing
// ---------------------------------------------------------------------

#[test]
fn price_codex_turn_refuses_an_unknown_model_even_for_zero_usage() {
    let table = libra_governor_gateway::pricing::PricingTable::pinned();
    assert_eq!(
        price_codex_turn(&TurnUsage::default(), "gpt-unknown-9", &table),
        None,
        "an unknown model is unpriced, never a priced zero"
    );
}

/// HORO-2325 (C7-Codex, 2026-11-15): three real `codex exec` turns on `gpt-6.1-sol`
/// each wrote 13,077 cache tokens (input 13,209, cached 0, output 5). The
/// provider billed 0.0330 USD per turn (cache writes at 1.25x input); Libra
/// settled 3 cents because v4 priced a write as plain input. Rounded up once
/// per turn at the invoiced rates it is 4.
#[test]
fn price_codex_turn_prices_gpt_6_1_sol_cache_writes_at_the_invoiced_rate() {
    let table = libra_governor_gateway::pricing::PricingTable::pinned();
    let c7_turn = TurnUsage {
        input_tokens: 132,
        cache_creation_input_tokens: 13_077,
        cache_read_input_tokens: 0,
        output_tokens: 5,
        records: 1,
    };
    assert_eq!(price_codex_turn(&c7_turn, "gpt-6.1-sol", &table), Some(4));
}

#[test]
fn a_measured_c7_codex_turn_on_the_pinned_gpt_6_1_sol_row_settles_four_cents_not_three() {
    let mut fx = fx_with_hold(HOLD, false, true);
    fx.admit("turn-c7");
    // [input incl. cache writes, cached, cache write, output, reasoning]
    let path = fx.rollout(
        "c7.jsonl",
        &turn_lines("turn-c7", [13_209, 0, 13_077, 5, 0]),
    );
    let out = fx.settle("turn-c7", Some("gpt-6.1-sol"), Some(&path));
    assert_eq!(settled(&out), (4, true, None));
}

// ---------------------------------------------------------------------
// Measured settlement
// ---------------------------------------------------------------------

#[test]
fn measured_turn_with_overrides_books_exact_cents_with_reasoning_not_double_added() {
    let mut fx = fx();
    fx.admit("turn-a");
    let path = fx.rollout("r.jsonl", &turn_lines("turn-a", TURN_BIG));
    let out = fx.settle("turn-a", Some(MODEL), Some(&path));
    // 276 = ceil(275.008); adding the 30 reasoning tokens would be 351.
    assert_eq!(settled(&out), (BIG_CENTS, true, None));
    let holds = fx.holds();
    assert_eq!(holds.len(), 1);
    assert_eq!(holds[0].state, ReservationState::Settled);
    assert_eq!(holds[0].settled_amount, Some(BIG_CENTS));
    assert_eq!(holds[0].usage_known, Some(true));
    assert_eq!(fx.used_reserved(), (BIG_CENTS, 0));
}

#[test]
fn a_measured_turn_above_the_hold_records_the_overrun_unclamped() {
    let mut fx = fx_with_hold(100, true, true);
    fx.admit("turn-a");
    let path = fx.rollout("r.jsonl", &turn_lines("turn-a", TURN_BIG));
    let out = fx.settle("turn-a", Some(MODEL), Some(&path));
    match out {
        CodexSettlement::Settled {
            hold_usd_cents,
            settled_usd_cents,
            overrun_usd_cents,
            usage_known,
            ..
        } => {
            assert_eq!(hold_usd_cents, 100);
            assert_eq!(settled_usd_cents, BIG_CENTS);
            assert_eq!(overrun_usd_cents, BIG_CENTS - 100);
            assert!(usage_known);
        }
        other => panic!("expected Settled, got {other:?}"),
    }
}

/// HORO-2350: `book_charge` never accepts one charge above ten months of
/// budget (`CAP * 10`); a measured settlement now follows the same bound.
/// Below it the real spend is recorded in full, above it the measurement is
/// not believed (corrupt or forged rollout) and is not booked, clipped or
/// otherwise turned into a number.
const CEILING_CENTS: u64 = CAP * 10;
const _: () = assert!(997_615 < CEILING_CENTS);

#[test]
fn a_large_but_plausible_measured_turn_is_recorded_in_full_not_clipped() {
    let mut fx = fx();
    fx.admit("turn-a");
    // 399,000 output tokens at 2.5001 cents each, plus the fixture's input:
    // 997,615 cents, just under the ten-month bound.
    let path = fx.rollout(
        "r.jsonl",
        &turn_lines("turn-a", [2000, 1500, 400, 399_000, 30]),
    );
    let out = fx.settle("turn-a", Some(MODEL), Some(&path));
    assert_eq!(settled(&out), (997_615, true, None));
    assert_eq!(fx.holds()[0].settled_amount, Some(997_615));
}

#[test]
fn a_measured_turn_above_ten_months_of_budget_is_not_booked_and_is_named() {
    let mut fx = fx();
    fx.admit("turn-a");
    let path = fx.rollout(
        "r.jsonl",
        &turn_lines("turn-a", [2000, 1500, 400, 600_000, 30]),
    );
    let out = fx.settle("turn-a", Some(MODEL), Some(&path));
    // The flat hold stands, flagged unmeasured with its own reason: neither
    // the implausible figure nor a clipped copy of it reaches the ledger.
    assert_eq!(settled(&out), (HOLD, false, Some("usage_implausible")));
    let holds = fx.holds();
    assert_eq!(holds[0].settled_amount, Some(HOLD));
    assert_eq!(holds[0].usage_known, Some(false));
    assert_eq!(fx.used_reserved(), (HOLD, 0));
}

#[test]
fn default_without_gpt_overrides_books_the_flat_hold_unmeasured_and_names_the_model() {
    let mut fx = fx_with_hold(HOLD, false, true);
    fx.admit("turn-a");
    let path = fx.rollout("r.jsonl", &turn_lines("turn-a", TURN_BIG));
    let out = fx.settle("turn-a", Some(MODEL), Some(&path));
    assert_eq!(settled(&out), (HOLD, false, Some("unpriced_model")));
    assert_eq!(fx.holds()[0].usage_known, Some(false));
    let st = status(fx.ledger.as_ref().unwrap(), &fx.rt).unwrap();
    assert_eq!(st.unpriced_models, vec![MODEL.to_string()]);
    assert_eq!(st.unmeasured_settlements, 1);
}

/// C9: fresh 1,000,000, cache-write 500,000, cache-read 1,000,000, output
/// 200,001 (reasoning 50,000 is inside the output). At the pinned
/// `gpt-6.1-sol` price (2.00 in / 2.50 cache-write / 0.10 cached / 10.00 out
/// per Mtok; the cache-write rate is the provider's invoiced 1.25x, HORO-2325)
/// that is 5,350,010 micro-dollars = 535.001 cents -> 536.
const TURN_PINNED: [i64; 5] = [2_500_000, 1_000_000, 500_000, 200_001, 50_000];
const PINNED_CENTS: u64 = 536;
/// The same turn at an override of 4.00 in / 4.00 cache-write / 0.20 cached /
/// 20.00 out: 10,200,020 micro-dollars = 1020.002 cents -> 1021.
const OVERRIDDEN_CENTS: u64 = 1021;

fn gpt_6_1_sol_override() -> String {
    r#","pricing_overrides":{"gpt-6.1-sol":{"input_usd_per_mtok":4.0,
    "cache_creation_input_usd_per_mtok":4.0,"cache_read_input_usd_per_mtok":0.2,
    "output_usd_per_mtok":20.0}}"#
        .to_string()
}

#[test]
fn a_pinned_gpt_model_with_no_override_books_the_pinned_price_measured() {
    let mut fx = fx_with_hold(HOLD, false, true);
    fx.admit("turn-a");
    let path = fx.rollout("r.jsonl", &turn_lines("turn-a", TURN_PINNED));
    let out = fx.settle("turn-a", Some("gpt-6.1-sol"), Some(&path));
    assert_eq!(settled(&out), (PINNED_CENTS, true, None));
    assert_eq!(fx.holds()[0].settled_amount, Some(PINNED_CENTS));
    let st = status(fx.ledger.as_ref().unwrap(), &fx.rt).unwrap();
    assert!(st.unpriced_models.is_empty(), "{:?}", st.unpriced_models);
}

#[test]
fn a_dated_snapshot_of_a_pinned_gpt_model_books_the_pinned_price() {
    let mut fx = fx_with_hold(HOLD, false, true);
    fx.admit("turn-a");
    let path = fx.rollout("r.jsonl", &turn_lines("turn-a", TURN_PINNED));
    let out = fx.settle("turn-a", Some("gpt-6.1-sol-20261024"), Some(&path));
    assert_eq!(settled(&out), (PINNED_CENTS, true, None));
}

#[test]
fn a_gpt_override_beats_the_pinned_price_through_the_settle_path() {
    let base = cfg_json(HOLD, false);
    let config = format!(
        "{}{}}}",
        base.strip_suffix('}').expect("a JSON object"),
        gpt_6_1_sol_override()
    );
    let mut fx = Fx::new(&config, true);
    fx.admit("turn-a");
    let path = fx.rollout("r.jsonl", &turn_lines("turn-a", TURN_PINNED));
    let out = fx.settle("turn-a", Some("gpt-6.1-sol"), Some(&path));
    assert_eq!(settled(&out), (OVERRIDDEN_CENTS, true, None));
}

#[test]
fn a_gpt_variant_that_is_not_pinned_books_the_flat_hold_unmeasured() {
    let mut fx = fx_with_hold(HOLD, false, true);
    fx.admit("turn-a");
    let path = fx.rollout("r.jsonl", &turn_lines("turn-a", TURN_PINNED));
    let out = fx.settle("turn-a", Some("gpt-6.1-sol-pro"), Some(&path));
    assert_eq!(settled(&out), (HOLD, false, Some("unpriced_model")));
    let st = status(fx.ledger.as_ref().unwrap(), &fx.rt).unwrap();
    assert_eq!(st.unpriced_models, vec!["gpt-6.1-sol-pro".to_string()]);
}

#[test]
fn an_absent_model_books_the_flat_hold_unmeasured() {
    let mut fx = fx();
    fx.admit("turn-a");
    let path = fx.rollout("r.jsonl", &turn_lines("turn-a", TURN_BIG));
    let out = fx.settle("turn-a", None, Some(&path));
    assert_eq!(settled(&out), (HOLD, false, Some("unpriced_model")));
}

// ---------------------------------------------------------------------
// Unmeasurable rollouts settle at the flat hold, never at 0
// ---------------------------------------------------------------------

fn assert_flat_hold(out: &CodexSettlement, reason: &str) {
    assert_eq!(settled(out), (HOLD, false, Some(reason_static(reason))));
}

fn reason_static(reason: &str) -> &'static str {
    match reason {
        "transcript_inconsistent" => "transcript_inconsistent",
        "no_transcript_path" => "no_transcript_path",
        "transcript_unreadable" => "transcript_unreadable",
        other => panic!("unexpected reason {other}"),
    }
}

#[test]
fn a_half_written_tail_books_the_flat_hold() {
    let mut fx = fx();
    fx.admit("turn-a");
    let path = fx.rollout("r.jsonl", &turn_lines("turn-a", TURN_BIG));
    // The writer was mid-line: no trailing newline.
    let mut body = std::fs::read_to_string(&path).unwrap();
    body.pop();
    std::fs::write(&path, body).unwrap();
    let out = fx.settle("turn-a", Some(MODEL), Some(&path));
    assert_flat_hold(&out, "transcript_inconsistent");
}

#[test]
fn a_rollout_of_another_session_books_the_flat_hold_and_imports_nothing() {
    let mut fx = fx();
    fx.admit("turn-a");
    let path = fx.rollout(
        "r.jsonl",
        &[
            task_started("turn-a"),
            usage_record("turn-a", "some-other-session", TURN_BIG, TURN_BIG),
            task_complete("turn-a"),
        ],
    );
    let out = fx.settle("turn-a", Some(MODEL), Some(&path));
    assert_flat_hold(&out, "transcript_inconsistent");
    assert_eq!(fx.used_reserved(), (HOLD, 0));
}

#[test]
fn a_running_total_mismatch_books_the_flat_hold() {
    let mut fx = fx();
    fx.admit("turn-a");
    let mut running = TURN_BIG;
    running[3] += 1;
    let path = fx.rollout(
        "r.jsonl",
        &[
            task_started("turn-a"),
            usage_record("turn-a", SESSION, TURN_BIG, running),
            task_complete("turn-a"),
        ],
    );
    let out = fx.settle("turn-a", Some(MODEL), Some(&path));
    assert_flat_hold(&out, "transcript_inconsistent");
}

#[test]
fn a_turn_id_absent_from_the_rollout_books_the_flat_hold() {
    let mut fx = fx();
    fx.admit("turn-a");
    let path = fx.rollout("r.jsonl", &turn_lines("some-other-turn", TURN_BIG));
    let out = fx.settle("turn-a", Some(MODEL), Some(&path));
    assert_flat_hold(&out, "transcript_inconsistent");
}

#[test]
fn no_transcript_path_and_a_missing_file_book_the_flat_hold() {
    let mut fx = fx();
    fx.admit("turn-a");
    let out = fx.settle("turn-a", Some(MODEL), None);
    assert_flat_hold(&out, "no_transcript_path");

    let mut fx = self::fx();
    fx.admit("turn-a");
    let missing = fx.dir.path().join("does-not-exist.jsonl");
    let out = fx.settle("turn-a", Some(MODEL), Some(&missing));
    assert_flat_hold(&out, "transcript_unreadable");
}

#[test]
fn an_invalid_config_books_the_flat_hold_and_does_not_use_its_overrides() {
    let mut fx = fx();
    fx.admit("turn-a");
    let path = fx.rollout("r.jsonl", &turn_lines("turn-a", TURN_BIG));
    std::fs::write(fx.dir.path().join(SHARED_BUDGET_FILE_NAME), "{ not json").unwrap();
    let out = fx.settle("turn-a", Some(MODEL), Some(&path));
    assert_eq!(settled(&out), (HOLD, false, Some("config_invalid")));
}

// ---------------------------------------------------------------------
// Idempotency and turn scoping
// ---------------------------------------------------------------------

#[test]
fn a_replayed_settle_turn_writes_nothing() {
    let mut fx = fx();
    fx.admit("turn-a");
    let path = fx.rollout("r.jsonl", &turn_lines("turn-a", TURN_BIG));
    fx.settle("turn-a", Some(MODEL), Some(&path));
    let before = fx.fingerprint();
    let again = fx.settle("turn-a", Some(MODEL), Some(&path));
    assert!(
        matches!(again, CodexSettlement::AlreadySettled),
        "{again:?}"
    );
    assert_eq!(fx.fingerprint(), before, "a replay writes no row");
}

#[test]
fn settle_turn_for_t1_after_admit_of_t2_leaves_the_t2_hold_untouched() {
    let mut fx = fx();
    let h1 = fx.admit("turn-1");
    let mut lines = turn_lines("turn-1", TURN_SMALL);
    let path = fx.rollout("r.jsonl", &lines);
    fx.settle("turn-1", Some(MODEL), Some(&path));
    let h2 = fx.admit("turn-2");
    assert_ne!(h1, h2, "a settled hold is not renewed");
    lines.extend(turn_lines("turn-2", TURN_BIG));
    fx.rollout("r.jsonl", &lines);
    let before = fx.fingerprint();
    // A late or duplicate Stop for T1 must not settle T2's pending hold.
    let again = fx.settle("turn-1", Some(MODEL), Some(&path));
    assert!(
        matches!(again, CodexSettlement::AlreadySettled),
        "{again:?}"
    );
    assert_eq!(fx.fingerprint(), before);
    let pending: Vec<_> = fx
        .holds()
        .into_iter()
        .filter(|h| h.state == ReservationState::Active)
        .collect();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, h2);
}

#[test]
fn interrupt_then_reprompt_books_both_turns_of_the_renewed_hold() {
    let mut fx = fx();
    let h1 = fx.admit("turn-1");
    // No Stop for turn-1 (interrupted); the re-prompt renews the same hold.
    let h2 = fx.admit("turn-2");
    assert_eq!(h1, h2, "a live hold is renewed, not reserved again");
    let mut lines = turn_lines("turn-1", TURN_SMALL);
    lines.extend(turn_lines("turn-2", TURN_BIG));
    let path = fx.rollout("r.jsonl", &lines);
    let out = fx.settle("turn-2", Some(MODEL), Some(&path));
    assert_eq!(
        settled(&out),
        (SMALL_CENTS + BIG_CENTS, true, None),
        "a reader of turn-2 alone would book only {BIG_CENTS}"
    );
    assert_eq!(fx.holds().len(), 1);
}

#[test]
fn an_unmeasurable_turn_in_a_renewed_hold_settles_at_the_larger_of_priced_and_hold() {
    // turn-1 measured (276 > hold 100), turn-2 missing from the rollout:
    // the measured part alone already exceeds the hold, so it is booked as
    // measured.
    let mut fx = fx_with_hold(100, true, true);
    fx.admit("turn-1");
    fx.admit("turn-2");
    let path = fx.rollout("r.jsonl", &turn_lines("turn-1", TURN_BIG));
    let out = fx.settle("turn-2", Some(MODEL), Some(&path));
    assert_eq!(
        settled(&out),
        (BIG_CENTS, true, Some("transcript_inconsistent"))
    );

    // Under the hold, the hold stands and is recorded as unmeasured.
    let mut fx = fx_with_hold(HOLD, true, true);
    fx.admit("turn-1");
    fx.admit("turn-2");
    let path = fx.rollout("r.jsonl", &turn_lines("turn-1", TURN_BIG));
    let out = fx.settle("turn-2", Some(MODEL), Some(&path));
    assert_eq!(
        settled(&out),
        (HOLD, false, Some("transcript_inconsistent"))
    );
}

#[test]
fn an_unmapped_stop_never_settles_another_turns_pending_hold() {
    let mut fx = fx();
    let pending = fx.admit("turn-a");
    // A Stop for a turn that was never admitted (a subagent turn firing Stop
    // with the parent's session id, say). Its rollout is measurable.
    let path = fx.rollout("r.jsonl", &turn_lines("turn-x", TURN_BIG));
    let out = fx.settle("turn-x", Some(MODEL), Some(&path));
    match out {
        CodexSettlement::Unadmitted {
            charged_usd_cents,
            usage_known,
            already_charged,
            unmeasured_reason,
            ..
        } => {
            assert_eq!(charged_usd_cents, BIG_CENTS);
            assert!(usage_known);
            assert!(!already_charged);
            assert_eq!(unmeasured_reason, None);
        }
        other => panic!("expected Unadmitted, got {other:?}"),
    }
    let holds = fx.holds();
    assert_eq!(holds.len(), 1);
    assert_eq!(holds[0].id, pending);
    assert_eq!(holds[0].state, ReservationState::Active, "hold untouched");
    let charge = fx.post_hoc("turn-x").expect("a post-hoc charge row");
    assert_eq!(charge.settled_amount, Some(BIG_CENTS));
    assert_eq!(charge.usage_known, Some(true));
    assert_eq!(charge.executor_kind, Some(ExecutorKind::AgentAbsent));
    assert_eq!(charge.charge_source, Some(ChargeSource::TurnHold));
    assert_eq!(fx.used_reserved(), (BIG_CENTS, HOLD));
    assert_eq!(fx.rt.unadmitted_turns(), 1);
}

#[test]
fn a_post_hoc_charge_for_an_unmeasurable_unadmitted_turn_is_the_flat_hold() {
    let mut fx = fx();
    let out = fx.settle("turn-x", Some(MODEL), None);
    match out {
        CodexSettlement::Unadmitted {
            charged_usd_cents,
            usage_known,
            unmeasured_reason,
            ..
        } => {
            assert_eq!(charged_usd_cents, HOLD);
            assert!(!usage_known);
            assert_eq!(unmeasured_reason, Some("no_transcript_path"));
        }
        other => panic!("expected Unadmitted, got {other:?}"),
    }
}

#[test]
fn a_post_hoc_charge_is_idempotent_on_retry() {
    let mut fx = fx();
    let path = fx.rollout("r.jsonl", &turn_lines("turn-x", TURN_BIG));
    fx.settle("turn-x", Some(MODEL), Some(&path));
    let before = fx.fingerprint();
    let again = fx.settle("turn-x", Some(MODEL), Some(&path));
    match again {
        CodexSettlement::Unadmitted {
            already_charged, ..
        } => assert!(already_charged),
        other => panic!("expected Unadmitted, got {other:?}"),
    }
    assert_eq!(fx.fingerprint(), before);
    assert_eq!(fx.used_reserved(), (BIG_CENTS, 0));
}

#[test]
fn a_late_settle_of_an_expired_hold_lands_in_its_own_row_and_period() {
    let mut fx = fx();
    let h = fx.admit("turn-a");
    let path = fx.rollout("r.jsonl", &turn_lines("turn-a", TURN_BIG));
    // The hold expires unsettled, the month rolls over, and only then does
    // the Stop arrive.
    fx.clock.set(t("2027-01-15T14:00:00Z"));
    let now = fx.clock.now();
    fx.ledger()
        .expire_stale_shared_pool_reservations(now)
        .unwrap();
    assert_eq!(fx.holds()[0].state, ReservationState::Expired);
    fx.clock.set(t("2027-02-02T09:00:00Z"));
    let out = fx.settle("turn-a", Some(MODEL), Some(&path));
    assert_eq!(settled(&out), (BIG_CENTS, true, None));
    let holds = fx.holds();
    assert_eq!(holds.len(), 1);
    assert_eq!(holds[0].id, h);
    assert_eq!(holds[0].pool_id.0, POOL_JAN, "the hold's own period");
    assert_eq!(holds[0].state, ReservationState::Settled);
    let pools: Vec<String> = fx
        .ledger()
        .shared_pool_ids_with_prefix(OWNER_PREFIX)
        .unwrap()
        .into_iter()
        .map(|p| p.0)
        .collect();
    assert_eq!(pools, vec![POOL_JAN.to_string()], "no February pool");
}

#[test]
fn a_restart_between_admit_and_settle_settles_exactly_once() {
    let mut fx = fx();
    fx.admit("turn-a");
    let path = fx.rollout("r.jsonl", &turn_lines("turn-a", TURN_BIG));
    fx.restart();
    let first = fx.settle("turn-a", Some(MODEL), Some(&path));
    assert_eq!(settled(&first), (BIG_CENTS, true, None));
    fx.restart();
    let second = fx.settle("turn-a", Some(MODEL), Some(&path));
    assert!(
        matches!(second, CodexSettlement::AlreadySettled),
        "{second:?}"
    );
    assert_eq!(fx.holds().len(), 1);
    assert_eq!(fx.used_reserved(), (BIG_CENTS, 0));
}

#[test]
fn a_codex_settle_never_touches_the_claude_hold_of_the_same_raw_session_id() {
    let mut fx = fx();
    // A Claude hold for the same raw session id, through the real admit.
    let claude = admit(
        fx.ledger.as_mut().unwrap(),
        &fx.rt,
        SESSION,
        None,
        Some("turn-a"),
        None,
    )
    .unwrap();
    assert!(matches!(claude, SharedBudgetOutcome::Allowed { .. }));
    fx.admit("turn-a");
    let path = fx.rollout("r.jsonl", &turn_lines("turn-a", TURN_BIG));
    fx.settle("turn-a", Some(MODEL), Some(&path));
    let claude_holds = fx
        .ledger()
        .shared_lane_holds(
            &principal(),
            SESSION,
            None,
            ExecutorKind::AgentAbsent,
            OWNER_PREFIX,
        )
        .unwrap();
    assert_eq!(claude_holds.len(), 1);
    assert_eq!(claude_holds[0].state, ReservationState::Active);
}

// ---------------------------------------------------------------------
// Dark: marker-gated
// ---------------------------------------------------------------------

#[test]
fn without_the_marker_every_codex_settle_is_not_configured_and_writes_zero_rows() {
    // A hold that would have been settled, then the marker is withdrawn.
    let mut fx = fx_with_hold(HOLD, true, true);
    fx.admit("turn-a");
    std::fs::remove_file(fx.dir.path().join("shared-budget.codex")).unwrap();
    let path = fx.rollout("r.jsonl", &turn_lines("turn-a", TURN_BIG));
    let other = fx.rollout("o.jsonl", &turn_lines("turn-x", TURN_BIG));
    let before = fx.fingerprint();
    for out in [
        fx.settle("turn-a", Some(MODEL), Some(&path)),
        fx.settle("turn-x", Some(MODEL), Some(&other)),
        fx.settle("turn-a", None, None),
    ] {
        assert!(matches!(out, CodexSettlement::NotConfigured), "{out:?}");
    }
    assert_eq!(fx.fingerprint(), before, "the whole ledger is unchanged");
    assert_eq!(fx.rt.unadmitted_turns(), 0);
    assert!(!fx.rt.codex_enrolled());
}

#[test]
fn the_marker_is_read_on_every_call_so_removing_it_switches_the_path_off() {
    let fx = fx();
    assert!(fx.rt.codex_enrolled());
    std::fs::remove_file(fx.dir.path().join("shared-budget.codex")).unwrap();
    assert!(!fx.rt.codex_enrolled());
}

#[test]
fn an_unusable_turn_id_is_not_applicable_and_writes_nothing() {
    let mut fx = fx();
    fx.admit("turn-a");
    let before = fx.fingerprint();
    for turn in ["", "   ", &"x".repeat(257)] {
        let out = fx.settle(turn, Some(MODEL), None);
        assert!(matches!(out, CodexSettlement::NotApplicable), "{out:?}");
    }
    assert_eq!(fx.fingerprint(), before);
}

#[test]
fn a_codex_request_is_inert_without_the_marker_and_a_charge_stays_inert_with_it() {
    use libra_governor_daemon::shared_budget::{charge, check};
    for marker in [false, true] {
        let mut fx = fx_with_hold(HOLD, true, marker);
        let before = fx.fingerprint();
        let rt = &fx.rt;
        let ledger = fx.ledger.as_mut().unwrap();
        if !marker {
            let admitted = admit(ledger, rt, SESSION, None, Some("turn-a"), Some("codex")).unwrap();
            assert!(
                matches!(admitted, SharedBudgetOutcome::NotConfigured),
                "{admitted:?}"
            );
            let checked = check(ledger, rt, SESSION, None, Some("codex")).unwrap();
            assert!(
                matches!(checked, SharedBudgetOutcome::NotConfigured),
                "{checked:?}"
            );
        }
        // Enrolment turns on Admit/Check/SettleTurn only; a Codex charge is
        // still not a thing the daemon books on a client's word.
        let charged = charge(
            ledger,
            rt,
            SESSION,
            None,
            5,
            "k",
            ChargeSource::TurnHold,
            None,
            Some("codex"),
        )
        .unwrap();
        assert!(
            matches!(charged, SharedBudgetOutcome::NotConfigured),
            "{charged:?}"
        );
        assert_eq!(
            fx.fingerprint(),
            before,
            "marker={marker}: nothing reserved or charged"
        );
    }
}

#[test]
fn removing_the_marker_after_enabling_returns_settlement_to_inert() {
    let mut fx = fx();
    fx.admit("turn-a");
    fx.admit("turn-b");
    let path = fx.rollout("r.jsonl", &turn_lines("turn-a", TURN_BIG));
    // Enrolled: an unadmitted turn is charged.
    let on = fx.settle("turn-x", Some(MODEL), None);
    assert!(matches!(on, CodexSettlement::Unadmitted { .. }), "{on:?}");
    std::fs::remove_file(fx.dir.path().join("shared-budget.codex")).unwrap();
    let before = fx.fingerprint();
    let off_hold = fx.settle("turn-a", Some(MODEL), Some(&path));
    let off_charge = fx.settle("turn-y", Some(MODEL), None);
    assert!(
        matches!(off_hold, CodexSettlement::NotConfigured),
        "{off_hold:?}"
    );
    assert!(
        matches!(off_charge, CodexSettlement::NotConfigured),
        "{off_charge:?}"
    );
    assert_eq!(
        fx.fingerprint(),
        before,
        "whole ledger unchanged once inert"
    );
}

// ---------------------------------------------------------------------
// Turn cap (HORO-2282 review follow-up)
// ---------------------------------------------------------------------

fn many_turn_hold(fx: &mut Fx, turns: usize) -> PathBuf {
    let mut lines = Vec::new();
    for i in 0..turns {
        let id = format!("turn-{i:02}");
        fx.admit(&id);
        lines.extend(turn_lines(&id, TURN_SMALL));
    }
    fx.rollout("r.jsonl", &lines)
}

#[test]
fn a_hold_over_the_turn_cap_measures_the_first_turns_and_books_the_larger_of_priced_and_hold() {
    // 20 turns on one hold; only the first 16 are measured: 16 * 179 = 2864,
    // above the 1,000 hold, so it is booked as measured with the cap label.
    let mut fx = fx();
    let path = many_turn_hold(&mut fx, 20);
    let out = fx.settle("turn-19", Some(MODEL), Some(&path));
    assert_eq!(
        settled(&out),
        (16 * SMALL_CENTS, true, Some("scan_cap_reached"))
    );
}

#[test]
fn a_hold_over_the_turn_cap_never_books_below_the_flat_hold() {
    // 16 * 179 = 2864 is under a 50,000 hold: the hold stands, unmeasured.
    let mut fx = fx_with_hold(50_000, true, true);
    let path = many_turn_hold(&mut fx, 20);
    let out = fx.settle("turn-19", Some(MODEL), Some(&path));
    assert_eq!(settled(&out), (50_000, false, Some("scan_cap_reached")));
}

// ---------------------------------------------------------------------
// Pins for judgement calls (HORO-2282 review follow-up)
// ---------------------------------------------------------------------

const TURN_ZERO: [i64; 5] = [0, 0, 0, 0, 0];

#[test]
fn a_measured_zero_unadmitted_turn_books_no_row() {
    let mut fx = fx();
    let path = fx.rollout("r.jsonl", &turn_lines("turn-x", TURN_ZERO));
    let before = fx.fingerprint();
    let out = fx.settle("turn-x", Some(MODEL), Some(&path));
    assert!(
        matches!(out, CodexSettlement::Unbooked("measured_zero")),
        "{out:?}"
    );
    assert_eq!(fx.fingerprint(), before);
    assert_eq!(fx.rt.unadmitted_turns(), 0);
}

#[test]
fn a_hold_whose_turns_all_measure_zero_settles_at_zero_as_measured() {
    let mut fx = fx();
    fx.admit("turn-a");
    let path = fx.rollout("r.jsonl", &turn_lines("turn-a", TURN_ZERO));
    let out = fx.settle("turn-a", Some(MODEL), Some(&path));
    assert_eq!(settled(&out), (0, true, None));
}

#[test]
fn a_released_hold_is_already_settled_and_writes_nothing() {
    let mut fx = fx();
    let h = fx.admit("turn-a");
    let now = fx.clock.now();
    fx.ledger().release_shared(h, now).unwrap();
    let path = fx.rollout("r.jsonl", &turn_lines("turn-a", TURN_BIG));
    let before = fx.fingerprint();
    let out = fx.settle("turn-a", Some(MODEL), Some(&path));
    assert!(matches!(out, CodexSettlement::AlreadySettled), "{out:?}");
    assert_eq!(fx.fingerprint(), before);
}

#[test]
fn a_pruned_hold_row_with_a_surviving_mapping_is_already_settled_and_writes_nothing() {
    let mut fx = fx();
    let h = fx.admit("turn-a");
    let path = fx.rollout("r.jsonl", &turn_lines("turn-a", TURN_BIG));
    // A retention prune deletes the hold row but keeps its prompt mapping.
    let conn = rusqlite::Connection::open(fx.dir.path().join("ledger.sqlite3")).unwrap();
    let n = conn
        .execute(
            "DELETE FROM shared_pool_reservations WHERE id = ?1",
            [h.0.to_string()],
        )
        .unwrap();
    assert_eq!(n, 1);
    drop(conn);
    let before = fx.fingerprint();
    let out = fx.settle("turn-a", Some(MODEL), Some(&path));
    assert!(matches!(out, CodexSettlement::AlreadySettled), "{out:?}");
    assert_eq!(fx.fingerprint(), before);
}

#[test]
fn an_unadmitted_turn_with_an_invalid_config_books_nothing() {
    let mut fx = fx();
    let path = fx.rollout("r.jsonl", &turn_lines("turn-x", TURN_BIG));
    std::fs::write(fx.dir.path().join(SHARED_BUDGET_FILE_NAME), "{ not json").unwrap();
    let before = fx.fingerprint();
    let out = fx.settle("turn-x", Some(MODEL), Some(&path));
    assert!(
        matches!(out, CodexSettlement::Unbooked("config_invalid")),
        "{out:?}"
    );
    assert_eq!(fx.fingerprint(), before);
}

#[test]
fn a_turn_charged_unmeasured_is_never_re_priced_by_a_later_measured_retry() {
    let mut fx = fx();
    // First attempt: no rollout path yet, so the flat hold is charged.
    let first = fx.settle("turn-x", Some(MODEL), None);
    assert!(
        matches!(
            first,
            CodexSettlement::Unadmitted {
                charged_usd_cents: HOLD,
                usage_known: false,
                ..
            }
        ),
        "{first:?}"
    );
    let path = fx.rollout("r.jsonl", &turn_lines("turn-x", TURN_BIG));
    let before = fx.fingerprint();
    let retry = fx.settle("turn-x", Some(MODEL), Some(&path));
    assert!(
        matches!(retry, CodexSettlement::Unbooked("already_charged")),
        "{retry:?}"
    );
    assert_eq!(fx.fingerprint(), before, "booked once, never re-priced");
    assert_eq!(fx.used_reserved(), (HOLD, 0));
}

#[test]
fn an_early_stop_for_t1_on_a_shared_hold_is_closed_by_the_c4_true_up() {
    // T1 and T2 share one hold; T1's Stop arrives while T2 has not reached
    // the rollout. The hold settles on what is there (T1, 276 > the 100
    // hold), and T2's own Stop is then a replay. C2 left T2's spend unbooked;
    // the C4 true-up re-measures the settled hold once the rollout is
    // complete and books the positive delta.
    let mut fx = fx_with_hold(100, true, true);
    let h = fx.admit("turn-1");
    fx.admit("turn-2");
    let mut lines = turn_lines("turn-1", TURN_BIG);
    let path = fx.rollout("r.jsonl", &lines);
    let early = fx.settle("turn-1", Some(MODEL), Some(&path));
    assert_eq!(
        settled(&early),
        (BIG_CENTS, true, Some("transcript_inconsistent"))
    );
    lines.extend(turn_lines("turn-2", TURN_BIG));
    let path = fx.rollout("r.jsonl", &lines);
    let late = fx.settle("turn-2", Some(MODEL), Some(&path));
    assert!(matches!(late, CodexSettlement::AlreadySettled), "{late:?}");
    assert_eq!(fx.trueup_total(h), BIG_CENTS, "T2's spend is booked once");
    assert_eq!(fx.used_reserved(), (2 * BIG_CENTS, 0));
    let before = fx.fingerprint();
    fx.settle("turn-2", Some(MODEL), Some(&path));
    assert_eq!(fx.fingerprint(), before, "replay books 0");
}

// ---------------------------------------------------------------------
// HORO-2284 (C4): orphan recovery and true-up
// ---------------------------------------------------------------------

/// `TURN_BIG - TURN_SMALL`: the record a flush adds after a settle that saw
/// only `TURN_SMALL`. Priced alone it is 97 cents on top of 179.
const TURN_LATE: [i64; 5] = [1000, 900, 100, 30, 10];
const LATE_DELTA: u64 = BIG_CENTS - SMALL_CENTS;

/// A turn whose final record was flushed after the first settle read it.
fn grown_lines(turn: &str) -> Vec<String> {
    vec![
        task_started(turn),
        usage_record(turn, SESSION, TURN_SMALL, TURN_SMALL),
        usage_record(turn, SESSION, TURN_LATE, TURN_BIG),
        task_complete(turn),
    ]
}

fn trueup_prefix(hold: SharedPoolReservationId) -> String {
    format!("codex-trueup:{}|{}|", lp(&lane()), hold.0)
}

impl Fx {
    fn trueup_total(&self, hold: SharedPoolReservationId) -> u64 {
        self.ledger
            .as_ref()
            .unwrap()
            .shared_charges_total_by_key_prefix(&principal(), &trueup_prefix(hold), OWNER_PREFIX)
            .unwrap()
    }

    fn trueup_row(
        &self,
        hold: SharedPoolReservationId,
        cumulative: u64,
    ) -> Option<SharedPoolReservation> {
        let key = format!("{}c{cumulative}", trueup_prefix(hold));
        self.ledger
            .as_ref()
            .unwrap()
            .find_shared_reservation_by_key(&principal(), &key, OWNER_PREFIX)
            .unwrap()
    }

    fn hold_row(&self, id: SharedPoolReservationId) -> SharedPoolReservation {
        self.holds().into_iter().find(|h| h.id == id).unwrap()
    }
}

#[test]
fn a_killed_turn_is_settled_at_the_next_settle_by_its_own_turn_id() {
    let mut fx = fx();
    let killed = fx.admit("turn-a");
    // No Stop for turn-a: its hold expires, the user prompts again.
    fx.clock.set(t("2027-01-15T14:00:00Z"));
    let live = fx.admit("turn-b");
    assert_ne!(killed, live);
    assert_eq!(fx.hold_row(killed).state, ReservationState::Expired);
    let lines = [
        turn_lines("turn-a", TURN_BIG),
        turn_lines("turn-b", TURN_SMALL),
    ]
    .concat();
    let path = fx.rollout("r.jsonl", &lines);
    let out = fx.settle("turn-b", Some(MODEL), Some(&path));
    assert_eq!(settled(&out), (SMALL_CENTS, true, None));
    let orphan = fx.hold_row(killed);
    assert_eq!(orphan.state, ReservationState::Settled);
    assert_eq!(
        orphan.settled_amount,
        Some(BIG_CENTS),
        "its own turn, not turn-b"
    );
    assert_eq!(orphan.usage_known, Some(true));
    assert_eq!(orphan.pool_id.0, POOL_JAN);
    assert_eq!(fx.used_reserved(), (BIG_CENTS + SMALL_CENTS, 0));
}

#[test]
fn an_unmeasurable_orphan_settles_at_the_hold_amount_never_zero_and_only_once() {
    let mut fx = fx();
    let killed = fx.admit("turn-a");
    fx.clock.set(t("2027-01-15T14:00:00Z"));
    fx.admit("turn-b");
    // The rollout has no trace of turn-a.
    let path = fx.rollout("r.jsonl", &turn_lines("turn-b", TURN_SMALL));
    fx.settle("turn-b", Some(MODEL), Some(&path));
    let orphan = fx.hold_row(killed);
    assert_eq!(orphan.state, ReservationState::Settled);
    assert_eq!(orphan.settled_amount, Some(HOLD));
    assert_eq!(orphan.usage_known, Some(false));
    let before = fx.fingerprint();
    fx.settle("turn-b", Some(MODEL), Some(&path));
    assert_eq!(fx.fingerprint(), before, "a replay books nothing");
}

#[test]
fn a_final_record_appended_after_settle_books_exactly_the_delta_and_replay_books_zero() {
    let mut fx = fx();
    let h = fx.admit("turn-a");
    let path = fx.rollout("r.jsonl", &turn_lines("turn-a", TURN_SMALL));
    let first = fx.settle("turn-a", Some(MODEL), Some(&path));
    assert_eq!(settled(&first), (SMALL_CENTS, true, None));
    assert_eq!(fx.trueup_total(h), 0);
    // The writer flushes the last record; the next settle sees it.
    fx.rollout("r.jsonl", &grown_lines("turn-a"));
    fx.clock.set(t("2027-01-15T12:10:00Z"));
    fx.settle("turn-a", Some(MODEL), Some(&path));
    assert_eq!(fx.trueup_total(h), LATE_DELTA);
    let row = fx.trueup_row(h, BIG_CENTS).expect("keyed by cumulative");
    assert_eq!(row.settled_amount, Some(LATE_DELTA));
    assert_eq!(row.pool_id.0, POOL_JAN);
    assert_eq!(
        fx.hold_row(h).settled_amount,
        Some(SMALL_CENTS),
        "hold row untouched"
    );
    assert_eq!(fx.used_reserved(), (BIG_CENTS, 0));
    let before = fx.fingerprint();
    fx.settle("turn-a", Some(MODEL), Some(&path));
    fx.restart();
    fx.settle("turn-a", Some(MODEL), Some(&path));
    assert_eq!(fx.fingerprint(), before, "replay books 0");
}

#[test]
fn a_smaller_re_measure_books_nothing() {
    let mut fx = fx();
    let h = fx.admit("turn-a");
    let path = fx.rollout("r.jsonl", &turn_lines("turn-a", TURN_BIG));
    fx.settle("turn-a", Some(MODEL), Some(&path));
    fx.rollout("r.jsonl", &turn_lines("turn-a", TURN_SMALL));
    let before = fx.fingerprint();
    fx.settle("turn-a", Some(MODEL), Some(&path));
    assert_eq!(fx.trueup_total(h), 0);
    assert_eq!(fx.fingerprint(), before, "never a refund");
    assert_eq!(fx.used_reserved(), (BIG_CENTS, 0));
}

#[test]
fn an_unmeasured_hold_never_trues_up() {
    let mut fx = fx_with_hold(HOLD, false, true);
    let h = fx.admit("turn-a");
    let path = fx.rollout("r.jsonl", &turn_lines("turn-a", TURN_SMALL));
    let first = fx.settle("turn-a", Some(MODEL), Some(&path));
    assert_eq!(settled(&first), (HOLD, false, Some("unpriced_model")));
    fx.rollout("r.jsonl", &grown_lines("turn-a"));
    let before = fx.fingerprint();
    fx.settle("turn-a", Some(MODEL), Some(&path));
    assert_eq!(fx.trueup_total(h), 0);
    assert_eq!(fx.fingerprint(), before);
}

#[test]
fn a_turn_without_task_complete_is_not_trued_up_until_it_has_one() {
    let mut fx = fx();
    let h = fx.admit("turn-a");
    let mut lines = vec![
        task_started("turn-a"),
        usage_record("turn-a", SESSION, TURN_SMALL, TURN_SMALL),
    ];
    let path = fx.rollout("r.jsonl", &lines);
    fx.settle("turn-a", Some(MODEL), Some(&path));
    let mut grown = grown_lines("turn-a");
    grown.pop();
    fx.rollout("r.jsonl", &grown);
    fx.settle("turn-a", Some(MODEL), Some(&path));
    assert_eq!(fx.trueup_total(h), 0, "no task_complete yet");
    lines = grown_lines("turn-a");
    fx.rollout("r.jsonl", &lines);
    fx.settle("turn-a", Some(MODEL), Some(&path));
    assert_eq!(fx.trueup_total(h), LATE_DELTA);
}

#[test]
fn the_trueup_key_does_not_change_when_a_smaller_turn_id_joins_the_hold() {
    let mut fx = fx();
    // turn-m creates the hold; turn-a (sorts first) re-prompts into it.
    let h = fx.admit("turn-m");
    assert_eq!(fx.admit("turn-a"), h);
    let first_lines = [
        turn_lines("turn-a", TURN_SMALL),
        turn_lines("turn-m", TURN_SMALL),
    ]
    .concat();
    let path = fx.rollout("r.jsonl", &first_lines);
    let out = fx.settle("turn-m", Some(MODEL), Some(&path));
    assert_eq!(settled(&out), (2 * SMALL_CENTS, true, None));
    let grown = [turn_lines("turn-a", TURN_SMALL), grown_lines("turn-m")].concat();
    fx.rollout("r.jsonl", &grown);
    fx.settle("turn-m", Some(MODEL), Some(&path));
    let cumulative = SMALL_CENTS + BIG_CENTS;
    assert!(
        fx.trueup_row(h, cumulative).is_some(),
        "keyed by the hold id"
    );
    assert_eq!(fx.trueup_total(h), LATE_DELTA);
    let before = fx.fingerprint();
    fx.settle("turn-a", Some(MODEL), Some(&path));
    fx.settle("turn-m", Some(MODEL), Some(&path));
    assert_eq!(fx.fingerprint(), before, "replay books 0");
}

#[test]
fn a_trueup_across_a_month_boundary_lands_in_the_holds_own_period() {
    let mut fx = fx();
    let h = fx.admit("turn-a");
    let path = fx.rollout("r.jsonl", &turn_lines("turn-a", TURN_SMALL));
    fx.settle("turn-a", Some(MODEL), Some(&path));
    fx.rollout("r.jsonl", &grown_lines("turn-a"));
    fx.clock.set(t("2027-02-02T09:00:00Z"));
    fx.settle("turn-a", Some(MODEL), Some(&path));
    let row = fx.trueup_row(h, BIG_CENTS).expect("booked");
    assert_eq!(row.pool_id.0, POOL_JAN, "the period the spend ran in");
    let pools: Vec<String> = fx
        .ledger()
        .shared_pool_ids_with_prefix(OWNER_PREFIX)
        .unwrap()
        .into_iter()
        .map(|p| p.0)
        .collect();
    assert_eq!(pools, vec![POOL_JAN.to_string()], "no February pool");
}

#[test]
fn prune_then_replay_books_zero() {
    let mut fx = fx();
    let h = fx.admit("turn-a");
    let path = fx.rollout("r.jsonl", &turn_lines("turn-a", TURN_SMALL));
    fx.settle("turn-a", Some(MODEL), Some(&path));
    fx.rollout("r.jsonl", &grown_lines("turn-a"));
    fx.settle("turn-a", Some(MODEL), Some(&path));
    assert_eq!(fx.trueup_total(h), LATE_DELTA);
    fx.clock.set(t("2027-04-10T09:00:00Z"));
    let now = fx.clock.now();
    let zone = IanaTimeZone::new("UTC").unwrap();
    let report = fx
        .ledger()
        .prune_closed_periods(PruneRequest {
            keep_months: 1,
            now,
            time_zone: &zone,
            dry_run: false,
        })
        .unwrap();
    assert_eq!(report.pools_pruned, 1);
    assert_eq!(fx.trueup_total(h), LATE_DELTA, "the floor keeps the total");
    let before = fx.fingerprint();
    let out = fx.settle("turn-a", Some(MODEL), Some(&path));
    assert!(matches!(out, CodexSettlement::AlreadySettled), "{out:?}");
    assert_eq!(fx.trueup_total(h), LATE_DELTA);
    assert_eq!(fx.fingerprint(), before, "replay books 0");
}

#[test]
fn recovery_writes_nothing_without_the_marker() {
    // Admit while enrolled (the real `admit` honours the marker), then remove
    // the marker so the settle sees an un-enrolled install with holds present.
    let mut fx = fx_with_hold(HOLD, true, true);
    let killed = fx.admit("turn-a");
    fx.clock.set(t("2027-01-15T14:00:00Z"));
    fx.admit("turn-b");
    let lines = [turn_lines("turn-a", TURN_BIG), grown_lines("turn-b")].concat();
    let path = fx.rollout("r.jsonl", &lines);
    std::fs::remove_file(fx.dir.path().join("shared-budget.codex")).unwrap();
    let before = fx.fingerprint();
    let out = fx.settle("turn-b", Some(MODEL), Some(&path));
    assert!(matches!(out, CodexSettlement::NotConfigured), "{out:?}");
    assert_eq!(fx.fingerprint(), before, "whole ledger unchanged");
    assert_eq!(fx.hold_row(killed).state, ReservationState::Expired);
}

// ---------------------------------------------------------------------
// HORO-2284 review follow-ups: FIFO guard, per-hold isolation, cap order
// ---------------------------------------------------------------------

impl Fx {
    /// A hold with no prompt mapping (admitted without a turn id).
    fn admit_unmapped(&mut self, tag: &str) {
        let now = self.clock.now();
        let pool = PoolId(POOL_JAN.to_string());
        let lane = lane();
        let hold = self.hold;
        let ledger = self.ledger();
        ledger
            .ensure_pool(&pool, &QuotaUnit::UsdCents, CAP, now)
            .unwrap();
        let key = format!("hold:{}|-|u{tag}", lp(&lane));
        let outcome = ledger
            .reserve_shared_metered_for_prompt(
                MeteredReserveRequest {
                    base: SharedPoolReserveRequest {
                        pool_id: &pool,
                        principal_id: &principal(),
                        session_id: &lane,
                        amount: hold,
                        unit: &QuotaUnit::UsdCents,
                        idempotency_key: &key,
                        now,
                        ttl_secs: 3600,
                        attribution: ExecutorAttribution::main_executor(Some(
                            ChargeSource::TurnHold,
                        )),
                    },
                    session_cap: None,
                    capacity_source: CapacitySource::LocalConfigured { cap: CAP },
                },
                None,
            )
            .unwrap();
        assert!(matches!(
            outcome,
            libra_governor_ledger::MeteredReserveOutcome::Granted(_)
        ));
    }
}

#[cfg(unix)]
#[test]
fn a_fifo_transcript_path_never_blocks_the_true_up() {
    let mut fx = fx();
    let h = fx.admit("turn-a");
    let path = fx.rollout("r.jsonl", &turn_lines("turn-a", TURN_SMALL));
    fx.settle("turn-a", Some(MODEL), Some(&path));
    let fifo = fx.dir.path().join("fifo");
    let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let (tx, rx) = std::sync::mpsc::channel();
    // A regression blocks in `open`; the timeout turns that into a failure
    // instead of a hung test run.
    std::thread::spawn(move || {
        let out = fx.settle("turn-a", Some(MODEL), Some(&fifo));
        let _ = tx.send((fx, format!("{out:?}")));
    });
    let (fx, out) = rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the settle blocked opening a FIFO transcript path");
    assert!(out.contains("AlreadySettled"), "{out}");
    assert_eq!(fx.trueup_total(h), 0);
}

#[test]
fn one_persistently_failing_orphan_does_not_stop_a_later_orphan_or_the_trueup() {
    let mut fx = fx();
    let target = fx.admit("turn-0");
    let path = fx.rollout("r.jsonl", &turn_lines("turn-0", TURN_SMALL));
    fx.settle("turn-0", Some(MODEL), Some(&path));
    fx.clock.set(t("2027-01-15T14:00:00Z"));
    let bad = fx.admit("turn-a");
    fx.clock.set(t("2027-01-15T16:00:00Z"));
    let good = fx.admit("turn-b");
    fx.clock.set(t("2027-01-15T18:00:00Z"));
    fx.admit("turn-c");
    // Settling `bad` fails at the database, every time.
    let conn = rusqlite::Connection::open(fx.dir.path().join("ledger.sqlite3")).unwrap();
    conn.execute_batch(&format!(
        "CREATE TRIGGER fail_one BEFORE UPDATE ON shared_pool_reservations
         WHEN NEW.id = '{}' BEGIN SELECT RAISE(ABORT, 'induced'); END;",
        bad.0
    ))
    .unwrap();
    drop(conn);
    let lines = [
        grown_lines("turn-0"),
        turn_lines("turn-a", TURN_BIG),
        turn_lines("turn-b", TURN_SMALL),
        turn_lines("turn-c", TURN_SMALL),
    ]
    .concat();
    fx.rollout("r.jsonl", &lines);
    let out = fx.settle("turn-c", Some(MODEL), Some(&path));
    assert_eq!(settled(&out), (SMALL_CENTS, true, None));
    assert_eq!(fx.hold_row(bad).state, ReservationState::Expired);
    assert_eq!(fx.hold_row(good).settled_amount, Some(SMALL_CENTS));
    assert_eq!(fx.trueup_total(target), LATE_DELTA, "the true-up still ran");
    let (errors, last) = fx.rt.codex_recovery_errors();
    assert!(errors >= 1, "the failure is counted, not swallowed");
    assert!(last.is_some_and(|l| l.len() <= 200 && !l.contains('\n')));
}

#[test]
fn unmapped_expired_holds_do_not_starve_a_mapped_orphan() {
    let mut fx = fx();
    for i in 0..17 {
        fx.admit_unmapped(&i.to_string());
    }
    fx.clock.set(t("2027-01-15T14:00:00Z"));
    let mapped = fx.admit("turn-a");
    fx.clock.set(t("2027-01-15T16:00:00Z"));
    fx.admit("turn-b");
    let lines = [
        turn_lines("turn-a", TURN_BIG),
        turn_lines("turn-b", TURN_SMALL),
    ]
    .concat();
    let path = fx.rollout("r.jsonl", &lines);
    fx.settle("turn-b", Some(MODEL), Some(&path));
    let row = fx.hold_row(mapped);
    assert_eq!(row.state, ReservationState::Settled);
    assert_eq!(row.settled_amount, Some(BIG_CENTS));
}

// ---------------------------------------------------------------------
// HORO-2340: C4 acceptance gaps (orphan cap, newest-only true-up)
// ---------------------------------------------------------------------

/// A turn of `n` output tokens only. Under [`OVERRIDES`] an output token is
/// 25,001 micro-dollars, so every `n` below prices to a different cent amount.
fn output_only(n: i64) -> [i64; 5] {
    [0, 0, 0, n, 0]
}

fn output_only_cents(n: i64) -> u64 {
    (n as u64 * 25_001).div_ceil(10_000)
}

#[test]
fn orphan_recovery_settles_at_most_sixteen_holds_per_settle_and_the_rest_on_the_next() {
    const ORPHANS: usize = 20;
    let mut fx = fx();
    let mut lines = Vec::new();
    // (hold id, the cents its own turn measures to)
    let mut orphans = Vec::new();
    // Each prompt comes two hours after the last, so every earlier hold has
    // expired (1 h TTL) with its Stop never delivered. Every turn has its
    // own usage, so a settled amount identifies the turn that was read.
    for i in 0..ORPHANS {
        let turn = format!("turn-{i}");
        let n = 10 * (i as i64 + 1);
        orphans.push((fx.admit(&turn), output_only_cents(n)));
        lines.extend(turn_lines(&turn, output_only(n)));
        fx.clock
            .set(t(BASE) + time::Duration::hours(2 * (i as i64 + 1)));
    }
    fx.admit("turn-live");
    let live_cents = output_only_cents(1_000);
    lines.extend(turn_lines("turn-live", output_only(1_000)));
    let path = fx.rollout("r.jsonl", &lines);
    let all: Vec<u64> = orphans.iter().map(|(_, c)| *c).collect();
    assert_eq!(
        all.iter().collect::<std::collections::BTreeSet<_>>().len(),
        ORPHANS,
        "the fixture's amounts identify their turns"
    );

    // Splits the orphans into (settled amounts, still expired), checking that
    // every settled row carries exactly its own turn's amount.
    let split = |fx: &Fx| {
        let mut booked = 0;
        let mut waiting = 0;
        for (id, own) in &orphans {
            let row = fx.hold_row(*id);
            match row.state {
                ReservationState::Settled => {
                    assert_eq!(row.settled_amount, Some(*own), "its own turn's amount");
                    assert_eq!(row.usage_known, Some(true));
                    booked += *own;
                }
                ReservationState::Expired => {
                    assert_eq!(row.settled_amount, None, "left unsettled");
                    waiting += 1;
                }
                other => panic!("unexpected state {other:?}"),
            }
        }
        (booked, waiting)
    };

    let out = fx.settle("turn-live", Some(MODEL), Some(&path));
    assert_eq!(settled(&out), (live_cents, true, None));
    let (booked, waiting) = split(&fx);
    assert_eq!(waiting, 4, "exactly 16 of 20 settled late");
    assert_eq!(fx.used_reserved(), (live_cents + booked, 0));

    fx.settle("turn-live", Some(MODEL), Some(&path));
    let (booked, waiting) = split(&fx);
    assert_eq!(waiting, 0, "the next settle takes the remainder");
    let total = live_cents + all.iter().sum::<u64>();
    assert_eq!(booked, all.iter().sum::<u64>());
    assert_eq!(fx.used_reserved(), (total, 0), "no double count");

    let before = fx.fingerprint();
    fx.settle("turn-live", Some(MODEL), Some(&path));
    assert_eq!(fx.fingerprint(), before, "replay books 0");
}

#[test]
fn only_the_newest_measured_hold_is_re_measured_by_the_true_up() {
    let mut fx = fx();
    // `older` is created first but settled last; `newer` is created second
    // and settled first. "Newest" is by settle time, not creation time.
    let older = fx.admit("turn-a");
    fx.clock.set(t("2027-01-15T13:30:00Z"));
    let newer = fx.admit("turn-b");
    assert_ne!(older, newer);
    let both = [
        turn_lines("turn-a", TURN_SMALL),
        turn_lines("turn-b", TURN_SMALL),
    ]
    .concat();
    let path = fx.rollout("r.jsonl", &both);
    // `older` has expired, so settling turn-b would recover it in the same
    // call. Block that update so it settles only on turn-a's own Stop.
    let conn = rusqlite::Connection::open(fx.dir.path().join("ledger.sqlite3")).unwrap();
    conn.execute_batch(&format!(
        "CREATE TRIGGER hold_older_back BEFORE UPDATE ON shared_pool_reservations
         WHEN NEW.id = '{}' BEGIN SELECT RAISE(ABORT, 'induced'); END;",
        older.0
    ))
    .unwrap();
    fx.clock.set(t("2027-01-15T13:35:00Z"));
    fx.settle("turn-b", Some(MODEL), Some(&path));
    assert_eq!(fx.hold_row(older).state, ReservationState::Expired);
    conn.execute_batch("DROP TRIGGER hold_older_back;").unwrap();
    drop(conn);
    fx.clock.set(t("2027-01-15T13:40:00Z"));
    fx.settle("turn-a", Some(MODEL), Some(&path));

    let (o, n) = (fx.hold_row(older), fx.hold_row(newer));
    assert_eq!((o.usage_known, n.usage_known), (Some(true), Some(true)));
    assert!(o.created_at < n.created_at, "older was created first");
    assert!(o.settled_at > n.settled_at, "but it was settled last");

    // Both turns' final records are flushed late.
    let grown = [grown_lines("turn-a"), grown_lines("turn-b")].concat();
    fx.rollout("r.jsonl", &grown);
    fx.clock.set(t("2027-01-15T13:50:00Z"));
    fx.settle("turn-b", Some(MODEL), Some(&path));
    assert_eq!(
        fx.trueup_total(older),
        LATE_DELTA,
        "the newest-settled hold is trued up"
    );
    assert!(fx.trueup_row(older, BIG_CENTS).is_some());
    assert_eq!(
        fx.trueup_total(newer),
        0,
        "the newer-created, earlier-settled hold is not re-measured"
    );
    assert!(fx.trueup_row(newer, BIG_CENTS).is_none());
    assert_eq!(fx.used_reserved(), (SMALL_CENTS + BIG_CENTS, 0));
    let before = fx.fingerprint();
    fx.settle("turn-b", Some(MODEL), Some(&path));
    fx.restart();
    fx.settle("turn-b", Some(MODEL), Some(&path));
    assert_eq!(fx.fingerprint(), before, "replay books 0");
}

// ---------------------------------------------------------------------
// HORO-2285 (C5): the doctor's stale-daemon probe is a Codex Check.
// ---------------------------------------------------------------------

#[test]
fn a_codex_check_under_the_marker_answers_for_real_and_writes_nothing() {
    let mut f = fx();
    // Give the ledger a period pool first so the comparison is of a live
    // ledger, not an empty one.
    f.admit("turn-seed");
    let before = f.fingerprint();
    let outcome = {
        let rt = &f.rt;
        let ledger = f.ledger.as_mut().unwrap();
        libra_governor_daemon::shared_budget::check(
            ledger,
            rt,
            "libra-doctor-codex-probe",
            None,
            Some("codex"),
        )
        .unwrap()
    };
    assert!(
        matches!(outcome, SharedBudgetOutcome::Checked { .. }),
        "an enrolled current daemon answers a real outcome: {outcome:?}"
    );
    assert_eq!(f.fingerprint(), before, "Check must write nothing");
}

#[test]
fn a_codex_check_without_the_marker_is_not_configured_and_writes_nothing() {
    let mut f = fx_with_hold(HOLD, true, false);
    let before = f.fingerprint();
    let rt = &f.rt;
    let ledger = f.ledger.as_mut().unwrap();
    let outcome = libra_governor_daemon::shared_budget::check(
        ledger,
        rt,
        "libra-doctor-codex-probe",
        None,
        Some("codex"),
    )
    .unwrap();
    assert!(matches!(outcome, SharedBudgetOutcome::NotConfigured));
    assert_eq!(f.fingerprint(), before);
}
