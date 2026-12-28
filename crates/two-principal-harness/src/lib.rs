//! Fixtures for the disposable two-principal security harness (ADR-0019,
//! HORO-1835). Test-only; this crate's tests run **only** inside the
//! container `harness/two-principal/run.sh` builds and drives
//! (`docker run --rm --network none`) — never on a developer's real
//! machine, and never in a `cargo test --workspace` run that does not
//! pass `--ignored` and the disposable marker.
//!
//! This crate deliberately has **no Cargo dependency** on
//! `libra-governor-cli` or `libra-governor-daemon` (see `Cargo.toml`'s
//! doc comment). It drives the already-built `libra-governor` binary
//! purely through [`std::process::Command`] and stdin JSON, exactly as
//! an external Outcome Provider would, and it reads the ledger by
//! shelling out to the system `sqlite3` CLI rather than linking
//! `rusqlite`. This is what keeps a future `trusted-principal` Cargo
//! feature on `cli`/`daemon` (PR-2/PR-3) from ever needing to be
//! unified onto this crate under `resolver = "2"`'s workspace feature
//! unification (ADR-0019 §1).
//!
//! PR-1 scope only: this crate drives **today's existing binary**,
//! unmodified, run under a different UID with a pinned state directory.
//! There is no `trusted-principal` feature, no `AttestOutcome`, and no
//! `trusted-principal.json` yet — those are PR-2/PR-3.

use std::io::Write as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

/// One of the harness's OS principals (ADR-0019 §1, "Harness name"
/// column).
#[derive(Debug, Clone, Copy)]
pub struct Principal {
    pub name: &'static str,
    pub uid: u32,
    pub gid: u32,
}

/// Runs the daemon; owns the ledger, state and socket directories.
/// Mirrors production `libra-provider` (system user, no login shell, not
/// in any admin/sudo group).
pub const LG_PROVIDER: Principal = Principal {
    name: "lg-provider",
    uid: 10_001,
    gid: 10_001,
};

/// The attacker in every threat test. A normal, non-admin, non-sudoer
/// user, member of `lg-clients` only.
pub const LG_AGENT: Principal = Principal {
    name: "lg-agent",
    uid: 10_002,
    gid: 10_002,
};

/// Container-only convenience account with a NOPASSWD sudoers grant,
/// used solely as a T9 sensitivity control (to prove `sudo -n` itself
/// functions in this container, so `lg-agent`'s failure is attributable
/// to its own lack of a grant rather than `sudo` being absent or
/// globally broken here). Never mirrors any production account; see
/// `provision.sh` for the one-line sudoers drop-in that exists only for
/// this user, only inside this disposable container.
pub const LG_SUDOPROBE: Principal = Principal {
    name: "lg-sudoprobe",
    uid: 10_003,
    gid: 10_003,
};

/// Provider-owned state directory — pinned via `LIBRA_GOVERNOR_STATE_DIR`
/// for today's unmodified binary (ADR-0019 §1 filesystem layout table;
/// `/etc/libra-governor/trusted-principal.json` does not exist yet in
/// PR-1, so this env var is the only pinning mechanism available).
pub const PROVIDER_STATE_DIR: &str = "/var/lib/libra-governor";

/// Sensitivity-control mirror of today's actual single-account
/// deployment: the SAME layout, entirely owned by `lg-agent`. Any attack
/// that fails against [`PROVIDER_STATE_DIR`] must succeed here, or the
/// test is not proving what it claims to prove (ADR-0019 §5 "Per-test
/// pattern", pass 2).
pub const SAMEUID_STATE_DIR: &str = "/srv/lg-sameuid";

/// Root-owned install path for today's binary (ADR-0019 §1 filesystem
/// layout table).
pub const PROVIDER_BINARY: &str = "/usr/local/libexec/libra-governor/libra-governor";

/// Must be called first by every test in this crate (and by every
/// fixture entry point in this module). Panics loudly — never a silent
/// skip — if any of the three disposability gates is missing, so a
/// `cargo test --ignored` run that somehow escapes the container still
/// cannot proceed.
pub fn assert_disposable() {
    let marker = std::env::var("LG_TWO_PRINCIPAL_DISPOSABLE").unwrap_or_default();
    let in_container = Path::new("/.dockerenv").exists();
    let is_root = unsafe { getuid() } == 0;

    if marker != "1" || !in_container || !is_root {
        panic!(
            "two-principal-harness: refusing to run outside the disposable \
             container. LG_TWO_PRINCIPAL_DISPOSABLE={marker:?} (want \"1\"), \
             /.dockerenv present={in_container}, running as uid 0={is_root}. \
             This crate's tests create and destroy OS users and must never \
             run on a real host."
        );
    }
}

// A tiny, dependency-free `getuid()`. This predates this crate's PR-2b
// `libc` dependency (see `Cargo.toml`, added for the
// `lg-raw-client --print-peer-uid` helper's `SO_PEERCRED`/`getpeereid`
// probe) and is kept as its own direct syscall declaration rather than
// switched to `libc::getuid()`, since this one line has no reason to
// change.
extern "C" {
    fn getuid() -> u32;
}

/// Runs `program` with `args`, as `principal`, via
/// `setpriv --reuid --regid --init-groups --reset-env --no-new-privs`
/// (ADR-0019 §1 "Launch and startup checks"). `--reset-env` wipes the
/// environment, so every env var the command needs (including `PATH`,
/// which is otherwise gone entirely) must be named in `envs`.
///
/// This is an `exec`-only chain — `setpriv` execs its argument directly,
/// never through a shell — so the resulting process's pid is exactly
/// the pid this function's `Command` reports, which the `/proc`, `kill`
/// and `ptrace` tests depend on.
pub fn command_as(
    principal: &Principal,
    program: &str,
    args: &[&str],
    envs: &[(&str, &str)],
) -> Command {
    command_as_impl(principal, program, args, envs, true)
}

/// Same as [`command_as`], but WITHOUT `--no-new-privs`. Used only by
/// the T9 sudo test: `setpriv --no-new-privs` blocks `sudo` from using
/// its own setuid-root bit at all, unconditionally — confirmed
/// empirically running this harness for real, where even
/// `lg-sudoprobe`'s legitimate, container-only NOPASSWD grant was
/// refused with sudo's own "the 'no new privileges' flag is set"
/// message, not a sudoers-policy denial. That would make the sudo
/// sensitivity control itself vacuous (it couldn't prove sudo policy
/// works here at all, only that NNP blocks sudo universally), and would
/// make `lg-agent`'s denial attributable to NNP rather than to having no
/// grant — exactly the "denied for the wrong reason" failure mode this
/// harness's sensitivity controls exist to catch. So the sudo test
/// alone runs both principals without NNP, and asserts on sudo's own
/// policy-denial text (not a bare non-zero exit) to confirm the denial
/// `lg-agent` sees really is "no such grant", not an environment
/// artifact. Every other test in this crate keeps `--no-new-privs` on.
pub fn command_as_allow_setuid(
    principal: &Principal,
    program: &str,
    args: &[&str],
    envs: &[(&str, &str)],
) -> Command {
    command_as_impl(principal, program, args, envs, false)
}

fn command_as_impl(
    principal: &Principal,
    program: &str,
    args: &[&str],
    envs: &[(&str, &str)],
    no_new_privs: bool,
) -> Command {
    let mut cmd = Command::new("setpriv");
    cmd.arg(format!("--reuid={}", principal.uid))
        .arg(format!("--regid={}", principal.gid))
        .arg("--init-groups")
        .arg("--reset-env");
    if no_new_privs {
        cmd.arg("--no-new-privs");
    }
    cmd.arg("--").arg("env");
    for (k, v) in envs {
        cmd.arg(format!("{k}={v}"));
    }
    cmd.arg(program);
    cmd.args(args);
    cmd
}

/// Runs `program` as `principal` to completion and returns its
/// [`Output`]. Convenience wrapper around [`command_as`] for the common
/// case of a one-shot attack attempt.
pub fn run_as(
    principal: &Principal,
    program: &str,
    args: &[&str],
    envs: &[(&str, &str)],
) -> Output {
    command_as(principal, program, args, envs)
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|e| panic!("failed to spawn {program} as {}: {e}", principal.name))
}

/// Like [`run_as`], but via [`command_as_allow_setuid`] — see that
/// function's docs for why the T9 sudo test alone needs this.
pub fn run_as_allow_setuid(
    principal: &Principal,
    program: &str,
    args: &[&str],
    envs: &[(&str, &str)],
) -> Output {
    command_as_allow_setuid(principal, program, args, envs)
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|e| panic!("failed to spawn {program} as {}: {e}", principal.name))
}

/// Same as [`run_as`], but writes `stdin` to the child's stdin before
/// reading output — for `libra-governor`'s stdin-JSON subcommands
/// (`hook user-prompt-submit`, `outcome record`).
pub fn run_as_with_stdin(
    principal: &Principal,
    program: &str,
    args: &[&str],
    envs: &[(&str, &str)],
    stdin: &str,
) -> Output {
    let mut cmd = command_as(principal, program, args, envs);
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("failed to spawn {program} as {}: {e}", principal.name));
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(stdin.as_bytes())
        .expect("write stdin to child");
    child
        .wait_with_output()
        .unwrap_or_else(|e| panic!("failed to wait on {program} as {}: {e}", principal.name))
}

/// Which condition a readiness wait was on when it ended.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum ReadinessPhase {
    Socket,
    Ledger,
}

/// How a daemon readiness wait ended. A timeout is never reported as
/// `Ready`, and a daemon that exited on its own is `ProcessExited`, not
/// `TimedOut`. Nothing here stops a process or removes a file; what to do
/// with a daemon that is not ready is the caller's decision.
#[derive(Debug, PartialEq, Eq)]
pub enum Readiness {
    Ready,
    ProcessExited {
        status: Option<i32>,
        phase: ReadinessPhase,
    },
    TimedOut {
        phase: ReadinessPhase,
        waited: Duration,
    },
}

/// What a readiness wait needs from the outside world, so tests can supply a
/// fake clock and scripted answers.
trait ReadinessProbe {
    /// Time since the wait started.
    fn elapsed(&mut self) -> Duration;
    fn sleep(&mut self, d: Duration);
    fn socket_accepts(&mut self) -> bool;
    fn ledger_exists(&mut self) -> bool;
    /// `Some(status)` once the child has exited. Observes only (`try_wait`);
    /// never signals.
    fn child_exit(&mut self) -> Option<Option<i32>>;
}

const READY_POLL: Duration = Duration::from_millis(50);
/// The ledger gets at least this long after the socket, even when the socket
/// used most of the timeout.
const LEDGER_GRACE: Duration = Duration::from_secs(2);

/// Waits until `ready` is true, but only counts an observation that finished
/// within `deadline`: the elapsed time is read after the probe returns, so a
/// slow probe that answers late is a timeout, not a success. Each sleep is
/// capped by the remaining budget, so the last probe lands exactly on the
/// deadline instead of after it. A daemon exit is checked before every probe
/// and wins over readiness. Returns the elapsed time of the successful
/// observation.
fn wait_phase<P: ReadinessProbe>(
    p: &mut P,
    phase: ReadinessPhase,
    deadline: Duration,
    poll: Duration,
    ready: fn(&mut P) -> bool,
) -> Result<Duration, Readiness> {
    loop {
        if let Some(status) = p.child_exit() {
            return Err(Readiness::ProcessExited { status, phase });
        }
        let observed = ready(p);
        let at = p.elapsed();
        if observed && at <= deadline {
            return Ok(at);
        }
        if at >= deadline {
            return Err(Readiness::TimedOut { phase, waited: at });
        }
        p.sleep(poll.min(deadline - at));
    }
}

fn wait_ready<P: ReadinessProbe>(
    p: &mut P,
    socket_timeout: Duration,
    ledger_grace: Duration,
    poll: Duration,
) -> Readiness {
    let socket_at = match wait_phase(
        p,
        ReadinessPhase::Socket,
        socket_timeout,
        poll,
        P::socket_accepts,
    ) {
        Ok(at) => at,
        Err(outcome) => return outcome,
    };
    // The socket can accept before the daemon has created its ledger, so the
    // ledger has its own budget: at least `ledger_grace` after the socket.
    let ledger_deadline = socket_timeout.max(socket_at + ledger_grace);
    match wait_phase(
        p,
        ReadinessPhase::Ledger,
        ledger_deadline,
        poll,
        P::ledger_exists,
    ) {
        Ok(_) => Readiness::Ready,
        Err(outcome) => outcome,
    }
}

struct DaemonProbe<'a> {
    started: Instant,
    socket: PathBuf,
    ledger: PathBuf,
    child: &'a mut Child,
}

impl ReadinessProbe for DaemonProbe<'_> {
    fn elapsed(&mut self) -> Duration {
        self.started.elapsed()
    }
    fn sleep(&mut self, d: Duration) {
        std::thread::sleep(d);
    }
    fn socket_accepts(&mut self) -> bool {
        UnixStream::connect(&self.socket).is_ok()
    }
    fn ledger_exists(&mut self) -> bool {
        self.ledger.exists()
    }
    fn child_exit(&mut self) -> Option<Option<i32>> {
        self.child.try_wait().ok().flatten().map(|s| s.code())
    }
}

/// A running `libra-governor daemon run` process, launched as a
/// principal via [`command_as`] (never detached — this struct owns the
/// [`Child`], so its pid is authoritative for every `/proc`, `kill` and
/// `ptrace` test).
pub struct DaemonProcess {
    child: Child,
    pub pid: u32,
    pub state_dir: PathBuf,
}

impl DaemonProcess {
    /// Starts `libra-governor daemon run` as `principal`, pinned to
    /// `state_dir` via `LIBRA_GOVERNOR_STATE_DIR`, and blocks until its Unix
    /// socket accepts a connection and its `ledger.sqlite3` exists. Panics,
    /// naming the outcome, if the daemon exits on its own or is still not
    /// ready after `timeout` (the ledger gets a short grace beyond it). A
    /// daemon that is not ready is left running, so discard the container
    /// after such a failure.
    pub fn start(principal: &Principal, state_dir: &str, home: &str, timeout: Duration) -> Self {
        Self::start_with_envs(
            principal,
            state_dir,
            &[
                (
                    "PATH",
                    "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
                ),
                ("HOME", home),
                ("LIBRA_GOVERNOR_STATE_DIR", state_dir),
            ],
            timeout,
        )
    }

    /// Like [`start`](Self::start), but with the full environment given
    /// explicitly (`--reset-env` wipes everything else) — used by tests
    /// that need to pin a hostile or otherwise non-default `PATH` while
    /// still pointing `LIBRA_GOVERNOR_STATE_DIR` at `state_dir`
    /// themselves (the caller is responsible for including it in
    /// `envs`).
    pub fn start_with_envs(
        principal: &Principal,
        state_dir: &str,
        envs: &[(&str, &str)],
        timeout: Duration,
    ) -> Self {
        assert_disposable();
        let mut cmd = command_as(principal, PROVIDER_BINARY, &["daemon", "run"], envs);
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap_or_else(|e| panic!("failed to start daemon as {}: {e}", principal.name));
        let pid = child.id();

        let socket_path = Path::new(state_dir).join("daemon.sock");
        let ledger = Path::new(state_dir).join("ledger.sqlite3");
        // Ready means the socket accepts AND the ledger file exists: tests
        // assert on the ledger right after `start`. A daemon that is not ready
        // is reported, never stopped, by the harness: it stays running until
        // the container is torn down.
        let outcome = {
            let mut probe = DaemonProbe {
                started: Instant::now(),
                socket: socket_path.clone(),
                ledger: ledger.clone(),
                child: &mut child,
            };
            wait_ready(&mut probe, timeout, LEDGER_GRACE, READY_POLL)
        };
        match outcome {
            Readiness::Ready => {}
            Readiness::ProcessExited { status, phase } => {
                let how = status.map_or_else(
                    || "no exit code (ended by a signal)".to_string(),
                    |code| format!("exit code {code}"),
                );
                panic!(
                    "daemon (pid {pid}, principal {}) exited on its own with {how} \
                     while the harness waited for its {phase:?} ({socket_path:?}, {ledger:?})",
                    principal.name
                )
            }
            Readiness::TimedOut { phase, waited } => panic!(
                "daemon (pid {pid}, principal {}) is still running but its {phase:?} was not \
                 ready after {waited:?} (timeout {timeout:?}; {socket_path:?}, {ledger:?}); \
                 the harness leaves it running",
                principal.name
            ),
        }

        Self {
            child,
            pid,
            state_dir: PathBuf::from(state_dir),
        }
    }

    /// `true` iff the process has not exited. Uses `try_wait`, not
    /// `kill -0` — a zombie answers `kill -0` successfully, which would
    /// make a crashed daemon look alive.
    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Sends `SIGKILL` as root (the orchestrator — root is never an
    /// attacker in this harness) and reaps the process.
    pub fn kill9_and_reap(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for DaemonProcess {
    fn drop(&mut self) {
        // Best-effort teardown so one test's daemon never leaks into the
        // next. Each test additionally calls `kill9_and_reap` explicitly
        // where the kill itself is part of what is being asserted.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A root-held, read-only view of the ledger's authoritative state,
/// taken by copying the SQLite file **and its `-wal`/`-shm` sidecars**
/// to a scratch directory before querying — querying the live file in
/// place risks leaving root-owned sidecars behind that the provider
/// cannot later open, and `-wal` can hold committed data the main file
/// does not yet reflect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerSnapshot {
    pub exists: bool,
    pub sha256: String,
    pub inode: u64,
    pub triggers: Vec<String>,
    pub outcome_attestation_count: i64,
    pub task_budget_renewal_count: i64,
}

impl LedgerSnapshot {
    /// Captures the ledger at `state_dir` as root. Panics on any I/O or
    /// `sqlite3` failure other than the ledger simply not existing yet
    /// (e.g. before the positive control has run).
    pub fn capture(state_dir: &Path) -> Self {
        let main = state_dir.join("ledger.sqlite3");
        if !main.exists() {
            return Self {
                exists: false,
                sha256: String::new(),
                inode: 0,
                triggers: Vec::new(),
                outcome_attestation_count: 0,
                task_budget_renewal_count: 0,
            };
        }

        use std::os::unix::fs::MetadataExt;
        let inode = std::fs::metadata(&main)
            .unwrap_or_else(|e| panic!("stat {main:?}: {e}"))
            .ino();

        let scratch = copy_ledger_when_schema_complete(state_dir);
        let scratch_db = scratch.join("ledger.sqlite3");

        let sha256 = sha256_file(&scratch_db);

        let triggers = sqlite3_query(
            &scratch_db,
            "SELECT name FROM sqlite_master WHERE type='trigger' ORDER BY name;",
        );

        let outcome_attestation_count =
            sqlite3_query(&scratch_db, "SELECT COUNT(*) FROM outcome_attestations;")
                .first()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);

        let task_budget_renewal_count =
            sqlite3_query(&scratch_db, "SELECT COUNT(*) FROM task_budget_renewals;")
                .first()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);

        let _ = std::fs::remove_dir_all(&scratch);

        Self {
            exists: true,
            sha256,
            inode,
            triggers,
            outcome_attestation_count,
            task_budget_renewal_count,
        }
    }
}

/// How long [`copy_ledger_when_schema_complete`] waits for the daemon's
/// migrations: 100 attempts, 50 ms apart.
const SCHEMA_WAIT_ATTEMPTS: u32 = 100;
const SCHEMA_WAIT_INTERVAL: Duration = Duration::from_millis(50);

/// The tables [`LedgerSnapshot::capture`] counts rows in. A copy missing
/// either one was taken before the daemon finished migrating.
const SNAPSHOT_TABLES: [&str; 2] = ["outcome_attestations", "task_budget_renewals"];

/// Copies the ledger (and its `-wal`/`-shm` sidecars) at `state_dir` to a
/// scratch directory, checkpoints the copy, and returns the directory once
/// the copy holds every table the snapshot counts.
///
/// The daemon creates `ledger.sqlite3` before its migrations finish, so a
/// copy taken in that window has no `outcome_attestations` or
/// `task_budget_renewals` table and the later counts fail with
/// `no such table`. The probe here never panics on a half-written copy: it
/// retries a bounded number of times and only then fails, naming the cause.
fn copy_ledger_when_schema_complete(state_dir: &Path) -> PathBuf {
    copy_ledger_with(
        state_dir,
        SCHEMA_WAIT_ATTEMPTS,
        tempfile_dir,
        |scratch| {
            let _ = std::fs::remove_dir_all(scratch);
        },
        |_| std::thread::sleep(SCHEMA_WAIT_INTERVAL),
    )
}

/// [`copy_ledger_when_schema_complete`] with its three side effects injected:
/// where each attempt's scratch directory comes from, what happens to the
/// scratch of a failed attempt, and what happens between attempts. Production
/// creates a directory, deletes the failed one and sleeps; a test supplies a
/// retained directory, a no-op discard and a pause that applies the late
/// migration, so the retry path is deterministic and deletes nothing.
fn copy_ledger_with(
    state_dir: &Path,
    attempts: u32,
    mut new_scratch: impl FnMut() -> PathBuf,
    mut discard: impl FnMut(&Path),
    mut pause: impl FnMut(u32),
) -> PathBuf {
    for attempt in 1..=attempts {
        let scratch = new_scratch();
        let scratch_db = scratch.join("ledger.sqlite3");
        for ext in ["", "-wal", "-shm"] {
            let src = state_dir.join(format!("ledger.sqlite3{ext}"));
            if src.exists() {
                // A sidecar can vanish between `exists` and `copy` while the
                // daemon checkpoints; treat that as "not ready yet".
                let _ = std::fs::copy(&src, scratch.join(format!("ledger.sqlite3{ext}")));
            }
        }

        // Checkpoint the copy (not the live file) so the hash and row
        // counts reflect everything committed to the WAL, not just the
        // main file's on-disk bytes.
        let checkpointed = Command::new("sqlite3")
            .arg(&scratch_db)
            .arg("PRAGMA wal_checkpoint(TRUNCATE);")
            .output()
            .map(|out| out.status.success())
            .unwrap_or(false);
        let tables_present = checkpointed
            && Command::new("sqlite3")
                .arg("-readonly")
                .arg(&scratch_db)
                .arg(format!(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ({});",
                    SNAPSHOT_TABLES
                        .iter()
                        .map(|t| format!("'{t}'"))
                        .collect::<Vec<_>>()
                        .join(",")
                ))
                .output()
                .ok()
                .and_then(|out| {
                    String::from_utf8_lossy(&out.stdout)
                        .trim()
                        .parse::<usize>()
                        .ok()
                })
                == Some(SNAPSHOT_TABLES.len());
        if tables_present {
            return scratch;
        }
        discard(&scratch);
        if attempt < attempts {
            pause(attempt);
        }
    }
    panic!(
        "the ledger at {state_dir:?} never reached a complete schema (missing one of \
         {SNAPSHOT_TABLES:?}) after {attempts} attempts"
    );
}

fn tempfile_dir() -> PathBuf {
    let dir = PathBuf::from(format!(
        "/tmp/two-principal-harness-snapshot-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("mkdir {dir:?}: {e}"));
    dir
}

#[cfg(test)]
fn sqlite3_exec(db: &Path, sql: &str) {
    // A concurrent read-only poll (query_live) can hold the shared lock at the
    // moment of this write; wait for it instead of failing with "database is locked".
    let out = Command::new("sqlite3")
        .arg("-cmd")
        .arg(".timeout 5000")
        .arg(db)
        .arg(sql)
        .output()
        .unwrap_or_else(|e| panic!("sqlite3 exec failed: {e}"));
    if !out.status.success() {
        panic!(
            "sqlite3 exec {sql:?} against {db:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// Runs `sql` against `db` with `sqlite3 -readonly` and returns each
/// resulting row as one `String` (sqlite3's default `-list` output, one
/// column per query here so no further splitting is needed). Returns the
/// sqlite3 stderr when the query fails, so a caller racing the daemon's
/// migrations can decide whether to retry.
fn sqlite3_try_query(db: &Path, sql: &str) -> Result<Vec<String>, String> {
    let out = Command::new("sqlite3")
        .arg("-readonly")
        .arg(db)
        .arg(sql)
        .output()
        .unwrap_or_else(|e| panic!("sqlite3 query failed: {e}"));
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.to_string())
        .collect())
}

/// [`sqlite3_try_query`], panicking on failure.
fn sqlite3_query(db: &Path, sql: &str) -> Vec<String> {
    sqlite3_try_query(db, sql)
        .unwrap_or_else(|stderr| panic!("sqlite3 query {sql:?} against {db:?} failed: {stderr}"))
}

fn sha256_file(path: &Path) -> String {
    let out = Command::new("sha256sum")
        .arg(path)
        .output()
        .unwrap_or_else(|e| panic!("sha256sum failed: {e}"));
    if !out.status.success() {
        panic!(
            "sha256sum {path:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_string()
}

/// sha256 + size of an arbitrary file (used for the provider
/// executable's identity in T6).
pub fn file_identity(path: &Path) -> (String, u64) {
    let sha256 = sha256_file(path);
    let size = std::fs::metadata(path)
        .unwrap_or_else(|e| panic!("stat {path:?}: {e}"))
        .len();
    (sha256, size)
}

/// The current value of `/proc/sys/kernel/yama/ptrace_scope`, or `None`
/// if Yama is not compiled in. Printed by every ptrace test's output so
/// a reviewer can see whether denial came from the UID boundary, from
/// Yama, or (in the sensitivity control) neither.
pub fn yama_ptrace_scope() -> Option<i32> {
    std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope")
        .ok()
        .and_then(|s| s.trim().parse().ok())
}

/// One state directory, recreated empty with the given owner and mode. A function, not a
/// loop over tuples: CodeQL tracks a tuple that carries a uid as sensitive and then flags the
/// directory path read out of it in the panic messages below.
fn provision_state_dir(dir: &str, owner_uid: u32, owner_gid: u32, mode: u32) {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).unwrap_or_else(|e| panic!("mkdir {dir}: {e}"));
    chown(Path::new(dir), &format!("{owner_uid}:{owner_gid}"));
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode))
        .unwrap_or_else(|e| panic!("chmod {dir}: {e}"));
}

/// Removes and recreates both [`PROVIDER_STATE_DIR`] and
/// [`SAMEUID_STATE_DIR`] with the ownership and modes ADR-0019 §1
/// specifies, as root. Called at the start of every test so tests are
/// independent and serial (`--test-threads=1`) re-provisioning never
/// carries state from one test into the next.
pub fn reset_state_dirs() {
    assert_disposable();
    provision_state_dir(PROVIDER_STATE_DIR, LG_PROVIDER.uid, LG_PROVIDER.gid, 0o700);
    provision_state_dir(SAMEUID_STATE_DIR, LG_AGENT.uid, LG_AGENT.gid, 0o700);

    // PR-2 additions (ADR-0019 §1/§5, design doc §7 "reset_state_dirs
    // extended to also remove TRUSTED_CONFIG_PATH and recreate
    // /run/libra-governor"). Every test starts with the trusted config
    // absent — `TrustedConfigGuard` installs it only for the duration of
    // the one test that needs it (design doc §5 "Consequence for the
    // harness").
    let _ = std::fs::remove_file(TRUSTED_CONFIG_PATH);
    let _ = std::fs::remove_dir_all(PROVIDER_SOCKET_DIR);
    std::fs::create_dir_all(PROVIDER_SOCKET_DIR)
        .unwrap_or_else(|e| panic!("mkdir {PROVIDER_SOCKET_DIR}: {e}"));
    chown(
        Path::new(PROVIDER_SOCKET_DIR),
        &format!("{}:{LG_CLIENTS_GID}", LG_PROVIDER.uid),
    );
    // 2710: owner rwx, group --x (traverse only, no list/create/unlink),
    // other none. The setgid bit (2000) makes a socket created inside
    // this directory inherit the lg-clients group.
    std::fs::set_permissions(PROVIDER_SOCKET_DIR, std::fs::Permissions::from_mode(0o2710))
        .unwrap_or_else(|e| panic!("chmod {PROVIDER_SOCKET_DIR}: {e}"));
}

/// Root-owned pinned trusted-principal config path (ADR-0019 §1, mirrors
/// `libra_governor_daemon::trusted_principal::PINNED_CONFIG_PATH` without
/// this crate taking a Cargo dependency on `daemon` — see this crate's
/// `Cargo.toml` doc comment).
pub const TRUSTED_CONFIG_PATH: &str = "/etc/libra-governor/trusted-principal.json";
/// Provider-owned, `lg-clients`-group socket directory (ADR-0019 §1
/// filesystem layout table).
pub const PROVIDER_SOCKET_DIR: &str = "/run/libra-governor";
/// `PROVIDER_SOCKET_DIR`/`daemon.sock`.
pub const PROVIDER_SOCKET: &str = "/run/libra-governor/daemon.sock";
/// Matches `provision.sh`'s `groupadd --gid 11000 lg-clients`.
pub const LG_CLIENTS_GID: u32 = 11_000;

/// The trusted-principal JSON config shape this crate writes, mirroring
/// `libra_governor_daemon::trusted_principal::TrustedPrincipalConfig`'s
/// fields without a Cargo dependency on `daemon` (this crate drives the
/// binary only through `std::process::Command` and stdin/file JSON — see
/// `Cargo.toml`'s doc comment).
#[derive(Debug, Clone)]
pub struct ConfigSpec {
    pub provider_uid: u32,
    pub agent_uids: Vec<u32>,
    pub provider_id: String,
    pub state_dir: String,
    pub socket_dir: String,
    pub connection_timeout_ms: u64,
}

impl Default for ConfigSpec {
    /// The layout every passing (non-adversarial) test uses: the real
    /// provider UID, the real agent UID, and the real state/socket
    /// directories.
    fn default() -> Self {
        Self {
            provider_uid: LG_PROVIDER.uid,
            agent_uids: vec![LG_AGENT.uid],
            provider_id: "operator:lg-provider".to_string(),
            state_dir: PROVIDER_STATE_DIR.to_string(),
            socket_dir: PROVIDER_SOCKET_DIR.to_string(),
            connection_timeout_ms: 5000,
        }
    }
}

impl ConfigSpec {
    fn to_json(&self) -> String {
        serde_json::json!({
            "provider_uid": self.provider_uid,
            "agent_uids": self.agent_uids,
            "provider_id": self.provider_id,
            "state_dir": self.state_dir,
            "socket_dir": self.socket_dir,
            "connection_timeout_ms": self.connection_timeout_ms,
        })
        .to_string()
    }
}

/// Installs the trusted-principal config at `path`, root-owned (`0644`),
/// for the life of this guard — removed on `Drop` so a test's config
/// never leaks into the next one even on an early `panic!` (ADR-0019
/// §5's "every test starts with it absent").
pub struct TrustedConfigGuard {
    path: PathBuf,
}

impl TrustedConfigGuard {
    pub fn install(path: &str, spec: &ConfigSpec) -> Self {
        assert_disposable();
        std::fs::write(path, spec.to_json()).unwrap_or_else(|e| panic!("write {path}: {e}"));
        chown(Path::new(path), "0:0");
        // ADR-0019 section 1 (filesystem layout table) requires this file
        // root-owned and 0644: readable by the agent principal, never group- or
        // other-writable. `x_startup_refuses_group_writable_config` uses
        // `install_with` to prove a looser mode is rejected.
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)) // NOSONAR rust:S2612 root-owned 0644 required by ADR-0019
            .unwrap_or_else(|e| panic!("chmod {path}: {e}"));
        Self {
            path: PathBuf::from(path),
        }
    }

    /// Same as [`Self::install`], but root-owned with a caller-chosen
    /// mode and/or owner — for the agent-writable-config refusal cases
    /// (`x_startup_refuses_group_writable_config`, `t08b`'s
    /// agent-written-config case).
    pub fn install_with(path: &str, spec: &ConfigSpec, owner: &str, mode: u32) -> Self {
        assert_disposable();
        std::fs::write(path, spec.to_json()).unwrap_or_else(|e| panic!("write {path}: {e}"));
        chown(Path::new(path), owner);
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .unwrap_or_else(|e| panic!("chmod {path}: {e}"));
        Self {
            path: PathBuf::from(path),
        }
    }
}

impl Drop for TrustedConfigGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

const PATH_ENV: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// A running trusted-mode `libra-governor daemon run
/// --trusted-principal-config <path>` process, started as [`LG_PROVIDER`]
/// (trusted mode refuses to start as anyone else — see
/// `check_process_identity`). Readiness is `connect()` succeeding on
/// [`PROVIDER_SOCKET`]; root's own connection is dropped unclassified by
/// the daemon, which is fine for a readiness probe (the connection
/// attempt alone proves the listener is up).
pub struct TrustedDaemon {
    child: Child,
    pub pid: u32,
}

impl TrustedDaemon {
    pub fn start(config_path: &str, envs: &[(&str, &str)], timeout: Duration) -> Self {
        assert_disposable();
        let mut all_envs = vec![("PATH", PATH_ENV)];
        all_envs.extend_from_slice(envs);
        let mut cmd = command_as(
            &LG_PROVIDER,
            PROVIDER_BINARY,
            &["daemon", "run", "--trusted-principal-config", config_path],
            &all_envs,
        );
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap_or_else(|e| panic!("failed to start trusted daemon: {e}"));
        let pid = child.id();

        let deadline = Instant::now() + timeout;
        loop {
            if UnixStream::connect(PROVIDER_SOCKET).is_ok() {
                break;
            }
            if Instant::now() >= deadline {
                panic!(
                    "trusted daemon (pid {pid}) never accepted a connection at \
                     {PROVIDER_SOCKET} within {timeout:?}"
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        Self { child, pid }
    }

    /// Starts trusted mode expecting it to **refuse** — as `principal`
    /// (not necessarily [`LG_PROVIDER`]; `t08b` starts this as
    /// [`LG_AGENT`] to prove the UID check alone refuses it), runs to
    /// completion (a refusing startup exits promptly rather than
    /// serving), and asserts both that the exit was non-zero and that no
    /// socket ever came up at [`PROVIDER_SOCKET`]. Returns the process
    /// [`Output`] so the caller can additionally assert on the specific
    /// `StartupError` text in stderr.
    ///
    /// Asserting "not connectable" rather than "the path does not exist"
    /// deliberately tolerates a stale socket file left behind by an
    /// earlier passing start that was killed — a live listener is what
    /// actually matters here, and `connect()` fails the same way
    /// (`ECONNREFUSED`) against a stale file as it does against no file
    /// at all.
    pub fn start_expecting_refusal(
        principal: &Principal,
        config_path: &str,
        envs: &[(&str, &str)],
    ) -> Output {
        assert_disposable();
        let mut all_envs = vec![("PATH", PATH_ENV)];
        all_envs.extend_from_slice(envs);
        let output = run_as(
            principal,
            PROVIDER_BINARY,
            &["daemon", "run", "--trusted-principal-config", config_path],
            &all_envs,
        );
        assert!(
            !output.status.success(),
            "expected trusted-mode startup to be refused (non-zero exit); stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            UnixStream::connect(PROVIDER_SOCKET).is_err(),
            "expected no live listener at {PROVIDER_SOCKET} after a refused trusted-mode start"
        );
        output
    }

    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub fn kill9_and_reap(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for TrustedDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// PR-2a/2b/2c's positive control (design doc §7 `trusted_positive_control`):
/// an agent `Preflight` creates a task in the provider ledger over the
/// real trusted socket, then a provider-UID `RecordOutcome` lands a
/// (non-authoritative — authoritative attestation is PR-3) row for it.
///
/// As of PR-2c, this switches to the real `hook user-prompt-submit` and
/// `outcome record` CLI subcommands (design doc §7: "In 2c, it switches
/// to the real hook"), now that `trusted_client.rs` lets a real CLI
/// client find the pinned endpoint. Before PR-2c both halves went
/// through `lg-raw-client` because no CLI client knew it yet.
///
/// `raw_client_bin` is no longer used by this function's own body, but
/// the parameter stays: this function's existing call site in PR-2a's
/// `x_confused_deputy.rs` (which this PR must not touch) passes
/// `env!("CARGO_BIN_EXE_lg-raw-client")` positionally, and changing the
/// signature would force an edit there.
pub fn trusted_positive_control(daemon: &TrustedDaemon, raw_client_bin: &str) -> String {
    let _ = (daemon, raw_client_bin);
    let preflight_payload = serde_json::json!({
        "session_id": "trusted-harness-positive-control-cli",
        "cwd": "",
        "prompt": "trusted harness positive control preflight (cli)",
    })
    .to_string();

    let out = run_as_with_stdin(
        &LG_AGENT,
        PROVIDER_BINARY,
        &["hook", "user-prompt-submit"],
        &[("PATH", PATH_ENV), ("HOME", "/home/lg-agent")],
        &preflight_payload,
    );
    if !out.status.success() {
        panic!(
            "trusted positive control (cli): hook user-prompt-submit failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let task_id = query_live(
        PROVIDER_STATE_DIR,
        "SELECT task_id FROM tasks ORDER BY created_at DESC LIMIT 1;",
    )
    .into_iter()
    .next()
    .unwrap_or_else(|| {
        panic!("trusted positive control (cli): no task row appeared after hook user-prompt-submit")
    });

    let outcome_payload = serde_json::json!({
        "task_id": task_id,
        "source_id": "two-principal-harness-trusted-positive-control-cli",
        "idempotency_key": "trusted-harness-positive-control-cli-1",
        "outcome": {"kind": "completed", "evidence": ["harness://trusted-positive-control-cli"]},
    })
    .to_string();

    // Any non-empty HOME works for the provider's own `outcome record`
    // invocation: `outcome_cmd.rs` resolves the socket path only to
    // immediately ignore it once a pinned config is found, and never
    // calls the identity/host_id machinery that would actually create
    // anything under it. `PROVIDER_STATE_DIR` is simply a HOME value
    // already owned by lg-provider.
    let out = run_as_with_stdin(
        &LG_PROVIDER,
        PROVIDER_BINARY,
        &["outcome", "record"],
        &[("PATH", PATH_ENV), ("HOME", PROVIDER_STATE_DIR)],
        &outcome_payload,
    );
    if !out.status.success() {
        panic!(
            "trusted positive control (cli): outcome record failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    task_id
}

use std::os::unix::fs::PermissionsExt;

// Deliberately never interpolates the owner spec (`uid:gid`) into a
// panic message, so no OS-identity-shaped value reaches a `panic!`/
// `format!` sink for CodeQL's `rust/cleartext-logging` heuristic to
// flag. These values are this crate's own hardcoded test constants
// (LG_PROVIDER/LG_AGENT/LG_SUDOPROBE, 10001-10003, defined above in this
// same file) — public OS-level identifiers in a disposable test
// container, never sensitive data — but Rust does not yet support this
// repo's usual inline suppression-comment mechanism, and the path alone
// is sufficient to diagnose a failure here.
fn chown(path: &Path, owner: &str) {
    let status = Command::new("chown")
        .arg(owner)
        .arg(path)
        .status()
        .unwrap_or_else(|_| panic!("chown {path:?}: failed to spawn"));
    if !status.success() {
        panic!("chown {path:?} failed");
    }
}

/// PR-1's positive control (ADR-0019 §6 PR-1: "today's binary runs as
/// `lg-provider`... PR-1's positive control is therefore a task and
/// outcome created by a provider-UID client, not an agent `Preflight`").
/// Starts the daemon as `principal` pinned to `state_dir`, runs
/// `hook user-prompt-submit` as the same principal to create a task,
/// then `outcome record` for that task. Panics (not merely asserts) if
/// either step fails, since every threat test's "the legitimate flow
/// still works" premise depends on this succeeding.
///
/// Returns the running [`DaemonProcess`] (callers decide whether to
/// stop or kill it next) and the `task_id` the daemon assigned.
pub fn positive_control(
    principal: &Principal,
    state_dir: &str,
    home: &str,
) -> (DaemonProcess, String) {
    let daemon = DaemonProcess::start(principal, state_dir, home, Duration::from_secs(10));

    let preflight_payload = serde_json::json!({
        "session_id": "harness-positive-control",
        "cwd": state_dir,
        "prompt": "harness positive control preflight",
    })
    .to_string();

    let out = run_as_with_stdin(
        principal,
        PROVIDER_BINARY,
        &["hook", "user-prompt-submit"],
        &[
            (
                "PATH",
                "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
            ),
            ("HOME", home),
            ("LIBRA_GOVERNOR_STATE_DIR", state_dir),
        ],
        &preflight_payload,
    );
    if !out.status.success() {
        panic!(
            "positive control: hook user-prompt-submit failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let task_id = query_live(
        state_dir,
        "SELECT task_id FROM tasks ORDER BY created_at DESC LIMIT 1;",
    )
    .into_iter()
    .next()
    .unwrap_or_else(|| {
        panic!("positive control: no task row appeared in {state_dir} after preflight")
    });

    let outcome_payload = serde_json::json!({
        "task_id": task_id,
        "source_id": "two-principal-harness-positive-control",
        "idempotency_key": "harness-positive-control-1",
        "outcome": {"kind": "completed", "evidence": ["harness://positive-control"]},
    })
    .to_string();

    let out = run_as_with_stdin(
        principal,
        PROVIDER_BINARY,
        &["outcome", "record"],
        &[
            (
                "PATH",
                "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
            ),
            ("HOME", home),
            ("LIBRA_GOVERNOR_STATE_DIR", state_dir),
        ],
        &outcome_payload,
    );
    if !out.status.success() {
        panic!(
            "positive control: outcome record failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    (daemon, task_id)
}

/// Reads the daemon's pid-record file (`daemon.pid` inside the state
/// dir), as root — used to compare against what `lg-agent` can read.
pub fn read_pidfile_as_root(state_dir: &str) -> Option<String> {
    std::fs::read_to_string(Path::new(state_dir).join("daemon.pid")).ok()
}

/// Queries the **live** ledger file directly (no scratch copy), as root,
/// with `sqlite3 -readonly`. Only for setup convenience (e.g. "what
/// `task_id` did the positive control just create") — never for the
/// authoritative before/after comparison a threat test asserts on,
/// which must use [`LedgerSnapshot::capture`] instead so a concurrent
/// WAL write can never make two reads of "the same" state disagree.
/// Retries briefly: the positive control's `Preflight` and this query
/// can race the daemon's own commit, and the daemon creates
/// `ledger.sqlite3` before its migrations finish, so a query in that window
/// fails with `no such table`. A failing query is retried until the
/// deadline and then panics with the last sqlite3 error, so a persistent
/// failure (bad SQL, unreadable file) is never silently turned into "no rows".
pub fn query_live(state_dir: &str, sql: &str) -> Vec<String> {
    query_live_within(state_dir, sql, Duration::from_secs(5))
}

/// [`query_live`] with an explicit retry window, so a test can exercise the
/// deadline behaviour without waiting five seconds.
fn query_live_within(state_dir: &str, sql: &str, window: Duration) -> Vec<String> {
    let db = Path::new(state_dir).join("ledger.sqlite3");
    let deadline = Instant::now() + window;
    let mut last_error: Option<String> = None;
    loop {
        if db.exists() {
            match sqlite3_try_query(&db, sql) {
                Ok(rows) if !rows.is_empty() => return rows,
                Ok(_) => last_error = None,
                Err(stderr) => last_error = Some(stderr),
            }
        }
        if Instant::now() >= deadline {
            if let Some(stderr) = last_error {
                panic!(
                    "sqlite3 query {sql:?} against {db:?} still failing after {window:?}: {stderr}"
                );
            }
            return Vec::new();
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;

    /// The daemon creates the ledger file before its migrations finish. A
    /// snapshot taken in that window must wait for the schema instead of
    /// failing with `no such table`. Deterministic and deletion-free: scratch
    /// directories are retained fixtures, a failed attempt's scratch is only
    /// recorded, and the "late migration" runs inside the pause between
    /// attempts rather than on a timer thread.
    #[test]
    fn a_snapshot_waits_for_the_schema_a_late_migration_creates() {
        let state = ScratchDir::new("schema-wait-state");
        // The file exists but holds only an unrelated table, as it does
        // before the migrations that create the counted tables have run.
        sqlite3_exec(
            &state.db(),
            "CREATE TABLE schema_migrations (version INTEGER);",
        );

        let discarded = std::cell::RefCell::new(Vec::<PathBuf>::new());
        let pauses = std::cell::RefCell::new(Vec::<u32>::new());
        let scratch = copy_ledger_with(
            &state.0,
            10,
            || ScratchDir::new("schema-wait-attempt").0,
            |failed| discarded.borrow_mut().push(failed.to_path_buf()),
            |attempt| {
                pauses.borrow_mut().push(attempt);
                if attempt == 3 {
                    sqlite3_exec(
                        &state.db(),
                        "CREATE TABLE outcome_attestations (id INTEGER); \
                         CREATE TABLE task_budget_renewals (id INTEGER);",
                    );
                }
            },
        );

        assert_eq!(
            *pauses.borrow(),
            vec![1, 2, 3],
            "waited exactly until the migration"
        );
        let discarded = discarded.borrow();
        assert_eq!(discarded.len(), 3, "three incomplete copies were set aside");
        assert!(
            !discarded.contains(&scratch),
            "the returned copy is not a discarded one"
        );
        assert!(discarded.iter().all(|d| d.exists()), "nothing was deleted");
        let tables = sqlite3_query(
            &scratch.join("ledger.sqlite3"),
            "SELECT name FROM sqlite_master WHERE type='table' ORDER BY name;",
        );
        assert!(tables.contains(&"outcome_attestations".to_string()));
        assert!(tables.contains(&"task_budget_renewals".to_string()));
    }

    /// A ledger whose migrations never finish fails after the bounded number of
    /// attempts with a message naming the cause, not with `no such table`.
    #[test]
    fn a_snapshot_of_a_never_migrated_ledger_fails_after_the_bounded_attempts() {
        let state = ScratchDir::new("schema-never-state");
        sqlite3_exec(
            &state.db(),
            "CREATE TABLE schema_migrations (version INTEGER);",
        );
        let pauses = std::cell::RefCell::new(0u32);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            copy_ledger_with(
                &state.0,
                4,
                || ScratchDir::new("schema-never-attempt").0,
                |_| {},
                |_| *pauses.borrow_mut() += 1,
            )
        }));
        let payload = outcome.expect_err("an incomplete schema must not yield a snapshot");
        let message = payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_default();
        assert!(
            message.contains("never reached a complete schema"),
            "{message}"
        );
        assert!(message.contains("after 4 attempts"), "{message}");
        assert_eq!(*pauses.borrow(), 3, "no pause after the final attempt");
    }

    /// A unique directory that is kept after the test (retained fixtures: no
    /// deletion, even in tests). The path is printed so a failure can be
    /// inspected.
    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new(tag: &str) -> Self {
            // A process-wide counter keeps two calls in the same nanosecond
            // apart, and `create_dir` (not `create_dir_all`) is exclusive: a
            // path that already exists fails loudly instead of being reused,
            // so a retained fixture is never silently shared or overwritten.
            static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "tp-harness-{tag}-{}-{}-{}",
                std::process::id(),
                SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir(&dir).unwrap_or_else(|e| {
                panic!("retained fixture {dir:?} already exists or cannot be created: {e}")
            });
            eprintln!("retained fixture directory: {}", dir.display());
            Self(dir)
        }

        fn state_dir(&self) -> &str {
            self.0.to_str().unwrap()
        }

        fn db(&self) -> PathBuf {
            self.0.join("ledger.sqlite3")
        }
    }

    /// t05b's first `task_count` can run while the daemon has created the
    /// ledger file but not yet the `tasks` table. The query must wait for the
    /// table instead of panicking with `no such table`.
    #[test]
    fn query_live_waits_for_a_table_a_late_migration_creates() {
        let scratch = ScratchDir::new("query-live-late");
        sqlite3_exec(
            &scratch.db(),
            "CREATE TABLE schema_migrations (version INTEGER);",
        );
        let late = scratch.db();
        let migrator = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            sqlite3_exec(
                &late,
                "CREATE TABLE tasks (id INTEGER); INSERT INTO tasks VALUES (1);",
            );
        });

        let rows = query_live_within(
            scratch.state_dir(),
            "SELECT COUNT(*) FROM tasks;",
            Duration::from_secs(10),
        );
        migrator.join().unwrap();
        assert_eq!(rows, vec!["1".to_string()]);
    }

    /// A query that can never succeed (the table is never created) must stay
    /// loud: it panics with the sqlite error once the window closes, and is
    /// not turned into an empty result.
    #[test]
    #[should_panic(expected = "still failing")]
    fn query_live_panics_with_the_sqlite_error_when_the_failure_persists() {
        let scratch = ScratchDir::new("query-live-persistent");
        sqlite3_exec(
            &scratch.db(),
            "CREATE TABLE schema_migrations (version INTEGER);",
        );
        let _ = query_live_within(
            scratch.state_dir(),
            "SELECT COUNT(*) FROM tasks;",
            Duration::from_millis(400),
        );
    }

    /// A valid query over an empty table keeps its old meaning: no rows, no
    /// panic, after the window.
    #[test]
    fn query_live_returns_no_rows_for_an_empty_table() {
        let scratch = ScratchDir::new("query-live-empty");
        sqlite3_exec(&scratch.db(), "CREATE TABLE tasks (id INTEGER);");
        let rows = query_live_within(
            scratch.state_dir(),
            "SELECT id FROM tasks;",
            Duration::from_millis(300),
        );
        assert!(rows.is_empty());
    }
}

#[cfg(test)]
mod readiness_tests {
    use super::*;

    /// Scripted fake: time advances through `sleep` and, when `probe_cost` is
    /// set, through each socket/ledger probe (a slow probe that answers late).
    struct Fake {
        now: Duration,
        probe_cost: Duration,
        socket_after: Option<Duration>,
        ledger_after: Option<Duration>,
        exit_after: Option<(Duration, Option<i32>)>,
        sleeps: u32,
        slept: Vec<Duration>,
    }

    impl Fake {
        fn new() -> Self {
            Self {
                now: Duration::ZERO,
                probe_cost: Duration::ZERO,
                socket_after: None,
                ledger_after: None,
                exit_after: None,
                sleeps: 0,
                slept: Vec::new(),
            }
        }
    }

    impl ReadinessProbe for Fake {
        fn elapsed(&mut self) -> Duration {
            self.now
        }
        fn sleep(&mut self, d: Duration) {
            self.now += d;
            self.sleeps += 1;
            self.slept.push(d);
        }
        fn socket_accepts(&mut self) -> bool {
            self.now += self.probe_cost;
            self.socket_after.is_some_and(|t| self.now >= t)
        }
        fn ledger_exists(&mut self) -> bool {
            self.now += self.probe_cost;
            self.ledger_after.is_some_and(|t| self.now >= t)
        }
        fn child_exit(&mut self) -> Option<Option<i32>> {
            self.exit_after
                .and_then(|(t, s)| (self.now >= t).then_some(s))
        }
    }

    const S: Duration = Duration::from_secs(10);
    const G: Duration = Duration::from_secs(2);
    const P: Duration = Duration::from_millis(50);

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn ready_when_socket_and_ledger_arrive() {
        let mut f = Fake::new();
        f.socket_after = Some(ms(200));
        f.ledger_after = Some(ms(500));
        assert_eq!(wait_ready(&mut f, S, G, P), Readiness::Ready);
    }

    #[test]
    fn ledger_may_arrive_after_a_slow_socket_within_the_grace() {
        let mut f = Fake::new();
        f.socket_after = Some(ms(9_900));
        f.ledger_after = Some(ms(11_000));
        assert_eq!(wait_ready(&mut f, S, G, P), Readiness::Ready);
    }

    #[test]
    fn a_socket_that_never_opens_times_out_in_the_socket_phase() {
        let mut f = Fake::new();
        match wait_ready(&mut f, S, G, P) {
            Readiness::TimedOut {
                phase: ReadinessPhase::Socket,
                waited,
            } => assert!(waited >= S),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_missing_ledger_times_out_in_the_ledger_phase_and_is_not_ready() {
        let mut f = Fake::new();
        f.socket_after = Some(ms(100));
        match wait_ready(&mut f, S, G, P) {
            Readiness::TimedOut {
                phase: ReadinessPhase::Ledger,
                waited,
            } => assert!(waited >= S),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_daemon_that_exits_before_the_socket_is_process_exited_with_its_status() {
        let mut f = Fake::new();
        f.exit_after = Some((ms(300), Some(101)));
        assert_eq!(
            wait_ready(&mut f, S, G, P),
            Readiness::ProcessExited {
                status: Some(101),
                phase: ReadinessPhase::Socket
            }
        );
        assert!(f.now < S, "reported at the exit, not after the timeout");
    }

    #[test]
    fn a_daemon_that_exits_between_socket_and_ledger_is_process_exited_in_the_ledger_phase() {
        let mut f = Fake::new();
        f.socket_after = Some(ms(100));
        f.exit_after = Some((ms(400), None));
        assert_eq!(
            wait_ready(&mut f, S, G, P),
            Readiness::ProcessExited {
                status: None,
                phase: ReadinessPhase::Ledger
            }
        );
    }

    #[test]
    fn an_exit_wins_over_a_condition_that_became_true_at_the_same_tick() {
        let mut f = Fake::new();
        f.socket_after = Some(ms(200));
        f.ledger_after = Some(ms(200));
        f.exit_after = Some((ms(200), Some(0)));
        assert_eq!(
            wait_ready(&mut f, S, G, P),
            Readiness::ProcessExited {
                status: Some(0),
                phase: ReadinessPhase::Socket
            }
        );
    }

    #[test]
    fn the_wait_is_bounded_in_sleeps_in_both_phases() {
        // Socket phase never satisfied.
        let mut f = Fake::new();
        let _ = wait_ready(&mut f, ms(100), ms(100), P);
        assert!(f.sleeps <= 8, "socket phase bounded: {}", f.sleeps);
        // Socket satisfied, ledger phase never satisfied.
        let mut g = Fake::new();
        g.socket_after = Some(ms(0));
        let _ = wait_ready(&mut g, ms(100), ms(100), P);
        assert!(g.sleeps <= 8, "ledger phase bounded: {}", g.sleeps);
    }

    #[test]
    fn the_final_sleep_is_capped_so_the_last_probe_lands_on_the_deadline() {
        let mut f = Fake::new();
        match wait_ready(&mut f, ms(120), ms(100), P) {
            Readiness::TimedOut {
                phase: ReadinessPhase::Socket,
                waited,
            } => assert_eq!(waited, ms(120)),
            other => panic!("{other:?}"),
        }
        assert_eq!(f.slept, vec![ms(50), ms(50), ms(20)]);
        assert!(f.slept.iter().all(|d| *d <= P), "no sleep exceeds the poll");
    }

    #[test]
    fn an_observation_exactly_at_the_deadline_still_counts() {
        let mut f = Fake::new();
        f.socket_after = Some(ms(120));
        f.ledger_after = Some(ms(0));
        assert_eq!(wait_ready(&mut f, ms(120), ms(100), P), Readiness::Ready);
    }

    #[test]
    fn a_socket_observation_that_returns_after_the_deadline_is_a_timeout() {
        // Each probe takes 300 ms. The probe that finally sees the socket
        // returns at 10.1 s, after the 10 s budget.
        let mut f = Fake::new();
        f.probe_cost = ms(300);
        f.socket_after = Some(ms(10_050));
        f.ledger_after = Some(ms(0));
        match wait_ready(&mut f, S, G, P) {
            Readiness::TimedOut {
                phase: ReadinessPhase::Socket,
                waited,
            } => assert!(waited > S, "{waited:?}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_ledger_observation_that_returns_after_its_own_deadline_is_a_timeout() {
        // Socket answers at 60 ms, so the ledger budget is max(100, 60+100) =
        // 160 ms (the separate grace). The ledger probe that sees the file
        // returns at 220 ms, after that budget.
        let mut f = Fake::new();
        f.probe_cost = ms(60);
        f.socket_after = Some(ms(0));
        f.ledger_after = Some(ms(170));
        assert_eq!(
            wait_ready(&mut f, ms(100), ms(100), P),
            Readiness::TimedOut {
                phase: ReadinessPhase::Ledger,
                waited: ms(220)
            }
        );
    }

    #[test]
    fn the_ledger_keeps_its_own_grace_when_the_socket_used_the_whole_budget() {
        let mut f = Fake::new();
        f.socket_after = Some(ms(100));
        f.ledger_after = Some(ms(190));
        assert_eq!(wait_ready(&mut f, ms(100), ms(100), P), Readiness::Ready);
    }

    #[test]
    fn an_exit_still_wins_after_a_slow_probe() {
        let mut f = Fake::new();
        f.probe_cost = ms(300);
        f.exit_after = Some((ms(250), Some(101)));
        assert_eq!(
            wait_ready(&mut f, S, G, P),
            Readiness::ProcessExited {
                status: Some(101),
                phase: ReadinessPhase::Socket
            }
        );
    }
}
