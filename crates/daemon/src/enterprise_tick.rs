//! Periodic enterprise reconcile tick (HORO-2570 P7, contract section 5).
//!
//! The accept loop owns the ledger and serves one request at a time, and a
//! connector spawn must never overlap an `Admit`. The tick therefore never
//! reconciles itself: its thread sleeps, then sends the daemon's own socket
//! a `Reconcile` request that the accept loop serves in order with all other
//! traffic. Dropping the [`TickHandle`] (when `serve` returns) disconnects
//! the thread's shutdown channel and it exits.

use std::io::BufReader;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::Duration;

use libra_governor_protocol::{
    wire, EnterpriseReconcileReport, Request, RequestEnvelope, Response, ResponseEnvelope,
    SharedBudgetOutcome, SharedBudgetRequest, PROTOCOL_VERSION,
};
use uuid::Uuid;

use crate::enterprise_budget::block_in_force;
use crate::log;
use crate::server::DaemonConfig;
use crate::shared_budget::SharedBudgetRuntime;

/// Cadence of the tick. `max_backoff` matches the 15 minute cap the contract
/// puts on an op's retry backoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TickConfig {
    pub interval: Duration,
    pub max_backoff: Duration,
}

impl Default for TickConfig {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(60),
            max_backoff: Duration::from_secs(15 * 60),
        }
    }
}

/// A `Reconcile` may run up to eight connector calls, each with its own
/// deadline; this only keeps a wedged daemon from holding the thread forever.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// Delay before the next pass after `stalls` consecutive stalled passes:
/// the base interval, doubled per stall, capped at `max_backoff`.
pub fn next_delay(config: &TickConfig, stalls: u32) -> Duration {
    config
        .interval
        .saturating_mul(1u32 << stalls.min(16))
        .min(config.max_backoff.max(config.interval))
}

/// Up to an eighth longer, so installations that started together do not
/// call one authority in lockstep.
fn jittered(delay: Duration) -> Duration {
    let fraction = (Uuid::new_v4().as_u128() % 1000) as f64 / 1000.0;
    delay + (delay / 8).mul_f64(fraction)
}

/// A pass made no headway: the authority or the registration is unusable.
fn stalled(report: &EnterpriseReconcileReport) -> bool {
    report.paused.is_some() || (report.failed > 0 && report.acked + report.resolved == 0)
}

pub struct TickHandle {
    _shutdown: Sender<()>,
}

/// Starts the tick against the socket `listener` is bound to. `None` when
/// the listener has no path or the thread cannot be spawned (the daemon then
/// reconciles only on request traffic and at start, as before).
pub fn start(
    listener: &UnixListener,
    config: &DaemonConfig,
    tick: TickConfig,
) -> Option<TickHandle> {
    let socket = listener.local_addr().ok()?.as_pathname()?.to_path_buf();
    let rt = Arc::clone(&config.shared_budget);
    let log_path = config.log_path.clone();
    let (tx, rx) = channel();
    std::thread::Builder::new()
        .name("libra-enterprise-tick".to_string())
        .spawn(move || run(&socket, &rt, &log_path, tick, &rx))
        .ok()?;
    Some(TickHandle { _shutdown: tx })
}

fn run(
    socket: &Path,
    rt: &SharedBudgetRuntime,
    log_path: &Path,
    tick: TickConfig,
    shutdown: &Receiver<()>,
) {
    let mut delay = tick.interval;
    let mut stalls = 0u32;
    loop {
        if !matches!(
            shutdown.recv_timeout(jittered(delay)),
            Err(RecvTimeoutError::Timeout)
        ) {
            return;
        }
        if !block_in_force(rt) {
            stalls = 0;
            delay = tick.interval;
            continue;
        }
        let stall = match request_pass(socket) {
            Ok(Some(report)) => {
                if report.calls > 0 || report.paused.is_some() {
                    log::append_line(log_path, &format!("enterprise reconcile tick: {report:?}"));
                }
                stalled(&report)
            }
            Ok(None) => false,
            Err(e) => {
                log::append_line(log_path, &format!("enterprise reconcile tick failed: {e}"));
                true
            }
        };
        stalls = if stall { stalls.saturating_add(1) } else { 0 };
        delay = next_delay(&tick, stalls);
    }
}

fn request_pass(socket: &Path) -> Result<Option<EnterpriseReconcileReport>, String> {
    let stream = UnixStream::connect(socket).map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(REQUEST_TIMEOUT))
        .and_then(|()| stream.set_write_timeout(Some(REQUEST_TIMEOUT)))
        .map_err(|e| e.to_string())?;
    let envelope = RequestEnvelope {
        protocol_version: PROTOCOL_VERSION,
        request: Request::SharedBudget {
            shared_budget: SharedBudgetRequest::Reconcile {},
        },
    };
    wire::write_message(&stream, &envelope).map_err(|e| e.to_string())?;
    let reply: ResponseEnvelope =
        wire::read_message(BufReader::new(&stream)).map_err(|e| e.to_string())?;
    match reply.response {
        Response::SharedBudget(outcome) => match *outcome {
            SharedBudgetOutcome::Reconciled(report) => Ok(Some(*report)),
            SharedBudgetOutcome::NotConfigured => Ok(None),
            _ => Err("unexpected shared budget outcome".to_string()),
        },
        Response::Error { message } => Err(message),
        _ => Err("unexpected response kind".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_delay_doubles_per_stall_and_is_capped() {
        let config = TickConfig {
            interval: Duration::from_secs(60),
            max_backoff: Duration::from_secs(900),
        };
        let secs = |stalls| next_delay(&config, stalls).as_secs();
        assert_eq!((secs(0), secs(1), secs(2), secs(3)), (60, 120, 240, 480));
        assert_eq!((secs(4), secs(40), secs(u32::MAX)), (900, 900, 900));
    }

    #[test]
    fn jitter_only_lengthens_by_at_most_an_eighth() {
        let base = Duration::from_secs(80);
        for _ in 0..50 {
            let d = jittered(base);
            assert!((base..=base + Duration::from_secs(10)).contains(&d));
        }
    }
}
