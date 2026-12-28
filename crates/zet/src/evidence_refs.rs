//! Advisory file/diff references inferred from recorded command evidence.
//!
//! References are plain text candidates extracted from recorded command
//! text/output. They carry explicit `Inferred` provenance and never claim
//! historical command-time identity. All filesystem resolution and metadata
//! inspection is deferred until an explicit user action. Resolution fails
//! closed when the recorded working directory is unknown/invalid, rejects
//! absolute paths, parent traversal, NUL bytes and symlinked components, and
//! never reads file contents or executes external actions.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use nix::errno::Errno;
use nix::fcntl::{open, openat, AtFlags, OFlag};
use nix::sys::stat::{fstatat, FileStat, Mode, SFlag};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefKind {
    File,
    Diff,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefProvenance {
    /// Extracted heuristically from recorded text; not an authorization or
    /// proof of command-time historical identity.
    Inferred,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceCandidate {
    pub path: String,
    pub line: Option<u32>,
    pub kind: RefKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefStatus {
    /// Extracted only; no filesystem access has occurred.
    Unchecked,
    /// Recorded working directory unknown/invalid or containment refused.
    Denied,
    /// Path does not exist under the recorded working directory.
    Missing,
    /// Observed present during this explicit validation.
    Observed,
    /// Changed since the first observation during this UI session.
    ChangedSinceObservation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fingerprint {
    pub len: u64,
    pub modified: Option<SystemTime>,
    pub is_file: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroundedReference {
    pub candidate: ReferenceCandidate,
    pub provenance: RefProvenance,
    pub status: RefStatus,
    pub detail: String,
    pub observation: Option<Fingerprint>,
}

fn lexically_safe(path: &str) -> bool {
    if path.is_empty() || path.contains('\0') {
        return false;
    }
    if path.starts_with('/') || path.starts_with('~') {
        return false;
    }
    path.split('/').all(|seg| seg != ".." && !seg.is_empty())
}

fn strip_token(token: &str) -> (String, Option<u32>) {
    let token = token.trim_matches(|c: char| {
        matches!(
            c,
            '`' | '"' | '\'' | '(' | ')' | '[' | ']' | ',' | ';' | ':'
        )
    });
    let mut parts = token.split(':');
    let path = parts.next().unwrap_or("").to_string();
    let line = parts.next().and_then(|v| v.parse::<u32>().ok());
    (path, line)
}

/// Extract bounded, conservatively formed advisory references from text.
/// No filesystem access occurs here.
pub fn extract_references(text: &str) -> Vec<ReferenceCandidate> {
    let mut out: Vec<ReferenceCandidate> = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        let (kind, rest) = if let Some(r) = line.strip_prefix("+++ b/") {
            (RefKind::Diff, r)
        } else if let Some(r) = line.strip_prefix("--- a/") {
            (RefKind::Diff, r)
        } else {
            (RefKind::File, line)
        };
        let tokens = rest.split_whitespace();
        for tok in tokens {
            let (path, line_no) = strip_token(tok);
            if !(path.contains('/') || path.contains('.')) {
                continue;
            }
            if path.starts_with('/') || path.starts_with('~') {
                continue;
            }
            if !path
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "/._-+@".contains(c))
            {
                continue;
            }
            if path == "." || path == ".." {
                continue;
            }
            // Versions and bare numbers are not file references.
            if path.chars().all(|c| c.is_ascii_digit() || c == '.') {
                continue;
            }
            if !(path.contains('/')
                || path.rsplit_once('.').is_some_and(|(_, ext)| {
                    !ext.is_empty() && ext.chars().all(|c| c.is_ascii_alphabetic())
                }))
            {
                continue;
            }
            let cand = ReferenceCandidate {
                path,
                line: line_no,
                kind,
            };
            if out.len() < 16 && !out.contains(&cand) {
                out.push(cand);
            }
        }
        if out.len() >= 16 {
            break;
        }
    }
    out
}

/// Next reference to validate and the cursor to store after the action.
/// A fresh cursor (0) validates the first candidate (index 0).
pub fn next_reference_action(cursor: usize, len: usize) -> Option<(usize, usize)> {
    if len == 0 {
        None
    } else {
        let idx = cursor % len;
        Some((idx, (idx + 1) % len))
    }
}

fn unchecked(cand: &ReferenceCandidate) -> GroundedReference {
    GroundedReference {
        candidate: cand.clone(),
        provenance: RefProvenance::Inferred,
        status: RefStatus::Unchecked,
        detail: "inferred textual reference; validation deferred until explicit action".to_string(),
        observation: None,
    }
}

fn denied(cand: &ReferenceCandidate, detail: &str) -> GroundedReference {
    GroundedReference {
        candidate: cand.clone(),
        provenance: RefProvenance::Inferred,
        status: RefStatus::Denied,
        detail: detail.to_string(),
        observation: None,
    }
}

pub fn unchecked_reference(cand: &ReferenceCandidate) -> GroundedReference {
    unchecked(cand)
}

fn fingerprint_from_stat(stat: &FileStat) -> Fingerprint {
    let modified = if stat.st_mtime >= 0 && stat.st_mtime_nsec >= 0 {
        Some(
            SystemTime::UNIX_EPOCH
                + std::time::Duration::new(
                    stat.st_mtime as u64,
                    (stat.st_mtime_nsec as u32).min(999_999_999),
                ),
        )
    } else {
        None
    };
    let mode = SFlag::from_bits_truncate(stat.st_mode);
    Fingerprint {
        len: stat.st_size.max(0) as u64,
        modified,
        is_file: mode.contains(SFlag::S_IFREG),
    }
}

/// Only pump-observed, absolute CWD is authoritative for reference
/// containment. Unknown, legacy/unverified, empty and relative CWD fail
/// closed and are never resolved against the application CWD.
pub fn authoritative_cwd(cwd: &zet_blocks::Cwd) -> Option<PathBuf> {
    match cwd {
        zet_blocks::Cwd::ProcessAtPump(p) if !p.is_empty() && Path::new(p).is_absolute() => {
            Some(PathBuf::from(p))
        }
        _ => None,
    }
}

/// A pinned handle to the recorded working directory. Every reference
/// resolution is descriptor-relative: intermediate directories are opened
/// with `O_NOFOLLOW | O_DIRECTORY` from the pinned parent handle and the
/// final entry is inspected with `fstatat(..., AT_SYMLINK_NOFOLLOW)` on the
/// pinned parent. No pathname is re-walked after the handle is opened, so
/// replacing the root path or an intermediate directory with a symlink
/// cannot redirect inspection outside the pinned tree.
#[derive(Debug)]
pub struct PinnedCwd {
    fd: OwnedFd,
}

/// Acquire the recorded CWD from `/` with descriptor-relative no-follow
/// traversal of every component. The hook exists for deterministic
/// replacement-race tests; production callers pass a no-op.
fn open_pinned_with_hook<F: FnMut(&std::ffi::OsStr)>(
    cwd: &Path,
    mut hook: F,
) -> Result<PinnedCwd, &'static str> {
    if cwd.as_os_str().is_empty() {
        return Err("recorded working directory unknown");
    }
    if !cwd.is_absolute() {
        return Err("recorded working directory not absolute");
    }
    let root_flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    let root_fd = open(Path::new("/"), root_flags, Mode::empty())
        .map_err(|_| "recorded working directory unavailable")?;
    // SAFETY: `root_fd` is a valid freshly opened descriptor owned by us.
    let mut current = unsafe { OwnedFd::from_raw_fd(root_fd) };
    let dir_flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    for comp in cwd.components() {
        match comp {
            std::path::Component::RootDir => continue,
            std::path::Component::Normal(seg) => {
                let fd = openat(Some(current.as_raw_fd()), seg, dir_flags, Mode::empty())
                    .map_err(|_| "recorded working directory unavailable")?;
                // SAFETY: `fd` is a valid freshly opened descriptor.
                current = unsafe { OwnedFd::from_raw_fd(fd) };
                hook(seg);
            }
            _ => return Err("recorded working directory invalid"),
        }
    }
    Ok(PinnedCwd { fd: current })
}

impl PinnedCwd {
    /// Open and pin the recorded CWD handle. Fails closed for empty,
    /// relative, missing, non-directory or symlinked recorded CWD paths.
    /// Absolute paths are acquired from the trusted filesystem root by
    /// descriptor-relative no-follow traversal of every component.
    pub fn open(cwd: &Path) -> Result<Self, &'static str> {
        open_pinned_with_hook(cwd, |_| {})
    }

    /// Explicitly inspect one inferred reference relative to this pinned
    /// root. Never reads file contents or executes external actions.
    pub fn validate(
        &self,
        cand: &ReferenceCandidate,
        prior: Option<&Fingerprint>,
    ) -> GroundedReference {
        if !lexically_safe(&cand.path) {
            return denied(cand, "reference escapes recorded working directory");
        }
        let segments: Vec<&str> = cand.path.split('/').collect();
        let Some((last, dirs)) = segments.split_last() else {
            return denied(cand, "empty reference");
        };
        let mut parent = match self.fd.try_clone() {
            Ok(fd) => fd,
            Err(_) => return denied(cand, "reference metadata unavailable"),
        };
        let dir_flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        for seg in dirs {
            match openat(Some(parent.as_raw_fd()), *seg, dir_flags, Mode::empty()) {
                Ok(fd) => {
                    // SAFETY: `fd` is a valid freshly opened descriptor.
                    parent = unsafe { OwnedFd::from_raw_fd(fd) };
                }
                Err(Errno::ENOENT) => {
                    return GroundedReference {
                        candidate: cand.clone(),
                        provenance: RefProvenance::Inferred,
                        status: RefStatus::Missing,
                        detail: "path not present under recorded working directory".to_string(),
                        observation: None,
                    }
                }
                Err(Errno::ELOOP) | Err(Errno::ENOTDIR) => {
                    return denied(cand, "reference traverses symlink or non-directory")
                }
                Err(_) => return denied(cand, "reference metadata unavailable"),
            }
        }
        let stat = match fstatat(
            Some(parent.as_raw_fd()),
            *last,
            AtFlags::AT_SYMLINK_NOFOLLOW,
        ) {
            Ok(stat) => stat,
            Err(Errno::ENOENT) => {
                return GroundedReference {
                    candidate: cand.clone(),
                    provenance: RefProvenance::Inferred,
                    status: RefStatus::Missing,
                    detail: "path not present under recorded working directory".to_string(),
                    observation: None,
                }
            }
            Err(_) => return denied(cand, "reference metadata unavailable"),
        };
        if SFlag::from_bits_truncate(stat.st_mode).contains(SFlag::S_IFLNK) {
            return denied(cand, "reference traverses symlink");
        }
        let now = fingerprint_from_stat(&stat);
        let (status, detail) = match prior {
            None => (
                RefStatus::Observed,
                "present at explicit observation; historical command-time presence not verified"
                    .to_string(),
            ),
            Some(prev) if prev != &now => (
                RefStatus::ChangedSinceObservation,
                "changed since first observation in this session; not command-time historical"
                    .to_string(),
            ),
            Some(_) => (
                RefStatus::Observed,
                "unchanged since first observation; historical command-time presence not verified"
                    .to_string(),
            ),
        };
        GroundedReference {
            candidate: cand.clone(),
            provenance: RefProvenance::Inferred,
            status,
            detail,
            observation: Some(now),
        }
    }
}

/// Convenience wrapper that opens a pinned handle for one explicit
/// validation. Callers that validate repeatedly should retain a
/// [`PinnedCwd`] so root-path replacement cannot change the root between
/// actions.
pub fn validate_reference(
    cwd: Option<&Path>,
    cand: &ReferenceCandidate,
    prior: Option<&Fingerprint>,
) -> GroundedReference {
    if !lexically_safe(&cand.path) {
        return denied(cand, "reference escapes recorded working directory");
    }
    let Some(cwd) = cwd else {
        return denied(cand, "recorded working directory unknown");
    };
    let pinned = match PinnedCwd::open(cwd) {
        Ok(pinned) => pinned,
        Err(detail) => return denied(cand, detail),
    };
    pinned.validate(cand, prior)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tempdir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!("zet_refs_{tag}_{nanos}"));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn cand(path: &str) -> ReferenceCandidate {
        ReferenceCandidate {
            path: path.into(),
            line: Some(1),
            kind: RefKind::File,
        }
    }

    #[test]
    fn extracts_file_and_diff_references_with_inferred_provenance() {
        let text = "error in src/main.rs:12:5\nerror: cannot find value\n+++ b/src/lib.rs\n";
        let refs = extract_references(text);
        assert!(refs
            .iter()
            .any(|r| r.path == "src/main.rs" && r.line == Some(12)));
        assert!(refs
            .iter()
            .any(|r| r.path == "src/lib.rs" && r.kind == RefKind::Diff));
        assert!(!refs.iter().any(|r| r.path == "error:"));
        let g = unchecked_reference(&refs[0]);
        assert_eq!(g.provenance, RefProvenance::Inferred);
        assert_eq!(g.status, RefStatus::Unchecked);
        assert!(g.observation.is_none());
    }

    #[test]
    fn ignores_version_numbers_and_plain_words() {
        let refs = extract_references("info: cargo 1.99.1\nhello world\nerror: failed\n");
        assert!(refs.is_empty());
    }

    #[test]
    fn first_reference_action_validates_first_candidate() {
        assert_eq!(next_reference_action(0, 3), Some((0, 1)));
        assert_eq!(next_reference_action(1, 3), Some((1, 2)));
        assert_eq!(next_reference_action(2, 3), Some((2, 0)));
        assert_eq!(next_reference_action(0, 0), None);
    }

    #[test]
    fn legacy_and_unknown_cwd_are_not_authoritative() {
        assert!(authoritative_cwd(&zet_blocks::Cwd::Unknown).is_none());
        assert!(authoritative_cwd(&zet_blocks::Cwd::Legacy("/tmp".into())).is_none());
        assert!(authoritative_cwd(&zet_blocks::Cwd::ProcessAtPump(String::new())).is_none());
        assert!(
            authoritative_cwd(&zet_blocks::Cwd::ProcessAtPump("relative/cwd".into())).is_none()
        );
        assert_eq!(
            authoritative_cwd(&zet_blocks::Cwd::ProcessAtPump("/tmp".into())),
            Some(PathBuf::from("/tmp"))
        );
    }

    #[test]
    fn valid_absolute_recorded_cwd_opens_and_validates() {
        let root = tempdir("valid_abs");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
        let pinned = PinnedCwd::open(&root).unwrap();
        assert_eq!(
            pinned.validate(&cand("src/main.rs"), None).status,
            RefStatus::Observed
        );
    }

    #[test]
    fn relative_recorded_cwd_is_denied() {
        assert!(PinnedCwd::open(Path::new("relative/dir")).is_err());
        let g = validate_reference(Some(Path::new("relative/dir")), &cand("src/main.rs"), None);
        assert_eq!(g.status, RefStatus::Denied);
        assert!(g.detail.contains("not absolute"));
    }

    #[test]
    fn unknown_and_empty_cwd_fail_closed() {
        let g = validate_reference(None, &cand("src/main.rs"), None);
        assert_eq!(g.status, RefStatus::Denied);
        assert_eq!(g.provenance, RefProvenance::Inferred);
        let g = validate_reference(Some(Path::new("")), &cand("src/main.rs"), None);
        assert_eq!(g.status, RefStatus::Denied);
    }

    #[test]
    fn denies_absolute_and_traversal_references() {
        let root = tempdir("deny");
        let abs = cand("/etc/passwd");
        assert_eq!(
            validate_reference(Some(&root), &abs, None).status,
            RefStatus::Denied
        );
        let trav = cand("../outside.rs");
        assert_eq!(
            validate_reference(Some(&root), &trav, None).status,
            RefStatus::Denied
        );
    }

    #[test]
    fn distinguishes_first_observation_from_later_change() {
        let root = tempdir("observe");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
        let c = cand("src/main.rs");
        let first = validate_reference(Some(&root), &c, None);
        assert_eq!(first.status, RefStatus::Observed);
        assert!(first.detail.contains("not verified"));
        let prior = first.observation.clone().unwrap();
        let second = validate_reference(Some(&root), &c, Some(&prior));
        assert_eq!(second.status, RefStatus::Observed);
        std::fs::write(root.join("src/main.rs"), "fn main() { /* changed */ }").unwrap();
        let changed = validate_reference(Some(&root), &c, Some(&prior));
        assert_eq!(changed.status, RefStatus::ChangedSinceObservation);
        assert!(changed.detail.contains("not command-time historical"));
        std::fs::remove_file(root.join("src/main.rs")).unwrap();
        let missing = validate_reference(Some(&root), &c, None);
        assert_eq!(missing.status, RefStatus::Missing);
    }

    #[test]
    fn denies_symlink_components() {
        let root = tempdir("symlink");
        let outside = tempdir("outside");
        let secret = outside.join("secret.rs");
        std::fs::write(&secret, "x").unwrap();
        std::os::unix::fs::symlink(&secret, root.join("link.rs")).unwrap();
        assert_eq!(
            validate_reference(Some(&root), &cand("link.rs"), None).status,
            RefStatus::Denied
        );
        std::os::unix::fs::symlink(&outside, root.join("dir")).unwrap();
        assert_eq!(
            validate_reference(Some(&root), &cand("dir/secret.rs"), None).status,
            RefStatus::Denied
        );
    }

    #[test]
    fn pinned_root_survives_root_path_replacement() {
        let root = tempdir("race_root");
        let outside = tempdir("race_root_outside");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), "inside").unwrap();
        std::fs::create_dir_all(outside.join("src")).unwrap();
        std::fs::write(
            outside.join("src/main.rs"),
            "outside replacement with a different length",
        )
        .unwrap();
        let pinned = PinnedCwd::open(&root).unwrap();
        let c = cand("src/main.rs");
        let first = pinned.validate(&c, None);
        assert_eq!(first.status, RefStatus::Observed);
        let prior = first.observation.clone().unwrap();
        let moved = root.with_file_name(format!(
            "{}-moved",
            root.file_name().unwrap().to_string_lossy()
        ));
        std::fs::rename(&root, &moved).unwrap();
        std::os::unix::fs::symlink(&outside, &root).unwrap();
        // The pinned handle still refers to the original directory inode,
        // not the replacement symlink at the recorded root pathname.
        let second = pinned.validate(&c, Some(&prior));
        assert_eq!(second.status, RefStatus::Observed);
        assert_eq!(
            second.observation.unwrap().len,
            first.observation.unwrap().len
        );
    }

    #[test]
    fn intermediate_directory_replaced_by_symlink_is_denied() {
        let root = tempdir("race_dir");
        let outside = tempdir("race_dir_outside");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), "inside").unwrap();
        std::fs::write(outside.join("main.rs"), "outside").unwrap();
        let pinned = PinnedCwd::open(&root).unwrap();
        let c = cand("src/main.rs");
        let first = pinned.validate(&c, None);
        assert_eq!(first.status, RefStatus::Observed);
        let prior = first.observation.clone().unwrap();
        std::fs::rename(root.join("src"), root.join("src-original")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("src")).unwrap();
        let second = pinned.validate(&c, Some(&prior));
        assert_eq!(second.status, RefStatus::Denied);
        assert!(second.detail.contains("symlink"));
    }

    #[test]
    fn symlinked_recorded_root_is_denied() {
        let real = tempdir("root_real");
        let link_parent = tempdir("root_link");
        let link = link_parent.join("cwd-link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(
            validate_reference(Some(&link), &cand("src/main.rs"), None).status,
            RefStatus::Denied
        );
    }

    #[test]
    fn symlinked_ancestor_with_real_final_directory_is_denied() {
        let base = tempdir("ancestor_link");
        let outside = tempdir("ancestor_link_outside");
        std::fs::create_dir_all(outside.join("recorded")).unwrap();
        std::fs::write(outside.join("recorded/marker.txt"), "outside").unwrap();
        std::os::unix::fs::symlink(&outside, base.join("link")).unwrap();
        let recorded = base.join("link").join("recorded");
        // Final component "recorded" is a genuine directory; only its
        // ancestor is a symlink.
        assert!(PinnedCwd::open(&recorded).is_err());
        let g = validate_reference(Some(&recorded), &cand("marker.txt"), None);
        assert_eq!(g.status, RefStatus::Denied);
    }

    #[test]
    fn ancestor_replacement_during_acquisition_stays_on_pinned_inode() {
        use std::cell::Cell;
        let base = tempdir("ancestor_replace");
        let original = base.join("ancestor");
        let outside = base.join("outside");
        std::fs::create_dir_all(original.join("recorded")).unwrap();
        std::fs::write(original.join("recorded/marker.txt"), "inside").unwrap();
        std::fs::create_dir_all(outside.join("recorded")).unwrap();
        std::fs::write(
            outside.join("recorded/marker.txt"),
            "outside replacement with different length",
        )
        .unwrap();
        let recorded_path = original.join("recorded");
        let moved = base.join("ancestor-original");
        let swapped = Cell::new(false);
        let pinned = open_pinned_with_hook(&recorded_path, |seg| {
            if seg == std::ffi::OsStr::new("ancestor") {
                std::fs::rename(&original, &moved).unwrap();
                std::os::unix::fs::symlink(&outside, &original).unwrap();
                swapped.set(true);
            }
        })
        .unwrap();
        assert!(swapped.get());
        let g = pinned.validate(&cand("marker.txt"), None);
        assert_eq!(g.status, RefStatus::Observed);
        assert_eq!(g.observation.unwrap().len, "inside".len() as u64);
    }
}
