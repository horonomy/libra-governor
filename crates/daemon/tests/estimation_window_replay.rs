//! HORO-3169: how much does bounding the estimation history change an estimate?
//!
//! `#[ignore]`d measurement, not a CI test. Point `LIBRA_REPLAY_LEDGER` at a COPY of a ledger
//! (opening it runs migrations, so never the live one):
//!
//! ```text
//! LIBRA_REPLAY_LEDGER=/path/to/copy/ledger.sqlite3 \
//!   cargo test --release -p libra-governor-daemon --test estimation_window_replay -- --ignored --nocapture
//! ```
//!
//! For each of the last `LIBRA_REPLAY_QUERIES` (default 300) receipts that carry task features, it
//! takes that receipt's features as the "current task", and the receipts recorded BEFORE it as the
//! history the daemon would have had. It computes the estimate and the typical tool-call count
//! from that full history, and again from only the newest N of it, and reports how often the
//! answer is identical. `sample_count` is excluded from "identical": a smaller window has fewer
//! samples by construction, and nothing but the confidence tier consumes it.

use libra_governor_domain::{RegimeProvenance, TaskFeatures};
use libra_governor_estimator::{estimate_bucketed, typical_tool_call_count_bucketed};
use libra_governor_ledger::LedgerStore;

const WINDOWS: [usize; 8] = [250, 500, 1_000, 2_000, 4_000, 8_000, 16_000, 32_000];
/// The window whose differing answers are listed one by one.
const DETAIL_WINDOW: usize = 4_000;

#[derive(Default)]
struct Tally {
    n: usize,
    identical: usize,
    tier_changed: usize,
    confidence_changed: usize,
    duration_changed: usize,
    resource_changed: usize,
    typical_changed: usize,
    worst_duration_rel: f64,
}

fn rel(a: Option<u64>, b: Option<u64>) -> f64 {
    match (a, b) {
        (Some(a), Some(b)) if a > 0 => (a as f64 - b as f64).abs() / a as f64,
        (None, None) => 0.0,
        _ => 1.0,
    }
}

#[test]
#[ignore = "measurement tool: needs LIBRA_REPLAY_LEDGER (a copy of a real ledger)"]
fn replay_estimates_under_each_window() {
    let path =
        std::env::var("LIBRA_REPLAY_LEDGER").expect("set LIBRA_REPLAY_LEDGER to a ledger COPY");
    let queries: usize = std::env::var("LIBRA_REPLAY_QUERIES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300);
    let store = LedgerStore::open(std::path::Path::new(&path)).expect("open ledger copy");
    let history = store
        .receipts_for_estimation_scoped(usize::MAX, None)
        .expect("read the whole history");
    let regime = RegimeProvenance::pre_regime_record();
    println!("history: {} receipts", history.len());

    let query_positions: Vec<usize> = history
        .iter()
        .enumerate()
        .filter(|(_, (features, _))| features.is_some())
        .map(|(i, _)| i)
        .rev()
        .take(queries)
        .collect();

    let mut full_tiers = std::collections::BTreeMap::<String, usize>::new();
    let mut tallies: Vec<Tally> = WINDOWS.iter().map(|_| Tally::default()).collect();

    for &k in &query_positions {
        let current: TaskFeatures = history[k].0.clone().expect("filtered on Some");
        let prefix = &history[..k];
        let full = estimate_bucketed(prefix, &current, &regime);
        let full_typical = typical_tool_call_count_bucketed(prefix, &current);
        *full_tiers
            .entry(format!("{:?}/{:?}", full.bucket_tier, full.confidence))
            .or_default() += 1;

        for (w, tally) in WINDOWS.iter().zip(tallies.iter_mut()) {
            let window = &prefix[k.saturating_sub(*w)..];
            let est = estimate_bucketed(window, &current, &regime);
            let typical = typical_tool_call_count_bucketed(window, &current);
            tally.n += 1;
            let tier = est.bucket_tier == full.bucket_tier;
            let conf = est.confidence == full.confidence;
            let dur = est.duration_p50_secs == full.duration_p50_secs
                && est.duration_p80_secs == full.duration_p80_secs
                && est.duration_p90_secs == full.duration_p90_secs;
            let res = est.resource_p50 == full.resource_p50
                && est.resource_p80 == full.resource_p80
                && est.resource_p90 == full.resource_p90;
            let typ = typical == full_typical;
            tally.tier_changed += usize::from(!tier);
            tally.confidence_changed += usize::from(!conf);
            tally.duration_changed += usize::from(!dur);
            tally.resource_changed += usize::from(!res);
            tally.typical_changed += usize::from(!typ);
            tally.identical += usize::from(tier && conf && dur && res && typ);
            if *w == DETAIL_WINDOW && !(tier && conf && dur && res && typ) {
                println!(
                    "  differs @{w}: full {:?}/{:?} n={} p50/p90={:?}/{:?} typical={:?} | window {:?}/{:?} n={} p50/p90={:?}/{:?} typical={:?}",
                    full.bucket_tier, full.confidence, full.sample_count,
                    full.duration_p50_secs, full.duration_p90_secs, full_typical,
                    est.bucket_tier, est.confidence, est.sample_count,
                    est.duration_p50_secs, est.duration_p90_secs, typical,
                );
            }
            tally.worst_duration_rel = tally
                .worst_duration_rel
                .max(rel(full.duration_p90_secs, est.duration_p90_secs));
        }
    }

    println!("queries replayed: {}", query_positions.len());
    println!("full-history answers by tier/confidence: {full_tiers:?}");
    println!(
        "{:>7} {:>9} {:>11} {:>13} {:>12} {:>12} {:>12} {:>14}",
        "window",
        "identical",
        "tier!=",
        "confidence!=",
        "duration!=",
        "resource!=",
        "typical!=",
        "worst p90 rel"
    );

    // Second experiment: the newest `global` receipts UNIONED with the newest `repo` receipts of the
    // current task's own repository. Three of the four narrow ladder tiers match inside one repo.
    println!("\nglobal+per-repo windows (rows read = at most global + repo):");
    println!(
        "{:>7} {:>6} {:>9} {:>11} {:>13} {:>12} {:>12}",
        "global", "repo", "identical", "tier!=", "confidence!=", "duration!=", "typical!="
    );
    for (global, repo) in [
        (1_000, 1_000),
        (2_000, 2_000),
        (1_000, 4_000),
        (2_000, 4_000),
        (4_000, 4_000),
    ] {
        let mut t = Tally::default();
        for &k in &query_positions {
            let current: TaskFeatures = history[k].0.clone().expect("filtered on Some");
            let prefix = &history[..k];
            let full = estimate_bucketed(prefix, &current, &regime);
            let full_typical = typical_tool_call_count_bucketed(prefix, &current);

            let mut keep = vec![false; prefix.len()];
            for flag in keep.iter_mut().skip(prefix.len().saturating_sub(global)) {
                *flag = true;
            }
            let mut taken = 0;
            for i in (0..prefix.len()).rev() {
                if taken == repo {
                    break;
                }
                if prefix[i]
                    .0
                    .as_ref()
                    .is_some_and(|f| f.repo_key == current.repo_key)
                {
                    keep[i] = true;
                    taken += 1;
                }
            }
            let subset: Vec<_> = prefix
                .iter()
                .zip(&keep)
                .filter(|(_, k)| **k)
                .map(|(r, _)| r.clone())
                .collect();
            let est = estimate_bucketed(&subset, &current, &regime);
            let typical = typical_tool_call_count_bucketed(&subset, &current);

            t.n += 1;
            let tier = est.bucket_tier == full.bucket_tier;
            let conf = est.confidence == full.confidence;
            let dur = est.duration_p50_secs == full.duration_p50_secs
                && est.duration_p80_secs == full.duration_p80_secs
                && est.duration_p90_secs == full.duration_p90_secs;
            let res = est.resource_p50 == full.resource_p50
                && est.resource_p80 == full.resource_p80
                && est.resource_p90 == full.resource_p90;
            let typ = typical == full_typical;
            t.tier_changed += usize::from(!tier);
            t.confidence_changed += usize::from(!conf);
            t.duration_changed += usize::from(!dur);
            t.typical_changed += usize::from(!typ);
            t.identical += usize::from(tier && conf && dur && res && typ);
        }
        println!(
            "{:>7} {:>6} {:>8.1}% {:>11} {:>13} {:>12} {:>12}",
            global,
            repo,
            100.0 * t.identical as f64 / t.n as f64,
            t.tier_changed,
            t.confidence_changed,
            t.duration_changed,
            t.typical_changed
        );
    }

    for (w, t) in WINDOWS.iter().zip(&tallies) {
        println!(
            "{:>7} {:>8.1}% {:>11} {:>13} {:>12} {:>12} {:>12} {:>13.1}%",
            w,
            100.0 * t.identical as f64 / t.n as f64,
            t.tier_changed,
            t.confidence_changed,
            t.duration_changed,
            t.resource_changed,
            t.typical_changed,
            100.0 * t.worst_duration_rel
        );
    }
}
