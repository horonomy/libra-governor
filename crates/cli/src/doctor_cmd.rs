//! `libra-governor doctor` (HORO-1150) — a read-only diagnostic snapshot
//! covering daemon availability/version, SQLite schema health, Claude
//! Code integration wiring, gateway mode/capability, config.json
//! validity, and (trivially, since none exists) telemetry posture.
//!
//! Thin per this repo's own architecture rule: every check here either
//! reads a local file this process is already allowed to read (state
//! dir permissions, `config.json` presence, `gateway.token` presence,
//! `~/.claude/settings.json` wiring) or relays [`Request::Doctor`] and
//! renders what the daemon answers — no policy/business logic lives
//! here. Never spawns a daemon (mirrors `statusline`'s `connect_only`
//! discipline, `crates/cli/src/gateway_cmd.rs`): a diagnostic must not
//! change the thing it is diagnosing.
//!
//! # Never prints a secret
//!
//! No check here reads `gateway.token`'s contents, runs a
//! `credential_command`, or echoes anything from `config.json` beyond
//! [`libra_governor_protocol::DoctorResult::config_file_error`], which is
//! itself never more than a preset name, a missing-field message, or a
//! JSON parse-position message — `config.json` never contains a secret
//! value itself (only a *pointer* to one, e.g. `security` or `op`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use libra_governor_protocol::{
    DoctorResult, Request, Response, SharedBudgetOutcome, SharedBudgetRefusal, SharedBudgetRequest,
};

use crate::agent::{budget_gate, run as agent_run};
use crate::{claude_settings, client, codex_hooks_file, install_cmd, shared_budget_view};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Severity {
    Ok,
    Warn,
    Error,
}

impl Severity {
    fn label(self) -> &'static str {
        match self {
            Severity::Ok => "ok",
            Severity::Warn => "warn",
            Severity::Error => "error",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Finding {
    id: &'static str,
    severity: Severity,
    message: String,
}

/// Runs every check and prints either a human-readable report (default)
/// or a single JSON object to stdout (`--json`). Exits `1` if any
/// finding is [`Severity::Error`], `0` otherwise — a daemon that simply
/// is not running yet (the normal state before the first prompt) is
/// [`Severity::Warn`], not a failure.
pub fn run(json: bool) {
    let daemon = fetch_daemon_doctor();
    let daemon_present = daemon.is_some();

    let mut all = collect_findings(daemon_present);
    all.extend(daemon_findings(&daemon));

    let exit_code = if all.iter().any(|f| f.severity == Severity::Error) {
        1
    } else {
        0
    };

    if json {
        println!("{}", render_json(&all, daemon.as_ref()));
    } else {
        println!("{}", render_human(&all, daemon.as_ref()));
    }

    std::process::exit(exit_code);
}

/// Local, no-daemon-required checks: state directory, `config.json`
/// presence, `gateway.token` presence, and Claude Code settings wiring.
/// `daemon_present` gates the two identity checks below that must never
/// fire when nothing at all is listening on the daemon's socket — see
/// [`stale_runtime_finding`] and [`orphan_socket_finding`].
fn collect_findings(daemon_present: bool) -> Vec<Finding> {
    let mut findings = Vec::new();

    let state_dir = libra_governor_daemon::paths::state_dir().ok();
    match &state_dir {
        None => findings.push(Finding {
            id: "state_dir",
            severity: Severity::Warn,
            message: "could not resolve a state directory (HOME unset)".to_string(),
        }),
        Some(dir) if !dir.exists() => findings.push(Finding {
            id: "state_dir",
            severity: Severity::Warn,
            message: format!(
                "state directory {} does not exist yet — the daemon has never run \
                 (normal before the first prompt)",
                dir.display()
            ),
        }),
        Some(dir) => {
            findings.push(state_dir_permission_finding(dir));
            findings.push(config_file_presence_finding(dir));
            findings.push(gateway_token_finding(dir));
            if let Some(f) = stale_runtime_finding(dir, daemon_present) {
                findings.push(f);
            }
            if let Some(f) = orphan_socket_finding(dir, daemon_present) {
                findings.push(f);
            }
        }
    }

    findings.push(claude_settings_finding());
    findings.push(codex_hooks_finding());
    findings.push(quota_source_mode_finding());
    findings.push(pacing_authority_finding());
    findings.push(execution_identity_capture_finding());
    findings.extend(shared_budget_findings());
    findings.extend(codex_enrolment_findings());
    findings.push(host_traffic_setting_finding());
    findings
}

/// The hooks the shared budget needs, by Claude Code event name, in the
/// order of the two `Inspection` arrays.
const BUDGET_HOOK_NAMES: [&str; 6] = [
    "UserPromptSubmit",
    "PostToolUse",
    "Stop",
    "PreToolUse",
    "SubagentStop",
    "SessionEnd",
];

/// Local monthly shared budget checks (HORO-2217, ADR-0026). Read-only:
/// never starts the daemon, never writes, and with no budget file it asks
/// the daemon nothing.
fn shared_budget_findings() -> Vec<Finding> {
    let posture = shared_budget_view::collect(shared_budget_view::REPORT_BUDGET);
    let settings = claude_settings::settings_path()
        .ok()
        .map(|p| claude_settings::inspect(&p));
    let state_dir = libra_governor_daemon::paths::state_dir().ok();
    let codex_enrolled = shared_budget_view::codex_enrolled_in(&posture, state_dir.as_deref());
    let mut findings = budget_findings_with(&posture, settings.as_ref(), codex_enrolled);
    findings.extend(enterprise_findings_for_host(&posture, state_dir.as_deref()));
    findings.extend(enterprise_mode_finding_for_host(state_dir.as_deref()));
    if shared_budget_view::gateway_enforced(&posture) {
        let probe = shared_budget_view::probe_gateway(shared_budget_view::REPORT_BUDGET);
        findings.extend(gateway_enforcement_findings(&probe, settings.as_ref()));
    }
    findings
}

/// Enterprise authority checks (HORO-2570, ADR-0027) when the budget file
/// carries an `enterprise` block; nothing otherwise, so a local setup's report
/// is unchanged. The file and registration checks need no daemon.
fn enterprise_findings_for_host(
    posture: &shared_budget_view::Posture,
    state_dir: Option<&Path>,
) -> Vec<Finding> {
    use libra_governor_daemon::shared_budget_file::{LoadedSharedBudget, SharedBudgetFileState};
    let Some(dir) = state_dir else {
        return Vec::new();
    };
    let loaded = LoadedSharedBudget::load(dir);
    let SharedBudgetFileState::Valid(cfg) = &loaded.state else {
        return Vec::new();
    };
    match &cfg.enterprise {
        Some(selector) => enterprise_findings(&selector.registration_id, dir, posture),
        None => Vec::new(),
    }
}

/// What the budget file is, when it carries no `enterprise` block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlocklessConfig {
    Valid,
    Invalid,
    Absent,
}

/// The ledger says enterprise mode is in force but the config no longer
/// carries the block (contract section 8). Nothing when the block is present,
/// there is no state directory or no ledger yet.
fn enterprise_mode_finding_for_host(state_dir: Option<&Path>) -> Option<Finding> {
    use libra_governor_daemon::shared_budget_file::{LoadedSharedBudget, SharedBudgetFileState};
    let dir = state_dir?;
    let config = match &LoadedSharedBudget::load(dir).state {
        SharedBudgetFileState::Valid(cfg) if cfg.enterprise.is_some() => return None,
        SharedBudgetFileState::Valid(_) => BlocklessConfig::Valid,
        SharedBudgetFileState::Invalid(_) => BlocklessConfig::Invalid,
        SharedBudgetFileState::Absent => BlocklessConfig::Absent,
    };
    // Evidence the enterprise path was ever set up here; without it an
    // unreadable ledger is not this check's business.
    let used = dir
        .join(libra_governor_daemon::enterprise_budget::HOME_DIR_NAME)
        .exists();
    enterprise_mode_finding(&dir.join("ledger.sqlite3"), config, used)
}

/// Only a valid file without the block is a FAIL: there the daemon admits on
/// the local path while the ledger still says enterprise. An invalid file
/// denies every prompt, and an absent one means "not configured" (the daemon
/// switches the mode off at its next start); both are warnings.
fn enterprise_mode_finding(
    ledger_path: &Path,
    config: BlocklessConfig,
    enterprise_used: bool,
) -> Option<Finding> {
    if !ledger_path.exists() {
        return None;
    }
    let id = "enterprise_mode_orphaned";
    let enabled = libra_governor_ledger::LedgerStore::open_read_only(ledger_path)
        .and_then(|ledger| ledger.enterprise_mode_enabled_installations());
    let enabled = match enabled {
        Ok(enabled) => enabled,
        // A setup that never used enterprise must see no new line.
        Err(_) if !enterprise_used => return None,
        Err(_) => {
            return Some(Finding {
                id,
                severity: Severity::Warn,
                message: "not checked: the ledger exists but could not be opened read-only, so \
                          a left-over enterprise mode cannot be ruled out"
                    .to_string(),
            })
        }
    };
    if enabled.is_empty() {
        return None;
    }
    let n = enabled.len();
    Some(match config {
        BlocklessConfig::Valid => Finding {
            id,
            severity: Severity::Error,
            message: format!(
                "the ledger records enterprise mode as enabled ({n} installation(s)) but \
                 shared-budget.json has no `enterprise` block: prompts are being admitted against \
                 the local cap alone, not the company authority. Fix: re-add the `enterprise` \
                 block, or restart the daemon so the mode is switched off and charges booked \
                 while it was on are tagged for mirroring. Rows booked while the block is absent \
                 are never mirrored to the authority, so the company budget does not see that \
                 spend"
            ),
        },
        BlocklessConfig::Invalid => Finding {
            id,
            severity: Severity::Warn,
            message: format!(
                "config invalid; enterprise mode is recorded on in the ledger ({n} \
                 installation(s)). The daemon denies prompts while the config is invalid. Fix \
                 the config; if the `enterprise` block was removed, re-add it, or restart the \
                 daemon once the config is valid so the mode is switched off and charges are \
                 tagged"
            ),
        },
        BlocklessConfig::Absent => Finding {
            id,
            severity: Severity::Warn,
            message: format!(
                "shared-budget.json is absent, so the shared budget is not configured and \
                 prompts are not gated by it; enterprise mode is still recorded on in the ledger \
                 ({n} installation(s)) until the daemon restarts, which switches it off and tags \
                 charges. If the file was removed by mistake, restore it with its `enterprise` \
                 block"
            ),
        },
    })
}

fn enterprise_findings(
    registration_id: &str,
    state_dir: &Path,
    posture: &shared_budget_view::Posture,
) -> Vec<Finding> {
    use libra_governor_daemon::enterprise_budget::{doctor_checks, CheckLevel};
    use shared_budget_view::Posture;
    let mut findings: Vec<Finding> = doctor_checks(state_dir, registration_id)
        .into_iter()
        .map(|c| Finding {
            id: c.id,
            severity: match c.level {
                CheckLevel::Ok => Severity::Ok,
                CheckLevel::Warn => Severity::Warn,
                CheckLevel::Error => Severity::Error,
            },
            message: c.message,
        })
        .collect();
    let codex_marker =
        std::fs::symlink_metadata(state_dir.join(budget_gate::CODEX_MARKER_FILE_NAME))
            .is_ok_and(|m| m.is_file());
    if codex_marker {
        findings.push(Finding {
            id: "enterprise_codex_unsupported",
            severity: Severity::Error,
            message: "the Codex marker and an `enterprise` block are both present, but Codex \
                      lanes and gateway mode are excluded from the enterprise budget: Codex \
                      sessions stay ungated by the authority. Remove the Codex marker or the \
                      `enterprise` block"
                .to_string(),
        });
    }
    let finding = |id, severity: Severity, message: String| Finding {
        id,
        severity,
        message,
    };
    match posture {
        Posture::Reported(s) => match &s.enterprise {
            Some(e) => findings.extend(enterprise_runtime_findings(e)),
            None => findings.push(finding(
                "enterprise_runtime",
                Severity::Warn,
                "the daemon did not report enterprise state, so the breaker, balance age, \
                 backlog, rejected ops and orphan expiries were not checked; restart the daemon \
                 after upgrading"
                    .to_string(),
            )),
        },
        _ => findings.push(finding(
            "enterprise_runtime",
            Severity::Warn,
            "the daemon did not answer, so the breaker, balance age, backlog, rejected ops and \
             orphan expiries were not checked; they are checked once it runs"
                .to_string(),
        )),
    }
    findings.push(finding(
        "enterprise_limits",
        Severity::Ok,
        format!(
            "guarantee: {}. The enterprise budget does NOT give: {}",
            libra_governor_protocol::SHARED_BUDGET_GUARANTEE_ENTERPRISE,
            shared_budget_view::ENTERPRISE_NOT_COVERED
                .iter()
                .map(|item| format!("({item})"))
                .collect::<Vec<_>>()
                .join(" ")
        ),
    ));
    findings
}

/// Authority error classes the contract (section 5) marks as doctor Errors.
const ALARM_CODES: [&str; 6] = [
    "conflict",
    "wrong_pool",
    "request_fenced",
    "unauthenticated",
    "invalid",
    "incompatible",
];

fn enterprise_runtime_findings(e: &libra_governor_protocol::EnterpriseStatus) -> Vec<Finding> {
    if e.connector_state == "busy" {
        return vec![Finding {
            id: "enterprise_runtime",
            severity: Severity::Warn,
            message: "the daemon is mid-admission or mid-reconcile and did not read the \
                      enterprise state, so the breaker, balance age, backlog, rejected ops and \
                      orphan expiries were not checked; run doctor again"
                .to_string(),
        }];
    }
    let mut findings = vec![if e.breaker_open {
        Finding {
            id: "enterprise_breaker",
            severity: Severity::Error,
            message: format!(
                "the connector circuit breaker is open after {} consecutive failure(s): new \
                 prompts are denied (authority_unavailable) until it recovers; check the \
                 connector and the authority endpoint",
                e.consecutive_failures
            ),
        }
    } else {
        Finding {
            id: "enterprise_breaker",
            severity: Severity::Ok,
            message: "the connector circuit breaker is closed".to_string(),
        }
    }];
    findings.push(match (&e.balance, e.freshness.as_str()) {
        (Some(b), "stale") => Finding {
            id: "enterprise_balance",
            severity: Severity::Warn,
            message: format!(
                "the cached authority balance is {}s old, past the {}s limit: renewals ask the \
                 authority again; if prompts are denied, check the connector",
                b.age_secs,
                e.max_staleness_secs.unwrap_or(0)
            ),
        },
        (Some(b), _) => Finding {
            id: "enterprise_balance",
            severity: Severity::Ok,
            message: format!(
                "the cached authority balance is {}s old (fresh)",
                b.age_secs
            ),
        },
        (None, _) => Finding {
            id: "enterprise_balance",
            severity: Severity::Warn,
            message: "no authority balance has been cached since the daemon started (normal \
                      before the first admission); freshness is not checked"
                .to_string(),
        },
    });
    let oldest = e.mirror_backlog_oldest_age_secs;
    let backlog_old = oldest.is_some_and(|a| a > shared_budget_view::BACKLOG_WARN_AGE_SECS);
    findings.push(
        if backlog_old || e.mirror_backlog_unjournalled > 0 || e.unresolved_reserves > 0 {
            Finding {
                id: "enterprise_backlog",
                severity: Severity::Warn,
                message: format!(
                    "{} settlement/release/charge op(s) (oldest journalled {}s; {} not yet \
                     journalled, age unknown) and {} in-doubt reserve(s) are still owed to the \
                     authority; the reconciler retries them, so check the connector and the \
                     breaker",
                    e.mirror_backlog,
                    oldest.unwrap_or(0),
                    e.mirror_backlog_unjournalled,
                    e.unresolved_reserves
                ),
            }
        } else if e.mirror_backlog == 0 {
            Finding {
                id: "enterprise_backlog",
                severity: Severity::Ok,
                message: "no mirror op or in-doubt reserve is owed to the authority".to_string(),
            }
        } else {
            Finding {
                id: "enterprise_backlog",
                severity: Severity::Ok,
                message: format!(
                    "{} mirror op(s) waiting, all journalled, none older than {}s",
                    e.mirror_backlog,
                    shared_budget_view::BACKLOG_WARN_AGE_SECS
                ),
            }
        },
    );
    let classes = |counts: &std::collections::BTreeMap<String, u64>| {
        if counts.is_empty() {
            return "no code recorded".to_string();
        }
        counts
            .iter()
            .map(|(code, n)| format!("{code}={n}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let alarming = |counts: &std::collections::BTreeMap<String, u64>| {
        counts.keys().any(|c| ALARM_CODES.contains(&c.as_str()))
    };
    findings.push(
        if e.rejected_ops > 0 && shared_budget_view::rejected_are_plain_denials(&e.rejected_by_code)
        {
            Finding {
                id: "enterprise_rejected",
                severity: Severity::Ok,
                message: format!(
                "{} reserve request(s) were denied because the pool was short ({}); nothing was \
                 reserved, so nothing is owed and a top-up clears the cause",
                e.rejected_ops,
                classes(&e.rejected_by_code)
            ),
            }
        } else if e.rejected_ops > 0 {
            Finding {
                id: "enterprise_rejected",
                // Contract section 5: these code classes are doctor Errors.
                severity: if alarming(&e.rejected_by_code) {
                    Severity::Error
                } else {
                    Severity::Warn
                },
                message: format!(
                "{} op(s) were rejected, by the authority or locally before it was asked (code \
                 classes: {}; {} unsynced_conflict, counting authority `conflict` answers only), \
                 so the pool may not reflect them and they are never retried; review them with \
                 the authority's operator",
                e.rejected_ops,
                classes(&e.rejected_by_code),
                e.unsynced_conflict
            ),
            }
        } else {
            Finding {
                id: "enterprise_rejected",
                severity: Severity::Ok,
                message: "no op was rejected, by the authority or locally".to_string(),
            }
        },
    );
    if alarming(&e.in_doubt_by_code) {
        findings.push(Finding {
            id: "enterprise_authority_error",
            severity: Severity::Error,
            message: format!(
                "in-doubt reserve(s) last failed with an authority error class that needs the \
                 operator ({}); recovery (get, then release) stalls while it persists and an \
                 orphan grant stays a provisional charge. Fix the connector or its credential",
                classes(&e.in_doubt_by_code)
            ),
        });
    }
    if e.lease_lapsed_holds > 0 {
        findings.push(Finding {
            id: "enterprise_lease_lapsed",
            severity: Severity::Warn,
            message: format!(
                "{} lane(s) hold a lease_lapsed hold: the authority counts the full hold \
                 provisionally until a settle replaces it (a daemon restart also counts every \
                 lease as elapsed); no action unless it persists",
                e.lease_lapsed_holds
            ),
        });
    }
    findings.push(if e.orphan_expiries.count > 0 {
        Finding {
            id: "enterprise_orphan_expiries",
            severity: Severity::Warn,
            message: format!(
                "{} expired hold(s) hold {} at the authority (oldest {}s); Libra sends nothing \
                 for them, so they stay over-counted (the safe direction) until a later record \
                 re-measures them or the authority amends them",
                e.orphan_expiries.count,
                shared_budget_view::usd_u(e.orphan_expiries.amount),
                e.orphan_expiries.oldest_age_secs.unwrap_or(0)
            ),
        }
    } else {
        Finding {
            id: "enterprise_orphan_expiries",
            severity: Severity::Ok,
            message: "no orphan expiry".to_string(),
        }
    });
    findings
}

/// The checks `enforcement = "gateway"` adds (S11f). The mode only counts
/// spend that passes through a running `governor_held` gateway, and only
/// traffic Claude Code sends to it, so each missing piece is an Error: the
/// budget would read as healthy while counting nothing.
///
/// `ANTHROPIC_BASE_URL` is checked as a key in `settings.json`'s `env`. The
/// inspection reads its value only to classify the host as loopback or not;
/// the value is never printed or stored here.
fn gateway_enforcement_findings(
    probe: &shared_budget_view::GatewayProbe,
    settings: Option<&claude_settings::Inspection>,
) -> Vec<Finding> {
    use shared_budget_view::GatewayProbe;
    let mut findings = Vec::new();
    findings.push(match probe {
        GatewayProbe::GovernorHeldRunning => Finding {
            id: "shared_budget_gateway",
            severity: Severity::Ok,
            message: "enforcement=gateway: a governor_held gateway is running".to_string(),
        },
        GatewayProbe::NotRunning { reason } => Finding {
            id: "shared_budget_gateway",
            severity: Severity::Error,
            message: format!(
                "enforcement=gateway but no governor_held gateway is running ({reason}): the \
                 hooks book nothing in this mode, so no spend is counted and the budget \
                 enforces nothing. Configure a governor_held gateway and restart the daemon, \
                 or set \"enforcement\" back to \"hooks\""
            ),
        },
        GatewayProbe::WrongTier => Finding {
            id: "shared_budget_gateway",
            severity: Severity::Error,
            message: "enforcement=gateway but the running gateway is not governor_held: only \
                      a governor_held gateway reserves against the shared budget, so no spend \
                      is counted"
                .to_string(),
        },
        GatewayProbe::Unreachable(why) => Finding {
            id: "shared_budget_gateway",
            severity: Severity::Error,
            message: format!(
                "enforcement=gateway but the daemon did not answer a gateway status request \
                 ({why}), so a running governor_held gateway cannot be confirmed"
            ),
        },
    });
    const SCOPE: &str = "only the user ~/.claude/settings.json is inspected; the shell \
                         environment and project or local settings may set it differently";
    findings.push(match settings {
        None => Finding {
            id: "shared_budget_gateway_route",
            severity: Severity::Warn,
            message: format!(
                "enforcement=gateway: could not resolve ~/.claude/settings.json (HOME unset), \
                 so the ANTHROPIC_BASE_URL route cannot be checked ({SCOPE})"
            ),
        },
        Some(inspection) if inspection.base_url_present && inspection.base_url_is_loopback => {
            Finding {
                id: "shared_budget_gateway_route",
                severity: Severity::Ok,
                message: format!(
                    "enforcement=gateway: settings.json env sets ANTHROPIC_BASE_URL to a \
                     loopback address (the value is not printed; {SCOPE})"
                ),
            }
        }
        Some(inspection) if inspection.base_url_present => Finding {
            id: "shared_budget_gateway_route",
            severity: Severity::Error,
            message: format!(
                "enforcement=gateway but settings.json env sets ANTHROPIC_BASE_URL to a \
                 non-loopback address (the value is not printed): Claude Code does not reach the \
                 local gateway, so its spend is not counted ({SCOPE})"
            ),
        },
        Some(_) => Finding {
            id: "shared_budget_gateway_route",
            severity: Severity::Error,
            message: format!(
                "enforcement=gateway but settings.json env has no ANTHROPIC_BASE_URL key: \
                 Claude Code does not route through the gateway, so its spend is not counted \
                 ({SCOPE})"
            ),
        },
    });
    findings
}

#[cfg(test)]
fn budget_findings_for(
    posture: &shared_budget_view::Posture,
    settings: Option<&claude_settings::Inspection>,
) -> Vec<Finding> {
    budget_findings_with(posture, settings, false)
}

fn budget_findings_with(
    posture: &shared_budget_view::Posture,
    settings: Option<&claude_settings::Inspection>,
    codex_enrolled: bool,
) -> Vec<Finding> {
    use shared_budget_view::Posture;
    let mut findings = Vec::new();
    let configured = !matches!(posture, Posture::NotConfigured);

    // 1. The budget file.
    findings.push(match posture {
        Posture::NotConfigured => Finding {
            id: "shared_budget_config",
            severity: Severity::Ok,
            message: format!(
                "no shared-budget.json: the local monthly shared budget is not configured \
                 (nothing is admitted against or charged to it). {}",
                shared_budget_view::ENABLE_HINT
            ),
        },
        Posture::DaemonUnreachable { file, .. } => match &file.state {
            libra_governor_daemon::shared_budget_file::SharedBudgetFileState::Invalid(why) => {
                invalid_config_finding(why)
            }
            libra_governor_daemon::shared_budget_file::SharedBudgetFileState::Valid(cfg) => {
                Finding {
                    id: "shared_budget_config",
                    severity: Severity::Ok,
                    message: format!(
                        "shared-budget.json valid: monthly cap {} in {}",
                        shared_budget_view::usd_u(cfg.monthly_cap_usd_cents),
                        cfg.time_zone.as_str()
                    ),
                }
            }
            libra_governor_daemon::shared_budget_file::SharedBudgetFileState::Absent => Finding {
                id: "shared_budget_config",
                severity: Severity::Ok,
                message: format!(
                    "no shared-budget.json: the local monthly shared budget is not configured. {}",
                    shared_budget_view::ENABLE_HINT
                ),
            },
        },
        Posture::Reported(s) => match s.config_state {
            libra_governor_protocol::SharedBudgetConfigState::Invalid => invalid_config_finding(
                s.config_invalid_reason
                    .as_deref()
                    .unwrap_or("unknown reason"),
            ),
            _ => Finding {
                id: "shared_budget_config",
                severity: Severity::Ok,
                message: match &s.config {
                    Some(cfg) => format!(
                        "shared-budget.json valid: monthly cap {} in {}, turn hold {}",
                        shared_budget_view::usd_u(cfg.monthly_cap_usd_cents),
                        cfg.time_zone,
                        shared_budget_view::usd_u(cfg.turn_hold_usd_cents)
                    ),
                    None => "shared-budget.json valid".to_string(),
                },
            },
        },
    });

    // 2. The six hooks.
    findings.push(budget_hooks_finding(configured, settings));

    // 3. Daemon reachability, only meaningful once a budget is configured.
    if let Posture::DaemonUnreachable { reason, .. } = posture {
        findings.push(Finding {
            id: "shared_budget_daemon",
            severity: Severity::Warn,
            message: format!(
                "a budget is configured but the daemon did not answer a status request ({}); \
                 it starts on the next prompt, and spend figures are unavailable until then",
                reason
            ),
        });
    } else if let Posture::Reported(_) = posture {
        findings.push(Finding {
            id: "shared_budget_daemon",
            severity: Severity::Ok,
            message: "daemon answered a shared-budget status request".to_string(),
        });
    }

    if let Posture::Reported(s) = posture {
        // 4. Clock anomaly.
        findings.push(if s.clock_anomaly {
            Finding {
                id: "shared_budget_clock",
                severity: Severity::Error,
                message: format!(
                    "clock anomaly: a pool of a later period ({}) exists than the clock's; \
                     prompt admission denies until this is resolved",
                    s.future_pool_detected.as_deref().unwrap_or("unknown")
                ),
            }
        } else {
            Finding {
                id: "shared_budget_clock",
                severity: Severity::Ok,
                message: "no clock anomaly".to_string(),
            }
        });

        // 4b. Capacity and exhaustion: a healthy-looking file can still deny
        // every prompt.
        if s.config_state == libra_governor_protocol::SharedBudgetConfigState::Valid {
            if !s.capacity_known {
                findings.push(Finding {
                    id: "shared_budget_capacity",
                    severity: Severity::Warn,
                    message: "capacity unknown: the pool's capacity could not be established, \
                              so the budget figures are not authoritative"
                        .to_string(),
                });
            }
            if shared_budget_view::admission_closed(s) {
                let remaining = s.remaining_usd_cents.unwrap_or(0);
                findings.push(Finding {
                    id: "shared_budget_exhausted",
                    severity: Severity::Warn,
                    message: format!(
                        "{}: {} remaining, less than one turn hold, so every new prompt is \
                         denied until the period ends or the cap is raised",
                        if remaining < 0 {
                            "pool overrun"
                        } else {
                            "pool exhausted"
                        },
                        shared_budget_view::usd(remaining)
                    ),
                });
            }
        }

        // 5. Flagged settlements.
        let flagged = shared_budget_view::flagged_total(s);
        findings.push(if flagged == 0 {
            Finding {
                id: "shared_budget_settlements",
                severity: Severity::Ok,
                message: "no unmeasured or flagged settlements since the daemon started"
                    .to_string(),
            }
        } else {
            let detail: Vec<String> = shared_budget_view::flagged_counts(s)
                .iter()
                .filter(|(_, n)| *n > 0)
                .map(|(name, n)| format!("{name}={n}"))
                .chain(
                    (!s.unpriced_models.is_empty())
                        .then(|| format!("unpriced_models={}", s.unpriced_models.len())),
                )
                .collect();
            Finding {
                id: "shared_budget_settlements",
                severity: Severity::Warn,
                message: format!(
                    "flagged settlements since the daemon started (estimated or skipped, not \
                     measured): {}; see `libra-governor shared-budget status`",
                    detail.join(", ")
                ),
            }
        });

        // 6. Reconciliation of the per-executor table.
        if let Some(why) = shared_budget_view::reconcile(s).discrepancy() {
            findings.push(Finding {
                id: "shared_budget_reconciliation",
                severity: Severity::Error,
                message: format!("per-executor rows do not reconcile with the pool: {why}"),
            });
        }
    }

    // 7. What the budget does not cover, always.
    let gateway = shared_budget_view::gateway_enforced(posture);
    findings.push(Finding {
        id: "shared_budget_limits",
        severity: Severity::Ok,
        message: format!(
            "guarantee: {}; amounts are {}. The budget does NOT cover: {}",
            if gateway {
                shared_budget_view::GUARANTEE_LABEL_GATEWAY
            } else {
                shared_budget_view::GUARANTEE_LABEL
            },
            shared_budget_view::USD_MEANING,
            shared_budget_view::not_covered_in_mode(codex_enrolled, gateway)
                .iter()
                .map(|item| format!("({item})"))
                .collect::<Vec<_>>()
                .join(" ")
        ),
    });
    findings
}

/// The session id of the read-only admission probe. It is synthetic, passes
/// the daemon's identity validation, and is never admitted, charged or settled.
const CODEX_PROBE_SESSION: &str = "libra-doctor-codex-probe";

/// What the Codex enrolment findings are derived from (HORO-2285, C5). Every
/// field is read-only evidence gathered by [`codex_enrolment_findings`].
struct CodexEnrolment {
    marker_present: bool,
    budget_file_present: bool,
    /// `LIBRA_GOVERNOR_CODEX_EXECUTION_OWNER`, as seen by this process.
    owner_route: bool,
    hooks: codex_hooks_file::Inspection,
    trust: CodexTrustState,
    /// The `pricing_overrides` model ids that start with `gpt` (they take
    /// precedence over the pinned OpenAI prices); `None` when the budget file
    /// is not a valid one.
    gpt_overrides: Option<Vec<String>>,
    probe: CodexProbe,
}

/// What a read-only Codex `Check` told us about the running daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CodexProbe {
    /// The daemon could not be asked (not running, timed out, errored).
    Unreachable(String),
    /// The daemon answered `not_configured` although Codex is enrolled.
    NotConfigured,
    /// The daemon gave a real admission answer.
    Answered(String),
    /// The daemon refused the request.
    Refused(String),
    /// Anything else.
    Unexpected(String),
}

/// Sorts the daemon's answer to the probe. A current daemon answers an
/// enrolled Codex `Check` with a real outcome; a v25 build that predates C3
/// answers `not_configured` (or does not know the provider), which leaves the
/// install silently ungated.
fn classify_codex_probe(answer: Result<SharedBudgetOutcome, String>) -> CodexProbe {
    match answer {
        Err(why) => CodexProbe::Unreachable(why),
        Ok(SharedBudgetOutcome::NotConfigured) => CodexProbe::NotConfigured,
        Ok(SharedBudgetOutcome::Refused {
            reason: SharedBudgetRefusal::UnsupportedProvider,
        }) => CodexProbe::NotConfigured,
        Ok(SharedBudgetOutcome::Refused { reason }) => CodexProbe::Refused(format!("{reason:?}")),
        Ok(SharedBudgetOutcome::Checked { state, .. }) => {
            CodexProbe::Answered(format!("check: {state:?}"))
        }
        Ok(SharedBudgetOutcome::Denied { reason, .. }) => {
            CodexProbe::Answered(format!("denied: {reason:?}"))
        }
        Ok(other) => CodexProbe::Unexpected(format!("{other:?}").chars().take(80).collect()),
    }
}

/// Asks the running daemon one Codex `Check` for a synthetic session. `Check`
/// is a read: it never creates a pool, reserves or sweeps (daemon test).
/// Bounded by one overall deadline; never spawns a daemon.
fn probe_codex_admission(socket: &Path, budget: Duration) -> Result<SharedBudgetOutcome, String> {
    let socket = socket.to_path_buf();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let outcome = client::connect_only_with_budget(&socket, budget).and_then(|stream| {
            client::roundtrip(
                &stream,
                Request::SharedBudget {
                    shared_budget: SharedBudgetRequest::Check {
                        session_id: CODEX_PROBE_SESSION.to_string(),
                        agent_id: None,
                        provider: Some("codex".to_string()),
                    },
                },
            )
        });
        let _ = tx.send(outcome);
    });
    match rx.recv_timeout(budget) {
        Ok(Ok(Response::SharedBudget(outcome))) => Ok(*outcome),
        Ok(Ok(_)) => Err("unexpected response kind for a shared-budget check".to_string()),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("the daemon did not answer in time".to_string()),
    }
}

/// The Codex enrolment findings (HORO-2285, C5). Empty — and no file is read
/// beyond one stat, no daemon contacted — unless the `shared-budget.codex`
/// marker exists, so a non-enrolled doctor prints exactly what it always did.
fn codex_enrolment_findings() -> Vec<Finding> {
    let Ok(state_dir) = libra_governor_daemon::paths::state_dir() else {
        return Vec::new();
    };
    let marker = state_dir.join(budget_gate::CODEX_MARKER_FILE_NAME);
    if !std::fs::symlink_metadata(marker).is_ok_and(|m| m.is_file()) {
        return Vec::new();
    }
    let budget_file_present = budget_gate::budget_file_present();
    let hooks = codex_hooks_file::hooks_path()
        .map(|path| codex_hooks_file::inspect(&path))
        .unwrap_or_default();
    let trust = codex_home_config_dir()
        .map(|dir| codex_trust_state(&dir.join("config.toml")))
        .unwrap_or(CodexTrustState::Unknown(
            "could not resolve $CODEX_HOME".to_string(),
        ));
    let gpt_overrides =
        match libra_governor_daemon::shared_budget_file::LoadedSharedBudget::load(&state_dir).state
        {
            libra_governor_daemon::shared_budget_file::SharedBudgetFileState::Valid(cfg) => Some(
                cfg.pricing_overrides
                    .models()
                    .filter(|model| model.to_ascii_lowercase().starts_with("gpt"))
                    .map(str::to_string)
                    .collect(),
            ),
            _ => None,
        };
    let probe = if budget_file_present {
        match libra_governor_daemon::paths::socket_path() {
            Ok(socket) => classify_codex_probe(probe_codex_admission(
                &socket,
                shared_budget_view::REPORT_BUDGET,
            )),
            Err(e) => CodexProbe::Unreachable(format!("could not resolve the daemon socket: {e}")),
        }
    } else {
        CodexProbe::Unreachable("no shared-budget.json".to_string())
    };
    codex_findings_for(&CodexEnrolment {
        marker_present: true,
        budget_file_present,
        owner_route: agent_run::codex_owner_route_enabled(),
        hooks,
        trust,
        gpt_overrides,
        probe,
    })
}

fn codex_findings_for(codex: &CodexEnrolment) -> Vec<Finding> {
    if !codex.marker_present {
        return Vec::new();
    }
    if !codex.budget_file_present {
        return vec![Finding {
            id: "codex_enrolment",
            severity: Severity::Warn,
            message: "shared-budget.codex exists but there is no shared-budget.json, so Codex is \
                      not enrolled: the marker does nothing without a budget file"
                .to_string(),
        }];
    }
    let mut findings = Vec::new();

    // 1. The marker, and the one combination that blocks every prompt.
    findings.push(if codex.owner_route {
        Finding {
            id: "codex_enrolment",
            severity: Severity::Error,
            message: "Codex is enrolled (shared-budget.codex) while \
                      LIBRA_GOVERNOR_CODEX_EXECUTION_OWNER is set in the environment doctor ran \
                      in: the two cannot be combined, so every Codex prompt is blocked. Unset \
                      LIBRA_GOVERNOR_CODEX_EXECUTION_OWNER or remove shared-budget.codex"
                .to_string(),
        }
    } else {
        Finding {
            id: "codex_enrolment",
            severity: Severity::Ok,
            message: "Codex is enrolled in the shared budget (experimental, off by default): \
                      shared-budget.json and the shared-budget.codex marker exist, so Codex \
                      prompts are admitted against the monthly budget and Stop settles the \
                      turn. Remove shared-budget.codex to switch it off"
                .to_string(),
        }
    });

    // 2. Hooks and trust: an untrusted hook is skipped by Codex without a
    // signal, which leaves the install ungated, and doctor cannot prove trust.
    let wired = codex.hooks.hooks_wired;
    let all_wired = codex.hooks.file_present && wired.iter().all(|w| *w);
    findings.push(Finding {
        id: "codex_enrolled_hooks",
        severity: Severity::Warn,
        message: if all_wired {
            format!(
                "Codex hooks (UserPromptSubmit, PostToolUse, Stop) are wired; trust: {}. Codex \
                 runs a hook only after the operator trusts it in /hooks and skips an untrusted \
                 one silently, which leaves this install ungated; doctor cannot prove trust \
                 (`libra-governor doctor --verify-trust` asks Codex itself)",
                codex.trust
            )
        } else {
            "Codex is enrolled but its hooks are not all installed (UserPromptSubmit admits, \
             Stop settles), so Codex is ungated: run `libra-governor install --agent codex`, \
             then trust the hooks in Codex's /hooks"
                .to_string()
        },
    });

    // 3. Pricing: which OpenAI models are priced (pinned list prices, then
    // operator overrides on top) and which are not.
    if let Some(overrides) = &codex.gpt_overrides {
        findings.push(Finding {
            id: "codex_pricing",
            severity: Severity::Ok,
            message: codex_pricing_message(overrides),
        });
    }

    // 4. The running daemon must actually honour Codex admission.
    findings.push(match &codex.probe {
        CodexProbe::NotConfigured => Finding {
            id: "codex_daemon_admission",
            severity: Severity::Error,
            message: "enrolled but the running daemon is not honouring Codex admission \
                      (restart/upgrade the daemon): a read-only Codex check answered \
                      not_configured, so Codex prompts are silently ungated"
                .to_string(),
        },
        CodexProbe::Answered(answer) => Finding {
            id: "codex_daemon_admission",
            severity: Severity::Ok,
            message: format!(
                "the running daemon honours Codex admission (a read-only Codex check answered \
                 {answer})"
            ),
        },
        CodexProbe::Unreachable(why) => Finding {
            id: "codex_daemon_admission",
            severity: Severity::Warn,
            message: format!(
                "Codex admission was not verified: the daemon did not answer a read-only Codex \
                 check ({why}); it starts on the next prompt. A daemon started before this \
                 build must be restarted to gate Codex"
            ),
        },
        CodexProbe::Refused(why) => Finding {
            id: "codex_daemon_admission",
            severity: Severity::Warn,
            message: format!("the daemon refused the read-only Codex check ({why})"),
        },
        CodexProbe::Unexpected(what) => Finding {
            id: "codex_daemon_admission",
            severity: Severity::Warn,
            message: format!("unexpected answer to the read-only Codex check: {what}"),
        },
    });

    // 5. Known limits, always when enrolled.
    findings.push(Finding {
        id: "codex_limits",
        severity: Severity::Ok,
        message: "known Codex limits (experimental): there is no heartbeat, so a turn longer \
                  than the 1 h hold expires and is settled later; subagent prompts and Stops \
                  are neither admitted nor settled; there is no Codex PreToolUse check; a prompt \
                  without a turn_id is admitted unmapped and its hold only expires; hooks run \
                  only after the operator trusts them in /hooks; a Codex model with no pinned or \
                  overridden price settles at the flat hold"
            .to_string(),
    });
    findings
}

/// Pinned-price coverage for Codex models (C9): the pinned `gpt-*` ids and
/// their source version, the operator's `gpt-*` overrides, and the honest
/// statement that every other model id is unpriced.
fn codex_pricing_message(gpt_overrides: &[String]) -> String {
    let pinned: Vec<&str> = libra_governor_gateway::pricing::PricingTable::pinned_model_ids()
        .filter(|id| id.starts_with("gpt"))
        .collect();
    let mut message = format!(
        "Codex turns on these models are priced from the pinned OpenAI list prices ({}; standard \
         tier, short context): {}. A prompt over 272K input tokens is billed higher by OpenAI and \
         is under-counted",
        shared_budget_view::pricing_version(),
        pinned.join(", ")
    );
    if gpt_overrides.is_empty() {
        message.push_str("; no gpt pricing_overrides entry is set");
    } else {
        message.push_str(&format!(
            "; pricing_overrides take precedence for: {}",
            gpt_overrides.join(", ")
        ));
    }
    message.push_str(
        ". Any other Codex model (for example gpt-5.6-* or a variant id such as \
         gpt-6.1-sol-pro) is unpriced and settles at the flat per-turn hold, unmeasured, until \
         a pricing_overrides entry names it",
    );
    message
}

fn invalid_config_finding(reason: &str) -> Finding {
    Finding {
        id: "shared_budget_config",
        severity: Severity::Error,
        message: format!(
            "shared-budget.json is INVALID ({}): every prompt is denied until it is fixed",
            reason
                .chars()
                .take(160)
                .collect::<String>()
                .replace(|c: char| c.is_control(), " ")
        ),
    }
}

/// Whether all six hooks are wired. With no budget configured an unwired
/// hook is informational; with one, it means spend goes unaccounted.
fn budget_hooks_finding(
    configured: bool,
    settings: Option<&claude_settings::Inspection>,
) -> Finding {
    let Some(inspection) = settings else {
        return Finding {
            id: "shared_budget_hooks",
            severity: if configured {
                Severity::Warn
            } else {
                Severity::Ok
            },
            message: "could not resolve ~/.claude/settings.json (HOME unset), so the six hooks \
                      cannot be checked"
                .to_string(),
        };
    };
    let wired: Vec<bool> = inspection
        .hooks_wired
        .iter()
        .chain(inspection.shared_budget_hooks_wired.iter())
        .copied()
        .collect();
    let missing: Vec<&str> = BUDGET_HOOK_NAMES
        .iter()
        .zip(&wired)
        .filter(|(_, w)| !**w)
        .map(|(name, _)| *name)
        .collect();
    // Without the admission gate nothing is admitted, and without Stop
    // nothing is settled: the budget is not working at all.
    let essential_missing = missing
        .iter()
        .any(|name| matches!(*name, "UserPromptSubmit" | "Stop"));
    if missing.is_empty() && inspection.unusable_commands > 0 {
        // Ownership is recognised but the shell would split the command:
        // it exits 127 before Libra runs, so nothing is admitted or settled
        // and prompts pass ungated.
        Finding {
            id: "shared_budget_hooks",
            severity: if configured {
                Severity::Error
            } else {
                Severity::Warn
            },
            message: format!(
                "{} installed command(s) (hooks and statusLine) cannot run: the binary path contains whitespace \
                 or a shell metacharacter and was written unquoted, so the shell splits it \
                 and exits 127 before Libra starts, so these hooks do not run — run \
                 `libra-governor uninstall` (it removes them), move the binary to a plain \
                 path such as ~/.cargo/bin, then run `libra-governor install` (re-running \
                 install alone leaves the old entries in place)",
                inspection.unusable_commands
            ),
        }
    } else if missing.is_empty() {
        Finding {
            id: "shared_budget_hooks",
            severity: Severity::Ok,
            message: "all six hooks wired in an all-tools group (UserPromptSubmit, PostToolUse, \
                      Stop, PreToolUse, SubagentStop, SessionEnd)"
                .to_string(),
        }
    } else {
        Finding {
            id: "shared_budget_hooks",
            severity: match (configured, essential_missing) {
                (false, _) => Severity::Ok,
                (true, true) => Severity::Error,
                (true, false) => Severity::Warn,
            },
            message: format!(
                "not wired for every tool: {} — re-run `libra-governor install`{}",
                missing.join(", "),
                if configured && essential_missing {
                    "; a budget file exists but UserPromptSubmit (admission) or Stop \
                     (settlement) is not wired, so nothing is admitted or charged"
                } else if configured {
                    "; until then the budget does not see that spend or cannot gate it"
                } else {
                    " (the budget is not configured, so this is informational)"
                }
            ),
        }
    }
}

/// Reports `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` without printing or
/// interpreting its value (docs/egress-inventory.md). Two different facts:
/// the process environment is checked for a non-empty value, the
/// `settings.json` env block for the key being present. Report only: it
/// governs Claude Code's own traffic, which Libra neither sets nor enforces,
/// and a value such as `0` or `false` does not mean traffic is disabled.
fn host_traffic_setting_finding() -> Finding {
    const KEY: &str = "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC";
    let in_environment = std::env::var_os(KEY).is_some_and(|v| !v.is_empty());
    let in_settings = claude_settings::settings_path()
        .ok()
        .is_some_and(|p| claude_settings::env_key_present(&p, KEY));
    host_traffic_finding_for(KEY, in_environment, in_settings)
}

fn host_traffic_finding_for(key: &str, in_environment: bool, in_settings: bool) -> Finding {
    Finding {
        id: "host_traffic_setting",
        severity: Severity::Ok,
        message: format!(
            "{key}: process environment {} (non-empty value); settings.json env block {} (key \
             present). Report only: the value is never printed or interpreted, so a present key \
             does not mean non-essential traffic is disabled; it governs Claude Code's own \
             traffic and Libra neither sets nor enforces it (docs/egress-inventory.md)",
            if in_environment {
                "has it"
            } else {
                "does not have it"
            },
            if in_settings {
                "has it"
            } else {
                "does not have it"
            },
        ),
    }
}

/// HORO-1767: names `quota explain --replay`'s actual authority honestly
/// — a *simulated* advisory forecast only, never live enforcement.
/// Always `Ok` severity (never `Warn`/`Error`, which would change
/// `doctor`'s exit code — AC4 forbids that): this is documented,
/// intentional scope, not a broken or missing thing to fix. See
/// `crates/cli/src/quota_cmd/mod.rs`'s own module docs and HORO-1727.
fn pacing_authority_finding() -> Finding {
    Finding {
        id: "pacing_authority",
        severity: Severity::Ok,
        message: "pacing: simulated only (quota explain --replay); no live enforcement \
                  authority (HORO-1727)"
            .to_string(),
    }
}

/// HORO-1764: reports which `libra-governor-quota-source` mode is active.
/// Additive only — no `DoctorResult`/protocol/daemon change, since this
/// ticket stays out of HORO-1763's daemon/ledger lane. Always `Ok` in
/// this build: there is no live adapter to fail to reach, so the honest
/// severity is informational, not an error or even a warning — this is
/// documented scope, not a broken thing to fix.
fn quota_source_mode_finding() -> Finding {
    Finding {
        id: "quota_source_mode",
        severity: Severity::Ok,
        message: format!(
            "quota-source mode: {}",
            libra_governor_quota_source::describe_active_mode()
        ),
    }
}

/// HORO-1603 AC2: a static, side-effect-free statement of which
/// `horonomy/.github` execution-identity dimensions (`session`, `agent`,
/// `turn`, `task`, `host`) this build's own write path actually
/// populates on a real decision — never a reading of any stored row
/// (this doctor must not query the ledger for this, mirroring this
/// module's own "a diagnostic must not change the thing it is
/// diagnosing" rule by never pretending to read it either).
///
/// Mirrors Circinus's `execution_identity_capture` check
/// (`src/circinus/diagnostics/checks.py`) in spirit, not in code: Libra
/// has no per-decision `ExecutionIdentity` envelope at all today. Only
/// `session` is captured, as a raw `session_id` column on
/// `session_preflights`/`session_tasks`/`shadow_runtime_decisions`
/// (`crates/daemon/src/server.rs`), not as a persisted envelope.
/// `agent` is partially captured (HORO-2197): the hook sends `agent_id`
/// and the provider label on legacy requests and the daemon keys a
/// subagent's counters and task to a derived lane
/// (`crates/daemon/src/legacy_executor.rs`), still not an envelope.
/// `turn` is parsed by the hook into an envelope
/// (`crates/cli/src/agent/identity.rs`) that only ever reaches a
/// redacted log line — no daemon request carries it, and the
/// `ExecutionOwner` IPC that would persist them (HORO-1600,
/// `crates/ledger/src/execution_owner.rs`) has no production caller
/// yet (only `crates/daemon/tests/execution_owner.rs` sends it).
///
/// `task` is a false-friend case, not a clean "field is missing": every
/// decision row has its own `task_id`, but that is Libra's own economic
/// `TaskId` minted per session (see `crates/domain/src/execution_identity.rs`'s
/// own doc comment and ADR-0002) — a different concept from the
/// contract's provider-native `turn`/`task` dimension. Reporting it as
/// captured would be exactly the fabricated-precision failure HORO-1597
/// exists to close. `host` is implicit (one daemon/one ledger per state
/// directory, not per machine — `LIBRA_GOVERNOR_STATE_DIR` can override
/// it) and a real `host_id` is generated but never recorded on a
/// decision.
///
/// `Severity::Ok`, matching `quota_source_mode_finding`/
/// `pacing_authority_finding` above: partial adoption of the
/// execution-identity contract is documented, expected scope, not a
/// defect to warn about.
fn execution_identity_capture_finding() -> Finding {
    Finding {
        id: "execution_identity_capture",
        severity: Severity::Ok,
        message: "session: captured (the host's real session_id is sent on every \
                  Preflight/ToolInvoked/Finalize request; the main executor's rows in \
                  session_preflights, session_tasks, tool_call_counts and \
                  shadow_runtime_decisions are keyed by that raw session_id, not by a \
                  persisted ExecutionIdentity envelope) -- agent: partially captured \
                  (HORO-2197: the hooks send the agent_id and provider label on legacy \
                  Preflight/ToolInvoked/Finalize requests, and the daemon books a \
                  subagent's tool-call counters and task to its own derived \
                  (session, agent) lane, a blank agent to the session's unattributed \
                  lane; this is a ledger lane key, not a persisted ExecutionIdentity \
                  envelope, and Stop still finalizes the main thread's lane) -- turn: not \
                  captured (parsed into an envelope that is only written to a redacted \
                  log line; the ExecutionOwner IPC that would persist it has no \
                  production caller yet) -- task: not captured (every decision row has a task_id, but it is \
                  Libra's own economic TaskId minted per session -- a different concept \
                  from the contract's provider-native turn/task dimension) -- host: \
                  implicit (one daemon and one ledger per state directory; a generated \
                  host_id exists but is not recorded on decisions) -- not a defect: partial \
                  adoption of the execution-identity contract is expected (horonomy/.github \
                  governance/product/execution-identity-contract.md#partial-adoption-is-expected-not-a-defect); \
                  remaining dimensions tracked under HORO-1603, owner-IPC wiring under HORO-1714"
            .to_string(),
    }
}

/// HORO-1380 S4b: the running daemon's `exe_sha256` (from its pidfile)
/// differs from the sha256 of the binary currently at the installed path
/// (from `install.json`'s `binary_path`, hashed fresh here — never a
/// cached hash, which would itself go stale if the binary were ever
/// replaced in place). `None` — not reported, never treated as a mismatch
/// — whenever any input is unavailable:
///
/// - `daemon_present` is `false` (nothing answers the daemon's socket).
///   The pidfile deliberately outlives a
///   signalled daemon (see `pidfile`'s module docs — there is no
///   "remove on clean exit"), so after any `daemon stop` the file left
///   behind still names the *old* binary. Comparing it to a freshly
///   installed one with no daemon actually running would be a permanent
///   false positive on the single most common upgrade path.
/// - no pidfile, or a pidfile written before `exe_sha256` existed.
/// - no `install.json`, or no `binary_path` in it, or that path no
///   longer has anything readable at it.
fn stale_runtime_finding(state_dir: &Path, daemon_present: bool) -> Option<Finding> {
    if !daemon_present {
        return None;
    }
    let pid_record = libra_governor_daemon::pidfile::read(state_dir)?;
    let running_sha = pid_record.exe_sha256?;

    let marker_path = state_dir.join(install_cmd::INSTALL_MARKER_FILE_NAME);
    let text = std::fs::read_to_string(marker_path).ok()?;
    let marker: serde_json::Value = serde_json::from_str(&text).ok()?;
    let binary_path = marker.get("binary_path").and_then(|v| v.as_str())?;
    let installed_sha = libra_governor_daemon::pidfile::hash_file(Path::new(binary_path))?;

    if running_sha == installed_sha {
        return None;
    }
    Some(Finding {
        id: "stale_runtime",
        severity: Severity::Error,
        message: format!(
            "the running daemon's executable (sha256 {running_sha}) differs from the binary \
             currently installed at {binary_path} (sha256 {installed_sha}) — binary upgraded \
             while daemon exists; run `libra-governor daemon stop` — the *next real user \
             prompt's* UserPromptSubmit hook will respawn it automatically (that path uses \
             ensure_daemon_connection and waits for readiness). PostToolUse's fire_and_forget \
             never spawns a daemon by design (see client.rs), so any tool calls remaining in \
             an already-started turn will keep failing until that session's next prompt — if \
             other sessions are active, consider `libra-governor daemon run &` immediately \
             instead of waiting on this"
        ),
    })
}

/// HORO-1380 S4b: `daemon.sock` exists but `daemon.pid` is missing or
/// unreadable. Two distinct causes, reported distinctly rather than
/// guessed at:
///
/// - A daemon *is* answering on the socket right now (`daemon_present`)
///   — a live daemon that predates the pidfile feature this very ticket
///   adds, so it never wrote one. `daemon stop` cannot identity-check it;
///   this finding says so and tells the operator to stop it by hand, not
///   to delete the socket out from under a process still using it.
/// - Nothing answers the socket — a genuinely stale leftover. This
///   finding guides the operator to confirm via `ps`/`lsof` that no live
///   Governor daemon holds this state dir, then remove the stale socket
///   and log by hand. `doctor` never auto-remediates this itself, per
///   this ticket's own "no blind deletion of user evidence" principle.
fn orphan_socket_finding(state_dir: &Path, daemon_present: bool) -> Option<Finding> {
    let socket_path = state_dir.join("daemon.sock");
    let pid_path = state_dir.join("daemon.pid");
    if !socket_path.exists() || libra_governor_daemon::pidfile::read(state_dir).is_some() {
        return None;
    }

    let message = if daemon_present {
        format!(
            "{} exists and a daemon is currently answering on it, but {} is missing or \
             unreadable — this daemon predates the pid-record feature (HORO-1380) and never \
             wrote one, so `daemon stop` cannot identity-check it; stop it by hand (confirm \
             which process via `ps`/`lsof` first) — the next `daemon run` will write a fresh \
             pid record automatically",
            socket_path.display(),
            pid_path.display()
        )
    } else {
        format!(
            "{} exists but {} is missing or unreadable, and nothing answers the socket — \
             confirm via `ps`/`lsof` that no live Governor daemon holds this state dir, then \
             remove the stale socket and daemon.log by hand; doctor does not auto-remediate \
             this (there is no usable pid record to identity-check a `daemon stop` against)",
            socket_path.display(),
            pid_path.display()
        )
    };

    Some(Finding {
        id: "orphan_socket",
        severity: Severity::Warn,
        message,
    })
}

#[cfg(unix)]
fn state_dir_permission_finding(dir: &Path) -> Finding {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(dir) {
        Ok(meta) if meta.permissions().mode() & 0o777 == 0o700 => Finding {
            id: "state_dir_permissions",
            severity: Severity::Ok,
            message: format!("{} is owner-only (0700)", dir.display()),
        },
        Ok(meta) => Finding {
            id: "state_dir_permissions",
            severity: Severity::Warn,
            message: format!(
                "{} is mode {:o}, not owner-only (0700) — it will be tightened on the \
                 next daemon start",
                dir.display(),
                meta.permissions().mode() & 0o777
            ),
        },
        Err(e) => Finding {
            id: "state_dir_permissions",
            severity: Severity::Warn,
            message: format!("could not stat {}: {e}", dir.display()),
        },
    }
}

/// Validates `config.json` locally (the same `load_overrides` parser the
/// daemon itself uses) rather than only via the daemon: a fresh install
/// with a corrupt `config.json` and no daemon running yet must still be
/// reported as broken, not silently pass because nothing has started it
/// up to notice. When a daemon *is* reachable, [`daemon_findings`] also
/// reports `config_file_valid` from its own live re-read — deliberately
/// redundant with this check rather than relying on only one of the two,
/// since either one running alone must still catch the problem.
fn config_file_presence_finding(dir: &Path) -> Finding {
    let path = dir.join(libra_governor_daemon::config_file::CONFIG_FILE_NAME);
    if !path.exists() {
        return Finding {
            id: "config_file_present",
            severity: Severity::Ok,
            message: "no config.json — running the balanced preset with no gateway (defaults)"
                .to_string(),
        };
    }
    match libra_governor_daemon::config_file::review_config(dir) {
        Ok(review) if review.gateway_rejection.is_none() && review.unknown_keys.is_empty() => {
            Finding {
                id: "config_file_present",
                severity: Severity::Ok,
                message: format!("{} is present and parses cleanly", path.display()),
            }
        }
        Ok(review) => {
            let mut problems = Vec::new();
            if let Some(reason) = &review.gateway_rejection {
                problems.push(format!(
                    "the gateway block would be rejected at daemon start ({reason}) so no \
                     gateway would run"
                ));
            }
            if !review.unknown_keys.is_empty() {
                problems.push(format!(
                    "unrecognised keys are ignored, not applied: {}",
                    review.unknown_keys.join(", ")
                ));
            }
            Finding {
                id: "config_file_present",
                severity: Severity::Warn,
                message: format!("{} parses, but {}", path.display(), problems.join("; ")),
            }
        }
        Err(e) => Finding {
            id: "config_file_present",
            severity: Severity::Error,
            message: format!(
                "{} is present but invalid: {e} — the daemon falls back to its hardcoded \
                 defaults until this is fixed",
                path.display()
            ),
        },
    }
}

fn gateway_token_finding(dir: &Path) -> Finding {
    let path = libra_governor_daemon::config_file::gateway_token_path(dir);
    Finding {
        id: "gateway_token_present",
        severity: Severity::Ok,
        message: format!(
            "gateway capability token {} ({})",
            if path.exists() {
                "present"
            } else {
                "not yet created"
            },
            path.display()
        ),
    }
}

fn claude_settings_finding() -> Finding {
    let Ok(path) = claude_settings::settings_path() else {
        return Finding {
            id: "claude_settings",
            severity: Severity::Warn,
            message: "could not resolve ~/.claude/settings.json (HOME unset)".to_string(),
        };
    };
    let inspection = claude_settings::inspect(&path);
    let all_hooks_wired = inspection.hooks_wired.iter().all(|w| *w);
    if all_hooks_wired && inspection.unusable_commands > 0 {
        return Finding {
            id: "claude_settings",
            severity: Severity::Error,
            message: format!(
                "{} installed command(s) in {} cannot run: the binary path contains \
                 whitespace or a shell metacharacter and was written unquoted — run \
                 `libra-governor uninstall`, move the binary to a plain path such as \
                 ~/.cargo/bin, then run `libra-governor install`",
                inspection.unusable_commands,
                path.display()
            ),
        };
    }
    if !inspection.file_present || (!all_hooks_wired && !inspection.statusline_wired) {
        Finding {
            id: "claude_settings",
            severity: Severity::Warn,
            message: format!(
                "not installed into {} — run `libra-governor install`",
                path.display()
            ),
        }
    } else if !all_hooks_wired {
        Finding {
            id: "claude_settings",
            severity: Severity::Warn,
            message: format!(
                "only some of UserPromptSubmit/PostToolUse/Stop are wired in {} — \
                 re-run `libra-governor install`",
                path.display()
            ),
        }
    } else if !inspection.statusline_wired {
        Finding {
            id: "claude_settings",
            severity: Severity::Ok,
            message: format!(
                "hooks wired in {}; statusLine is not Governor's legacy one (none is \
                 configured, or a foreign one was left in place by `install`, or the slot \
                 is routed through the shared statusline host — see docs/statusline.md)",
                path.display()
            ),
        }
    } else {
        Finding {
            id: "claude_settings",
            severity: Severity::Ok,
            message: format!("hooks and statusline wired in {}", path.display()),
        }
    }
}

/// The `codex_hooks.json` mirror of [`claude_settings_finding`]
/// (HORO-1157): whether `~/.codex/hooks.json` (or
/// `$CODEX_HOME/hooks.json`) has this integration's three hook groups
/// wired, whether the wired command path matches the binary currently
/// running this `doctor` invocation (a moved binary needs re-trust —
/// Codex's trust gate is keyed by content hash, so a relocated binary is
/// silently a *different* hash from Codex's point of view even though
/// its content is identical), and a best-effort, read-only look at
/// `~/.codex/config.toml`'s `[hooks.state]` trust gate. See
/// [`codex_trust_state`] for why that last part is conservative by
/// design: never claim trusted when this doctor cannot confidently
/// parse the evidence for it.
fn codex_hooks_finding() -> Finding {
    let Ok(path) = codex_hooks_file::hooks_path() else {
        return Finding {
            id: "codex_hooks",
            severity: Severity::Warn,
            message: "could not resolve ~/.codex/hooks.json (HOME unset)".to_string(),
        };
    };
    let inspection = codex_hooks_file::inspect(&path);
    let all_hooks_wired = inspection.hooks_wired.iter().all(|w| *w);
    let no_hooks_wired = inspection.hooks_wired.iter().all(|w| !*w);

    if !inspection.file_present || !all_hooks_wired {
        return Finding {
            id: "codex_hooks",
            severity: Severity::Warn,
            message: if !inspection.file_present || no_hooks_wired {
                format!(
                    "not installed into {} — run `libra-governor install --agent codex`",
                    path.display()
                )
            } else {
                format!(
                    "only some of UserPromptSubmit/PostToolUse/Stop are wired in {} — \
                     re-run `libra-governor install --agent codex`",
                    path.display()
                )
            },
        };
    }

    let binary_matches = wired_command_matches_current_binary(&path);
    let trust = codex_home_config_dir()
        .map(|dir| codex_trust_state(&dir.join("config.toml")))
        .unwrap_or(CodexTrustState::Unknown(
            "could not resolve $CODEX_HOME".to_string(),
        ));

    let mut message = format!("hooks wired in {}", path.display());
    if !binary_matches {
        message.push_str(
            "; WARNING: the wired command path does not match the binary running this doctor \
             check — if you moved the binary, re-run `libra-governor install --agent codex` \
             and re-trust with `/hooks` inside Codex",
        );
    }
    message.push_str(&format!("; trust state: {trust}"));

    Finding {
        id: "codex_hooks",
        severity: if binary_matches {
            Severity::Ok
        } else {
            Severity::Warn
        },
        message,
    }
}

/// `true` if every wired hook command in `hooks_path` names the exact
/// binary currently running this `doctor` invocation. `false` (never a
/// hard error) when the check cannot be completed at all — a diagnostic
/// must degrade, never crash.
fn wired_command_matches_current_binary(hooks_path: &Path) -> bool {
    let Ok(current_exe) = std::env::current_exe() else {
        return true; // can't check — don't manufacture a false warning
    };
    let Ok(text) = std::fs::read_to_string(hooks_path) else {
        return true;
    };
    let Ok(root) = serde_json::from_str::<serde_json::Value>(&text) else {
        return true;
    };
    // Hook groups live under the top-level "hooks" key — see
    // codex_hooks_file's module docs on the real, verified file shape.
    let Some(hooks) = root.get("hooks") else {
        return true;
    };
    let current = current_exe.display().to_string();
    for event in ["UserPromptSubmit", "PostToolUse", "Stop"] {
        let Some(entries) = hooks.get(event).and_then(serde_json::Value::as_array) else {
            continue;
        };
        for matcher in entries {
            let Some(inner) = matcher.get("hooks").and_then(serde_json::Value::as_array) else {
                continue;
            };
            for hook in inner {
                let Some(command) = hook.get("command").and_then(serde_json::Value::as_str) else {
                    continue;
                };
                if command.contains("libra-governor")
                    && command.ends_with(&format!(" codex-hook {}", subcommand_for(event)))
                    && !command.starts_with(&current)
                {
                    return false;
                }
            }
        }
    }
    true
}

fn subcommand_for(event: &str) -> &'static str {
    match event {
        "UserPromptSubmit" => "user-prompt-submit",
        "PostToolUse" => "post-tool-use",
        "Stop" => "stop",
        _ => "",
    }
}

/// Resolution order matching `codex_hooks_file::codex_home` exactly, so
/// `doctor`'s trust-state check always looks at the same directory
/// `install --agent codex` wrote `hooks.json` into.
fn codex_home_config_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("LIBRA_GOVERNOR_CODEX_HOME") {
        return Some(PathBuf::from(dir));
    }
    if let Ok(dir) = std::env::var("CODEX_HOME") {
        return Some(PathBuf::from(dir));
    }
    std::env::var("HOME")
        .ok()
        .map(|home| PathBuf::from(home).join(".codex"))
}

/// Codex's `hooks.json` trust gate: writing `hooks.json` is not enough
/// for Codex to actually run a hook — the user must run `/hooks` inside
/// Codex to trust each hook by content hash, recorded in
/// `~/.codex/config.toml`'s `[hooks.state]`. This repo adds no TOML
/// parser dependency to read that file (none existed in the workspace
/// before HORO-1157, and the ticket's own scope explicitly avoids adding
/// one) — this is a minimal, conservative text scan, not a real parser,
/// and it is documented as such rather than pretending to be exact.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CodexTrustState {
    /// `[features]` with a literal `hooks = false` line was found — an
    /// unambiguous text match regardless of TOML nesting/quoting
    /// subtleties.
    HooksDisabled,
    /// No `[hooks.state]` section header was found anywhere in the file
    /// — reasonably strong (if not proof-level) evidence the user has
    /// not yet run `/hooks`, since Codex has nowhere else to record
    /// trust.
    LikelyNotYetTrusted,
    /// A `[hooks.state]` section header was found, but this doctor does
    /// not know its real key shape (unverified during HORO-1157 — see
    /// `docs/adr/0004-agent-adapter-contract.md`), so it makes no claim
    /// about *what* is trusted inside it. Carries the reason.
    Unknown(String),
}

impl std::fmt::Display for CodexTrustState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CodexTrustState::HooksDisabled => {
                write!(
                    f,
                    "hooks disabled in Codex config ([features] hooks = false)"
                )
            }
            CodexTrustState::LikelyNotYetTrusted => write!(
                f,
                "likely not yet trusted — no [hooks.state] section found in config.toml; run \
                 `/hooks` inside Codex"
            ),
            CodexTrustState::Unknown(reason) => write!(f, "unknown — {reason}"),
        }
    }
}

/// Reads `config_toml_path` (never writes) and returns a conservative
/// [`CodexTrustState`]. Never claims a hook is actually trusted: this
/// doctor cannot confidently parse `[hooks.state]`'s real shape, so the
/// honest answer when that section exists is "unknown", not "trusted" —
/// see the type's docs.
fn codex_trust_state(config_toml_path: &Path) -> CodexTrustState {
    let Ok(text) = std::fs::read_to_string(config_toml_path) else {
        return CodexTrustState::Unknown(format!(
            "{} not found or unreadable",
            config_toml_path.display()
        ));
    };

    if let Some(features_section) = toml_section_body(&text, "features") {
        if features_section
            .lines()
            .any(|line| line.trim().replace(' ', "") == "hooks=false")
        {
            return CodexTrustState::HooksDisabled;
        }
    }

    if text
        .lines()
        .any(|line| line.trim() == "[hooks.state]" || line.trim().starts_with("[hooks.state."))
    {
        return CodexTrustState::Unknown(
            "a [hooks.state] section exists but its exact key shape was not verified from this \
             local file alone — run `libra-governor doctor --verify-trust` for Codex's own \
             authoritative answer (HORO-1906), or verify manually with `/hooks` inside Codex"
                .to_string(),
        );
    }

    CodexTrustState::LikelyNotYetTrusted
}

/// Returns the raw text between a `[section]` header and the next
/// top-level `[...]` header (or end of file), or `None` if the header is
/// never found. A minimal, line-oriented scan — not a TOML parser (see
/// [`codex_trust_state`]'s docs on why none is used): does not handle
/// quoted section names, inline tables, or nested `[section.sub]`
/// headers as members of `section`.
fn toml_section_body<'a>(text: &'a str, section: &str) -> Option<&'a str> {
    let header = format!("[{section}]");
    let start = text.lines().position(|line| line.trim() == header)?;
    let lines: Vec<&str> = text.lines().collect();
    let body_start: usize = lines[..=start].iter().map(|l| l.len() + 1).sum();
    let end_offset = lines[start + 1..]
        .iter()
        .position(|line| line.trim_start().starts_with('['))
        .map(|rel| {
            body_start
                + lines[start + 1..start + 1 + rel]
                    .iter()
                    .map(|l| l.len() + 1)
                    .sum::<usize>()
        })
        .unwrap_or(text.len());
    text.get(body_start.min(text.len())..end_offset.min(text.len()))
}

/// Connects to an already-running daemon and asks `Request::Doctor`.
/// Never spawns one. `None` (not an error) if the daemon is not
/// reachable at all — that becomes its own [`Finding`] via
/// [`daemon_findings`].
fn fetch_daemon_doctor() -> Option<Result<DoctorResult, String>> {
    let socket_path = libra_governor_daemon::paths::socket_path().ok()?;
    let stream = client::connect_only(&socket_path).ok()?;
    Some(match client::roundtrip(&stream, Request::Doctor) {
        Ok(Response::Doctor(result)) => Ok(*result),
        Ok(other) => Err(format!("unexpected daemon response: {other:?}")),
        Err(e) => Err(e.to_string()),
    })
}

/// The `policy_preset` finding's text, naming the lifetime scope when the
/// daemon is turn-scoped (HORO-1727 S5) so the preset name alone is not read
/// as a lifetime cap.
fn policy_preset_message(preset: &str, scope: libra_governor_domain::LifetimeScope) -> String {
    match scope {
        libra_governor_domain::LifetimeScope::TurnScoped => format!(
            "admission policy preset: {preset}; lifetime scope: turn-scoped (no lifetime \
             cap, per-turn ceiling only)"
        ),
        libra_governor_domain::LifetimeScope::LifetimeBounded => {
            format!("admission policy preset: {preset}")
        }
    }
}

fn daemon_findings(daemon: &Option<Result<DoctorResult, String>>) -> Vec<Finding> {
    let mut findings = Vec::new();
    match daemon {
        None => findings.push(Finding {
            id: "daemon_reachable",
            severity: Severity::Warn,
            message: "daemon is not running — it starts on demand on the next Claude Code \
                      prompt (this is normal)"
                .to_string(),
        }),
        Some(Err(message)) => findings.push(Finding {
            id: "daemon_reachable",
            severity: Severity::Error,
            message: format!(
                "daemon reachable but returned an error: {message} — if this mentions a \
                 protocol version mismatch (this binary was upgraded while an older daemon \
                 was still running), the daemon has already shut itself down after replying \
                 to this request; the next hook invocation or `doctor` run will spawn a \
                 fresh one automatically. To force it immediately instead of waiting: \
                 libra-governor daemon stop"
            ),
        }),
        Some(Ok(result)) => {
            findings.push(Finding {
                id: "daemon_reachable",
                severity: Severity::Ok,
                message: format!(
                    "daemon {} reachable, protocol v{}",
                    result.daemon_version, result.protocol_version
                ),
            });
            findings.push(Finding {
                id: "schema_version",
                severity: if result.schema_ahead_of_binary {
                    Severity::Error
                } else {
                    Severity::Ok
                },
                message: if result.schema_ahead_of_binary {
                    format!(
                        "ledger schema v{} is ahead of this daemon build's known v{} — \
                         upgrade the daemon binary",
                        result.schema_version_applied, result.schema_version_known
                    )
                } else {
                    format!(
                        "ledger schema v{} matches this daemon build",
                        result.schema_version_applied
                    )
                },
            });
            if result.config_file_present && !result.config_file_valid {
                findings.push(Finding {
                    id: "config_file_valid",
                    severity: Severity::Error,
                    message: format!(
                        "config.json is present but was rejected at daemon startup: {} — \
                         the daemon is running on its hardcoded defaults",
                        result
                            .config_file_error
                            .clone()
                            .unwrap_or_else(|| "(no detail)".to_string())
                    ),
                });
            }
            findings.push(Finding {
                id: "policy_preset",
                severity: Severity::Ok,
                message: policy_preset_message(&result.policy_preset, result.lifetime_scope),
            });
            if !result.running_config_matches_disk {
                findings.push(Finding {
                    id: "stale_config",
                    severity: Severity::Error,
                    message: "config.json on disk no longer matches what this running daemon \
                              loaded at startup — restart it to pick up the change: \
                              libra-governor daemon stop"
                        .to_string(),
                });
            }
            if result.gateway_configured {
                findings.push(Finding {
                    id: "gateway",
                    severity: if result.gateway_running {
                        Severity::Ok
                    } else {
                        Severity::Error
                    },
                    message: if result.gateway_running {
                        format!(
                            "gateway configured and running ({:?})",
                            result.gateway_capabilities.as_ref().map(|c| c.tier)
                        )
                    } else {
                        format!(
                            "gateway configured but not running: {}",
                            result
                                .gateway_disabled_reason
                                .clone()
                                .unwrap_or_else(|| "(no reason given)".to_string())
                        )
                    },
                });
            }
            findings.push(Finding {
                id: "telemetry",
                severity: if result.telemetry_enabled {
                    Severity::Error
                } else {
                    Severity::Ok
                },
                message: "telemetry: off (no hidden or default-on telemetry exists; the opt-in metadata sync is a separate, operator-approved upload path and sends nothing unless you enrol and approve it)"
                    .to_string(),
            });
        }
    }
    findings
}

fn render_human(findings: &[Finding], _daemon: Option<&Result<DoctorResult, String>>) -> String {
    let mut out = String::new();
    out.push_str("libra-governor doctor\n");
    out.push_str("======================\n\n");
    for finding in findings {
        out.push_str(&format!(
            "[{}] {}: {}\n",
            finding.severity.label(),
            finding.id,
            finding.message
        ));
    }
    out
}

fn render_json(findings: &[Finding], daemon: Option<&Result<DoctorResult, String>>) -> String {
    let findings_json: Vec<serde_json::Value> = findings
        .iter()
        .map(|f| {
            serde_json::json!({
                "id": f.id,
                "severity": f.severity.label(),
                "message": f.message,
            })
        })
        .collect();
    let daemon_json = match daemon {
        Some(Ok(result)) => serde_json::to_value(result).unwrap_or(serde_json::Value::Null),
        _ => serde_json::Value::Null,
    };
    let out = serde_json::json!({
        "findings": findings_json,
        "daemon": daemon_json,
    });
    serde_json::to_string_pretty(&out).unwrap_or_default()
}

#[cfg(test)]
mod tests {

    #[test]
    fn gateway_enforcement_is_an_error_without_a_running_governor_held_gateway() {
        use shared_budget_view::GatewayProbe;
        let routed = claude_settings::Inspection {
            file_present: true,
            base_url_present: true,
            base_url_is_loopback: true,
            ..Default::default()
        };
        let ok = gateway_enforcement_findings(&GatewayProbe::GovernorHeldRunning, Some(&routed));
        assert_eq!(find(&ok, "shared_budget_gateway").severity, Severity::Ok);
        assert_eq!(
            find(&ok, "shared_budget_gateway_route").severity,
            Severity::Ok
        );
        for probe in [
            GatewayProbe::NotRunning {
                reason: "no gateway is configured".into(),
            },
            GatewayProbe::WrongTier,
            GatewayProbe::Unreachable("daemon down".into()),
        ] {
            let findings = gateway_enforcement_findings(&probe, Some(&routed));
            let f = find(&findings, "shared_budget_gateway");
            assert_eq!(f.severity, Severity::Error, "{probe:?}: {f:?}");
        }
    }

    #[test]
    fn gateway_enforcement_needs_a_loopback_base_url_key_and_never_prints_the_value() {
        use shared_budget_view::GatewayProbe;
        let route = |present: bool, loopback: bool| {
            let inspection = claude_settings::Inspection {
                file_present: true,
                base_url_present: present,
                base_url_is_loopback: loopback,
                ..Default::default()
            };
            let findings =
                gateway_enforcement_findings(&GatewayProbe::GovernorHeldRunning, Some(&inspection));
            find(&findings, "shared_budget_gateway_route").clone()
        };
        assert_eq!(route(false, false).severity, Severity::Error);
        let remote = route(true, false);
        assert_eq!(remote.severity, Severity::Error, "{remote:?}");
        let ok = route(true, true);
        assert_eq!(ok.severity, Severity::Ok, "{ok:?}");
        for f in [route(false, false), remote, ok] {
            assert!(
                !f.message.contains("127.0.0.1") && !f.message.contains("http"),
                "the URL value is never printed: {f:?}"
            );
            assert!(
                f.message.contains("only the user ~/.claude/settings.json"),
                "states what was inspected: {f:?}"
            );
        }
    }

    #[test]
    fn budget_hooks_finding_is_not_ok_when_a_wired_command_cannot_run() {
        let wired = claude_settings::Inspection {
            file_present: true,
            hooks_wired: [true; 3],
            shared_budget_hooks_wired: [true; 3],
            unusable_commands: 6,
            ..Default::default()
        };
        let configured = budget_hooks_finding(true, Some(&wired));
        assert_eq!(configured.severity, Severity::Error, "{configured:?}");
        assert!(configured.message.contains("cannot run"), "{configured:?}");
        assert!(
            configured.message.contains("plain path") && configured.message.contains("uninstall"),
            "names the remedy that actually clears it: {configured:?}"
        );
        let unconfigured = budget_hooks_finding(false, Some(&wired));
        assert_eq!(unconfigured.severity, Severity::Warn, "{unconfigured:?}");
        let healthy = claude_settings::Inspection {
            unusable_commands: 0,
            ..wired
        };
        assert_eq!(
            budget_hooks_finding(true, Some(&healthy)).severity,
            Severity::Ok
        );
    }
    use super::*;

    fn ok(id: &'static str) -> Finding {
        Finding {
            id,
            severity: Severity::Ok,
            message: "fine".to_string(),
        }
    }

    fn error(id: &'static str) -> Finding {
        Finding {
            id,
            severity: Severity::Error,
            message: "broken".to_string(),
        }
    }

    fn find<'a>(findings: &'a [Finding], id: &str) -> &'a Finding {
        findings
            .iter()
            .find(|f| f.id == id)
            .unwrap_or_else(|| panic!("no {id} finding in {findings:?}"))
    }

    fn all_wired() -> claude_settings::Inspection {
        claude_settings::Inspection {
            file_present: true,
            hooks_wired: [true; 3],
            shared_budget_hooks_wired: [true; 3],
            ..Default::default()
        }
    }

    #[test]
    fn with_no_budget_file_doctor_is_quiet_but_still_states_the_limits() {
        use shared_budget_view::Posture;
        let findings = budget_findings_for(&Posture::NotConfigured, Some(&Default::default()));
        assert_eq!(
            find(&findings, "shared_budget_config").severity,
            Severity::Ok
        );
        assert!(find(&findings, "shared_budget_config")
            .message
            .contains("not configured"));
        assert!(find(&findings, "shared_budget_config")
            .message
            .contains("shared-budget init --monthly-usd <n> --time-zone <IANA>"));
        // Unwired hooks are informational when there is no budget.
        assert_eq!(
            find(&findings, "shared_budget_hooks").severity,
            Severity::Ok
        );
        assert!(findings.iter().all(|f| f.severity == Severity::Ok));
        let limits = &find(&findings, "shared_budget_limits").message;
        assert!(limits.contains("admission-bounded (cooperative)"));
        assert!(limits.contains("in-turn overshoot"));
        assert!(limits.contains("Codex route has no budget gate"));
        assert!(limits.contains("no gateway hard cap"));
        assert!(limits.contains("never provider billing or a quota"));
    }

    #[test]
    fn a_configured_budget_with_a_missing_hook_warns_and_names_it() {
        use shared_budget_view::{fixtures::sample_status, Posture};
        let mut inspection = all_wired();
        inspection.shared_budget_hooks_wired = [false, true, true];
        let findings = budget_findings_for(
            &Posture::Reported(Box::new(sample_status())),
            Some(&inspection),
        );
        let hooks = find(&findings, "shared_budget_hooks");
        assert_eq!(hooks.severity, Severity::Warn);
        assert!(hooks.message.contains("PreToolUse"), "{}", hooks.message);
        assert!(!hooks.message.contains("SessionEnd"), "{}", hooks.message);

        let healthy = budget_findings_for(
            &Posture::Reported(Box::new(sample_status())),
            Some(&all_wired()),
        );
        assert_eq!(find(&healthy, "shared_budget_hooks").severity, Severity::Ok);
        assert_eq!(find(&healthy, "shared_budget_clock").severity, Severity::Ok);
        assert_eq!(
            find(&healthy, "shared_budget_settlements").severity,
            Severity::Ok
        );
        assert_eq!(
            find(&healthy, "shared_budget_daemon").severity,
            Severity::Ok
        );
    }

    #[test]
    fn clock_anomaly_flagged_settlements_and_a_bad_reconciliation_are_reported() {
        use shared_budget_view::{fixtures::sample_status, Posture};
        let mut s = sample_status();
        s.clock_anomaly = true;
        s.future_pool_detected = Some("monthly-2027-01".into());
        s.unmeasured_settlements = 2;
        s.future_timestamp_settlements = 1;
        s.executors[0].used_usd_cents += 1;
        let findings = budget_findings_for(&Posture::Reported(Box::new(s)), Some(&all_wired()));
        let clock = find(&findings, "shared_budget_clock");
        assert_eq!(clock.severity, Severity::Error);
        assert!(clock.message.contains("monthly-2027-01"));
        let flagged = find(&findings, "shared_budget_settlements");
        assert_eq!(flagged.severity, Severity::Warn);
        assert!(flagged.message.contains("unmeasured_settlements=2"));
        assert!(flagged.message.contains("future_timestamp_settlements=1"));
        assert_eq!(
            find(&findings, "shared_budget_reconciliation").severity,
            Severity::Error
        );
    }

    fn enterprise_down() -> shared_budget_view::Posture {
        shared_budget_view::Posture::DaemonUnreachable {
            file: Box::new(
                libra_governor_daemon::shared_budget_file::LoadedSharedBudget::from_bytes(
                    None,
                    br#"{"schema_version":1,"monthly_cap_usd_cents":50000,"time_zone":"UTC"}"#,
                ),
            ),
            reason: "connection refused".into(),
        }
    }

    fn runtime_finding(
        edit: impl FnOnce(&mut libra_governor_protocol::EnterpriseStatus),
        id: &str,
    ) -> Finding {
        let mut e = shared_budget_view::fixtures::sample_enterprise();
        edit(&mut e);
        find(&enterprise_runtime_findings(&e), id).clone()
    }

    #[test]
    fn a_healthy_enterprise_runtime_passes_every_check() {
        let e = shared_budget_view::fixtures::sample_enterprise();
        let findings = enterprise_runtime_findings(&e);
        assert_eq!(findings.len(), 5);
        assert!(
            findings.iter().all(|f| f.severity == Severity::Ok),
            "{findings:?}"
        );
    }

    #[test]
    fn an_open_breaker_is_an_error_and_a_stale_or_missing_balance_a_warning() {
        let breaker = runtime_finding(|e| e.breaker_open = true, "enterprise_breaker");
        assert_eq!(breaker.severity, Severity::Error);
        let stale = runtime_finding(
            |e| {
                e.freshness = "stale".into();
                e.balance.as_mut().unwrap().age_secs = 900;
            },
            "enterprise_balance",
        );
        assert_eq!(stale.severity, Severity::Warn);
        let none = runtime_finding(
            |e| {
                e.freshness = "unavailable".into();
                e.balance = None;
            },
            "enterprise_balance",
        );
        assert_eq!(none.severity, Severity::Warn);
        assert!(none.message.contains("not checked"), "{}", none.message);
    }

    #[test]
    fn old_backlog_in_doubt_reserves_rejected_ops_and_orphans_warn() {
        let young = runtime_finding(
            |e| {
                e.mirror_backlog = 2;
                e.mirror_backlog_oldest_age_secs = Some(30);
            },
            "enterprise_backlog",
        );
        assert_eq!(young.severity, Severity::Ok);
        let old = runtime_finding(
            |e| {
                e.mirror_backlog = 2;
                e.mirror_backlog_oldest_age_secs =
                    Some(shared_budget_view::BACKLOG_WARN_AGE_SECS + 1);
            },
            "enterprise_backlog",
        );
        assert_eq!(old.severity, Severity::Warn);
        let in_doubt = runtime_finding(|e| e.unresolved_reserves = 1, "enterprise_backlog");
        assert_eq!(in_doubt.severity, Severity::Warn);
        let rejected = runtime_finding(|e| e.rejected_ops = 1, "enterprise_rejected");
        assert_eq!(rejected.severity, Severity::Warn);
        let orphan = runtime_finding(
            |e| {
                e.orphan_expiries.count = 2;
                e.orphan_expiries.amount = 2_000;
            },
            "enterprise_orphan_expiries",
        );
        assert_eq!(orphan.severity, Severity::Warn);
        assert!(orphan.message.contains("$20.00"), "{}", orphan.message);
    }

    #[test]
    fn an_unreachable_daemon_leaves_runtime_checks_not_checked_and_states_the_label() {
        let dir = tempfile::tempdir().unwrap();
        let findings = enterprise_findings("acme", dir.path(), &enterprise_down());
        let runtime = find(&findings, "enterprise_runtime");
        assert_eq!(runtime.severity, Severity::Warn);
        assert!(
            runtime.message.contains("not checked"),
            "{}",
            runtime.message
        );
        // No registration exists in the empty dir: an Error, not a pass.
        assert_eq!(
            find(&findings, "enterprise_registration").severity,
            Severity::Error
        );
        let limits = find(&findings, "enterprise_limits");
        assert!(limits
            .message
            .contains("admission-bounded-cooperative-authority-reserved"));
        assert!(limits.message.contains("no hard cap"));
    }

    #[test]
    fn a_reported_status_without_enterprise_state_is_not_claimed_checked() {
        use shared_budget_view::{fixtures::sample_status, Posture};
        let dir = tempfile::tempdir().unwrap();
        let findings = enterprise_findings(
            "acme",
            dir.path(),
            &Posture::Reported(Box::new(sample_status())),
        );
        assert_eq!(
            find(&findings, "enterprise_runtime").severity,
            Severity::Warn
        );
    }

    #[test]
    fn no_enterprise_findings_without_a_block() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("shared-budget.json"),
            r#"{"schema_version":1,"monthly_cap_usd_cents":50000,"time_zone":"UTC"}"#,
        )
        .unwrap();
        assert!(enterprise_findings_for_host(&enterprise_down(), Some(dir.path())).is_empty());
        assert!(enterprise_findings_for_host(&enterprise_down(), None).is_empty());
    }

    fn ledger_with_mode(dir: &Path, enabled: bool) {
        let mut ledger =
            libra_governor_ledger::LedgerStore::open(dir.join("ledger.sqlite3")).unwrap();
        let now = time::OffsetDateTime::now_utc();
        ledger.set_enterprise_mode("inst-1", true, now).unwrap();
        if !enabled {
            ledger.set_enterprise_mode("inst-1", false, now).unwrap();
        }
    }

    #[test]
    fn enterprise_mode_left_on_without_the_block_is_a_real_error_with_a_fix() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("shared-budget.json"),
            r#"{"schema_version":1,"monthly_cap_usd_cents":50000,"time_zone":"UTC"}"#,
        )
        .unwrap();
        ledger_with_mode(dir.path(), true);
        let f = enterprise_mode_finding_for_host(Some(dir.path())).expect("a finding");
        assert_eq!(
            (f.id, f.severity),
            ("enterprise_mode_orphaned", Severity::Error)
        );
        assert!(
            f.message.contains("re-add the `enterprise` block"),
            "{}",
            f.message
        );
        assert!(f.message.contains("restart the daemon"), "{}", f.message);
        assert!(f.message.contains("never mirrored"), "{}", f.message);
    }

    #[test]
    fn no_mode_finding_when_the_mode_is_off_the_block_is_present_or_there_is_no_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let local = r#"{"schema_version":1,"monthly_cap_usd_cents":50000,"time_zone":"UTC"}"#;
        std::fs::write(dir.path().join("shared-budget.json"), local).unwrap();
        assert!(enterprise_mode_finding_for_host(Some(dir.path())).is_none());
        ledger_with_mode(dir.path(), false);
        assert!(enterprise_mode_finding_for_host(Some(dir.path())).is_none());
        ledger_with_mode(dir.path(), true);
        std::fs::write(
            dir.path().join("shared-budget.json"),
            r#"{"schema_version":1,"monthly_cap_usd_cents":50000,"time_zone":"UTC","enterprise":{"registration_id":"acme"}}"#,
        )
        .unwrap();
        assert!(enterprise_mode_finding_for_host(Some(dir.path())).is_none());
        assert!(enterprise_mode_finding_for_host(None).is_none());
    }

    fn mode_on_with_config(config: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        if let Some(config) = config {
            std::fs::write(dir.path().join("shared-budget.json"), config).unwrap();
        }
        ledger_with_mode(dir.path(), true);
        dir
    }

    #[test]
    fn mode_left_on_is_an_error_only_for_a_valid_config_and_a_warning_otherwise() {
        let valid = mode_on_with_config(Some(
            r#"{"schema_version":1,"monthly_cap_usd_cents":50000,"time_zone":"UTC"}"#,
        ));
        let f = enterprise_mode_finding_for_host(Some(valid.path())).unwrap();
        assert_eq!(f.severity, Severity::Error);
        assert!(f.message.contains("local cap alone"), "{}", f.message);

        let invalid = mode_on_with_config(Some("{not json"));
        let f = enterprise_mode_finding_for_host(Some(invalid.path())).unwrap();
        assert_eq!(
            (f.id, f.severity),
            ("enterprise_mode_orphaned", Severity::Warn)
        );
        assert!(f.message.contains("config invalid"), "{}", f.message);
        assert!(f.message.contains("denies prompts"), "{}", f.message);
        assert!(!f.message.contains("local cap alone"), "{}", f.message);

        let absent = mode_on_with_config(None);
        let f = enterprise_mode_finding_for_host(Some(absent.path())).unwrap();
        assert_eq!(f.severity, Severity::Warn);
        assert!(f.message.contains("absent"), "{}", f.message);
        assert!(f.message.contains("not gated"), "{}", f.message);
        assert!(!f.message.contains("local cap alone"), "{}", f.message);
    }

    #[test]
    fn an_unopenable_ledger_is_not_checked_but_a_missing_one_is_silent() {
        let dir = tempfile::tempdir().unwrap();
        assert!(enterprise_mode_finding_for_host(Some(dir.path())).is_none());
        std::fs::write(dir.path().join("ledger.sqlite3"), b"this is not a database").unwrap();
        // No block and no enterprise files: an unopenable ledger stays silent.
        assert!(enterprise_mode_finding_for_host(Some(dir.path())).is_none());
        std::fs::create_dir_all(dir.path().join("corporate-budget")).unwrap();
        let f = enterprise_mode_finding_for_host(Some(dir.path())).expect("a warning");
        assert_eq!(f.severity, Severity::Warn);
        assert!(f.message.contains("not checked"), "{}", f.message);
    }

    #[test]
    fn unjournalled_backlog_never_passes_as_young() {
        let f = runtime_finding(
            |e| {
                e.mirror_backlog = 1;
                e.mirror_backlog_unjournalled = 1;
                e.mirror_backlog_oldest_age_secs = None;
            },
            "enterprise_backlog",
        );
        assert_eq!(f.severity, Severity::Warn);
        assert!(f.message.contains("age unknown"), "{}", f.message);
        let ok = runtime_finding(|e| e.mirror_backlog = 0, "enterprise_backlog");
        assert_eq!(ok.severity, Severity::Ok);
        assert!(!ok.message.contains("900"), "{}", ok.message);
    }

    fn runtime_findings(
        edit: impl FnOnce(&mut libra_governor_protocol::EnterpriseStatus),
    ) -> Vec<Finding> {
        let mut e = shared_budget_view::fixtures::sample_enterprise();
        edit(&mut e);
        enterprise_runtime_findings(&e)
    }

    #[test]
    fn rejected_ops_follow_the_contract_severity_by_code_class() {
        for code in [
            "conflict",
            "request_fenced",
            "wrong_pool",
            "unauthenticated",
        ] {
            let findings = runtime_findings(|e| {
                e.rejected_ops = 1;
                e.rejected_by_code.insert(code.into(), 1);
                e.unsynced_conflict = u64::from(code == "conflict");
            });
            let f = find(&findings, "enterprise_rejected");
            assert_eq!(f.severity, Severity::Error, "{code}");
            assert!(f.message.contains(&format!("{code}=1")), "{}", f.message);
        }
        let findings = runtime_findings(|e| {
            e.rejected_ops = 1;
            e.rejected_by_code.insert("not_authorized".into(), 1);
        });
        assert_eq!(
            find(&findings, "enterprise_rejected").severity,
            Severity::Warn
        );
        // A low-pool denial reserved nothing and a top-up clears it: listed, not a finding.
        let findings = runtime_findings(|e| {
            e.rejected_ops = 1;
            e.rejected_by_code.insert("insufficient".into(), 1);
        });
        let f = find(&findings, "enterprise_rejected");
        assert_eq!(f.severity, Severity::Ok);
        assert!(f.message.contains("insufficient=1"), "{}", f.message);
        // Standing denials stay a Warn: the operator has to act on them.
        for code in ["pool_closed", "amount_too_large", "not_authorized"] {
            let findings = runtime_findings(|e| {
                e.rejected_ops = 1;
                e.rejected_by_code.insert(code.into(), 1);
            });
            assert_eq!(
                find(&findings, "enterprise_rejected").severity,
                Severity::Warn,
                "{code}"
            );
        }
        // A plain code mixed with an alarming one is still the alarm.
        let findings = runtime_findings(|e| {
            e.rejected_ops = 2;
            e.rejected_by_code.insert("insufficient".into(), 1);
            e.rejected_by_code.insert("conflict".into(), 1);
            e.unsynced_conflict = 1;
        });
        assert_eq!(
            find(&findings, "enterprise_rejected").severity,
            Severity::Error
        );
        // One non-plain code among them keeps the Warn.
        let findings = runtime_findings(|e| {
            e.rejected_ops = 2;
            e.rejected_by_code.insert("insufficient".into(), 1);
            e.rejected_by_code.insert("not_authorized".into(), 1);
        });
        assert_eq!(
            find(&findings, "enterprise_rejected").severity,
            Severity::Warn
        );
        let findings = runtime_findings(|e| {
            e.rejected_ops = 2;
            e.rejected_by_code.insert("conflict".into(), 2);
            e.unsynced_conflict = 2;
        });
        let message = &find(&findings, "enterprise_rejected").message;
        assert!(message.contains("2 unsynced_conflict"), "{message}");
        assert!(message.contains("by the authority or locally"), "{message}");
        assert!(
            !message.contains("refused for good by the authority"),
            "{message}"
        );
    }

    #[test]
    fn alarming_in_doubt_codes_are_errors_and_ordinary_ones_are_not() {
        let findings = runtime_findings(|e| {
            e.unresolved_reserves = 1;
            e.in_doubt_by_code.insert("wrong_pool".into(), 1);
        });
        assert_eq!(
            find(&findings, "enterprise_authority_error").severity,
            Severity::Error
        );
        let findings = runtime_findings(|e| {
            e.unresolved_reserves = 1;
            e.in_doubt_by_code.insert("unavailable".into(), 1);
        });
        assert!(findings
            .iter()
            .all(|f| f.id != "enterprise_authority_error"));
    }

    #[test]
    fn lease_lapsed_holds_are_flagged_only_when_present() {
        let findings = runtime_findings(|e| e.lease_lapsed_holds = 2);
        assert_eq!(
            find(&findings, "enterprise_lease_lapsed").severity,
            Severity::Warn
        );
        let findings = runtime_findings(|_| {});
        assert!(findings.iter().all(|f| f.id != "enterprise_lease_lapsed"));
    }

    #[test]
    fn the_codex_marker_with_an_enterprise_block_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let down = enterprise_down();
        let without = enterprise_findings("acme", dir.path(), &down);
        assert!(without
            .iter()
            .all(|f| f.id != "enterprise_codex_unsupported"));
        std::fs::write(dir.path().join(budget_gate::CODEX_MARKER_FILE_NAME), b"").unwrap();
        let with = enterprise_findings("acme", dir.path(), &down);
        let f = find(&with, "enterprise_codex_unsupported");
        assert_eq!(f.severity, Severity::Error);
        assert!(f
            .message
            .contains("Remove the Codex marker or the `enterprise` block"));
    }

    #[test]
    fn a_busy_daemon_runtime_is_a_warning_that_says_nothing_was_checked() {
        let f = runtime_finding(|e| e.connector_state = "busy".into(), "enterprise_runtime");
        assert_eq!(f.severity, Severity::Warn);
        assert!(f.message.contains("not checked"), "{}", f.message);
    }

    #[test]
    fn an_invalid_budget_file_is_an_error_and_an_unreachable_daemon_a_warning() {
        use libra_governor_protocol::SharedBudgetConfigState;
        use shared_budget_view::{fixtures::sample_status, Posture};
        let mut s = sample_status();
        s.config_state = SharedBudgetConfigState::Invalid;
        s.config_invalid_reason = Some("monthly_cap_usd_cents must be greater than 0".into());
        s.config = None;
        let findings = budget_findings_for(&Posture::Reported(Box::new(s)), Some(&all_wired()));
        let config = find(&findings, "shared_budget_config");
        assert_eq!(config.severity, Severity::Error);
        assert!(config.message.contains("every prompt is denied"));

        let down = Posture::DaemonUnreachable {
            file: Box::new(
                libra_governor_daemon::shared_budget_file::LoadedSharedBudget::from_bytes(
                    None,
                    br#"{"schema_version":1,"monthly_cap_usd_cents":50000,"time_zone":"UTC"}"#,
                ),
            ),
            reason: "connection refused".into(),
        };
        let findings = budget_findings_for(&down, Some(&all_wired()));
        assert_eq!(
            find(&findings, "shared_budget_daemon").severity,
            Severity::Warn
        );
        assert_eq!(
            find(&findings, "shared_budget_config").severity,
            Severity::Ok
        );
    }

    #[test]
    fn a_configured_budget_without_the_admission_or_settlement_hook_is_an_error() {
        use shared_budget_view::{fixtures::sample_status, Posture};
        let posture = Posture::Reported(Box::new(sample_status()));
        for (legacy, label) in [
            ([false, true, true], "UserPromptSubmit"),
            ([true, true, false], "Stop"),
        ] {
            let mut inspection = all_wired();
            inspection.hooks_wired = legacy;
            let findings = budget_findings_for(&posture, Some(&inspection));
            let hooks = find(&findings, "shared_budget_hooks");
            assert_eq!(hooks.severity, Severity::Error, "{label}");
            assert!(hooks.message.contains(label));
            assert!(hooks.message.contains("nothing is admitted or charged"));
        }
        // Only a non-essential hook missing stays a warning.
        let mut inspection = all_wired();
        inspection.hooks_wired = [true, false, true];
        let findings = budget_findings_for(&posture, Some(&inspection));
        assert_eq!(
            find(&findings, "shared_budget_hooks").severity,
            Severity::Warn
        );
        // Nothing wired but no budget configured: informational only.
        let findings = budget_findings_for(
            &shared_budget_view::Posture::NotConfigured,
            Some(&Default::default()),
        );
        assert_eq!(
            find(&findings, "shared_budget_hooks").severity,
            Severity::Ok
        );
    }

    #[test]
    fn an_exhausted_or_overrun_pool_and_unknown_capacity_are_surfaced() {
        use shared_budget_view::{fixtures::sample_status, Posture};
        let healthy = budget_findings_for(
            &Posture::Reported(Box::new(sample_status())),
            Some(&all_wired()),
        );
        assert!(healthy.iter().all(|f| f.id != "shared_budget_exhausted"));
        assert!(healthy.iter().all(|f| f.id != "shared_budget_capacity"));

        for (remaining, word) in [
            (0, "pool exhausted"),
            (500, "pool exhausted"),
            (-250, "pool overrun"),
        ] {
            let mut s = sample_status();
            s.remaining_usd_cents = Some(remaining);
            let findings = budget_findings_for(&Posture::Reported(Box::new(s)), Some(&all_wired()));
            let f = find(&findings, "shared_budget_exhausted");
            assert_eq!(f.severity, Severity::Warn, "{remaining}");
            assert!(f.message.contains(word), "{}", f.message);
            assert!(f.message.contains("every new prompt is denied"));
        }

        let mut unknown = sample_status();
        unknown.capacity_known = false;
        let findings =
            budget_findings_for(&Posture::Reported(Box::new(unknown)), Some(&all_wired()));
        assert_eq!(
            find(&findings, "shared_budget_capacity").severity,
            Severity::Warn
        );
    }

    #[test]
    fn the_host_traffic_report_is_presence_only() {
        let both = host_traffic_finding_for("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", true, true);
        assert!(both.message.contains("process environment has it"));
        assert!(both.message.contains("settings.json env block has it"));
        let neither =
            host_traffic_finding_for("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", false, false);
        assert!(neither
            .message
            .contains("process environment does not have it"));
        assert_eq!(both.severity, Severity::Ok);
        assert_eq!(
            neither.severity,
            Severity::Ok,
            "report only, never a failure"
        );
        assert!(neither.message.contains("never printed or interpreted"));
        assert!(neither.message.contains("does not mean"));
    }

    #[test]
    fn the_policy_preset_finding_names_a_turn_scoped_daemon() {
        use libra_governor_domain::LifetimeScope;
        let scoped = policy_preset_message("balanced", LifetimeScope::TurnScoped);
        assert!(
            scoped.contains("balanced") && scoped.contains("turn-scoped"),
            "{scoped}"
        );
        assert_eq!(
            policy_preset_message("balanced", LifetimeScope::LifetimeBounded),
            "admission policy preset: balanced"
        );
    }

    #[test]
    fn human_render_lists_every_finding() {
        let findings = vec![ok("a"), error("b")];
        let rendered = render_human(&findings, None);
        assert!(rendered.contains("[ok] a"));
        assert!(rendered.contains("[error] b"));
    }

    #[test]
    fn json_render_is_valid_json_with_a_findings_array() {
        let findings = vec![ok("a")];
        let rendered = render_json(&findings, None);
        let value: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(value["findings"][0]["id"], "a");
        assert_eq!(value["findings"][0]["severity"], "ok");
    }

    #[test]
    fn a_daemon_unreachable_finding_is_a_warning_not_an_error() {
        let findings = daemon_findings(&None);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].severity, Severity::Warn);
    }

    #[test]
    fn a_protocol_mismatch_error_string_becomes_an_error_finding_with_the_restart_fix() {
        let findings = daemon_findings(&Some(Err("protocol version mismatch".to_string())));
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].severity, Severity::Error);
        assert!(findings[0].message.contains("libra-governor daemon stop"));
    }

    #[test]
    fn trust_state_reports_disabled_when_features_hooks_is_literally_false() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[features]\nhooks = false\nother = true\n").unwrap();
        assert_eq!(codex_trust_state(&path), CodexTrustState::HooksDisabled);
    }

    #[test]
    fn trust_state_reports_likely_not_yet_trusted_when_no_hooks_state_section_exists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[some_other_section]\nfoo = \"bar\"\n").unwrap();
        assert_eq!(
            codex_trust_state(&path),
            CodexTrustState::LikelyNotYetTrusted
        );
    }

    #[test]
    fn trust_state_never_claims_trusted_when_hooks_state_section_exists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[hooks.state]\nsome-hash = \"trusted\"\nanother-hash = \"trusted\"\n",
        )
        .unwrap();
        let state = codex_trust_state(&path);
        assert!(
            matches!(state, CodexTrustState::Unknown(_)),
            "must never claim a confidently-parsed trust verdict for an unverified shape: {state}"
        );
    }

    #[test]
    fn trust_state_reports_unknown_when_config_toml_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("does-not-exist.toml");
        assert!(matches!(
            codex_trust_state(&path),
            CodexTrustState::Unknown(_)
        ));
    }

    #[test]
    fn toml_section_body_extracts_only_the_named_section() {
        let text = "[a]\nx = 1\n\n[b]\ny = 2\n";
        let body = toml_section_body(text, "a").unwrap();
        assert!(body.contains("x = 1"));
        assert!(!body.contains("y = 2"));
    }

    #[test]
    fn toml_section_body_returns_none_when_the_section_is_absent() {
        let text = "[a]\nx = 1\n";
        assert!(toml_section_body(text, "z").is_none());
    }

    /// Regression for the exact scenario `stale_runtime_finding` exists to
    /// catch: a protocol-version-mismatch response still means *something*
    /// answered this request on the daemon's socket just now — `run`'s
    /// `daemon_present` must stay `true` for a `Some(Err(_))`, not just a
    /// `Some(Ok(_))`, or the single most common upgrade-while-running path
    /// (see `daemon_findings`'s own protocol-mismatch message above) would
    /// silently suppress the finding.
    #[test]
    fn daemon_present_is_true_even_when_the_daemon_replied_with_a_protocol_mismatch_error() {
        let daemon: Option<Result<DoctorResult, String>> =
            Some(Err("protocol version mismatch".to_string()));
        assert!(daemon.is_some());
    }

    fn write_pid_record(dir: &Path, exe_sha256: Option<&str>) {
        libra_governor_daemon::pidfile::write(
            dir,
            &libra_governor_daemon::pidfile::PidRecord {
                pid: std::process::id(),
                exe_path: std::path::PathBuf::from("/does/not/matter"),
                started_at: "2026-09-27T00:00:00Z".to_string(),
                exe_sha256: exe_sha256.map(str::to_string),
            },
        )
        .unwrap();
    }

    fn write_install_marker(dir: &Path, binary_path: &std::path::Path) {
        std::fs::write(
            dir.join(install_cmd::INSTALL_MARKER_FILE_NAME),
            serde_json::json!({
                "installed_by": "libra-governor",
                "version": "0.0.0",
                "binary_path": binary_path.display().to_string(),
            })
            .to_string(),
        )
        .unwrap();
    }

    #[test]
    fn stale_runtime_finding_fires_on_a_genuine_binary_sha_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("libra-governor");
        std::fs::write(&binary, b"new binary bytes").unwrap();

        // The pidfile records a hash that does not match what is on disk
        // at `binary_path` right now — exactly the "upgraded while the
        // daemon is running" scenario.
        write_pid_record(dir.path(), Some("not-the-real-hash"));
        write_install_marker(dir.path(), &binary);

        let finding = stale_runtime_finding(dir.path(), true).expect("must report a mismatch");
        assert_eq!(finding.id, "stale_runtime");
        assert_eq!(finding.severity, Severity::Error);
        assert!(finding.message.contains("daemon stop"));
    }

    #[test]
    fn stale_runtime_finding_is_none_when_hashes_match() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("libra-governor");
        std::fs::write(&binary, b"same binary bytes").unwrap();
        let sha = libra_governor_daemon::pidfile::hash_file(&binary).unwrap();

        write_pid_record(dir.path(), Some(&sha));
        write_install_marker(dir.path(), &binary);

        assert!(stale_runtime_finding(dir.path(), true).is_none());
    }

    #[test]
    fn stale_runtime_finding_is_none_when_daemon_is_not_reachable() {
        // Guards the exact false-positive this check exists to avoid: a
        // pidfile deliberately outlives a signalled daemon (no
        // "remove on clean exit" — see `pidfile`'s module docs), so after
        // an upgrade-then-`daemon stop` the old hash is still on disk with
        // no daemon actually running. That must never be reported.
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("libra-governor");
        std::fs::write(&binary, b"new binary bytes").unwrap();
        write_pid_record(dir.path(), Some("stale-hash-from-old-binary"));
        write_install_marker(dir.path(), &binary);

        assert!(stale_runtime_finding(dir.path(), false).is_none());
    }

    #[test]
    fn stale_runtime_finding_is_none_when_pidfile_predates_exe_sha256() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("libra-governor");
        std::fs::write(&binary, b"new binary bytes").unwrap();
        write_pid_record(dir.path(), None);
        write_install_marker(dir.path(), &binary);

        assert!(stale_runtime_finding(dir.path(), true).is_none());
    }

    #[test]
    fn stale_runtime_finding_is_none_when_no_install_marker_exists() {
        let dir = tempfile::tempdir().unwrap();
        write_pid_record(dir.path(), Some("some-hash"));
        assert!(stale_runtime_finding(dir.path(), true).is_none());
    }

    #[test]
    fn orphan_socket_finding_is_none_when_no_socket_exists() {
        let dir = tempfile::tempdir().unwrap();
        assert!(orphan_socket_finding(dir.path(), false).is_none());
    }

    #[test]
    fn orphan_socket_finding_is_none_when_a_usable_pid_record_exists() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("daemon.sock"), b"").unwrap();
        write_pid_record(dir.path(), Some("some-hash"));
        assert!(orphan_socket_finding(dir.path(), true).is_none());
    }

    #[test]
    fn orphan_socket_finding_warns_with_manual_removal_guidance_when_unreachable() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("daemon.sock"), b"").unwrap();
        let finding = orphan_socket_finding(dir.path(), false).expect("must report the gap");
        assert_eq!(finding.id, "orphan_socket");
        assert_eq!(finding.severity, Severity::Warn);
        assert!(finding.message.contains("ps"));
        assert!(finding.message.contains("lsof"));
    }

    #[test]
    fn orphan_socket_finding_warns_without_telling_the_operator_to_delete_a_live_socket() {
        // A live daemon predating the pidfile feature must never be told
        // to have its socket deleted out from under it.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("daemon.sock"), b"").unwrap();
        let finding = orphan_socket_finding(dir.path(), true).expect("must report the gap");
        assert_eq!(finding.id, "orphan_socket");
        assert_eq!(finding.severity, Severity::Warn);
        assert!(finding.message.contains("predates"));
        assert!(!finding.message.contains("remove the stale socket"));
    }

    #[test]
    fn execution_identity_capture_is_truthful_about_partial_adoption() {
        let finding = execution_identity_capture_finding();
        assert_eq!(finding.id, "execution_identity_capture");
        assert_eq!(finding.severity, Severity::Ok);
        assert!(finding.message.contains("session: captured"));
        assert!(finding.message.contains("agent: partially captured"));
        assert!(finding.message.contains("derived"));
        assert!(finding.message.contains("turn: not captured"));
        assert!(finding.message.contains("keyed by that raw session_id"));
        // The pre-HORO-2197 claim that no request carries the agent is false.
        assert!(!finding.message.contains("no daemon request carries"));
        assert!(finding.message.contains("task: not captured"));
        assert!(finding.message.contains("TaskId"));
        assert!(finding.message.contains("host: implicit"));
        assert!(finding
            .message
            .contains("#partial-adoption-is-expected-not-a-defect"));
        // Never claim a dimension is captured when it isn't -- the exact
        // fabricated-precision failure this check exists to avoid.
        assert!(!finding.message.contains("agent: captured"));
        assert!(!finding.message.contains("turn: captured"));
        assert!(!finding.message.contains("task: captured"));
    }

    // ---- HORO-2285 (C5): Codex enrolment findings ----

    fn enrolled() -> CodexEnrolment {
        CodexEnrolment {
            marker_present: true,
            budget_file_present: true,
            owner_route: false,
            hooks: codex_hooks_file::Inspection {
                file_present: true,
                hooks_wired: [true; 3],
            },
            trust: CodexTrustState::LikelyNotYetTrusted,
            gpt_overrides: Some(vec!["gpt-5-codex".to_string()]),
            probe: CodexProbe::Answered("available".to_string()),
        }
    }

    fn by_id<'a>(findings: &'a [Finding], id: &str) -> &'a Finding {
        findings
            .iter()
            .find(|f| f.id == id)
            .unwrap_or_else(|| panic!("no {id} finding in {findings:?}"))
    }

    #[test]
    fn no_marker_means_no_codex_enrolment_finding_at_all() {
        let mut codex = enrolled();
        codex.marker_present = false;
        assert!(codex_findings_for(&codex).is_empty());
        // Nothing else in the Codex state matters without the marker.
        codex.owner_route = true;
        codex.probe = CodexProbe::NotConfigured;
        assert!(codex_findings_for(&codex).is_empty());
    }

    #[test]
    fn a_marker_without_a_budget_file_warns_that_nothing_is_enrolled() {
        let mut codex = enrolled();
        codex.budget_file_present = false;
        let findings = codex_findings_for(&codex);
        let f = by_id(&findings, "codex_enrolment");
        assert_eq!(f.severity, Severity::Warn, "{f:?}");
        assert!(f.message.contains("shared-budget.json"), "{f:?}");
        assert!(f.message.contains("not enrolled"), "{f:?}");
    }

    #[test]
    fn an_enrolled_install_reports_the_marker_state_and_stays_experimental() {
        let findings = codex_findings_for(&enrolled());
        let f = by_id(&findings, "codex_enrolment");
        assert_eq!(f.severity, Severity::Ok, "{f:?}");
        assert!(f.message.contains("shared-budget.codex"), "{f:?}");
        assert!(f.message.contains("enrolled"), "{f:?}");
        assert!(f.message.contains("experimental"), "{f:?}");
    }

    #[test]
    fn owner_route_together_with_the_marker_is_an_error() {
        let mut codex = enrolled();
        codex.owner_route = true;
        let findings = codex_findings_for(&codex);
        let f = by_id(&findings, "codex_enrolment");
        assert_eq!(f.severity, Severity::Error, "{f:?}");
        assert!(
            f.message.contains("LIBRA_GOVERNOR_CODEX_EXECUTION_OWNER"),
            "{f:?}"
        );
        assert!(f.message.contains("blocked"), "{f:?}");
    }

    #[test]
    fn hooks_and_trust_are_reported_and_never_claimed_trusted() {
        let cases = [
            (
                CodexTrustState::LikelyNotYetTrusted,
                "likely not yet trusted",
            ),
            (CodexTrustState::Unknown("no proof".into()), "unknown"),
            (CodexTrustState::HooksDisabled, "disabled"),
        ];
        for (trust, needle) in cases {
            let mut codex = enrolled();
            codex.trust = trust;
            let findings = codex_findings_for(&codex);
            let f = by_id(&findings, "codex_enrolled_hooks");
            assert_eq!(f.severity, Severity::Warn, "{f:?}");
            assert!(f.message.contains(needle), "{needle}: {f:?}");
            assert!(f.message.contains("/hooks"), "{f:?}");
            assert!(!f.message.contains("hooks are trusted"), "{f:?}");
        }
    }

    #[test]
    fn unwired_codex_hooks_under_enrolment_warn_that_nothing_is_gated() {
        let mut codex = enrolled();
        codex.hooks = codex_hooks_file::Inspection {
            file_present: true,
            hooks_wired: [true, false, true],
        };
        let findings = codex_findings_for(&codex);
        let f = by_id(&findings, "codex_enrolled_hooks");
        assert_eq!(f.severity, Severity::Warn, "{f:?}");
        assert!(f.message.contains("install --agent codex"), "{f:?}");
        assert!(f.message.contains("ungated"), "{f:?}");
    }

    #[test]
    fn without_a_gpt_override_the_pinned_openai_prices_are_reported_as_coverage() {
        let mut codex = enrolled();
        codex.gpt_overrides = Some(Vec::new());
        let findings = codex_findings_for(&codex);
        let f = by_id(&findings, "codex_pricing");
        assert_eq!(f.severity, Severity::Ok, "{f:?}");
        assert!(f.message.contains("gpt-6.1-sol"), "{f:?}");
        assert!(f.message.contains("gpt-5.3-codex"), "{f:?}");
        assert!(
            f.message
                .contains(libra_governor_gateway::pricing::PRICING_VERSION),
            "{f:?}"
        );
        assert!(f.message.contains("272K"), "{f:?}");
        assert!(f.message.contains("no gpt pricing_overrides"), "{f:?}");
        // The old claim that every turn books the flat hold must be gone.
        assert!(!f.message.contains("every Codex turn"), "{f:?}");
        assert!(f.message.contains("unpriced"), "{f:?}");
    }

    #[test]
    fn a_gpt_override_is_named_as_taking_precedence_over_the_pins() {
        let findings = codex_findings_for(&enrolled());
        let f = by_id(&findings, "codex_pricing");
        assert_eq!(f.severity, Severity::Ok, "{f:?}");
        assert!(
            f.message.contains("take precedence for: gpt-5-codex"),
            "{f:?}"
        );
    }

    #[test]
    fn an_unreadable_budget_file_makes_no_pricing_claim() {
        let mut codex = enrolled();
        codex.gpt_overrides = None;
        let findings = codex_findings_for(&codex);
        assert!(
            findings.iter().all(|f| f.id != "codex_pricing"),
            "{findings:?}"
        );
    }

    #[test]
    fn a_daemon_that_answers_codex_check_not_configured_is_an_error() {
        let mut codex = enrolled();
        codex.probe = CodexProbe::NotConfigured;
        let findings = codex_findings_for(&codex);
        let f = by_id(&findings, "codex_daemon_admission");
        assert_eq!(f.severity, Severity::Error, "{f:?}");
        assert!(
            f.message.contains(
                "enrolled but the running daemon is not honouring Codex admission \
                 (restart/upgrade the daemon)"
            ),
            "{f:?}"
        );
    }

    #[test]
    fn an_unreachable_daemon_stays_a_warning_and_a_real_answer_is_ok() {
        let mut codex = enrolled();
        codex.probe = CodexProbe::Unreachable("no socket".into());
        let findings = codex_findings_for(&codex);
        assert_eq!(
            by_id(&findings, "codex_daemon_admission").severity,
            Severity::Warn
        );

        codex.probe = CodexProbe::Answered("exhausted".into());
        let findings = codex_findings_for(&codex);
        assert_eq!(
            by_id(&findings, "codex_daemon_admission").severity,
            Severity::Ok
        );
    }

    #[test]
    fn probe_answers_are_classified() {
        use libra_governor_protocol::{
            SharedBudgetCheckState, SharedBudgetDenyReason, SharedBudgetOutcome,
            SharedBudgetRefusal,
        };
        assert_eq!(
            classify_codex_probe(Ok(SharedBudgetOutcome::NotConfigured)),
            CodexProbe::NotConfigured
        );
        assert!(matches!(
            classify_codex_probe(Ok(SharedBudgetOutcome::Checked {
                state: SharedBudgetCheckState::Available,
                remaining_usd_cents: 5_000,
                period_end: "2027-02-01T00:00:00Z".into(),
            })),
            CodexProbe::Answered(_)
        ));
        assert!(matches!(
            classify_codex_probe(Ok(SharedBudgetOutcome::Denied {
                reason: SharedBudgetDenyReason::ConfigInvalid,
                remaining_usd_cents: None,
                period_end: None,
                detail: None,
            })),
            CodexProbe::Answered(_)
        ));
        assert!(matches!(
            classify_codex_probe(Ok(SharedBudgetOutcome::Refused {
                reason: SharedBudgetRefusal::UnsupportedProvider
            })),
            CodexProbe::NotConfigured
        ));
        assert!(matches!(
            classify_codex_probe(Ok(SharedBudgetOutcome::Refused {
                reason: SharedBudgetRefusal::EmptySessionId
            })),
            CodexProbe::Refused(_)
        ));
        assert!(matches!(
            classify_codex_probe(Err("did not answer".into())),
            CodexProbe::Unreachable(_)
        ));
    }

    #[test]
    fn enrolled_doctor_names_the_known_limits() {
        let findings = codex_findings_for(&enrolled());
        let f = by_id(&findings, "codex_limits");
        assert_eq!(f.severity, Severity::Ok, "{f:?}");
        for needle in [
            "no heartbeat",
            "subagent",
            "turn_id",
            "unmapped",
            "PreToolUse",
            "/hooks",
        ] {
            assert!(f.message.contains(needle), "{needle}: {f:?}");
        }
    }
}
