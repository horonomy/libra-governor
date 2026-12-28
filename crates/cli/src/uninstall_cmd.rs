//! `libra-governor uninstall` (HORO-1150) — removes only what this
//! integration's own installer put in place:
//!
//! 1. Governor-owned keys from `~/.claude/settings.json`
//!    ([`claude_settings::remove`] — see that module for the safety
//!    guarantees), attempted unconditionally (a user may have wired
//!    settings by hand from the README rather than via `install`).
//! 2. The daemon binary is never deleted directly by this command. When
//!    `install`'s own marker file
//!    ([`crate::install_cmd::INSTALL_MARKER_FILE_NAME`], read *before*
//!    the state directory that holds it is removed — see step 3) names
//!    this exact binary path, `uninstall` prints how to remove it
//!    (`cargo uninstall libra-governor-cli`, since `scripts/install.sh`
//!    installs via `cargo install`) instead of calling
//!    `fs::remove_file` on it directly — a raw filesystem delete would
//!    leave `~/.cargo/.crates.toml`/`.crates2.json` still recording the
//!    crate as installed with its binary missing, corrupting `cargo`'s
//!    own bookkeeping in a way this tool has no business doing on
//!    another tool's behalf.
//! 3. The daemon's state directory (`ledger.sqlite3`, `daemon.sock`,
//!    `daemon.log`, `config.json`, `gateway.token`, the install marker)
//!    — **only** with explicit confirmation (`--yes`, or an interactive
//!    "yes" at the prompt), because it holds the only local record of
//!    estimate-vs-actual calibration history and deleting it is
//!    unrecoverable. Mirrors this repo's own global policy: never delete
//!    without explicit confirmation. A daemon still serving that directory
//!    is stopped first (identity-checked `daemon stop`); if it cannot be
//!    stopped the directory is left in place and the command exits non-zero.

use crate::{claude_settings, codex_hooks_file, install_cmd};

pub fn run(assume_yes: bool) {
    let settings_ok = uninstall_claude_settings();

    let state_dir = libra_governor_daemon::paths::state_dir().ok();
    let marker_binary_path = state_dir
        .as_deref()
        .and_then(read_install_marker_binary_path);

    report_binary(marker_binary_path.as_deref());
    let state_ok = uninstall_state_dir(state_dir.as_deref(), assume_yes);

    if !settings_ok || !state_ok {
        std::process::exit(1);
    }
}

/// `libra-governor uninstall --agent codex [--yes]` — removes exactly
/// this integration's own hook groups from `~/.codex/hooks.json` (or
/// `$CODEX_HOME/hooks.json`), then (with confirmation) the shared state
/// directory, same as the Claude Code path. See [`run`]'s module docs
/// for the state-directory safety discipline, unchanged here.
pub fn run_codex(assume_yes: bool) {
    let hooks_ok = uninstall_codex_hooks();

    let state_dir = libra_governor_daemon::paths::state_dir().ok();
    let marker_binary_path = state_dir
        .as_deref()
        .and_then(read_install_marker_binary_path);

    report_binary(marker_binary_path.as_deref());
    let state_ok = uninstall_state_dir(state_dir.as_deref(), assume_yes);

    if !hooks_ok || !state_ok {
        std::process::exit(1);
    }
}

fn uninstall_codex_hooks() -> bool {
    let hooks_path = match codex_hooks_file::hooks_path() {
        Ok(path) => path,
        Err(e) => {
            eprintln!("libra-governor uninstall: {e}");
            return false;
        }
    };
    match codex_hooks_file::remove(&hooks_path) {
        Ok(removed) if removed.file_absent => {
            println!(
                "libra-governor uninstall: {} does not exist — nothing to remove",
                hooks_path.display()
            );
            true
        }
        Ok(removed) => {
            println!(
                "libra-governor uninstall: removed from {}",
                hooks_path.display()
            );
            println!("  hook commands removed: {}", removed.hook_commands_removed);
            if let Some(backup) = &removed.backup_path {
                println!("  backup written:        {}", backup.display());
            }
            true
        }
        Err(e) => {
            eprintln!(
                "libra-governor uninstall: could not update {}: {e} — nothing was changed \
                 there; continuing with the remaining uninstall steps",
                hooks_path.display()
            );
            false
        }
    }
}

fn uninstall_claude_settings() -> bool {
    let settings_path = match claude_settings::settings_path() {
        Ok(path) => path,
        Err(e) => {
            eprintln!("libra-governor uninstall: {e}");
            return false;
        }
    };
    let guarded = (|| {
        let root = libra_governor_daemon::paths::state_dir().map_err(|_| {
            libra_governor_daemon::host_runtime::RegistryFailure::new(
                "lifecycle",
                "state_unavailable",
            )
        })?;
        let contract = libra_governor_daemon::host_runtime::contract::HostContract::load()?;
        libra_governor_daemon::host_runtime::config_lifecycle::ConfigLifecycle::new(root, contract)
            .run_legacy_claude(&settings_path, false, |_| {
                claude_settings::remove(&settings_path)
            })
    })();
    let removed = match guarded {
        Ok(Some(result)) => result,
        Ok(None) => {
            println!(
                "libra-governor uninstall: {} does not exist — nothing to remove",
                settings_path.display()
            );
            return true;
        }
        Err(error) => {
            eprintln!("libra-governor uninstall: legacy configuration refused: {error}");
            return false;
        }
    };
    match removed {
        Ok(removed) if removed.file_absent => {
            println!(
                "libra-governor uninstall: {} does not exist — nothing to remove",
                settings_path.display()
            );
            true
        }
        Ok(removed) => {
            println!(
                "libra-governor uninstall: removed from {}",
                settings_path.display()
            );
            println!("  hook commands removed: {}", removed.hook_commands_removed);
            println!("  statusline removed:    {}", removed.statusline_removed);
            println!(
                "  apiKeyHelper removed:  {}",
                removed.api_key_helper_removed
            );
            println!("  base URL removed:      {}", removed.base_url_removed);
            if let Some(backup) = &removed.backup_path {
                println!("  backup written:        {}", backup.display());
            }
            true
        }
        Err(e) => {
            eprintln!(
                "libra-governor uninstall: could not update {}: {e} — nothing was changed \
                 there; continuing with the remaining uninstall steps",
                settings_path.display()
            );
            false
        }
    }
}

/// Reads `install`'s marker (if present) and returns the `binary_path`
/// it recorded — never anything else from the file, and never treated
/// as authoritative on its own (see [`uninstall_binary`], which also
/// requires it to equal `current_exe()`).
fn read_install_marker_binary_path(state_dir: &std::path::Path) -> Option<String> {
    let path = state_dir.join(install_cmd::INSTALL_MARKER_FILE_NAME);
    let text = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    if value.get("installed_by").and_then(|v| v.as_str()) != Some("libra-governor") {
        return None;
    }
    value
        .get("binary_path")
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

/// Reports how to remove the daemon binary, when the install marker's
/// recorded path equals `current_exe()` — the binary running this very
/// uninstall command must be the one the marker names. Never deletes the
/// binary itself: it was installed via `cargo install` (see
/// `scripts/install.sh`), and only `cargo uninstall` keeps cargo's own
/// package bookkeeping (`~/.cargo/.crates.toml`, `.crates2.json`)
/// consistent with the binary's presence on disk.
fn report_binary(marker_binary_path: Option<&str>) {
    let Some(marker_path) = marker_binary_path else {
        return;
    };
    let Ok(current_exe) = std::env::current_exe() else {
        return;
    };
    if current_exe.display().to_string() != marker_path {
        println!(
            "libra-governor uninstall: install marker names {marker_path}, which is not the \
             binary running this command ({}) — leaving both in place",
            current_exe.display()
        );
        return;
    }

    println!(
        "libra-governor uninstall: the daemon binary at {} was installed via `cargo install`.",
        current_exe.display()
    );
    println!("  To remove it, run: cargo uninstall libra-governor-cli");
}

fn uninstall_state_dir(state_dir: Option<&std::path::Path>, assume_yes: bool) -> bool {
    let Some(state_dir) = state_dir else {
        return true;
    };
    if matches!(std::fs::symlink_metadata(state_dir), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
    {
        println!(
            "libra-governor uninstall: state dir {} does not exist — nothing to remove",
            state_dir.display()
        );
        return true;
    }

    let confirmed = assume_yes
        || confirm(
            "This will permanently delete the state directory, including ledger.sqlite3 \
             (the only local record of estimate-vs-actual calibration history). This cannot \
             be undone. Continue",
            state_dir,
        );
    if !confirmed {
        println!(
            "libra-governor uninstall: leaving {} in place (not confirmed). Re-run with \
             --yes, or delete it yourself, to remove it.",
            state_dir.display()
        );
        return true;
    }

    if !stop_daemon_before_delete(state_dir) {
        return false;
    }

    match libra_governor_daemon::host_runtime::state::delete_legacy_state(state_dir) {
        Ok(()) => {
            println!("libra-governor uninstall: removed {}", state_dir.display());
            true
        }
        Err(_) => {
            eprintln!("libra-governor uninstall: state deletion refused; prior hook cleanup may already have applied. Adapter registrations require explicit unregister and ownership review.");
            false
        }
    }
}

/// How long to wait for a stopped daemon to exit before refusing to delete
/// the state directory it is still serving.
const DAEMON_EXIT_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Stops the daemon recorded in `state_dir`, if one is running, so the state
/// directory (its socket, pid record and ledger) is never deleted out from
/// under it. Uses the identity-checked `daemon stop`, never a signal by name.
/// Returns `false`, having deleted nothing, when a live daemon cannot be
/// stopped; a missing or dead pid record means there is nothing to stop.
fn stop_daemon_before_delete(state_dir: &std::path::Path) -> bool {
    let Some(record) = libra_governor_daemon::pidfile::read(state_dir) else {
        return true;
    };
    if !crate::daemon_cmd::process_is_alive(record.pid) {
        return true;
    }

    if crate::daemon_cmd::stop() != 0 {
        eprintln!(
            "libra-governor uninstall: the daemon (pid {}) is still running and could not be \
             stopped safely; leaving {} in place. Run `libra-governor daemon stop` (or stop \
             that process yourself), then re-run uninstall.",
            record.pid,
            state_dir.display()
        );
        return false;
    }

    let deadline = std::time::Instant::now() + DAEMON_EXIT_WAIT;
    while crate::daemon_cmd::process_is_alive(record.pid) {
        if std::time::Instant::now() >= deadline {
            eprintln!(
                "libra-governor uninstall: the daemon (pid {}) did not exit within {}s of \
                 SIGTERM; leaving {} in place. Stop it, then re-run uninstall.",
                record.pid,
                DAEMON_EXIT_WAIT.as_secs(),
                state_dir.display()
            );
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    true
}

/// Interactive confirmation prompt. Defaults to "no" on an empty answer
/// or when stdin is not a terminal (a non-interactive run must never
/// silently delete real data) — see module docs.
fn confirm(prompt: &str, subject: &std::path::Path) -> bool {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() {
        println!(
            "libra-governor uninstall: stdin is not a terminal and --yes was not passed; \
             not deleting {}",
            subject.display()
        );
        return false;
    }

    print!(
        "{prompt} [{}]? Type \"yes\" to continue [no]: ",
        subject.display()
    );
    let _ = std::io::Write::flush(&mut std::io::stdout());

    let mut answer = String::new();
    if std::io::stdin().read_line(&mut answer).is_err() {
        return false;
    }
    answer.trim().eq_ignore_ascii_case("yes")
}
