//! Binding of the enterprise installation identity to the state directory it
//! was created in (HORO-2570).
//!
//! The authority keys everything by `installation_id`. A copy of the state
//! directory (`cp`, `rsync`, a restore) carries the id and its owed ops, so a
//! second machine could drain them under the original's identity. The
//! `installation_binding` file records the inode and birth time of the
//! `corporate-budget/` directory itself; a copy is a new directory with a
//! different inode, so it no longer matches. A move on one volume keeps both.
//! There is deliberately no device number: it changes across reboots on some
//! systems.
//!
//! File content: `v1 ino=<n> btime=<ns|none>`, mode `0600`. A birth time that
//! was not readable when recorded (`none`) is not compared; one recorded but
//! unreadable now is a mismatch.

use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::time::UNIX_EPOCH;

use uuid::Uuid;

const BINDING_FILE: &str = "installation_binding";

/// How the identity in `corporate-budget/` relates to this directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingStatus {
    /// The recorded directory is this one.
    Bound,
    /// No binding file yet (a new or pre-binding identity).
    Unbound,
    /// The binding describes another directory: this is a copy.
    Cloned,
    /// The binding file is unreadable or malformed.
    Invalid,
}

/// What the directory looks like now: inode and birth time in nanoseconds.
fn measure(home: &Path) -> std::io::Result<(u64, Option<u128>)> {
    let metadata = std::fs::metadata(home)?;
    let btime = metadata
        .created()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos());
    Ok((metadata.ino(), btime))
}

fn render(ino: u64, btime: Option<u128>) -> String {
    match btime {
        Some(ns) => format!("v1 ino={ino} btime={ns}\n"),
        None => format!("v1 ino={ino} btime=none\n"),
    }
}

/// `(ino, recorded birth time)`; `None` for anything but the exact format.
fn parse(text: &str) -> Option<(u64, Option<u128>)> {
    let mut parts = text.trim_end_matches('\n').split(' ');
    if parts.next()? != "v1" {
        return None;
    }
    let ino = parts.next()?.strip_prefix("ino=")?.parse().ok()?;
    let btime = match parts.next()?.strip_prefix("btime=")? {
        "none" => None,
        ns => Some(ns.parse().ok()?),
    };
    parts.next().is_none().then_some((ino, btime))
}

pub fn binding_status(home: &Path) -> BindingStatus {
    let path = home.join(BINDING_FILE);
    if std::fs::symlink_metadata(&path).is_ok_and(|m| !m.is_file()) {
        return BindingStatus::Invalid;
    }
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return BindingStatus::Unbound,
        Err(_) => return BindingStatus::Invalid,
    };
    let Some((ino, recorded)) = parse(&text) else {
        return BindingStatus::Invalid;
    };
    let Ok((now_ino, now_btime)) = measure(home) else {
        return BindingStatus::Invalid;
    };
    let btime_matches = match recorded {
        None => true,
        Some(ns) => now_btime == Some(ns),
    };
    if ino == now_ino && btime_matches {
        BindingStatus::Bound
    } else {
        BindingStatus::Cloned
    }
}

/// Records this directory as the home of the identity, replacing any earlier
/// binding atomically (temp file in the same directory, then rename).
pub(crate) fn write_binding(home: &Path) -> std::io::Result<()> {
    let (ino, btime) = measure(home)?;
    let temp = home.join(format!("{BINDING_FILE}.tmp-{}", Uuid::new_v4().simple()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    let written = file
        .write_all(render(ino, btime).as_bytes())
        .and_then(|()| file.sync_all())
        .and_then(|()| std::fs::rename(&temp, home.join(BINDING_FILE)));
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

/// The shared gate of the daemon and the CLI: refuses a copy and a garbled
/// binding with the stable denial code, and, when `create` is set, binds an
/// identity that has no binding yet. A read-only caller never writes.
pub fn require_bound(home: &Path, create: bool) -> Result<(), &'static str> {
    match binding_status(home) {
        BindingStatus::Bound => Ok(()),
        BindingStatus::Cloned => Err("installation_cloned"),
        BindingStatus::Invalid => Err("installation_binding_invalid"),
        BindingStatus::Unbound if create => write_binding(home).map_err(|_| "identity_unwritable"),
        BindingStatus::Unbound => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_binding_text_round_trips_and_rejects_anything_else() {
        assert_eq!(parse(&render(7, Some(99))), Some((7, Some(99))));
        assert_eq!(parse(&render(7, None)), Some((7, None)));
        for bad in [
            "",
            "v2 ino=1 btime=none",
            "v1 ino=x btime=none",
            "v1 ino=1",
            "v1 ino=1 btime=none extra",
            "v1 btime=none ino=1",
        ] {
            assert_eq!(parse(bad), None, "{bad:?}");
        }
    }
}
