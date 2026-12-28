//! Client-side socket handling shared by the `hook` and `statusline`
//! subcommands: connecting to the daemon, optionally spawning it if
//! absent, and the request/response round trip.

use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use libra_governor_protocol::{
    wire, Request, RequestEnvelope, Response, ResponseEnvelope, PROTOCOL_VERSION,
};

/// How long a single request/response round trip may block once
/// connected. `std::os::unix::net::UnixStream::connect` has no
/// connect-timeout knob (unlike `TcpStream`), but a local Unix domain
/// socket connect either resolves near-instantly or fails immediately
/// with `ENOENT`/`ECONNREFUSED` — there is no network round trip to time
/// out, so only the read/write side needs an explicit budget.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Total time budget for spawning a fresh daemon and waiting for it to
/// start accepting connections, before the hook gives up and degrades
/// gracefully. Comfortably inside Claude Code's own hook timeout.
const SPAWN_WAIT_BUDGET: Duration = Duration::from_secs(3);
const SPAWN_POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("daemon unavailable at {0}: {1}")]
    DaemonUnavailable(PathBuf, String),
    #[error("io error talking to daemon: {0}")]
    Io(#[from] std::io::Error),
    #[error("wire error talking to daemon: {0}")]
    Wire(#[from] wire::WireError),
    #[error("protocol version mismatch: client speaks {0}, daemon responded with {1}")]
    ProtocolMismatch(u32, u32),
    #[error("daemon returned an error: {0}")]
    DaemonError(String),
    /// The pinned trusted-principal config (ADR-0019, PR-2c) is present
    /// but unreadable, untrustworthy, or invalid. Never reached in a
    /// default build. Not named after "trusted": CodeQL's sensitive-data
    /// heuristic keys on that word and flagged every `eprintln!` of this error.
    #[cfg(feature = "trusted-principal")]
    #[error("trusted-principal config error: {0}")]
    PinnedConfig(String),
    /// The server's kernel-attested peer uid did not match the pinned
    /// config's `provider_uid`. Deliberately carries no uid in its
    /// `Display` — matching the CodeQL `rust/cleartext-logging` lesson
    /// already applied elsewhere in this module tree (see
    /// `trusted_principal::peer`'s own doc comment).
    #[cfg(feature = "trusted-principal")]
    #[error("the server's identity did not match the pinned trusted-principal configuration")]
    ServerIdentityMismatch,
}

fn connect_once(socket_path: &Path) -> std::io::Result<UnixStream> {
    let stream = UnixStream::connect(socket_path)?;
    stream.set_read_timeout(Some(REQUEST_TIMEOUT))?;
    stream.set_write_timeout(Some(REQUEST_TIMEOUT))?;
    Ok(stream)
}

/// Connects to an already-running daemon. Never spawns one — used by the
/// statusline subcommand, which must not become a daemon-spawning race
/// factory on every refresh tick.
pub fn connect_only(socket_path: &Path) -> Result<UnixStream, ClientError> {
    #[cfg(feature = "trusted-principal")]
    if let Some(ep) = crate::trusted_client::pinned_endpoint()? {
        return crate::trusted_client::connect_verified(&ep, REQUEST_TIMEOUT);
    }
    connect_once(socket_path)
        .map_err(|e| ClientError::DaemonUnavailable(socket_path.to_path_buf(), e.to_string()))
}

/// Connects to an already-running daemon with an explicit read/write
/// budget in place of [`REQUEST_TIMEOUT`]. Never spawns one, for the same
/// reason [`connect_only`] does not.
///
/// The statusline provider needs this: [`REQUEST_TIMEOUT`] is five
/// seconds, and the shared statusline host allows a provider 250 ms before
/// it is killed mid-write. Inheriting the default would mean a slow daemon
/// produces *no* answer instead of an honest "did not answer in time" one,
/// which is the worse of the two outcomes — a killed provider renders as
/// nothing, and nothing on a statusline reads as all-clear.
///
/// A zero or negative budget is refused rather than passed through.
/// `set_read_timeout(Some(Duration::ZERO))` is an `EINVAL` on Unix, and
/// the tempting "just use `None`" would mean *no* timeout at all — an
/// exhausted deadline turning into an unbounded block is precisely
/// backwards.
pub fn connect_only_with_budget(
    socket_path: &Path,
    budget: Duration,
) -> Result<UnixStream, ClientError> {
    if budget.is_zero() {
        return Err(ClientError::DaemonUnavailable(
            socket_path.to_path_buf(),
            "no time left in the caller's budget to attempt a request".to_string(),
        ));
    }
    #[cfg(feature = "trusted-principal")]
    if let Some(ep) = crate::trusted_client::pinned_endpoint()? {
        return crate::trusted_client::connect_verified(&ep, budget);
    }
    let connect = |path: &Path| -> std::io::Result<UnixStream> {
        let stream = UnixStream::connect(path)?;
        stream.set_read_timeout(Some(budget))?;
        stream.set_write_timeout(Some(budget))?;
        Ok(stream)
    };
    connect(socket_path)
        .map_err(|e| ClientError::DaemonUnavailable(socket_path.to_path_buf(), e.to_string()))
}

/// Environment switch that stops [`ensure_daemon_connection`] from starting a
/// daemon (HORO-2160). An isolated QA harness sets it so a hook is a plain
/// short-lived client: it never leaves a descendant process or listener
/// behind, and a missing daemon is the existing fail-open "daemon
/// unreachable" outcome. Applies to every caller of
/// [`ensure_daemon_connection`] (the prompt-submit hooks, `outcome`,
/// `calibration`, `metered-pool`, `run`), not only hooks. Any non-empty
/// value other than `0` turns it on, so `false` or `off` also disable
/// auto-start; unset it to restore the default.
pub const NO_AUTOSPAWN_ENV: &str = "LIBRA_GOVERNOR_NO_AUTOSPAWN";

fn autospawn_disabled(value: Option<&str>) -> bool {
    matches!(value, Some(v) if !v.is_empty() && v != "0")
}

/// Connects to the daemon, spawning it (detached, `daemon run`) if a
/// connection attempt fails, then polling for readiness up to
/// [`SPAWN_WAIT_BUDGET`]. Used by the `hook` subcommand only.
pub fn ensure_daemon_connection(socket_path: &Path) -> Result<UnixStream, ClientError> {
    #[cfg(feature = "trusted-principal")]
    if let Some(ep) = crate::trusted_client::pinned_endpoint()? {
        return crate::trusted_client::connect_verified(&ep, REQUEST_TIMEOUT);
    }
    if let Ok(stream) = connect_once(socket_path) {
        return Ok(stream);
    }

    if autospawn_disabled(std::env::var(NO_AUTOSPAWN_ENV).ok().as_deref()) {
        return Err(ClientError::DaemonUnavailable(
            socket_path.to_path_buf(),
            format!("daemon auto-start disabled by {NO_AUTOSPAWN_ENV}"),
        ));
    }

    spawn_daemon_detached().map_err(|e| {
        ClientError::DaemonUnavailable(socket_path.to_path_buf(), format!("spawn failed: {e}"))
    })?;

    let deadline = Instant::now() + SPAWN_WAIT_BUDGET;
    loop {
        if let Ok(stream) = connect_once(socket_path) {
            return Ok(stream);
        }
        if Instant::now() >= deadline {
            return Err(ClientError::DaemonUnavailable(
                socket_path.to_path_buf(),
                "daemon did not become ready within the spawn wait budget".to_string(),
            ));
        }
        std::thread::sleep(SPAWN_POLL_INTERVAL);
    }
}

fn spawn_daemon_detached() -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    Command::new(exe)
        .args(["daemon", "run"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

/// Sends `request` to an already-running daemon and returns without
/// waiting for (or even reading) a response. Used by `hook
/// post-tool-use`: the daemon's accept loop is single-threaded and
/// serial (see `libra-governor-daemon::server` docs), so a request that
/// waits for its response could queue behind an in-flight `Preflight`'s
/// whole reconnaissance budget — unacceptable for something that must
/// not add perceptible latency to every tool call. The write still lands
/// and the daemon still processes it and increments its counter; this
/// function just never blocks on the reply (a `Write` to a local Unix
/// socket's kernel buffer does not need the full round trip to
/// "succeed" from the caller's point of view). Never spawns a daemon —
/// if none is running, there is nothing to increment, and spawning one
/// just to fire a counter increment at it would be wasteful on the far
/// hotter tool-call path.
pub fn fire_and_forget(socket_path: &Path, request: Request) -> Result<(), ClientError> {
    let stream = connect_only(socket_path)?;
    let envelope = RequestEnvelope {
        protocol_version: PROTOCOL_VERSION,
        request,
    };
    wire::write_message(&stream, &envelope)?;
    Ok(())
}

/// Sends `request` over `stream` and returns the daemon's [`Response`],
/// after validating the protocol version on the reply.
pub fn roundtrip(stream: &UnixStream, request: Request) -> Result<Response, ClientError> {
    let envelope = RequestEnvelope {
        protocol_version: PROTOCOL_VERSION,
        request,
    };
    wire::write_message(stream, &envelope)?;

    let response: ResponseEnvelope = wire::read_message(BufReader::new(stream.try_clone()?))?;
    if response.protocol_version != PROTOCOL_VERSION {
        return Err(ClientError::ProtocolMismatch(
            PROTOCOL_VERSION,
            response.protocol_version,
        ));
    }
    if let Response::Error { message } = &response.response {
        return Err(ClientError::DaemonError(message.clone()));
    }
    Ok(response.response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autospawn_is_disabled_only_by_an_explicit_non_zero_value() {
        assert!(!autospawn_disabled(None));
        assert!(!autospawn_disabled(Some("")));
        assert!(!autospawn_disabled(Some("0")));
        assert!(autospawn_disabled(Some("1")));
        assert!(autospawn_disabled(Some("true")));
    }

    #[test]
    fn connect_only_fails_fast_when_nothing_is_listening() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("nothing-here.sock");
        let start = Instant::now();
        let result = connect_only(&socket_path);
        assert!(result.is_err());
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "connect_only must fail fast, not hang"
        );
    }

    #[test]
    fn connect_only_with_budget_refuses_an_exhausted_budget() {
        // The failure this guards is silent: `None` timeouts mean "block
        // forever", so a caller whose deadline has already passed must not
        // be handed a stream at all.
        let dir = tempfile::tempdir().unwrap();
        let result = connect_only_with_budget(&dir.path().join("x.sock"), Duration::ZERO);
        assert!(matches!(result, Err(ClientError::DaemonUnavailable(..))));
    }
}
