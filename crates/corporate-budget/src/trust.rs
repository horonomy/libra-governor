//! Path-permission trust check for the connector a budget registration runs.
//!
//! One implementation shared by the operator CLI (`approve`, `verify`,
//! `test`, `show`) and the daemon's connector spawn, so a connector that the
//! CLI would refuse is never spawned by the daemon either. Metadata reads
//! only; nothing here spawns or opens a connector file.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::registration::Registration;

/// Which registered file failed the check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Subject {
    Executable,
    RuntimeFile,
}

/// Why something on the connector's path cannot be trusted, in a fixed
/// vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustReason {
    NotRegularFile,
    NotOwnedByTrustedUser,
    SetuidOrSetgid,
    WorldWritable,
    GroupWritable,
    TooManySymlinks,
}

impl TrustReason {
    pub fn as_str(self) -> &'static str {
        match self {
            TrustReason::NotRegularFile => "not_regular_file",
            TrustReason::NotOwnedByTrustedUser => "not_owned_by_trusted_user",
            TrustReason::SetuidOrSetgid => "setuid_or_setgid",
            TrustReason::WorldWritable => "world_writable",
            TrustReason::GroupWritable => "group_writable",
            TrustReason::TooManySymlinks => "too_many_symlinks",
        }
    }

    /// The denial code a daemon surfaces for this reason.
    pub fn denial_code(self) -> &'static str {
        match self {
            TrustReason::NotRegularFile => "connector_untrusted:not_regular_file",
            TrustReason::NotOwnedByTrustedUser => "connector_untrusted:not_owned_by_trusted_user",
            TrustReason::SetuidOrSetgid => "connector_untrusted:setuid_or_setgid",
            TrustReason::WorldWritable => "connector_untrusted:world_writable",
            TrustReason::GroupWritable => "connector_untrusted:group_writable",
            TrustReason::TooManySymlinks => "connector_untrusted:too_many_symlinks",
        }
    }
}

/// The first reason a connector file must not be run: the file itself
/// (`dir` is `None`) or a directory on its path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Untrusted {
    pub reason: TrustReason,
    pub subject: Subject,
    pub dir: Option<PathBuf>,
    pub path: String,
}

/// Owner, group and mode of one file or directory.
struct Facts {
    uid: u32,
    gid: u32,
    mode: u32,
}

impl Facts {
    fn of(metadata: &fs::Metadata) -> Self {
        Facts {
            uid: metadata.uid(),
            gid: metadata.gid(),
            mode: metadata.mode(),
        }
    }
}

/// Root-only groups: gid 0, and macOS `admin` (80), whose members can
/// already administer the machine.
fn trusted_gid(gid: u32) -> bool {
    gid == 0 || (cfg!(target_os = "macos") && gid == 80)
}

/// Why something on the connector's path cannot be trusted. `me` is the
/// current uid. A sticky world-writable directory (`/tmp`) is accepted
/// because other users cannot replace our entries in it.
fn judge(facts: &Facts, is_dir: bool, me: u32) -> Option<TrustReason> {
    let world_writable = facts.mode & 0o002 != 0;
    if facts.uid != 0 && facts.uid != me {
        return Some(TrustReason::NotOwnedByTrustedUser);
    }
    if !is_dir && facts.mode & 0o6000 != 0 {
        return Some(TrustReason::SetuidOrSetgid);
    }
    if is_dir && world_writable && facts.mode & 0o1000 != 0 {
        return None;
    }
    if world_writable {
        return Some(TrustReason::WorldWritable);
    }
    if facts.mode & 0o020 != 0 && !trusted_gid(facts.gid) {
        return Some(TrustReason::GroupWritable);
    }
    None
}

fn effective_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// `Err` for the first reason the registration's executable or any approved
/// runtime file must not be run as a budget connector. An unreadable path is
/// left to measurement (`identity::verify_identity`).
pub fn check_registration(registration: &Registration) -> Result<(), Untrusted> {
    check_file(Subject::Executable, &registration.transport.executable)?;
    for file in &registration.approval.runtime_files {
        check_file(Subject::RuntimeFile, &file.path)?;
    }
    Ok(())
}

/// The check for one path: not a regular file, or the file or any directory
/// above it (resolved through symlinks, both the link's own directory and the
/// target's) fails [`judge`].
pub fn check_file(subject: Subject, path: &str) -> Result<(), Untrusted> {
    let me = effective_uid();
    let refuse = |reason: TrustReason, dir: Option<PathBuf>| Untrusted {
        reason,
        subject,
        dir,
        path: path.to_owned(),
    };
    let Ok(target) = fs::metadata(path) else {
        return Ok(());
    };
    if !target.is_file() {
        return Err(refuse(TrustReason::NotRegularFile, None));
    }
    if let Some(why) = judge(&Facts::of(&target), false, me) {
        return Err(refuse(why, None));
    }
    let Ok(canonical) = fs::canonicalize(path) else {
        return Ok(());
    };
    let mut dirs: Vec<PathBuf> = canonical
        .ancestors()
        .skip(1)
        .map(Path::to_path_buf)
        .collect();
    if let Some(parent) = Path::new(path)
        .parent()
        .and_then(|p| fs::canonicalize(p).ok())
    {
        dirs.extend(parent.ancestors().map(Path::to_path_buf));
    }
    // Every directory the OS visits resolving the path as written, hop by hop:
    // the one that holds each symlink passed through is above neither
    // canonical path, yet whoever can write there can repoint the link
    // between the digest and the exec.
    match directories_on_path(Path::new(path)) {
        Ok(visited) => dirs.extend(visited),
        Err(()) => return Err(refuse(TrustReason::TooManySymlinks, None)),
    }
    for dir in dirs {
        let Ok(metadata) = fs::metadata(&dir) else {
            continue;
        };
        if let Some(why) = judge(&Facts::of(&metadata), true, me) {
            return Err(refuse(why, Some(dir)));
        }
    }
    Ok(())
}

/// Symlinks one path may pass through before it is refused (the kernel's own
/// limit is 40 on Linux, 32 on macOS).
const MAX_SYMLINK_HOPS: usize = 40;

/// The directories visited resolving an absolute `path` one component at a
/// time: each directory that contains a component, including the directory
/// that holds every symlink passed through and every directory a link leads
/// into, however many hops. `Err(())` when the hop limit is exceeded. An
/// unreadable component ends the walk (measurement reports it).
fn directories_on_path(path: &Path) -> Result<Vec<PathBuf>, ()> {
    fn push_reversed(stack: &mut Vec<std::ffi::OsString>, path: &Path) {
        for component in path.components().rev() {
            stack.push(component.as_os_str().to_os_string());
        }
    }
    let mut visited: Vec<PathBuf> = Vec::new();
    let mut current = PathBuf::from("/");
    let mut pending: Vec<std::ffi::OsString> = Vec::new();
    push_reversed(&mut pending, path);
    let mut hops = 0usize;
    while let Some(name) = pending.pop() {
        if name == "/" {
            current = PathBuf::from("/");
            continue;
        }
        if name == "." {
            continue;
        }
        if name == ".." {
            current.pop();
            continue;
        }
        visited.push(current.clone());
        let next = current.join(&name);
        match fs::symlink_metadata(&next) {
            Ok(meta) if meta.file_type().is_symlink() => {
                hops += 1;
                if hops > MAX_SYMLINK_HOPS {
                    return Err(());
                }
                let Ok(target) = fs::read_link(&next) else {
                    return Ok(visited);
                };
                push_reversed(&mut pending, &target);
            }
            Ok(_) => current = next,
            Err(_) => return Ok(visited),
        }
    }
    Ok(visited)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: u32 = 501;

    fn facts(uid: u32, gid: u32, mode: u32) -> Facts {
        Facts { uid, gid, mode }
    }

    #[test]
    fn own_and_root_files_are_trusted() {
        assert_eq!(judge(&facts(ME, 20, 0o100755), false, ME), None);
        assert_eq!(judge(&facts(0, 0, 0o100755), false, ME), None);
        assert_eq!(judge(&facts(ME, 20, 0o040700), true, ME), None);
    }

    #[test]
    fn another_owner_is_refused_even_when_not_writable() {
        assert_eq!(
            judge(&facts(502, 20, 0o100755), false, ME),
            Some(TrustReason::NotOwnedByTrustedUser)
        );
        assert_eq!(
            judge(&facts(502, 0, 0o041777), true, ME),
            Some(TrustReason::NotOwnedByTrustedUser)
        );
    }

    #[test]
    fn setuid_setgid_and_world_writable_files_are_refused() {
        assert_eq!(
            judge(&facts(ME, 20, 0o104755), false, ME),
            Some(TrustReason::SetuidOrSetgid)
        );
        assert_eq!(
            judge(&facts(ME, 20, 0o102755), false, ME),
            Some(TrustReason::SetuidOrSetgid)
        );
        assert_eq!(
            judge(&facts(ME, 20, 0o100757), false, ME),
            Some(TrustReason::WorldWritable)
        );
        // The sticky bit does not excuse a world-writable file.
        assert_eq!(
            judge(&facts(ME, 20, 0o101757), false, ME),
            Some(TrustReason::WorldWritable)
        );
    }

    #[test]
    fn group_write_needs_a_root_only_group() {
        assert_eq!(
            judge(&facts(ME, 20, 0o100775), false, ME),
            Some(TrustReason::GroupWritable)
        );
        assert_eq!(judge(&facts(ME, 0, 0o100775), false, ME), None);
        let admin = judge(&facts(ME, 80, 0o100775), false, ME);
        if cfg!(target_os = "macos") {
            assert_eq!(admin, None);
        } else {
            assert_eq!(admin, Some(TrustReason::GroupWritable));
        }
    }

    #[test]
    fn directories_follow_the_tmp_rule() {
        // /tmp: root-owned, sticky, world-writable.
        assert_eq!(judge(&facts(0, 0, 0o041777), true, ME), None);
        assert_eq!(judge(&facts(ME, 20, 0o041777), true, ME), None);
        assert_eq!(
            judge(&facts(0, 0, 0o040777), true, ME),
            Some(TrustReason::WorldWritable)
        );
        assert_eq!(
            judge(&facts(ME, 20, 0o040775), true, ME),
            Some(TrustReason::GroupWritable)
        );
        // A setgid directory is ordinary.
        assert_eq!(judge(&facts(ME, 20, 0o042755), true, ME), None);
    }

    #[test]
    fn a_symlink_loop_is_refused_not_followed_forever() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let a = root.path().join("a");
        let b = root.path().join("b");
        symlink(&b, &a).unwrap();
        symlink(&a, &b).unwrap();
        assert_eq!(
            directories_on_path(&a.join("exe")),
            Err(()),
            "a loop exceeds the hop limit"
        );
    }
}
