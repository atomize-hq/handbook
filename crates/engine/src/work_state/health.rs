//! Read-only, bounded observation of the directory scopes of Work object paths.
use crate::repository_durability::{
    RepositoryDirectoryEntryKindV1, RepositoryDurabilityErrorKindV1, RepositoryDurabilityErrorV1,
    RetainedRepositoryRootV1,
};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const FIXED: [(&str, &str); 4] = [
    (".handbook", "work-state"),
    (".handbook/work-state", "v1"),
    (".handbook/work-state/v1", "database"),
    (".handbook/work-state/v1/database", "objects"),
];
const OBJECTS: &str = ".handbook/work-state/v1/database/objects";
#[cfg(test)]
thread_local! { static AFTER_DISCOVERY: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = std::cell::RefCell::new(None); }

/// Terminal observation, not a whole-store readiness or integrity verdict.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkObjectPathHealthTerminalV1 {
    Complete,
    Absent,
    Refused,
    Incomplete,
}

/// The sorted shard strings encode the discovered and completed sets; each is
/// a concatenation of distinct, two-character lowercase hexadecimal names.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WorkObjectPathHealthV1 {
    pub scope: String,
    pub started_unix_ms: u64,
    pub finished_unix_ms: u64,
    pub elapsed_ms: u64,
    pub fixed_completed: u8,
    pub planned_shards: Option<u16>,
    pub completed_shard_count: u16,
    pub discovered_shards: Option<String>,
    pub completed_shards: String,
    pub terminal: WorkObjectPathHealthTerminalV1,
    pub terminal_scope: Option<String>,
    pub error_kind: Option<String>,
    pub diagnostic: Option<String>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}
fn fail(report: &mut WorkObjectPathHealthV1, scope: &str, error: RepositoryDurabilityErrorV1) {
    report.terminal = match error.kind() {
        RepositoryDurabilityErrorKindV1::InvalidRelativePath => {
            WorkObjectPathHealthTerminalV1::Refused
        }
        RepositoryDurabilityErrorKindV1::UnsafeFilesystem
            if matches!(
                error.detail(),
                "repository directory contains a hard-linked regular file"
                    | "retained Windows regular file is unsafe"
                    | "repository directory contains a link or special file"
                    | "repository directory contains a link or reparse point"
                    | "repository directory contains a special file"
                    | "repository directory contains a non-UTF-8 child"
                    | "initialization root is not a link-free directory"
            ) =>
        {
            WorkObjectPathHealthTerminalV1::Refused
        }
        _ => WorkObjectPathHealthTerminalV1::Incomplete,
    };
    report.terminal_scope = Some(scope.to_owned());
    report.error_kind = Some(format!("{:?}", error.kind()));
    report.diagnostic = Some(error.detail().to_owned());
}
fn guarded_list(
    root: &RetainedRepositoryRootV1,
    path: &str,
) -> Result<
    Vec<crate::repository_durability::RepositoryDirectoryEntryV1>,
    RepositoryDurabilityErrorV1,
> {
    root.governance_physical_root_fingerprint_v1()?;
    let entries = root.list_directory_bounded(path, 4096)?;
    root.governance_physical_root_fingerprint_v1()?;
    Ok(entries)
}
fn inspect(root: &RetainedRepositoryRootV1, report: &mut WorkObjectPathHealthV1) {
    match root.initialization_handbook_exists() {
        Ok(false) => {
            report.terminal = WorkObjectPathHealthTerminalV1::Absent;
            report.terminal_scope = Some(".handbook".into());
            return;
        }
        Err(e) => {
            fail(report, ".handbook", e);
            return;
        }
        Ok(true) => {}
    }
    for (parent, child) in FIXED {
        let entries = match guarded_list(root, parent) {
            Ok(entries) => entries,
            Err(e) => {
                fail(report, parent, e);
                return;
            }
        };
        report.fixed_completed += 1;
        let target = format!("{parent}/{child}");
        match entries.iter().find(|entry| entry.name() == child) {
            None => {
                report.terminal = WorkObjectPathHealthTerminalV1::Absent;
                report.terminal_scope = Some(target);
                return;
            }
            Some(entry) if entry.kind() == RepositoryDirectoryEntryKindV1::Directory => {}
            Some(_) => {
                report.terminal = WorkObjectPathHealthTerminalV1::Incomplete;
                report.terminal_scope = Some(target);
                report.diagnostic = Some("required scope is not a directory".into());
                return;
            }
        }
    }
    let entries = match guarded_list(root, OBJECTS) {
        Ok(entries) => entries,
        Err(e) => {
            fail(report, OBJECTS, e);
            return;
        }
    };
    report.fixed_completed += 1;
    let mut shards = std::collections::BTreeMap::new();
    for entry in entries {
        let name = entry.name();
        if name.len() == 2
            && name
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            shards
                .entry(name.to_owned())
                .and_modify(|kind: &mut RepositoryDirectoryEntryKindV1| {
                    *kind = (*kind).min(entry.kind())
                })
                .or_insert(entry.kind());
        }
    }
    report.planned_shards = Some(shards.len() as u16);
    report.discovered_shards = Some(shards.keys().cloned().collect());
    #[cfg(test)]
    AFTER_DISCOVERY.with(|hook| {
        if let Some(hook) = hook.borrow_mut().take() {
            hook();
        }
    });
    for (shard, kind) in shards {
        let path = format!("{OBJECTS}/{shard}");
        if kind != RepositoryDirectoryEntryKindV1::Directory {
            report.terminal = WorkObjectPathHealthTerminalV1::Incomplete;
            report.terminal_scope = Some(path);
            report.diagnostic = Some("discovered shard is not a directory".into());
            return;
        }
        if let Err(e) = guarded_list(root, &path) {
            fail(report, &path, e);
            return;
        }
        report.completed_shards.push_str(&shard);
        report.completed_shard_count += 1;
    }
    report.terminal = WorkObjectPathHealthTerminalV1::Complete;
}

/// Retains the physical root until its caller finishes using the observation.
pub struct WorkObjectPathHealthObservationV1 {
    report: WorkObjectPathHealthV1,
    _root: Option<RetainedRepositoryRootV1>,
}
impl std::fmt::Debug for WorkObjectPathHealthObservationV1 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.report.fmt(f)
    }
}
impl std::ops::Deref for WorkObjectPathHealthObservationV1 {
    type Target = WorkObjectPathHealthV1;
    fn deref(&self) -> &Self::Target {
        &self.report
    }
}

/// Opens one exact physical repository root and inspects only directory paths.
pub fn check_work_object_paths_v1(
    repo_root: impl AsRef<Path>,
) -> WorkObjectPathHealthObservationV1 {
    let started = Instant::now();
    let mut report = WorkObjectPathHealthV1 {
        scope: "work-object-paths".into(),
        started_unix_ms: now_ms(),
        finished_unix_ms: 0,
        elapsed_ms: 0,
        fixed_completed: 0,
        planned_shards: None,
        completed_shard_count: 0,
        discovered_shards: None,
        completed_shards: String::new(),
        terminal: WorkObjectPathHealthTerminalV1::Incomplete,
        terminal_scope: None,
        error_kind: None,
        diagnostic: None,
    };
    let root = match RetainedRepositoryRootV1::open_exact(repo_root) {
        Ok(root) => {
            inspect(&root, &mut report);
            Some(root)
        }
        Err(e) => {
            fail(&mut report, "repository root", e);
            None
        }
    };
    report.elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    report.finished_unix_ms = now_ms();
    WorkObjectPathHealthObservationV1 {
        report,
        _root: root,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn windows_positive_unsafe_identity_is_refused_but_opaque_failures_are_incomplete() {
        let dir = tempfile::tempdir().unwrap();
        let base = check_work_object_paths_v1(dir.path()).report.clone();
        for (detail, expected) in [
            (
                "retained Windows regular file is unsafe",
                WorkObjectPathHealthTerminalV1::Refused,
            ),
            (
                "Windows directory child retained open failed",
                WorkObjectPathHealthTerminalV1::Incomplete,
            ),
            (
                "retained Windows file identity is unavailable",
                WorkObjectPathHealthTerminalV1::Incomplete,
            ),
            (
                "Windows directory changed identity during listing",
                WorkObjectPathHealthTerminalV1::Incomplete,
            ),
        ] {
            let mut report = base.clone();
            fail(
                &mut report,
                OBJECTS,
                RepositoryDurabilityErrorV1::initialization_refusal(
                    RepositoryDurabilityErrorKindV1::UnsafeFilesystem,
                    detail,
                ),
            );
            assert_eq!(report.terminal, expected, "{detail}");
            assert_eq!(report.terminal_scope.as_deref(), Some(OBJECTS));
            assert_eq!(report.error_kind.as_deref(), Some("UnsafeFilesystem"));
            assert_eq!(report.diagnostic.as_deref(), Some(detail));
        }
    }

    #[test]
    fn reports_absence_empty_populated_and_second_level_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let absent = check_work_object_paths_v1(dir.path());
        assert_eq!(absent.terminal, WorkObjectPathHealthTerminalV1::Absent);
        assert_eq!(absent.terminal_scope.as_deref(), Some(".handbook"));
        fs::create_dir_all(dir.path().join(OBJECTS)).unwrap();
        let empty = check_work_object_paths_v1(dir.path());
        assert_eq!(empty.terminal, WorkObjectPathHealthTerminalV1::Complete);
        assert_eq!(empty.fixed_completed, 5);
        assert_eq!(
            (empty.planned_shards, empty.completed_shard_count),
            (Some(0), 0)
        );
        assert_eq!(empty.discovered_shards.as_deref(), Some(""));
        for shard in ["00", "ab", "ff"] {
            fs::create_dir_all(dir.path().join(OBJECTS).join(shard)).unwrap();
        }
        fs::create_dir_all(dir.path().join(OBJECTS).join("ab/cd")).unwrap();
        fs::write(dir.path().join(OBJECTS).join("ab/cd/fault"), b"x").unwrap();
        fs::hard_link(
            dir.path().join(OBJECTS).join("ab/cd/fault"),
            dir.path().join("alias"),
        )
        .unwrap();
        fs::write(dir.path().join(OBJECTS).join("AC"), b"allowed").unwrap();
        let report = check_work_object_paths_v1(dir.path());
        assert_eq!(report.terminal, WorkObjectPathHealthTerminalV1::Complete);
        assert_eq!(report.discovered_shards.as_deref(), Some("00abff"));
        assert_eq!(report.completed_shards, "00abff");
        assert_eq!(
            (report.planned_shards, report.completed_shard_count),
            (Some(3), 3)
        );
    }

    #[test]
    fn different_shard_and_file_occupant_block_coverage() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(OBJECTS).join("ab")).unwrap();
        fs::create_dir_all(dir.path().join(OBJECTS).join("ff")).unwrap();
        let fault = dir.path().join(OBJECTS).join("ff/fault");
        fs::write(&fault, b"fault").unwrap();
        fs::hard_link(&fault, dir.path().join("alias")).unwrap();
        let report = check_work_object_paths_v1(dir.path());
        assert_eq!(report.terminal, WorkObjectPathHealthTerminalV1::Refused);
        assert_eq!(
            report.terminal_scope.as_deref(),
            Some(".handbook/work-state/v1/database/objects/ff")
        );
        assert_eq!(report.discovered_shards.as_deref(), Some("abff"));
        assert_eq!(
            (report.planned_shards, report.completed_shard_count),
            (Some(2), 1)
        );
        assert_eq!(report.completed_shards, "ab");
        fs::remove_file(dir.path().join("alias")).unwrap();
        fs::remove_file(fault).unwrap();
        fs::write(dir.path().join(OBJECTS).join("cc"), b"file").unwrap();
        let report = check_work_object_paths_v1(dir.path());
        assert_eq!(report.terminal, WorkObjectPathHealthTerminalV1::Incomplete);
        assert_eq!(
            report.terminal_scope.as_deref(),
            Some(".handbook/work-state/v1/database/objects/cc")
        );
        assert_eq!(report.completed_shards, "ab");
    }

    #[test]
    fn discovered_shard_disappearance_is_incomplete() {
        let dir = tempfile::tempdir().unwrap();
        let shard = dir.path().join(OBJECTS).join("ab");
        fs::create_dir_all(&shard).unwrap();
        AFTER_DISCOVERY.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || fs::remove_dir(shard).unwrap()))
        });
        let report = check_work_object_paths_v1(dir.path());
        assert_eq!(report.terminal, WorkObjectPathHealthTerminalV1::Incomplete);
        assert_eq!(report.discovered_shards.as_deref(), Some("ab"));
        assert_eq!(
            (report.planned_shards, report.completed_shard_count),
            (Some(1), 0)
        );
        assert_eq!(report.completed_shards, "");
        assert_eq!(
            report.terminal_scope.as_deref(),
            Some(".handbook/work-state/v1/database/objects/ab")
        );
        assert!(report.error_kind.is_some());
    }

    #[test]
    fn entry_bound_is_incomplete_without_discovery_claim() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(OBJECTS)).unwrap();
        for n in 0..4097 {
            fs::write(dir.path().join(OBJECTS).join(format!("entry-{n:04}")), b"").unwrap();
        }
        let report = check_work_object_paths_v1(dir.path());
        assert_eq!(report.terminal, WorkObjectPathHealthTerminalV1::Incomplete);
        assert_eq!(report.error_kind.as_deref(), Some("BoundExceeded"));
        assert_eq!(report.fixed_completed, 4);
        assert_eq!(report.discovered_shards, None);
        assert_eq!(
            (report.planned_shards, report.completed_shard_count),
            (None, 0)
        );
    }
}
