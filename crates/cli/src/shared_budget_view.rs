//! Read-only presentation of the local monthly shared budget (HORO-2217,
//! ADR-0026 S8): the model behind `shared-budget status`, the statusline
//! segment and the `doctor` checks.
//!
//! One rule governs everything here: **it observes, never changes**. It
//! never spawns a daemon, never writes a file, never reserves or charges,
//! and with no `shared-budget.json` it does not even connect. The daemon's
//! `Status` answer is the single source of the figures; this module only
//! formats them and cross-checks that they add up.
//!
//! Wording is fixed on purpose and must not be strengthened: the limit is
//! *admission-bounded (cooperative)*, and the unit is Libra-accounted
//! list-price-equivalent USD, never provider billing or a quota.

use std::path::{Path, PathBuf};
use std::time::Duration;

use libra_governor_daemon::shared_budget_file::{
    Enforcement, LoadedSharedBudget, SharedBudgetFileState,
};
use libra_governor_domain::{format_local_rfc3339, IanaTimeZone};
use libra_governor_protocol::{
    EnterpriseStatus, Request, Response, SharedBudgetConfigDrift, SharedBudgetConfigState,
    SharedBudgetOutcome, SharedBudgetRequest, SharedBudgetStatus, SoftLimitScope,
    SHARED_BUDGET_ENFORCEMENT_GATEWAY, SHARED_BUDGET_GUARANTEE_ENTERPRISE,
    SHARED_BUDGET_GUARANTEE_GATEWAY,
};
use serde_json::{json, Value};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::agent::budget_gate;
use crate::client;

pub const STATUS_SCHEMA: &str = "libra.shared-budget-status.v1";

/// The limit's kind, as ADR-0026 words it.
pub const GUARANTEE_LABEL: &str = "admission-bounded (cooperative)";

/// The limit's kind under `enforcement = "gateway"` (S11). Never shortened to
/// "hard cap": both qualifiers belong with it.
pub const GUARANTEE_LABEL_GATEWAY: &str = "gateway-reserved-modelled-worst-case (Libra-accounted; \
    gateway-routed spend only; not a provider-billing guarantee; not tamper-proof against the \
    same OS user)";

/// How to turn the budget on; shown wherever "not configured" is reported.
pub const ENABLE_HINT: &str = "To enable it: libra-governor shared-budget init --monthly-usd <n> \
    --time-zone <IANA> (for example --monthly-usd 200 --time-zone America/New_York)";

/// What a dollar figure means.
pub const USD_MEANING: &str = "Libra-accounted list-price-equivalent USD at the pinned \
     PRICING_VERSION; never provider billing or a quota";

/// What the budget does not cover. Stated by `status` and `doctor` alike.
pub const NOT_COVERED: [&str; 4] = [
    "in-turn overshoot in hooks-only mode: spend inside a turn is visible only after the fact \
     (at Stop), so a turn can cost more than its hold",
    "the Codex route has no budget gate: Codex sessions are not admitted or charged by this budget",
    "there is no gateway hard cap: the per-request hard cap (gateway governor_held mode) is not \
     built",
    "accounting boundary (Cooperative Preview): only Claude Code sessions and subagents \
     whose settlement hooks run and whose transcripts can be read and attributed are counted; \
     other executors and unreadable or unattributed spend can settle at the flat hold, be \
     recorded as unattributed, or be missed. Turns around /compact, partly flushed \
     interactive turns, subagent files over 32 MiB and a hook that fails open when the daemon \
     is down can also be missed. A forward clock or time-zone change opens the next month's \
     budget early",
];

/// What an enterprise authority does not give (contract section 10), stated
/// wherever the enterprise label is shown.
pub const ENTERPRISE_NOT_COVERED: [&str; 5] = [
    "no hard cap: in-turn overshoot in hooks mode is not stopped",
    "spend by processes that bypass Libra hooks is not counted unless the authority's \
     spent_other includes it",
    "a same-user process can edit the config, the ledger or the connector, delete the \
     enterprise block, or clone the state directory; digests catch connector drift only",
    "responses are not cryptographically verified as coming from the authority",
    "an orphan expiry stays over-counted at the hold amount until amended (the safe \
     direction), and Libra cannot vouch for the authority's own accounting",
];

/// Backlog older than this is a doctor warning: the reconciler normally
/// drains within a few retries.
pub const BACKLOG_WARN_AGE_SECS: u64 = 900;

/// The "does NOT cover" list of a report whose Codex route is enrolled
/// (HORO-2285). The Codex route is gated at prompt admission and settled at
/// `Stop`, so "no budget gate" no longer holds; the remaining Codex gaps
/// replaces it. The other three entries are [`NOT_COVERED`]'s, verbatim.
const NOT_COVERED_CODEX_ENROLLED: [&str; 4] = [
    NOT_COVERED[0],
    "Codex coverage is partial (experimental shared-budget.codex marker): Codex subagent \
     prompts and Stops are neither admitted nor settled, there is no Codex PreToolUse check and \
     no Codex heartbeat, a prompt without a turn_id is admitted unmapped, Codex hooks the \
     operator has not trusted in /hooks do not run (that install is ungated), and a Codex model \
     with neither a pinned OpenAI price nor a pricing_overrides entry settles at the flat \
     per-turn hold, unmeasured",
    NOT_COVERED[2],
    NOT_COVERED[3],
];

/// The "does NOT cover" list under `enforcement = "gateway"`: the hooks book
/// nothing, so the hooks-only overshoot and "no gateway cap" entries no longer
/// apply and the gateway's own residuals take their place.
const NOT_COVERED_GATEWAY: [&str; 4] = [
    "spend that does not pass through the Libra gateway is NOT counted in gateway mode: a \
     session that stopped without any gateway request is reported as unrouted (detection \
     only), and the Claude Code hooks book nothing",
    NOT_COVERED[1],
    "modelled worst case, not provider billing: a request whose actual cost exceeds its modelled \
     worst case (output past max_tokens, input past the pre-flight bound) is detected and \
     reported but can overrun the cap; server tools and content the gateway cannot bound are \
     refused; the 1-hour cache tier, fast mode and similar premiums are billing drift; any \
     process running as the same OS user can edit shared-budget.json or the ledger",
    "a request in flight when the daemon stops is booked at its full reservation by the next \
     start (an over-count); a forward clock or time-zone change opens the next month's budget \
     early",
];

/// Is Codex enrolled in the budget, judged from what this report was built
/// from: a budget exists (`posture`) and a regular `shared-budget.codex` file
/// sits in `state_dir`, by stat alone like the hook and the daemon (a symlink
/// does not count)?
pub fn codex_enrolled_in(posture: &Posture, state_dir: Option<&Path>) -> bool {
    if matches!(posture, Posture::NotConfigured) {
        return false;
    }
    state_dir
        .map(|dir| dir.join(budget_gate::CODEX_MARKER_FILE_NAME))
        .is_some_and(|path| std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file()))
}

/// The "does NOT cover" list for a report. Without Codex enrolment it is
/// exactly [`NOT_COVERED`], so every Claude-side byte is unchanged.
#[cfg(test)]
pub fn not_covered_for(codex_enrolled: bool) -> Vec<&'static str> {
    not_covered_in_mode(codex_enrolled, false)
}

/// [`not_covered_for`] for a mode: `gateway` is `enforcement = "gateway"`.
pub fn not_covered_in_mode(codex_enrolled: bool, gateway: bool) -> Vec<&'static str> {
    if gateway {
        let mut items = NOT_COVERED_GATEWAY.to_vec();
        if codex_enrolled {
            items[1] = NOT_COVERED_CODEX_ENROLLED[1];
        }
        items
    } else if codex_enrolled {
        NOT_COVERED_CODEX_ENROLLED.to_vec()
    } else {
        NOT_COVERED.to_vec()
    }
}

/// Whether the budget in `posture` is enforced by the gateway.
pub fn gateway_enforced(posture: &Posture) -> bool {
    match posture {
        Posture::NotConfigured => false,
        Posture::DaemonUnreachable { file, .. } => file
            .config()
            .is_some_and(|c| c.enforcement == Enforcement::Gateway),
        Posture::Reported(s) => s.enforcement == SHARED_BUDGET_ENFORCEMENT_GATEWAY,
    }
}

/// How long the statusline segment may wait for the daemon. The shared
/// statusline host kills a provider after 250 ms.
pub const SEGMENT_BUDGET: Duration = Duration::from_millis(200);

/// How long `status` and `doctor` wait for the daemon.
pub const REPORT_BUDGET: Duration = Duration::from_secs(2);

/// What a read-only look at the budget found.
#[derive(Debug)]
pub enum Posture {
    /// No budget file: nothing was consulted, connected to or written.
    NotConfigured,
    /// The daemon answered `Status`.
    Reported(Box<SharedBudgetStatus>),
    /// A budget file exists but the daemon did not answer (it is never
    /// started from here). Only the file itself can be described.
    DaemonUnreachable {
        file: Box<LoadedSharedBudget>,
        reason: String,
    },
}

pub fn pricing_version() -> &'static str {
    libra_governor_gateway::pricing::PRICING_VERSION
}

/// Asks a running daemon for the budget status, bounded by one overall
/// deadline around connect + write + read (a daemon that trickles bytes
/// defeats per-read socket timeouts). Never spawns a daemon.
pub fn fetch_status(socket: &Path, budget: Duration) -> Result<SharedBudgetStatus, String> {
    let socket = socket.to_path_buf();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let outcome = client::connect_only_with_budget(&socket, budget).and_then(|stream| {
            client::roundtrip(
                &stream,
                Request::SharedBudget {
                    shared_budget: SharedBudgetRequest::Status {},
                },
            )
        });
        let _ = tx.send(outcome);
    });
    match rx.recv_timeout(budget) {
        Ok(Ok(Response::SharedBudget(outcome))) => match *outcome {
            SharedBudgetOutcome::Status(status) => Ok(*status),
            other => Err(format!("unexpected shared-budget answer: {other:?}")),
        },
        Ok(Ok(_)) => Err("unexpected response kind for a shared-budget status".to_string()),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("the daemon did not answer in time".to_string()),
    }
}

/// What `doctor` learned about the gateway `enforcement = "gateway"` depends on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GatewayProbe {
    /// A gateway is running and it is `governor_held`.
    GovernorHeldRunning,
    /// No gateway runs; `reason` is the daemon's own account.
    NotRunning { reason: String },
    /// A gateway runs but is not `governor_held`.
    WrongTier,
    /// The daemon could not be asked.
    Unreachable(String),
}

/// Asks the running daemon for its gateway status. Never spawns a daemon.
pub fn probe_gateway(budget: Duration) -> GatewayProbe {
    let socket = match libra_governor_daemon::paths::socket_path() {
        Ok(socket) => socket,
        Err(e) => return GatewayProbe::Unreachable(format!("no daemon socket: {e}")),
    };
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let answer = client::connect_only_with_budget(&socket, budget)
            .and_then(|stream| client::roundtrip(&stream, Request::GatewayStatus));
        let _ = tx.send(answer);
    });
    match rx.recv_timeout(budget) {
        Ok(Ok(Response::GatewayStatus(result))) => classify_gateway(&result),
        Ok(Ok(_)) => GatewayProbe::Unreachable("unexpected daemon response".to_string()),
        Ok(Err(e)) => GatewayProbe::Unreachable(one_line(&e.to_string())),
        Err(_) => GatewayProbe::Unreachable("the daemon did not answer in time".to_string()),
    }
}

/// Pure half of [`probe_gateway`].
pub fn classify_gateway(result: &libra_governor_protocol::GatewayStatusResult) -> GatewayProbe {
    use libra_governor_domain::EnforcementTier;
    if !result.running {
        return GatewayProbe::NotRunning {
            reason: one_line(
                result
                    .disabled_reason
                    .as_deref()
                    .unwrap_or("the gateway is disabled"),
            ),
        };
    }
    match &result.capabilities {
        Some(c) if c.tier == EnforcementTier::GatewayMetered => GatewayProbe::GovernorHeldRunning,
        _ => GatewayProbe::WrongTier,
    }
}

/// Looks at the budget without changing anything.
pub fn collect(budget: Duration) -> Posture {
    if !budget_gate::budget_file_present() {
        return Posture::NotConfigured;
    }
    let reason = match libra_governor_daemon::paths::socket_path() {
        Ok(socket) => match fetch_status(&socket, budget) {
            // The file vanished between the stat and the daemon's read.
            Ok(status) if status.config_state == SharedBudgetConfigState::Absent => {
                return Posture::NotConfigured;
            }
            Ok(status) => return Posture::Reported(Box::new(status)),
            Err(reason) => reason,
        },
        Err(e) => format!("could not resolve the daemon socket: {e}"),
    };
    let file = match libra_governor_daemon::paths::state_dir() {
        Ok(dir) => LoadedSharedBudget::load(&dir),
        Err(_) => LoadedSharedBudget::absent(),
    };
    Posture::DaemonUnreachable {
        file: Box::new(file),
        reason,
    }
}

// ---------------------------------------------------------------------
// Figures
// ---------------------------------------------------------------------

pub fn usd(cents: i64) -> String {
    let sign = if cents < 0 { "-" } else { "" };
    let abs = cents.unsigned_abs();
    format!("{sign}${}.{:02}", abs / 100, abs % 100)
}

pub fn usd_u(cents: u64) -> String {
    format!("${}.{:02}", cents / 100, cents % 100)
}

/// `$500` for a whole-dollar figure, `$500.25` otherwise.
fn usd_short(cents: u64) -> String {
    if cents.is_multiple_of(100) {
        format!("${}", cents / 100)
    } else {
        usd_u(cents)
    }
}

/// Flattens daemon- or file-supplied text to one bounded printable line.
fn one_line(text: &str) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let flat = flat.trim();
    if flat.chars().count() > 120 {
        let cut: String = flat.chars().take(120).collect();
        format!("{cut}...")
    } else {
        flat.to_string()
    }
}

/// Whether the per-executor rows add up to the pool figures beside them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reconciliation {
    pub executors_used: u128,
    pub executors_reserved: u128,
    pub pool_used: u64,
    pub pool_reserved: u64,
    /// `cap - used - reserved` as the reported remaining figure claims.
    pub remaining_consistent: bool,
}

impl Reconciliation {
    pub fn sums_match(&self) -> bool {
        self.executors_used == u128::from(self.pool_used)
            && self.executors_reserved == u128::from(self.pool_reserved)
    }

    pub fn ok(&self) -> bool {
        self.sums_match() && self.remaining_consistent
    }

    /// One line naming every disagreement, or `None` when all agree.
    pub fn discrepancy(&self) -> Option<String> {
        if self.ok() {
            return None;
        }
        let mut parts = Vec::new();
        if self.executors_used != u128::from(self.pool_used) {
            parts.push(format!(
                "executors settled {} != pool settled {}",
                usd_u(clamp_u64(self.executors_used)),
                usd_u(self.pool_used)
            ));
        }
        if self.executors_reserved != u128::from(self.pool_reserved) {
            parts.push(format!(
                "executors held {} != pool held {}",
                usd_u(clamp_u64(self.executors_reserved)),
                usd_u(self.pool_reserved)
            ));
        }
        if !self.remaining_consistent {
            parts.push("remaining != cap - settled - held".to_string());
        }
        Some(parts.join("; "))
    }
}

fn clamp_u64(v: u128) -> u64 {
    u64::try_from(v).unwrap_or(u64::MAX)
}

pub fn reconcile(status: &SharedBudgetStatus) -> Reconciliation {
    let executors_used = status
        .executors
        .iter()
        .map(|e| u128::from(e.used_usd_cents))
        .sum();
    let executors_reserved = status
        .executors
        .iter()
        .map(|e| u128::from(e.reserved_usd_cents))
        .sum();
    let remaining_consistent = match (&status.config, status.remaining_usd_cents) {
        (Some(cfg), Some(remaining)) => {
            let expected = i128::from(cfg.monthly_cap_usd_cents)
                - i128::from(status.used_usd_cents)
                - i128::from(status.reserved_usd_cents);
            expected.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) == i128::from(remaining)
        }
        _ => true,
    };
    Reconciliation {
        executors_used,
        executors_reserved,
        pool_used: status.used_usd_cents,
        pool_reserved: status.reserved_usd_cents,
        remaining_consistent,
    }
}

/// Settlement counts that mean "this spend was estimated or skipped, not
/// measured". They count since the daemon started.
pub fn flagged_counts(status: &SharedBudgetStatus) -> [(&'static str, u64); 8] {
    [
        ("unmeasured_settlements", status.unmeasured_settlements),
        ("unmeasured_charges", status.unmeasured_charges),
        (
            "future_timestamp_settlements",
            status.future_timestamp_settlements,
        ),
        ("binding_mismatch", status.transcript_binding_mismatches),
        ("transcript_unverified", status.transcript_unverified),
        ("foreign_lines", status.foreign_lines),
        ("sweep_deferred_files", status.sweep_deferred_files),
        ("id_less_records", status.id_less_records),
    ]
}

pub fn flagged_total(status: &SharedBudgetStatus) -> u64 {
    flagged_counts(status)
        .iter()
        .fold(0u64, |acc, (_, n)| acc.saturating_add(*n))
        .saturating_add(status.unpriced_models.len() as u64)
}

/// Settled plus held: what the pool has committed against the cap.
fn committed(status: &SharedBudgetStatus) -> u64 {
    status
        .used_usd_cents
        .saturating_add(status.reserved_usd_cents)
}

// ---------------------------------------------------------------------
// Statusline segment
// ---------------------------------------------------------------------

/// The short statusline segment, e.g. `budget $12.30/$500 (2%)` with a
/// ` WARN` marker when a soft limit is crossed or the pool is overrun, and
/// a ` · budget low: new sessions blocked` marker once less than a turn hold
/// remains. `None` for a state that has nothing useful to say in a few characters.
pub fn statusline_segment(status: &SharedBudgetStatus) -> Option<String> {
    match status.config_state {
        SharedBudgetConfigState::Absent => return None,
        SharedBudgetConfigState::Invalid => return Some("budget: config invalid".to_string()),
        SharedBudgetConfigState::Valid => {}
    }
    if status.clock_anomaly {
        return Some("budget: clock anomaly".to_string());
    }
    // The authority owns the balance: the local cap figure would mislead.
    if let Some(enterprise) = &status.enterprise {
        return Some(enterprise_segment(enterprise));
    }
    let cap = status.config.as_ref()?.monthly_cap_usd_cents;
    let spent = committed(status);
    // Rounded up for any spend, so 0.4% never reads 0% and 99.9% never 99%.
    let percent = if cap == 0 {
        0
    } else {
        (u128::from(spent) * 100)
            .div_ceil(u128::from(cap))
            .min(9_999)
    };
    // At or below zero remaining, admission is closed (fully held or overrun).
    let closed = status.remaining_usd_cents.is_some_and(|r| r <= 0);
    let warn = !status.warnings.is_empty() || closed;
    // Less than one turn hold left: a lane without a hold is denied. The
    // statusline is per session and a lane that already holds budget is
    // renewed, so this says "new sessions" rather than "your next prompt".
    let blocked = if admission_closed(status) {
        " · budget low: new sessions blocked"
    } else {
        ""
    };
    Some(format!(
        "budget {}/{} ({percent}%){}{blocked}",
        usd_u(spent),
        usd_short(cap),
        if warn { " WARN" } else { "" }
    ))
}

fn age_text(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        _ => format!("{}h", secs / 3600),
    }
}

/// The one reserve denial that is a passing condition (contract section 5):
/// the pool was low, the request reserved nothing, nothing is owed, and a
/// top-up clears the cause. It is still counted and listed, but it does not
/// raise a WARN or a doctor finding (a rejected op is final and never ages
/// out, so a momentary shortfall would otherwise warn for good). Every other
/// denial stays an alarm because it is a standing condition the operator
/// must act on: `pool_closed`, `amount_too_large` (the turn hold exceeds the
/// authority's cap) and `not_authorized` (wrong credential or scope).
const PLAIN_DENIAL_CODES: [&str; 1] = ["insufficient"];

/// True only when there are rejected ops and every one of them carries a
/// plain denial code. An empty code map (an unknown cause) is never plain.
pub(crate) fn rejected_are_plain_denials(counts: &std::collections::BTreeMap<String, u64>) -> bool {
    !counts.is_empty()
        && counts
            .keys()
            .all(|c| PLAIN_DENIAL_CODES.contains(&c.as_str()))
}

/// `budget company $450.25 left (42s)`, with ` (stale 12m)`, a breaker or
/// backlog note and ` WARN` when the figure cannot be trusted as current.
/// Fixed fields only: nothing the connector sent is echoed.
fn enterprise_segment(e: &EnterpriseStatus) -> String {
    if e.connector_state == "busy" {
        return "budget company: unavailable WARN".to_string();
    }
    if e.connector_state != "ready" {
        return "budget company: registration unusable WARN".to_string();
    }
    let mut warn = e.breaker_open
        || e.freshness != "fresh"
        || (e.rejected_ops > 0 && !rejected_are_plain_denials(&e.rejected_by_code))
        || e.unsynced_conflict > 0
        || e.lease_lapsed_holds > 0;
    let figure = match (&e.balance, e.freshness.as_str()) {
        (Some(b), "stale") => format!(
            "budget company {} left (stale {})",
            usd(b.remaining),
            age_text(b.age_secs)
        ),
        (Some(b), _) => format!(
            "budget company {} left ({})",
            usd(b.remaining),
            age_text(b.age_secs)
        ),
        (None, _) => "budget company: unavailable".to_string(),
    };
    let mut out = figure;
    if e.breaker_open {
        out.push_str(" · breaker open");
    }
    let owed = e.mirror_backlog.saturating_add(e.unresolved_reserves);
    if owed > 0 {
        out.push_str(&format!(" · backlog {owed}"));
        warn |= e.mirror_backlog_unjournalled > 0
            || e.mirror_backlog_oldest_age_secs
                .is_some_and(|a| a > BACKLOG_WARN_AGE_SECS);
    }
    if warn {
        out.push_str(" WARN");
    }
    out
}

/// The segment for the legacy statusline line, or `None` (printing
/// nothing extra) when no budget file exists or anything goes wrong.
pub fn statusline_segment_if_configured() -> Option<String> {
    if !budget_gate::budget_file_present() {
        return None;
    }
    let socket = libra_governor_daemon::paths::socket_path().ok()?;
    let status = fetch_status(&socket, SEGMENT_BUDGET).ok()?;
    statusline_segment(&status)
}

// ---------------------------------------------------------------------
// `shared-budget status`
// ---------------------------------------------------------------------

fn local(instant: &str, tz: Option<&IanaTimeZone>) -> Option<String> {
    let parsed = OffsetDateTime::parse(instant, &Rfc3339).ok()?;
    Some(match tz {
        Some(tz) => format_local_rfc3339(parsed, tz),
        None => parsed.format(&Rfc3339).ok()?,
    })
}

fn period_label(pool_id: &str) -> &str {
    pool_id.rsplit('/').next().unwrap_or(pool_id)
}

fn drift_text(drift: SharedBudgetConfigDrift) -> Option<&'static str> {
    match drift {
        SharedBudgetConfigDrift::None => None,
        SharedBudgetConfigDrift::Changed => Some("file edited since the daemon started"),
        SharedBudgetConfigDrift::Appeared => Some("file created since the daemon started"),
        SharedBudgetConfigDrift::Removed => Some("file removed since the daemon started"),
        SharedBudgetConfigDrift::Unreadable => Some("file unreadable now"),
    }
}

fn scope_word(scope: SoftLimitScope) -> &'static str {
    match scope {
        SoftLimitScope::PerSession => "session",
        SoftLimitScope::PerAgent => "agent",
    }
}

pub fn render_human(posture: &Posture, state_dir: Option<&Path>) -> String {
    let mut out = String::new();
    match posture {
        Posture::NotConfigured => {
            out.push_str("Shared budget: not configured\n");
            match state_dir {
                Some(dir) => out.push_str(&format!(
                    "  No shared-budget.json in {}; nothing was consulted or written.\n",
                    dir.display()
                )),
                None => {
                    out.push_str("  No shared-budget.json; nothing was consulted or written.\n")
                }
            }
            out.push_str(&format!("  {ENABLE_HINT}\n"));
        }
        Posture::DaemonUnreachable { file, reason } => {
            out.push_str("Shared budget (local, this host and OS user)\n");
            push_labels(&mut out, gateway_enforced(posture));
            match &file.state {
                SharedBudgetFileState::Absent => out.push_str("Config: absent\n"),
                SharedBudgetFileState::Invalid(why) => out.push_str(&format!(
                    "Config: INVALID ({}); prompt admission will deny until it is fixed\n",
                    one_line(why)
                )),
                SharedBudgetFileState::Valid(cfg) => out.push_str(&format!(
                    "Config: valid; monthly cap {} in {}\n",
                    usd_u(cfg.monthly_cap_usd_cents),
                    cfg.time_zone.as_str()
                )),
            }
            out.push_str(&format!(
                "Daemon: not reachable ({}); it was not started. Spend, holds and per-executor \
                 figures are unavailable until it runs.\n",
                one_line(reason)
            ));
        }
        Posture::Reported(status) => {
            let not_covered = not_covered_in_mode(
                codex_enrolled_in(posture, state_dir),
                gateway_enforced(posture),
            );
            render_reported(&mut out, status, &not_covered)
        }
    }
    out
}

fn push_labels(out: &mut String, gateway: bool) {
    let label = if gateway {
        GUARANTEE_LABEL_GATEWAY
    } else {
        GUARANTEE_LABEL
    };
    out.push_str(&format!("Guarantee: {label}\n"));
    out.push_str(&format!("Units: {USD_MEANING} ({})\n", pricing_version()));
}

fn render_reported(out: &mut String, s: &SharedBudgetStatus, not_covered: &[&str]) {
    out.push_str("Shared budget (local, this host and OS user)\n");
    let gateway = s.enforcement == SHARED_BUDGET_ENFORCEMENT_GATEWAY;
    push_labels(out, gateway);
    if gateway {
        out.push_str(&format!(
            "Enforcement: gateway (the gateway reserves every request and is the only writer \
             of spend; the hooks book nothing; label {SHARED_BUDGET_GUARANTEE_GATEWAY})\n"
        ));
    }
    match s.config_state {
        SharedBudgetConfigState::Absent => out.push_str("Config: absent\n"),
        SharedBudgetConfigState::Invalid => out.push_str(&format!(
            "Config: INVALID ({}); prompt admission denies until it is fixed\n",
            one_line(
                s.config_invalid_reason
                    .as_deref()
                    .unwrap_or("unknown reason")
            )
        )),
        SharedBudgetConfigState::Valid => out.push_str("Config: valid\n"),
    }
    if let Some(path) = &s.config_path {
        out.push_str(&format!("  file: {}\n", one_line(path)));
    }
    if let Some(note) = &s.config_permissions_note {
        out.push_str(&format!("  note: {}\n", one_line(note)));
    }
    if let Some(text) = drift_text(s.config_drift) {
        out.push_str(&format!(
            "  note: {text}; the daemon re-reads the file on every request, so the figures \
             below already use the file in force\n"
        ));
    }
    let Some(cfg) = &s.config else {
        out.push_str("No capacity is known, so no spend figures are authoritative.\n");
        return;
    };
    if !s.capacity_known {
        out.push_str(
            "CAPACITY UNKNOWN: the pool exists but its capacity could not be established, so \
             the figures below are not authoritative\n",
        );
    }
    let tz = IanaTimeZone::new(&cfg.time_zone).ok();
    if let Some(period) = &s.period {
        out.push_str(&format!(
            "Period: {} ({})\n  start: {}\n  end:   {}\n",
            period_label(&period.pool_id),
            cfg.time_zone,
            local(&period.start, tz.as_ref()).unwrap_or_else(|| period.start.clone()),
            local(&period.end, tz.as_ref()).unwrap_or_else(|| period.end.clone()),
        ));
    }
    if s.clock_anomaly {
        out.push_str(&format!(
            "CLOCK ANOMALY: a pool of a later period ({}) exists than the clock's; admission \
             denies until this is resolved\n",
            s.future_pool_detected.as_deref().unwrap_or("unknown")
        ));
    } else {
        out.push_str("Clock: no anomaly\n");
    }
    out.push_str(&format!(
        "Monthly cap: {}   Turn hold: {}\n",
        usd_u(cfg.monthly_cap_usd_cents),
        usd_u(cfg.turn_hold_usd_cents)
    ));
    if !s.pool_exists {
        out.push_str("Pool: not created yet (the first admission of the period creates it)\n");
    }
    out.push_str(&format!(
        "Settled: {}   Held: {}\n",
        usd_u(s.used_usd_cents),
        usd_u(s.reserved_usd_cents)
    ));
    match s.remaining_usd_cents {
        Some(r) if r < 0 => out.push_str(&format!(
            "Remaining: {} (OVERRUN: spend exceeded the cap; admission is closed)\n",
            usd(r)
        )),
        Some(r) => out.push_str(&format!("Remaining: {}\n", usd(r))),
        None => out.push_str("Remaining: unknown\n"),
    }

    if let Some(e) = &s.enterprise {
        render_enterprise(out, e);
    }
    if gateway {
        out.push_str(&format!(
            "Gateway: {} request(s) in flight; {} truncated settle(s), {} input-bound \
             violation(s) since the gateway started; {} unrouted session(s) and {} orphan \
             hold(s) booked since the daemon started\n",
            s.gateway_in_flight,
            s.truncated_settles,
            s.input_bound_violations,
            s.unrouted_sessions,
            s.orphans_booked
        ));
    }
    out.push_str(&format!("Executors ({}):\n", s.executors.len()));
    if s.executors.is_empty() {
        out.push_str("  (none)\n");
    } else {
        out.push_str(&format!(
            "  {:<28} {:<24} {:<13} {:>10} {:>10}\n",
            "SESSION", "AGENT", "KIND", "SETTLED", "HELD"
        ));
        for e in &s.executors {
            out.push_str(&format!(
                "  {:<28} {:<24} {:<13} {:>10} {:>10}\n",
                clip(&one_line(&e.session_id), 28),
                clip(&one_line(e.agent_id.as_deref().unwrap_or("-")), 24),
                e.executor_kind.as_str(),
                usd_u(e.used_usd_cents),
                usd_u(e.reserved_usd_cents),
            ));
        }
    }
    let rec = reconcile(s);
    match rec.discrepancy() {
        None => out.push_str("Reconciliation: OK (executor rows sum to the pool totals)\n"),
        Some(why) => out.push_str(&format!("Reconciliation: DISCREPANCY ({why})\n")),
    }

    let limits = match (
        cfg.soft_limit_per_session_usd_cents,
        cfg.soft_limit_per_agent_usd_cents,
    ) {
        (None, None) => "none configured".to_string(),
        (a, b) => format!(
            "per session {}, per agent {}",
            a.map_or("-".to_string(), usd_u),
            b.map_or("-".to_string(), usd_u)
        ),
    };
    out.push_str(&format!(
        "Soft limits (warn-only; they never deny admission): {limits}\n"
    ));
    for w in &s.warnings {
        out.push_str(&format!(
            "  WARN {} {}{}: {} settled+held over the {} limit\n",
            scope_word(w.scope),
            clip(&one_line(&w.session_id), 28),
            w.agent_id
                .as_deref()
                .map(|a| format!("/{}", clip(&one_line(a), 24)))
                .unwrap_or_default(),
            usd_u(w.used_plus_reserved_usd_cents),
            usd_u(w.threshold_usd_cents),
        ));
    }

    let flagged = flagged_total(s);
    if flagged == 0 {
        out.push_str("Flagged settlements (since daemon start): none\n");
    } else {
        out.push_str(
            "Flagged settlements (since daemon start; estimated or skipped, not measured):\n",
        );
        for (name, n) in flagged_counts(s) {
            if n > 0 {
                out.push_str(&format!("  {name}: {n}\n"));
            }
        }
        if !s.unpriced_models.is_empty() {
            let models: Vec<String> = s.unpriced_models.iter().map(|m| one_line(m)).collect();
            out.push_str(&format!("  unpriced_models: {}\n", models.join(", ")));
        }
    }
    out.push_str("Does NOT cover:\n");
    for item in not_covered {
        out.push_str(&format!("  - {item}\n"));
    }
}

fn render_enterprise(out: &mut String, e: &EnterpriseStatus) {
    out.push_str(&format!(
        "Enterprise authority (ADR-0027)\n  Guarantee: {SHARED_BUDGET_GUARANTEE_ENTERPRISE}\n  \
         Registration: {}   Connector: {}\n",
        one_line(&e.registration_id),
        match (&e.connector_detail, e.connector_state.as_str()) {
            (Some(why), _) => format!("UNUSABLE ({}); prompt admission denies", one_line(why)),
            (None, state) => one_line(state),
        }
    ));
    out.push_str(
        "  Note: the monthly cap, settled, held and remaining figures above are this host's own \
         bookkeeping, not the company balance.\n",
    );
    match &e.balance {
        Some(b) => out.push_str(&format!(
            "  Company remaining (the authority's figure): {} of limit {}; settled {}, held {}, \
             other {}; window {}, as of {}; answer age {} ({})\n",
            usd(b.remaining),
            usd(b.limit),
            usd(b.spent_settled),
            usd(b.held_active),
            usd(b.spent_other),
            one_line(&b.window_id),
            one_line(&b.as_of),
            age_text(b.age_secs),
            e.freshness.to_uppercase()
        )),
        None => out.push_str(
            "  Company remaining: unavailable (no authority answer cached since the daemon \
             started)\n",
        ),
    }
    out.push_str(&format!(
        "  Breaker: {} ({} consecutive failure(s))\n",
        if e.breaker_open { "OPEN" } else { "closed" },
        e.consecutive_failures
    ));
    out.push_str(&format!(
        "  Owed to the authority: {} mirror op(s){}, {} in-doubt reserve(s), {} rejected op(s); \
         orphan expiries: {}{}\n",
        e.mirror_backlog,
        e.mirror_backlog_oldest_age_secs
            .map(|a| format!(" (oldest {})", age_text(a)))
            .unwrap_or_default(),
        e.unresolved_reserves,
        e.rejected_ops,
        e.orphan_expiries.count,
        if e.orphan_expiries.count > 0 {
            format!(" holding {}", usd_u(e.orphan_expiries.amount))
        } else {
            String::new()
        }
    ));
    out.push_str(&format!(
        "  Alarms: {} unsynced_conflict op(s) (never retried); {} lease_lapsed hold(s)\n",
        e.unsynced_conflict, e.lease_lapsed_holds
    ));
    out.push_str("  Enterprise limits:\n");
    for item in ENTERPRISE_NOT_COVERED {
        out.push_str(&format!("    - {item}\n"));
    }
}

fn clip(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        text.to_string()
    } else {
        let cut: String = text.chars().take(width.saturating_sub(1)).collect();
        format!("{cut}~")
    }
}

pub fn render_json(posture: &Posture, state_dir: Option<&Path>) -> Value {
    let gateway = gateway_enforced(posture);
    let base = |state: &str| {
        json!({
            "schema": STATUS_SCHEMA,
            "state": state,
            "guarantee": if gateway { SHARED_BUDGET_GUARANTEE_GATEWAY } else { GUARANTEE_LABEL },
            "usd_meaning": USD_MEANING,
            "pricing_version": pricing_version(),
            "not_covered": not_covered_in_mode(codex_enrolled_in(posture, state_dir), gateway),
            "state_dir": state_dir.map(|d| d.display().to_string()),
        })
    };
    match posture {
        Posture::NotConfigured => {
            let mut v = base("not_configured");
            v["how_to_enable"] = json!(ENABLE_HINT);
            v
        }
        Posture::DaemonUnreachable { file, reason } => {
            let mut v = base("daemon_unreachable");
            v["daemon_reason"] = json!(one_line(reason));
            v["config"] = match &file.state {
                SharedBudgetFileState::Absent => json!({ "state": "absent" }),
                SharedBudgetFileState::Invalid(why) => {
                    json!({ "state": "invalid", "invalid_reason": one_line(why) })
                }
                SharedBudgetFileState::Valid(cfg) => json!({
                    "state": "valid",
                    "monthly_cap_usd_cents": cfg.monthly_cap_usd_cents,
                    "time_zone": cfg.time_zone.as_str(),
                    "turn_hold_usd_cents": cfg.turn_hold_usd_cents,
                }),
            };
            v
        }
        Posture::Reported(s) => {
            let mut v = base("reported");
            let tz = s
                .config
                .as_ref()
                .and_then(|c| IanaTimeZone::new(&c.time_zone).ok());
            let rec = reconcile(s);
            v["config"] = json!({
                "state": s.config_state,
                "invalid_reason": s.config_invalid_reason,
                "path": s.config_path,
                "permissions_note": s.config_permissions_note,
                "drift": s.config_drift,
                "changed_since_start": s.config_changed_since_start,
                "values": s.config,
            });
            v["period"] = match &s.period {
                Some(p) => json!({
                    "label": period_label(&p.pool_id),
                    "pool_id": p.pool_id,
                    "time_zone": s.config.as_ref().map(|c| c.time_zone.clone()),
                    "start_utc": p.start,
                    "end_utc": p.end,
                    "start_local": local(&p.start, tz.as_ref()),
                    "end_local": local(&p.end, tz.as_ref()),
                }),
                None => Value::Null,
            };
            v["pool_exists"] = json!(s.pool_exists);
            v["capacity_known"] = json!(s.capacity_known);
            v["amounts_usd_cents"] = json!({
                "monthly_cap": s.config.as_ref().map(|c| c.monthly_cap_usd_cents),
                "settled": s.used_usd_cents,
                "held": s.reserved_usd_cents,
                "remaining": s.remaining_usd_cents,
                "overrun": s.remaining_usd_cents.is_some_and(|r| r < 0),
            });
            v["executors"] = json!(s
                .executors
                .iter()
                .map(|e| json!({
                    "session_id": e.session_id,
                    "agent_id": e.agent_id,
                    "kind": e.executor_kind.as_str(),
                    "settled_usd_cents": e.used_usd_cents,
                    "held_usd_cents": e.reserved_usd_cents,
                }))
                .collect::<Vec<_>>());
            v["reconciliation"] = json!({
                "ok": rec.ok(),
                "executors_settled_usd_cents": clamp_u64(rec.executors_used),
                "executors_held_usd_cents": clamp_u64(rec.executors_reserved),
                "pool_settled_usd_cents": rec.pool_used,
                "pool_held_usd_cents": rec.pool_reserved,
                "remaining_consistent": rec.remaining_consistent,
                "discrepancy": rec.discrepancy(),
            });
            v["soft_limits"] = json!({
                "behaviour": "warn-only; never denies admission",
                "warnings": s.warnings.iter().map(|w| json!({
                    "scope": w.scope,
                    "session_id": w.session_id,
                    "agent_id": w.agent_id,
                    "settled_plus_held_usd_cents": w.used_plus_reserved_usd_cents,
                    "threshold_usd_cents": w.threshold_usd_cents,
                })).collect::<Vec<_>>(),
            });
            let mut flagged = serde_json::Map::new();
            for (name, n) in flagged_counts(s) {
                flagged.insert(name.to_string(), json!(n));
            }
            flagged.insert("unpriced_models".to_string(), json!(s.unpriced_models));
            flagged.insert("window".to_string(), json!("since daemon start"));
            v["flagged_settlements"] = Value::Object(flagged);
            v["clock_anomaly"] = json!(s.clock_anomaly);
            v["future_pool_detected"] = json!(s.future_pool_detected);
            // Only under an enterprise block, so a local report is unchanged.
            if let Some(e) = &s.enterprise {
                let mut object = json!(e);
                object["not_covered"] = json!(ENTERPRISE_NOT_COVERED);
                v["enterprise"] = object;
            }
            // Only in gateway mode, so a hooks-mode report is unchanged.
            if gateway {
                v["enforcement"] = json!(s.enforcement);
                v["gateway"] = json!({
                    "in_flight": s.gateway_in_flight,
                    "truncated_settles": s.truncated_settles,
                    "input_bound_violations": s.input_bound_violations,
                    "unrouted_sessions": s.unrouted_sessions,
                    "orphans_booked": s.orphans_booked,
                });
            }
            v
        }
    }
}

/// Whether a new prompt would be refused for lack of budget: less than one
/// turn hold remains (which includes fully held and overrun pools).
pub fn admission_closed(s: &SharedBudgetStatus) -> bool {
    match (&s.config, s.remaining_usd_cents) {
        (Some(cfg), Some(remaining)) => {
            remaining < i64::try_from(cfg.turn_hold_usd_cents).unwrap_or(i64::MAX)
        }
        _ => false,
    }
}

pub fn state_dir() -> Option<PathBuf> {
    libra_governor_daemon::paths::state_dir().ok()
}

#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;
    use libra_governor_domain::ExecutorKind;
    use libra_governor_protocol::{
        SharedBudgetConfigView, SharedBudgetExecutorRow, SharedBudgetPeriod, SHARED_BUDGET_BASIS,
        SHARED_BUDGET_GUARANTEE, SHARED_BUDGET_SCOPE,
    };

    pub(crate) fn row(
        session: &str,
        agent: Option<&str>,
        kind: ExecutorKind,
        used: u64,
        held: u64,
    ) -> SharedBudgetExecutorRow {
        SharedBudgetExecutorRow {
            session_id: session.into(),
            agent_id: agent.map(str::to_owned),
            executor_kind: kind,
            used_usd_cents: used,
            reserved_usd_cents: held,
        }
    }

    pub(crate) fn sample_status() -> SharedBudgetStatus {
        SharedBudgetStatus {
            basis: SHARED_BUDGET_BASIS.into(),
            guarantee: SHARED_BUDGET_GUARANTEE.into(),
            scope: SHARED_BUDGET_SCOPE.into(),
            config_state: SharedBudgetConfigState::Valid,
            config_invalid_reason: None,
            config_drift: SharedBudgetConfigDrift::None,
            config_changed_since_start: false,
            config_path: Some("/s/shared-budget.json".into()),
            config_permissions_note: None,
            config: Some(SharedBudgetConfigView {
                monthly_cap_usd_cents: 50_000,
                time_zone: "America/New_York".into(),
                turn_hold_usd_cents: 1_000,
                soft_limit_per_session_usd_cents: Some(500),
                soft_limit_per_agent_usd_cents: None,
                subagent_unmeasured_charge_usd_cents: None,
                pricing_override_count: 0,
            }),
            clock_anomaly: false,
            future_pool_detected: None,
            period: Some(SharedBudgetPeriod {
                pool_id: "metered:local-budget/monthly-2026-10".into(),
                start: "2026-10-01T04:00:00Z".into(),
                end: "2026-11-01T04:00:00Z".into(),
            }),
            pool_exists: true,
            capacity_known: true,
            used_usd_cents: 230,
            reserved_usd_cents: 1_000,
            remaining_usd_cents: Some(48_770),
            executors: vec![
                row("s1", None, ExecutorKind::AgentAbsent, 100, 1_000),
                row("s1", Some("a1"), ExecutorKind::Agent, 100, 0),
                row("s1", None, ExecutorKind::Unattributed, 30, 0),
            ],
            warnings: vec![],
            unpriced_models: vec![],
            transcript_binding_mismatches: 0,
            transcript_unverified: 0,
            unmeasured_settlements: 0,
            unmeasured_charges: 0,
            id_less_records: 0,
            foreign_lines: 0,
            sweep_deferred_files: 0,
            future_timestamp_settlements: 0,
            enforcement: libra_governor_protocol::SHARED_BUDGET_ENFORCEMENT_HOOKS.into(),
            gateway_in_flight: 0,
            truncated_settles: 0,
            input_bound_violations: 0,
            unrouted_sessions: 0,
            orphans_booked: 0,
            enterprise: None,
        }
    }

    /// A ready enterprise block with a fresh authority answer.
    pub(crate) fn sample_enterprise() -> libra_governor_protocol::EnterpriseStatus {
        use libra_governor_protocol::{
            EnterpriseBalanceView, EnterpriseOrphanView, EnterpriseStatus,
            SHARED_BUDGET_GUARANTEE_ENTERPRISE,
        };
        EnterpriseStatus {
            guarantee: SHARED_BUDGET_GUARANTEE_ENTERPRISE.into(),
            registration_id: "acme-ai-budget".into(),
            connector_state: "ready".into(),
            connector_detail: None,
            installation_id: Some("0b0d3a52-6a63-4c2e-9d34-0e8f5d3a1a11".into()),
            breaker_open: false,
            consecutive_failures: 0,
            freshness: "fresh".into(),
            max_staleness_secs: Some(300),
            balance: Some(EnterpriseBalanceView {
                window_id: "2026-11".into(),
                limit: 50_000,
                spent_settled: 4_975,
                held_active: 0,
                spent_other: 0,
                remaining: 45_025,
                version: 7,
                as_of: "2026-11-21T10:00:00Z".into(),
                age_secs: 42,
            }),
            unresolved_reserves: 0,
            mirror_backlog: 0,
            mirror_backlog_oldest_age_secs: None,
            mirror_backlog_unjournalled: 0,
            rejected_ops: 0,
            rejected_by_code: Default::default(),
            in_doubt_by_code: Default::default(),
            unsynced_conflict: 0,
            lease_lapsed_holds: 0,
            orphan_expiries: EnterpriseOrphanView {
                count: 0,
                oldest_age_secs: None,
                amount: 0,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::sample_status as status;
    use super::*;
    use libra_governor_protocol::{
        SoftLimitWarning, SHARED_BUDGET_ENFORCEMENT_GATEWAY, SHARED_BUDGET_GUARANTEE_GATEWAY,
    };

    /// Honesty rule (ADR 0026, enforced for the dashboard by
    /// `web/apps/local-dashboard/e2e/honesty.spec.ts`): the whole word `bill`
    /// must never reach the dashboard, which renders this text verbatim.
    fn has_whole_word_bill(text: &str) -> bool {
        text.split(|c: char| !c.is_ascii_alphanumeric())
            .any(|w| w.eq_ignore_ascii_case("bill"))
    }

    #[test]
    fn rendered_budget_text_never_contains_the_whole_word_bill() {
        let mut texts: Vec<String> = vec![
            GUARANTEE_LABEL.into(),
            GUARANTEE_LABEL_GATEWAY.into(),
            USD_MEANING.into(),
            render_human(&Posture::Reported(Box::new(status())), None),
            // The dashboard reads this JSON, not the human text.
            render_json(&Posture::Reported(Box::new(status())), None).to_string(),
        ];
        for codex in [false, true] {
            texts.extend(not_covered_for(codex).into_iter().map(String::from));
        }
        texts.extend(NOT_COVERED_GATEWAY.iter().map(|s| (*s).to_string()));
        for t in &texts {
            assert!(!has_whole_word_bill(t), "{t}");
        }
        assert!(has_whole_word_bill("not a provider bill"));
        assert!(!has_whole_word_bill("provider billing, billed"));
    }

    #[test]
    fn usd_renders_negative_remaining_honestly() {
        assert_eq!(usd(-1_250), "-$12.50");
        assert_eq!(usd(5), "$0.05");
        assert_eq!(usd_short(50_000), "$500");
        assert_eq!(usd_short(50_025), "$500.25");
    }

    #[test]
    fn reconcile_accepts_matching_rows_and_names_each_discrepancy() {
        assert!(reconcile(&status()).ok());

        let mut bad = status();
        bad.executors[0].used_usd_cents += 1;
        bad.executors[2].reserved_usd_cents += 7;
        let rec = reconcile(&bad);
        assert!(!rec.ok());
        let why = rec.discrepancy().unwrap();
        assert!(why.contains("settled") && why.contains("held"), "{why}");

        let mut bad_remaining = status();
        bad_remaining.remaining_usd_cents = Some(1);
        let rec = reconcile(&bad_remaining);
        assert!(rec.sums_match() && !rec.ok());
        assert!(rec.discrepancy().unwrap().contains("remaining"));
    }

    #[test]
    fn the_segment_shows_committed_spend_cap_and_percent() {
        assert_eq!(
            statusline_segment(&status()).as_deref(),
            Some("budget $12.30/$500 (3%)")
        );
    }

    #[test]
    fn the_segment_carries_warn_for_a_soft_limit_or_an_overrun() {
        let mut warned = status();
        warned.warnings.push(SoftLimitWarning {
            scope: SoftLimitScope::PerSession,
            session_id: "s1".into(),
            agent_id: None,
            used_plus_reserved_usd_cents: 600,
            threshold_usd_cents: 500,
        });
        assert!(statusline_segment(&warned).unwrap().ends_with(" WARN"));

        let mut over = status();
        over.remaining_usd_cents = Some(-1);
        let over_segment = statusline_segment(&over).unwrap();
        assert!(over_segment.contains(" WARN"), "{over_segment}");
    }

    /// Privacy regression guard (HORO-2179 / HORO-2303): the status the
    /// segment is built from carries session and agent ids (executor rows and
    /// soft-limit warnings), but the statusline segment must never echo them.
    #[test]
    fn the_segment_never_carries_a_session_or_agent_id() {
        let mut with_ids = status();
        with_ids.executors = vec![
            fixtures::row(
                "sess-SECRET-1",
                Some("agent-SECRET-1"),
                libra_governor_domain::ExecutorKind::Agent,
                230,
                1_000,
            ),
            fixtures::row(
                "sess-SECRET-1",
                None,
                libra_governor_domain::ExecutorKind::AgentAbsent,
                0,
                0,
            ),
        ];
        for (scope, agent) in [
            (SoftLimitScope::PerSession, None),
            (SoftLimitScope::PerAgent, Some("agent-SECRET-1".to_string())),
        ] {
            with_ids.warnings.push(SoftLimitWarning {
                scope,
                session_id: "sess-SECRET-1".into(),
                agent_id: agent,
                used_plus_reserved_usd_cents: 600,
                threshold_usd_cents: 500,
            });
        }
        let segment = statusline_segment(&with_ids).unwrap();
        assert!(segment.contains(" WARN"), "{segment}");
        assert!(!segment.contains("SECRET"), "{segment}");
    }

    #[test]
    fn the_segment_says_when_new_sessions_would_be_denied() {
        // The healthy fixture ($487.70 left, $10 hold) carries no marker.
        assert!(!statusline_segment(&status()).unwrap().contains("blocked"));

        // $9.99 left is below the $10 hold: not zero, but a prompt is denied.
        let mut short = status();
        short.remaining_usd_cents = Some(999);
        assert_eq!(
            statusline_segment(&short).as_deref(),
            Some("budget $12.30/$500 (3%) · budget low: new sessions blocked")
        );

        // Exactly one hold left still admits.
        let mut exact = status();
        exact.remaining_usd_cents = Some(1_000);
        assert!(!statusline_segment(&exact).unwrap().contains("blocked"));

        // Unusable states keep their terse text.
        let mut anomaly = status();
        anomaly.clock_anomaly = true;
        anomaly.remaining_usd_cents = Some(0);
        assert_eq!(
            statusline_segment(&anomaly).as_deref(),
            Some("budget: clock anomaly")
        );
    }

    #[test]
    fn the_segment_warns_when_nothing_remains_and_rounds_the_percent_up() {
        let mut full = status();
        full.remaining_usd_cents = Some(0);
        let full_segment = statusline_segment(&full).unwrap();
        assert!(full_segment.contains(" WARN"), "{full_segment}");
        assert!(full_segment.ends_with(" · budget low: new sessions blocked"));

        // 1 cent of a $500 cap is 0.002%: shown as 1%, not 0%.
        let mut tiny = status();
        tiny.used_usd_cents = 1;
        tiny.reserved_usd_cents = 0;
        assert!(statusline_segment(&tiny).unwrap().contains("(1%)"));
        // 49,951 of 50,000 is 99.9%: shown as 100%, not 99%.
        let mut almost = status();
        almost.used_usd_cents = 49_951;
        almost.reserved_usd_cents = 0;
        assert!(statusline_segment(&almost).unwrap().contains("(100%)"));
        // No spend stays 0%.
        let mut none = status();
        none.used_usd_cents = 0;
        none.reserved_usd_cents = 0;
        assert!(statusline_segment(&none).unwrap().contains("(0%)"));
    }

    #[test]
    fn the_segment_is_silent_without_a_budget_and_terse_when_unusable() {
        let mut absent = status();
        absent.config_state = SharedBudgetConfigState::Absent;
        assert_eq!(statusline_segment(&absent), None);

        let mut invalid = status();
        invalid.config_state = SharedBudgetConfigState::Invalid;
        assert_eq!(
            statusline_segment(&invalid).as_deref(),
            Some("budget: config invalid")
        );

        let mut anomaly = status();
        anomaly.clock_anomaly = true;
        assert_eq!(
            statusline_segment(&anomaly).as_deref(),
            Some("budget: clock anomaly")
        );
    }

    // ---- HORO-2285 (C5): the Codex-enrolled "does NOT cover" list ----

    fn enrolled_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("shared-budget.codex"), b"").unwrap();
        dir
    }

    #[test]
    fn codex_is_enrolled_only_with_a_budget_and_a_regular_marker_file() {
        let reported = Posture::Reported(Box::new(status()));
        let marked = enrolled_dir();
        assert!(codex_enrolled_in(&reported, Some(marked.path())));

        let unmarked = tempfile::tempdir().unwrap();
        assert!(!codex_enrolled_in(&reported, Some(unmarked.path())));
        assert!(!codex_enrolled_in(&reported, None));
        // No budget file: a marker alone enrols nothing.
        assert!(!codex_enrolled_in(
            &Posture::NotConfigured,
            Some(marked.path())
        ));

        // A symlink does not count, as for the hook and the daemon.
        let linked = tempfile::tempdir().unwrap();
        let target = linked.path().join("elsewhere");
        std::fs::write(&target, b"").unwrap();
        std::os::unix::fs::symlink(&target, linked.path().join("shared-budget.codex")).unwrap();
        assert!(!codex_enrolled_in(&reported, Some(linked.path())));
    }

    #[test]
    fn not_covered_without_codex_enrolment_is_the_unchanged_const() {
        assert_eq!(not_covered_for(false), NOT_COVERED.to_vec());
    }

    #[test]
    fn enrolled_not_covered_names_the_remaining_codex_gaps_not_a_missing_gate() {
        let items = not_covered_for(true);
        let joined = items.join(" | ");
        assert!(
            !joined.contains("Codex route has no budget gate"),
            "an enrolled Codex route is gated at prompt admission: {joined}"
        );
        for needle in ["subagent", "PreToolUse", "/hooks", "pricing", "heartbeat"] {
            assert!(joined.contains(needle), "{needle}: {joined}");
        }
        // The Claude-side limits are still listed.
        assert!(joined.contains("in-turn overshoot"), "{joined}");
        assert!(joined.contains("no gateway hard cap"), "{joined}");
    }

    #[test]
    fn status_json_and_text_switch_the_list_only_when_enrolled() {
        let reported = Posture::Reported(Box::new(status()));
        let plain = tempfile::tempdir().unwrap();
        let marked = enrolled_dir();

        let base = render_json(&reported, Some(plain.path()));
        assert_eq!(base["not_covered"], serde_json::json!(NOT_COVERED));
        let enrolled = render_json(&reported, Some(marked.path()));
        assert_eq!(
            enrolled["not_covered"],
            serde_json::json!(not_covered_for(true))
        );
        assert_eq!(enrolled["guarantee"], base["guarantee"]);

        let text = render_human(&reported, Some(marked.path()));
        for item in not_covered_for(true) {
            assert!(text.contains(item), "{item}");
        }
        assert!(!text.contains("Codex route has no budget gate"), "{text}");
        let plain_text = render_human(&reported, Some(plain.path()));
        assert!(plain_text.contains("Codex route has no budget gate"));
    }

    #[test]
    fn human_status_labels_the_guarantee_units_and_what_is_not_covered() {
        let text = render_human(&Posture::Reported(Box::new(status())), None);
        assert!(text.contains("admission-bounded (cooperative)"), "{text}");
        assert!(text.contains("never provider billing or a quota"), "{text}");
        assert!(text.contains("pricing-"), "{text}");
        assert!(text.contains("Reconciliation: OK"), "{text}");
        assert!(text.contains("unattributed"), "{text}");
        assert!(
            text.contains("2026-10-01T00:00:00-04:00"),
            "zone-local start: {text}"
        );
        for item in NOT_COVERED {
            assert!(text.contains(item), "{item}");
        }
    }

    fn gateway_status() -> SharedBudgetStatus {
        let mut s = status();
        s.enforcement = SHARED_BUDGET_ENFORCEMENT_GATEWAY.into();
        s.guarantee = SHARED_BUDGET_GUARANTEE_GATEWAY.into();
        s.gateway_in_flight = 2;
        s.truncated_settles = 3;
        s.input_bound_violations = 1;
        s.unrouted_sessions = 4;
        s.orphans_booked = 5;
        s
    }

    #[test]
    fn a_gateway_report_carries_its_own_label_residuals_and_counters() {
        let posture = Posture::Reported(Box::new(gateway_status()));
        let text = render_human(&posture, None);
        assert!(
            text.contains("gateway-reserved-modelled-worst-case"),
            "{text}"
        );
        assert!(text.contains("gateway-routed"), "{text}");
        assert!(!text.contains("admission-bounded (cooperative)"), "{text}");
        assert!(
            text.contains("2 request(s) in flight")
                && text.contains("4 unrouted session(s)")
                && text.contains("5 orphan"),
            "{text}"
        );
        assert!(
            !text.contains("the per-request hard cap (gateway governor_held mode) is not built"),
            "the replace-mode report must not say the gateway cap is unbuilt: {text}"
        );
        for item in not_covered_in_mode(false, true) {
            assert!(text.contains(item), "{item}");
        }
        let v = render_json(&posture, None);
        assert_eq!(v["guarantee"], SHARED_BUDGET_GUARANTEE_GATEWAY);
        assert_eq!(v["enforcement"], "gateway");
        assert_eq!(v["gateway"]["in_flight"], 2);
        assert_eq!(v["gateway"]["unrouted_sessions"], 4);
    }

    #[test]
    fn a_hooks_report_is_unchanged_by_the_new_status_fields() {
        let v = render_json(&Posture::Reported(Box::new(status())), None);
        assert_eq!(v["guarantee"], GUARANTEE_LABEL);
        assert!(v.get("enforcement").is_none());
        assert!(v.get("gateway").is_none());
        let text = render_human(&Posture::Reported(Box::new(status())), None);
        assert!(!text.contains("Enforcement:"), "{text}");
        assert!(!text.contains("in flight"), "{text}");
    }

    fn gateway_result(
        running: bool,
        tier: libra_governor_domain::EnforcementTier,
    ) -> libra_governor_protocol::GatewayStatusResult {
        libra_governor_protocol::GatewayStatusResult {
            running,
            disabled_reason: (!running).then(|| "no gateway is configured".to_string()),
            capabilities: Some(libra_governor_domain::EnforcementCapabilities::for_tier(
                tier,
                "pricing-test",
            )),
            bind_addr: None,
            forwarded: 0,
            denied_budget: 0,
            denied_unenforceable: 0,
            denied_unauthorized: 0,
            approval_gated: 0,
            settled_with_known_usage: 0,
            settled_without_usage: 0,
            upstream_errors: 0,
            bound_violations: 0,
        }
    }

    #[test]
    fn only_a_running_governor_held_gateway_satisfies_the_probe() {
        use libra_governor_domain::EnforcementTier;
        assert_eq!(
            classify_gateway(&gateway_result(true, EnforcementTier::GatewayMetered)),
            GatewayProbe::GovernorHeldRunning
        );
        assert_eq!(
            classify_gateway(&gateway_result(true, EnforcementTier::GatewayObservedQuota)),
            GatewayProbe::WrongTier
        );
        assert!(matches!(
            classify_gateway(&gateway_result(false, EnforcementTier::HooksOnly)),
            GatewayProbe::NotRunning { .. }
        ));
    }

    #[test]
    fn human_status_shows_an_overrun_and_a_reconciliation_discrepancy() {
        let mut s = status();
        s.remaining_usd_cents = Some(-250);
        s.executors[0].used_usd_cents += 5;
        let text = render_human(&Posture::Reported(Box::new(s)), None);
        assert!(text.contains("-$2.50"), "{text}");
        assert!(text.contains("OVERRUN"), "{text}");
        assert!(text.contains("DISCREPANCY"), "{text}");
    }

    #[test]
    fn unknown_capacity_is_surfaced_in_human_and_json_status() {
        let mut s = status();
        s.capacity_known = false;
        let text = render_human(&Posture::Reported(Box::new(s.clone())), None);
        assert!(text.contains("CAPACITY UNKNOWN"), "{text}");
        let v = render_json(&Posture::Reported(Box::new(s)), None);
        assert_eq!(v["capacity_known"], false);
        let known = render_json(&Posture::Reported(Box::new(status())), None);
        assert_eq!(known["capacity_known"], true);
    }

    #[test]
    fn flagged_counts_are_listed_only_when_non_zero() {
        let quiet = render_human(&Posture::Reported(Box::new(status())), None);
        assert!(quiet.contains("Flagged settlements (since daemon start): none"));

        let mut s = status();
        s.future_timestamp_settlements = 2;
        s.foreign_lines = 3;
        s.unpriced_models = vec!["mystery-model".into()];
        let text = render_human(&Posture::Reported(Box::new(s)), None);
        assert!(text.contains("future_timestamp_settlements: 2"), "{text}");
        assert!(text.contains("foreign_lines: 3"), "{text}");
        assert!(text.contains("mystery-model"), "{text}");
        assert!(!text.contains("binding_mismatch:"), "{text}");
    }

    #[test]
    fn not_configured_says_so_and_json_is_marked() {
        let text = render_human(&Posture::NotConfigured, Some(Path::new("/s")));
        assert!(text.starts_with("Shared budget: not configured"), "{text}");
        assert!(
            text.contains("shared-budget init --monthly-usd <n> --time-zone <IANA>"),
            "the how-to-enable line is shown: {text}"
        );
        let v = render_json(&Posture::NotConfigured, None);
        assert_eq!(v["state"], "not_configured");
        assert_eq!(v["how_to_enable"], ENABLE_HINT);
        assert_eq!(v["schema"], STATUS_SCHEMA);
        assert_eq!(v["guarantee"], GUARANTEE_LABEL);
    }

    #[test]
    fn json_reports_reconciliation_and_zone_local_period() {
        let v = render_json(&Posture::Reported(Box::new(status())), None);
        assert_eq!(v["reconciliation"]["ok"], true);
        assert_eq!(v["period"]["start_local"], "2026-10-01T00:00:00-04:00");
        assert_eq!(v["period"]["label"], "monthly-2026-10");
        assert_eq!(v["amounts_usd_cents"]["remaining"], 48_770);
        assert_eq!(v["executors"][2]["kind"], "unattributed");
    }

    fn enterprise_status() -> SharedBudgetStatus {
        let mut s = status();
        s.enterprise = Some(fixtures::sample_enterprise());
        s
    }

    #[test]
    fn json_has_no_enterprise_object_without_a_block() {
        let v = render_json(&Posture::Reported(Box::new(status())), None);
        assert!(v.get("enterprise").is_none());
        assert_eq!(v["guarantee"], GUARANTEE_LABEL);
        let wire = serde_json::to_value(status()).unwrap();
        assert!(wire.get("enterprise").is_none());
    }

    #[test]
    fn json_carries_the_enterprise_object_label_and_limits() {
        let v = render_json(&Posture::Reported(Box::new(enterprise_status())), None);
        let e = &v["enterprise"];
        assert_eq!(
            e["guarantee"],
            "admission-bounded-cooperative-authority-reserved"
        );
        assert_eq!(e["freshness"], "fresh");
        assert_eq!(e["balance"]["remaining"], 45_025);
        assert_eq!(e["balance"]["age_secs"], 42);
        assert_eq!(e["breaker_open"], false);
        assert_eq!(e["not_covered"].as_array().unwrap().len(), 5);
        // Existing fields keep their bytes.
        assert_eq!(v["guarantee"], GUARANTEE_LABEL);
        assert_eq!(v["amounts_usd_cents"]["remaining"], 48_770);
    }

    #[test]
    fn human_report_names_the_label_and_limits_only_with_a_block() {
        let plain = render_human(&Posture::Reported(Box::new(status())), None);
        assert!(!plain.contains("Enterprise"), "{plain}");
        let text = render_human(&Posture::Reported(Box::new(enterprise_status())), None);
        assert!(
            text.contains("admission-bounded-cooperative-authority-reserved"),
            "{text}"
        );
        assert!(
            text.contains("Company remaining (the authority's figure): $450.25"),
            "{text}"
        );
        assert!(text.contains("no hard cap"), "{text}");
        assert!(text.contains("not the company balance"), "{text}");
        assert!(text.contains("0 unsynced_conflict op(s)"), "{text}");
    }

    fn segment(edit: impl FnOnce(&mut libra_governor_protocol::EnterpriseStatus)) -> String {
        let mut s = enterprise_status();
        edit(s.enterprise.as_mut().unwrap());
        statusline_segment(&s).unwrap()
    }

    #[test]
    fn the_enterprise_segment_shows_the_authority_figure_and_age() {
        assert_eq!(segment(|_| {}), "budget company $450.25 left (42s)");
    }

    #[test]
    fn the_enterprise_segment_flags_stale_unavailable_breaker_and_backlog() {
        assert_eq!(
            segment(|e| {
                e.freshness = "stale".into();
                e.balance.as_mut().unwrap().age_secs = 720;
            }),
            "budget company $450.25 left (stale 12m) WARN"
        );
        assert_eq!(
            segment(|e| {
                e.freshness = "unavailable".into();
                e.balance = None;
            }),
            "budget company: unavailable WARN"
        );
        assert_eq!(
            segment(|e| e.breaker_open = true),
            "budget company $450.25 left (42s) · breaker open WARN"
        );
        assert_eq!(
            segment(|e| {
                e.mirror_backlog = 3;
                e.mirror_backlog_oldest_age_secs = Some(10);
            }),
            "budget company $450.25 left (42s) · backlog 3"
        );
        // Items with no journalled op have no recorded age: never reassuring.
        assert!(segment(|e| {
            e.mirror_backlog = 1;
            e.mirror_backlog_unjournalled = 1;
        })
        .ends_with(" · backlog 1 WARN"));
        assert!(segment(|e| {
            e.mirror_backlog = 3;
            e.mirror_backlog_oldest_age_secs = Some(BACKLOG_WARN_AGE_SECS + 1);
        })
        .ends_with(" · backlog 3 WARN"));
        assert_eq!(
            segment(|e| e.unsynced_conflict = 1),
            "budget company $450.25 left (42s) WARN"
        );
        assert_eq!(
            segment(|e| e.lease_lapsed_holds = 1),
            "budget company $450.25 left (42s) WARN"
        );
        // A low-pool denial reserved nothing and a top-up clears it: counted, not a warning.
        assert_eq!(
            segment(|e| {
                e.rejected_ops = 2;
                e.rejected_by_code.insert("insufficient".into(), 2);
            }),
            "budget company $450.25 left (42s)"
        );
        // Standing denials, anything else rejected, or an unknown cause still warn.
        for codes in [
            vec![("insufficient", 1), ("not_authorized", 1)],
            vec![("insufficient", 1), ("conflict", 1)],
            vec![("pool_closed", 1)],
            vec![("amount_too_large", 1)],
            vec![("conflict", 1)],
            vec![],
        ] {
            assert_eq!(
                segment(|e| {
                    e.rejected_ops = 1;
                    for (c, n) in &codes {
                        e.rejected_by_code.insert((*c).into(), *n);
                    }
                }),
                "budget company $450.25 left (42s) WARN",
                "{codes:?}"
            );
        }
        assert_eq!(
            segment(|e| e.connector_state = "unusable".into()),
            "budget company: registration unusable WARN"
        );
    }

    #[test]
    fn the_enterprise_segment_stays_compact_at_its_widest() {
        let widest = segment(|e| {
            e.breaker_open = true;
            e.freshness = "stale".into();
            e.mirror_backlog = 99_999;
            e.balance.as_mut().unwrap().remaining = -99_999_999;
            e.balance.as_mut().unwrap().age_secs = 99 * 3600;
        });
        assert!(widest.chars().count() <= 80, "{widest}");
    }

    #[test]
    fn hostile_connector_text_never_reaches_the_segment_and_is_flattened_in_the_report() {
        let hostile = "\u{1b}[31mEVIL\u{7}\n".to_string() + &"x".repeat(500);
        let mut s = enterprise_status();
        let e = s.enterprise.as_mut().unwrap();
        e.registration_id = hostile.clone();
        e.connector_detail = Some(hostile.clone());
        e.balance.as_mut().unwrap().window_id = hostile.clone();
        e.balance.as_mut().unwrap().as_of = hostile;
        assert!(!statusline_segment(&s).unwrap().contains("EVIL"));
        let text = render_human(&Posture::Reported(Box::new(s)), None);
        for line in text.lines() {
            assert!(!line.chars().any(|c| c.is_control()), "{line:?}");
        }

        // The same status with short benign values: every field the hostile
        // one fills renders on the same lines, so a newline that survives
        // shows up as an extra line, and a field that loses its 120-character
        // cap shows up as a longer line than two capped fields can explain.
        let mut benign = enterprise_status();
        let e = benign.enterprise.as_mut().unwrap();
        e.registration_id = "reg".into();
        e.connector_detail = Some("detail".into());
        e.balance.as_mut().unwrap().window_id = "w".into();
        e.balance.as_mut().unwrap().as_of = "a".into();
        let baseline = render_human(&Posture::Reported(Box::new(benign)), None);
        assert_eq!(
            text.lines().count(),
            baseline.lines().count(),
            "a hostile newline must not add a line:\n{text}"
        );
        let longest = |t: &str| t.lines().map(|l| l.chars().count()).max().unwrap_or(0);
        assert!(
            longest(&text) <= longest(&baseline) + 2 * 123,
            "a hostile field exceeded its cap: {} vs {}",
            longest(&text),
            longest(&baseline)
        );
        // The hostile text is shown, flattened, not dropped.
        assert!(text.contains("EVIL"), "{text}");
    }

    fn sorted_keys(v: &Value) -> Vec<&str> {
        let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        keys
    }

    /// Golden for the no-block rendering. The expected literals are the field
    /// and key names of the code as it was before the enterprise object was
    /// added, written out by hand (not captured from a run), so a new key
    /// leaking into a local setup fails here.
    #[test]
    fn a_status_without_a_block_keeps_exactly_the_pre_enterprise_wire_keys() {
        let mut expected = vec![
            "basis",
            "guarantee",
            "scope",
            "config_state",
            "config_invalid_reason",
            "config_drift",
            "config_changed_since_start",
            "config_path",
            "config_permissions_note",
            "config",
            "clock_anomaly",
            "future_pool_detected",
            "period",
            "pool_exists",
            "capacity_known",
            "used_usd_cents",
            "reserved_usd_cents",
            "remaining_usd_cents",
            "executors",
            "warnings",
            "unpriced_models",
            "transcript_binding_mismatches",
            "transcript_unverified",
            "unmeasured_settlements",
            "unmeasured_charges",
            "id_less_records",
            "foreign_lines",
            "sweep_deferred_files",
            "future_timestamp_settlements",
            "enforcement",
            "gateway_in_flight",
            "truncated_settles",
            "input_bound_violations",
            "unrouted_sessions",
            "orphans_booked",
        ];
        expected.sort_unstable();
        let wire = serde_json::to_value(status()).unwrap();
        assert_eq!(sorted_keys(&wire), expected);
    }

    #[test]
    fn status_json_and_report_without_a_block_are_the_pre_enterprise_shape() {
        let v = render_json(&Posture::Reported(Box::new(status())), None);
        let mut expected = vec![
            "schema",
            "state",
            "guarantee",
            "usd_meaning",
            "pricing_version",
            "not_covered",
            "state_dir",
            "config",
            "period",
            "pool_exists",
            "capacity_known",
            "amounts_usd_cents",
            "executors",
            "reconciliation",
            "soft_limits",
            "flagged_settlements",
            "clock_anomaly",
            "future_pool_detected",
        ];
        expected.sort_unstable();
        assert_eq!(sorted_keys(&v), expected);

        let text = render_human(&Posture::Reported(Box::new(status())), None);
        assert!(
            text.starts_with(
                "Shared budget (local, this host and OS user)\nGuarantee: admission-bounded \
                 (cooperative)\nUnits: "
            ),
            "{text}"
        );
        // Nothing is inserted between the figures and the executor table.
        assert!(
            text.contains("Settled: $2.30   Held: $10.00\nRemaining: $487.70\nExecutors (3):\n"),
            "{text}"
        );
        assert!(!text.contains("nterprise"), "{text}");
        assert!(text.ends_with(&format!(
            "Does NOT cover:\n{}",
            NOT_COVERED
                .iter()
                .map(|item| format!("  - {item}\n"))
                .collect::<String>()
        )));
    }
}
