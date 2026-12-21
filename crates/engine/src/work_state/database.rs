//! Root-relative database capability. The reusable crate never receives an
//! ambient repository path or a Handbook permission/authority token.
use crate::{RepositoryExclusiveLockV1, RepositoryReadV1, RetainedRepositoryRootV1};
use file_native::{Backend, Storage};
#[derive(Clone)]
pub(super) struct WorkFs<'a> {
    pub root: &'a RetainedRepositoryRootV1,
    pub prefix: String,
    pub physical: String,
}
impl WorkFs<'_> {
    fn path(&self, p: &str) -> String {
        format!("{}/{p}", self.prefix)
    }
}
impl Storage for WorkFs<'_> {
    fn validate(&self) -> file_native::Result<()> {
        if self.root.governance_physical_root_fingerprint_v1()? != self.physical {
            return Err("original work physical root required".into());
        }
        Ok(())
    }
    fn read(&self, p: &str, n: usize) -> file_native::Result<Option<Vec<u8>>> {
        self.validate()?;
        let parts: Vec<_> = p.split('/').collect();
        let object = parts.len() == 4
            && parts[0] == "objects"
            && parts[3].len() == 64
            && parts[3]
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            && parts[1] == &parts[3][..2]
            && parts[2] == &parts[3][2..4];
        Ok(
            match if self.prefix == ".handbook/work-state/v1/database" && object {
                self.root
                    .read_work_object_optional_bounded(&self.path(p), n)?
            } else {
                self.root
                    .read_local_owner_optional_bounded(&self.path(p), n)?
            } {
                RepositoryReadV1::Absent => None,
                RepositoryReadV1::Found(b) => Some(b),
            },
        )
    }
    fn mkdir(&self, p: &str) -> file_native::Result<()> {
        self.validate()?;
        self.root.create_directories(&self.path(p))?;
        Ok(())
    }
    fn write_new(&self, p: &str, b: &[u8]) -> file_native::Result<()> {
        self.validate()?;
        self.root.write_new_durable(&self.path(p), b)?;
        self.validate()
    }
    fn rename_new(&self, a: &str, b: &str) -> file_native::Result<()> {
        self.validate()?;
        self.root
            .rename_noreplace_durable(&self.path(a), &self.path(b))?;
        self.validate()
    }
    fn displace(&self, a: &str, expected: &[u8], b: &str) -> file_native::Result<()> {
        self.validate()?;
        self.root
            .displace_exact_durable(&self.path(a), expected, &self.path(b))?;
        self.validate()
    }
    fn remove(&self, p: &str) -> file_native::Result<()> {
        self.validate()?;
        self.validate()?;
        if matches!(
            self.root
                .read_local_owner_optional_bounded(&self.path(p), 16 * 1024 * 1024)?,
            RepositoryReadV1::Found(_)
        ) {
            self.root.remove_regular_durable(&self.path(p))?;
        }
        self.validate()
    }
    fn directory_sync_supported(&self) -> bool {
        cfg!(unix)
    }
}
impl Backend for WorkFs<'_> {
    type Guard = RepositoryExclusiveLockV1;
    fn lock(&self, p: &str) -> file_native::Result<Self::Guard> {
        self.validate()?;
        Ok(self
            .root
            .acquire_existing_exclusive_lock_v1(&self.path(p))?)
    }
    fn try_lock(&self, p: &str) -> file_native::Result<Option<Self::Guard>> {
        self.validate()?;
        Ok(self
            .root
            .try_acquire_existing_exclusive_lock_v1(&self.path(p))?)
    }
    fn lock_identity(&self, g: &Self::Guard) -> file_native::Result<String> {
        Ok(g.physical_fingerprint_v1()?)
    }
    fn validate_lock(&self, p: &str, g: &Self::Guard) -> file_native::Result<()> {
        g.validate_at(self.root, &self.path(p))?;
        self.validate()
    }
}
pub(super) fn db_error(e: impl std::fmt::Display) -> super::LocalAuthorityRefusalV1 {
    crate::local_authority::refuse("work_database", &e.to_string())
}

#[cfg(test)]
mod object_path_tests {
    use super::*;
    use crate::repository_durability::WORK_OBJECT_OBSERVATIONS;
    use std::fs;

    const PREFIX: &str = ".handbook/work-state/v1/database";
    const ID: &str = "abcd000000000000000000000000000000000000000000000000000000000000";
    const OBJECT: &str =
        "objects/ab/cd/abcd000000000000000000000000000000000000000000000000000000000000";

    fn fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(PREFIX).join(OBJECT);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"object").unwrap();
        dir
    }
    fn root(dir: &tempfile::TempDir) -> RetainedRepositoryRootV1 {
        RetainedRepositoryRootV1::open_exact(dir.path()).unwrap()
    }
    fn work(root: &RetainedRepositoryRootV1) -> WorkFs<'_> {
        WorkFs {
            root,
            prefix: PREFIX.into(),
            physical: root.governance_physical_root_fingerprint_v1().unwrap(),
        }
    }
    fn parents() -> [&'static str; 6] {
        [
            ".handbook",
            ".handbook/work-state",
            ".handbook/work-state/v1",
            PREFIX,
            ".handbook/work-state/v1/database/objects",
            ".handbook/work-state/v1/database/objects/ab",
        ]
    }

    #[test]
    fn selected_read_enumerates_six_parents_and_skips_only_unselected_metadata() {
        for parent in parents() {
            let dir = fixture();
            let other = dir.path().join(parent).join("unselected");
            fs::write(&other, b"fault").unwrap();
            fs::hard_link(&other, dir.path().join("alias")).unwrap();
            let root = root(&dir);
            let io = work(&root);
            assert!(root
                .read_local_owner_optional_bounded(&format!("{PREFIX}/{OBJECT}"), 64)
                .is_err());
            WORK_OBJECT_OBSERVATIONS.with(|events| events.borrow_mut().clear());
            assert_eq!(io.read(OBJECT, 64).unwrap(), Some(b"object".to_vec()));
            let events = WORK_OBJECT_OBSERVATIONS.with(|events| events.borrow().clone());
            let lists: Vec<_> = events
                .iter()
                .filter(|e| e.0 == "list")
                .map(|e| e.1.as_str())
                .collect();
            assert_eq!(lists, parents());
            let metadata: Vec<_> = events
                .iter()
                .filter(|e| e.0 == "metadata")
                .map(|e| e.1.as_str())
                .collect();
            assert_eq!(
                metadata,
                ["work-state", "v1", "database", "objects", "ab", "cd"]
            );
            #[cfg(windows)]
            {
                assert_eq!(events.iter().filter(|e| e.0 == "guard").count(), 6);
                assert_eq!(events.iter().filter(|e| e.0 == "postcheck").count(), 6);
            }
            assert!(io.remove(OBJECT).is_err());
            let absent = format!("objects/ab/cd/{}1", &ID[..63]);
            assert!(io.remove(&absent).is_err());
            assert!(dir.path().join(PREFIX).join(OBJECT).exists());
        }
    }

    #[test]
    fn selected_and_final_hardlinks_refuse_and_other_routes_remain_strict() {
        let dir = fixture();
        fs::hard_link(
            dir.path().join(PREFIX).join(OBJECT),
            dir.path().join(".handbook/alias"),
        )
        .unwrap();
        let root = root(&dir);
        let io = work(&root);
        assert!(io.read(OBJECT, 64).is_err());
        fs::remove_file(dir.path().join(".handbook/alias")).unwrap();
        let sibling = dir.path().join(".handbook/unselected");
        fs::write(&sibling, b"fault").unwrap();
        fs::hard_link(&sibling, dir.path().join(".handbook/alias")).unwrap();
        for path in [
            "STORE.json",
            "objects/ab/cd/bad",
            "objects/ab/cd/ABCD000000000000000000000000000000000000000000000000000000000000",
            "objects/zz/cd/abcd000000000000000000000000000000000000000000000000000000000000",
        ] {
            assert!(io.read(path, 64).is_err(), "{path}");
        }
        let staged = WorkFs {
            root: &root,
            prefix: ".handbook/work-state-stage/v1/database".into(),
            physical: io.physical.clone(),
        };
        assert!(staged.read(OBJECT, 64).is_err());
    }

    #[test]
    fn selected_parent_file_and_missing_parent_are_distinguished() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".handbook")).unwrap();
        fs::write(dir.path().join(".handbook/work-state"), b"file").unwrap();
        let root = root(&dir);
        assert!(work(&root).read(OBJECT, 64).is_err());
        fs::remove_file(dir.path().join(".handbook/work-state")).unwrap();
        assert_eq!(work(&root).read(OBJECT, 64).unwrap(), None);
    }

    #[test]
    fn controlled_sibling_and_selected_changes_are_distinguished() {
        use crate::repository_durability::WORK_OBJECT_GATE;
        for selected_change in [false, true] {
            let dir = fixture();
            let root = root(&dir);
            let path = dir.path().to_path_buf();
            let (started_tx, started_rx) = std::sync::mpsc::channel();
            let (resumed_tx, resumed_rx) = std::sync::mpsc::channel();
            WORK_OBJECT_GATE.with(|gate| {
                *gate.borrow_mut() = Some(("work-state".into(), started_tx, resumed_rx))
            });
            let worker = std::thread::spawn(move || {
                started_rx
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .unwrap();
                let result = if selected_change {
                    fs::rename(
                        path.join(".handbook/work-state"),
                        path.join(".handbook/displaced"),
                    )
                } else {
                    fs::write(path.join(".handbook/fault"), b"fault").and_then(|_| {
                        fs::hard_link(
                            path.join(".handbook/fault"),
                            path.join(".handbook/fault-alias"),
                        )
                    })
                };
                resumed_tx.send(()).unwrap();
                result
            });
            let result = work(&root).read(OBJECT, 64);
            worker.join().unwrap().unwrap();
            if selected_change {
                assert!(result.is_err());
            } else {
                assert_eq!(result.unwrap(), Some(b"object".to_vec()));
            }
        }
    }

    #[test]
    fn clean_removal_and_final_absence_remain_supported() {
        let dir = fixture();
        let root = root(&dir);
        let io = work(&root);
        io.remove(OBJECT).unwrap();
        assert_eq!(io.read(OBJECT, 64).unwrap(), None);
        io.remove(OBJECT).unwrap();
    }

    #[test]
    fn selected_parent_name_comparison_is_case_exact() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(PREFIX).join("objects/AB/cd").join(ID);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"object").unwrap();
        let root = root(&dir);
        assert!(matches!(
            root.read_local_owner_optional_bounded(&format!("{PREFIX}/{OBJECT}"), 64)
                .unwrap(),
            RepositoryReadV1::Absent
        ));
        assert_eq!(work(&root).read(OBJECT, 64).unwrap(), None);
    }

    #[test]
    fn all_names_count_toward_the_directory_bound() {
        let dir = fixture();
        let parent = dir.path().join(".handbook");
        for n in 0..4096 {
            fs::write(parent.join(format!("sibling-{n:04}")), b"").unwrap();
        }
        let root = root(&dir);
        assert!(work(&root).read(OBJECT, 64).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_read_sharing_refusal_is_selected_only() {
        use std::os::windows::fs::OpenOptionsExt;
        for parent in parents() {
            let dir = fixture();
            let other = dir.path().join(parent).join("unselected");
            fs::write(&other, b"fault").unwrap();
            let root = root(&dir);
            let io = work(&root);
            let denied = fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(other)
                .unwrap();
            assert!(root
                .read_local_owner_optional_bounded(&format!("{PREFIX}/{OBJECT}"), 64)
                .is_err());
            assert_eq!(io.read(OBJECT, 64).unwrap(), Some(b"object".to_vec()));
            assert!(io.remove(OBJECT).is_err());
            drop(denied);
        }
        let dir = fixture();
        let root = root(&dir);
        let denied = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(dir.path().join(PREFIX).join(OBJECT))
            .unwrap();
        assert!(work(&root).read(OBJECT, 64).is_err());
        drop(denied);
    }

    #[cfg(windows)]
    #[test]
    fn windows_fixture_symlinks_and_junctions_follow_selected_boundary() {
        use std::os::windows::fs::{symlink_dir, symlink_file};
        fn junction(parent: &std::path::Path, name: &str, target: &str) {
            let output = std::process::Command::new("cmd.exe")
                .current_dir(parent)
                .args(["/C", "mklink", "/J", name, target])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "junction creation failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                fs::canonicalize(parent.join(name)).unwrap(),
                fs::canonicalize(parent.join(target)).unwrap()
            );
        }
        let dir = tempfile::Builder::new()
            .prefix("work-object-links-")
            .tempdir()
            .unwrap();
        let object = dir.path().join(PREFIX).join(OBJECT);
        fs::create_dir_all(object.parent().unwrap()).unwrap();
        fs::write(&object, b"object").unwrap();
        let handbook = dir.path().join(".handbook");
        fs::create_dir(handbook.join("junction-target")).unwrap();
        fs::write(handbook.join("symlink-target"), b"target").unwrap();
        symlink_file(
            handbook.join("symlink-target"),
            handbook.join("unselected-file-link"),
        )
        .unwrap();
        symlink_dir(
            handbook.join("junction-target"),
            handbook.join("unselected-dir-link"),
        )
        .unwrap();
        junction(&handbook, "unselected-junction", "junction-target");
        let root = root(&dir);
        let io = work(&root);
        assert!(root
            .read_local_owner_optional_bounded(&format!("{PREFIX}/{OBJECT}"), 64)
            .is_err());
        assert_eq!(io.read(OBJECT, 64).unwrap(), Some(b"object".to_vec()));
        println!("unselected file symlink, directory symlink, and junction bypassed; strict read refused");
        fs::remove_file(handbook.join("unselected-file-link")).unwrap();
        fs::remove_dir(handbook.join("unselected-dir-link")).unwrap();
        fs::remove_dir(handbook.join("unselected-junction")).unwrap();
        fs::rename(handbook.join("work-state"), handbook.join("actual-state")).unwrap();
        junction(&handbook, "work-state", "actual-state");
        let error = io.read(OBJECT, 64).unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<crate::RepositoryDurabilityErrorV1>()
                .unwrap()
                .kind(),
            crate::RepositoryDurabilityErrorKindV1::UnsafeFilesystem
        );
        println!("selected junction refused");
        fs::remove_dir(handbook.join("work-state")).unwrap();
        symlink_dir(handbook.join("actual-state"), handbook.join("work-state")).unwrap();
        let error = io.read(OBJECT, 64).unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<crate::RepositoryDurabilityErrorV1>()
                .unwrap()
                .kind(),
            crate::RepositoryDurabilityErrorKindV1::UnsafeFilesystem
        );
        println!("selected directory symlink refused");
        fs::remove_dir(handbook.join("work-state")).unwrap();
        fs::rename(handbook.join("actual-state"), handbook.join("work-state")).unwrap();
        let real_object = handbook.join("real-object");
        fs::rename(&object, &real_object).unwrap();
        symlink_file(&real_object, &object).unwrap();
        let error = io.read(OBJECT, 64).unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<crate::RepositoryDurabilityErrorV1>()
                .unwrap()
                .kind(),
            crate::RepositoryDurabilityErrorKindV1::UnsafeFilesystem
        );
        println!("selected final file symlink refused");
        fs::remove_file(&object).unwrap();
        fs::rename(&real_object, &object).unwrap();
        assert_eq!(io.read(OBJECT, 64).unwrap(), Some(b"object".to_vec()));
        println!("fixture links removed and selected read restored");
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires explicitly prepared ACL fixture; proof remains pending"]
    fn windows_fixture_acl_denied_unselected_file_is_not_opened() {
        let fixture = std::path::PathBuf::from(
            std::env::var_os("WORK_OBJECT_ACL_FIXTURE").expect("explicit isolated ACL fixture"),
        );
        let denied = fixture.join(".handbook/acl-denied");
        let error = fs::OpenOptions::new().read(true).open(&denied).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        let root = RetainedRepositoryRootV1::open_exact(&fixture).unwrap();
        let strict = root.read_local_owner_optional_bounded(&format!("{PREFIX}/{OBJECT}"), 64);
        assert!(strict.is_err());
        assert_eq!(
            work(&root).read(OBJECT, 64).unwrap(),
            Some(b"object".to_vec())
        );
        println!("native read open denied; strict read refused; selected object read succeeded");
    }

    #[cfg(windows)]
    #[test]
    #[allow(
        unsafe_code,
        reason = "fixture-local observation of the selected Windows delete-pending state"
    )]
    fn windows_selected_delete_pending_is_observed_before_read() {
        use std::ffi::c_void;
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
        #[repr(C)]
        struct Disposition {
            delete_file: u8,
        }
        #[repr(C)]
        struct Standard {
            allocation: i64,
            size: i64,
            links: u32,
            pending: u8,
            directory: u8,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn SetFileInformationByHandle(
                handle: *mut c_void,
                class: i32,
                info: *mut c_void,
                size: u32,
            ) -> i32;
            fn GetFileInformationByHandleEx(
                handle: *mut c_void,
                class: i32,
                info: *mut c_void,
                size: u32,
            ) -> i32;
        }
        let dir = tempfile::Builder::new()
            .prefix("work-object-delete-pending-")
            .tempdir()
            .unwrap();
        let handbook = dir.path().join(".handbook");
        fs::create_dir(&handbook).unwrap();
        let selected = handbook.join("work-state");
        fs::write(&selected, b"fixture").unwrap();
        let root = RetainedRepositoryRootV1::open_exact(dir.path()).unwrap();
        let file = fs::OpenOptions::new()
            .access_mode(0x8000_0000 | 0x0001_0000)
            .share_mode(0x1 | 0x2 | 0x4)
            .custom_flags(0x0020_0000)
            .open(&selected)
            .unwrap();
        let mut disposition = Disposition { delete_file: 1 };
        let marked = unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle(),
                4,
                (&mut disposition as *mut Disposition).cast(),
                std::mem::size_of::<Disposition>() as u32,
            )
        };
        assert_ne!(
            marked,
            0,
            "mark fixture delete pending failed: {}",
            std::io::Error::last_os_error()
        );
        let mut info = Standard {
            allocation: 0,
            size: 0,
            links: 0,
            pending: 0,
            directory: 0,
        };
        let observed = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                1,
                (&mut info as *mut Standard).cast(),
                std::mem::size_of::<Standard>() as u32,
            )
        };
        assert_ne!(
            observed,
            0,
            "observe delete pending failed: {}",
            std::io::Error::last_os_error()
        );
        assert_ne!(
            info.pending, 0,
            "native handle did not report delete-pending"
        );
        let visible = fs::read_dir(&handbook)
            .unwrap()
            .any(|entry| entry.unwrap().file_name() == "work-state");
        println!("selected name enumerated while delete-pending: {visible}");
        assert!(
            visible,
            "selected name hidden by native enumeration; no refusal proof"
        );
        let result = work(&root).read(OBJECT, 64);
        println!("selected delete-pending read result: {result:?}");
        assert!(result.is_err(), "absence is not a refusal pass");
        drop(file);
        assert!(!selected.exists());
        println!("delete-pending fixture file disappeared after handle close");
    }

    #[cfg(unix)]
    #[test]
    fn invalid_unselected_native_names_still_refuse() {
        use std::os::unix::ffi::OsStringExt;
        for name in [
            std::ffi::OsString::from("invalid\\name"),
            std::ffi::OsString::from_vec(vec![b'x', 0xff]),
        ] {
            let dir = fixture();
            fs::write(dir.path().join(".handbook").join(name), b"").unwrap();
            let root = root(&dir);
            assert!(work(&root).read(OBJECT, 64).is_err());
        }
    }
    #[cfg(feature = "test-support")]
    #[test]
    fn positive_publication_writes_outputs_despite_unselected_fault() {
        use file_native::{Database, PublicationBoundary, Transaction};
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(PREFIX)).unwrap();
        let root = root(&dir);
        let io = work(&root);
        let db = Database::create(io, "publication-fault").unwrap();
        let mut tx = Transaction::new(db.version().unwrap(), "original", b"receipt".to_vec());
        tx.put("key", b"value".to_vec()).unwrap();
        let child = dir.path().join(".handbook/unselected");
        let alias = dir.path().join(".handbook/unselected-alias");
        let mut owned = Vec::new();
        let outcome = db
            .publish_with_boundary(tx, |at| {
                if at == PublicationBoundary::Owned {
                    let active: serde_json::Value = serde_json::from_slice(&fs::read(
                        dir.path().join(PREFIX).join("active.json"),
                    )?)?;
                    owned = active["value"]["positive"]["owned"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|v| v.as_str().unwrap().to_owned())
                        .collect();
                    assert!(!owned.is_empty());
                    fs::write(&child, b"fault")?;
                    fs::hard_link(&child, &alias)?;
                    assert!(root
                        .read_local_owner_optional_bounded(
                            &format!("{PREFIX}/objects/ab/cd/{ID}"),
                            64
                        )
                        .is_err());
                }
                if at == PublicationBoundary::Outputs {
                    for id in &owned {
                        assert!(dir
                            .path()
                            .join(PREFIX)
                            .join(format!("objects/{}/{}/{}", &id[..2], &id[2..4], id))
                            .is_file());
                    }
                    fs::remove_file(&alias)?;
                    fs::remove_file(&child)?;
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(
            outcome.disposition,
            file_native::OriginalDisposition::Selected
        );
        assert_eq!(db.get("key").unwrap(), Some(b"value".to_vec()));
        assert!(matches!(
            db.resolve("original").unwrap(),
            file_native::OriginalResolution::Resolved(_)
        ));
    }

    #[cfg(feature = "test-support")]
    #[derive(Clone)]
    struct FaultAfterAbsent<'a> {
        inner: WorkFs<'a>,
        fixture: std::path::PathBuf,
        state: std::rc::Rc<std::cell::RefCell<(bool, Option<String>, bool)>>,
        present_target: std::rc::Rc<std::cell::RefCell<Option<String>>>,
    }
    #[cfg(feature = "test-support")]
    impl Storage for FaultAfterAbsent<'_> {
        fn validate(&self) -> file_native::Result<()> {
            self.inner.validate()
        }
        fn read(&self, p: &str, n: usize) -> file_native::Result<Option<Vec<u8>>> {
            let result = self.inner.read(p, n)?;
            let target = self.present_target.borrow();
            let trigger = if let Some(target) = target.as_deref() {
                p == target && result.is_some()
            } else {
                p.starts_with("objects/") && result.is_none()
            };
            if trigger && self.state.borrow().0 {
                fs::write(self.fixture.join(".handbook/fault"), b"fault")?;
                fs::hard_link(
                    self.fixture.join(".handbook/fault"),
                    self.fixture.join(".handbook/fault-alias"),
                )?;
                let mut state = self.state.borrow_mut();
                state.0 = false;
                state.1 = Some(p.into());
            }
            Ok(result)
        }
        fn mkdir(&self, p: &str) -> file_native::Result<()> {
            self.inner.mkdir(p)
        }
        fn write_new(&self, p: &str, b: &[u8]) -> file_native::Result<()> {
            self.inner.write_new(p, b)
        }
        fn rename_new(&self, a: &str, b: &str) -> file_native::Result<()> {
            self.inner.rename_new(a, b)
        }
        fn displace(&self, a: &str, e: &[u8], b: &str) -> file_native::Result<()> {
            self.inner.displace(a, e, b)
        }
        fn remove(&self, p: &str) -> file_native::Result<()> {
            let relevant = self
                .state
                .borrow()
                .1
                .as_ref()
                .is_some_and(|object| p == object || p == format!("{object}.writing"));
            if relevant {
                self.state.borrow_mut().2 = true;
            }
            self.inner.remove(p)
        }
        fn directory_sync_supported(&self) -> bool {
            self.inner.directory_sync_supported()
        }
    }
    #[cfg(feature = "test-support")]
    impl Backend for FaultAfterAbsent<'_> {
        type Guard = <WorkFs<'static> as Backend>::Guard;
        fn lock(&self, p: &str) -> file_native::Result<Self::Guard> {
            self.inner.lock(p)
        }
        fn try_lock(&self, p: &str) -> file_native::Result<Option<Self::Guard>> {
            self.inner.try_lock(p)
        }
        fn validate_lock(&self, p: &str, g: &Self::Guard) -> file_native::Result<()> {
            self.inner.validate_lock(p, g)
        }
        fn lock_identity(&self, g: &Self::Guard) -> file_native::Result<String> {
            self.inner.lock_identity(g)
        }
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn negative_recovery_refuses_at_strict_writing_barrier() {
        use file_native::{Database, PublicationBoundary, Transaction};
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(PREFIX)).unwrap();
        let root = root(&dir);
        let state = std::rc::Rc::new(std::cell::RefCell::new((false, None, false)));
        let io = FaultAfterAbsent {
            inner: work(&root),
            fixture: dir.path().to_path_buf(),
            state: state.clone(),
            present_target: Default::default(),
        };
        let db = Database::create(io, "recovery-fault").unwrap();
        let mut tx = Transaction::new(db.version().unwrap(), "original", b"receipt".to_vec());
        tx.put("key", b"value".to_vec()).unwrap();
        let interrupted = db.publish_with_boundary(tx, |at| {
            if at == PublicationBoundary::Owned {
                return Err("test-owned-interruption".into());
            }
            Ok(())
        });
        assert!(interrupted.is_err());
        state.borrow_mut().0 = true;
        assert!(db.recover().is_err());
        let saved = state.borrow();
        assert!(!saved.0);
        assert!(
            saved.2,
            "the exact .writing remove must have been attempted"
        );
        let object = saved.1.as_ref().unwrap();
        assert!(!dir.path().join(PREFIX).join(object).exists());
        assert!(!dir
            .path()
            .join(PREFIX)
            .join(format!("{object}.writing"))
            .exists());
        drop(saved);
        fs::remove_file(dir.path().join(".handbook/fault-alias")).unwrap();
        fs::remove_file(dir.path().join(".handbook/fault")).unwrap();
        db.recover().unwrap();
        assert!(matches!(
            db.resolve("original").unwrap(),
            file_native::OriginalResolution::Resolved(_)
        ));
        assert_eq!(db.get("key").unwrap(), None);
    }

    #[test]
    fn maintenance_advances_past_absent_retirement_then_removes_present() {
        use file_native::{Database, MaintenanceBudget, Transaction};
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(PREFIX)).unwrap();
        let root = root(&dir);
        let io = work(&root);
        let db = Database::create(io.clone(), "maintenance-absence").unwrap();
        let mut first = Transaction::new(db.version().unwrap(), "first", b"receipt-1".to_vec());
        first.put("key", b"before".to_vec()).unwrap();
        db.publish(first).unwrap();
        let drained = db.maintain(MaintenanceBudget::default()).unwrap();
        assert!(drained.complete);
        let mut second = Transaction::new(db.version().unwrap(), "second", b"receipt-2".to_vec());
        second.put("key", b"after".to_vec()).unwrap();
        db.publish(second).unwrap();
        let sequence = db.version().unwrap().sequence;
        let hex = format!("{sequence:016x}");
        let event = format!(
            "retirements/{}/{}/{}/{}/{}/{}/{}/{}",
            &hex[..2],
            &hex[2..4],
            &hex[4..6],
            &hex[6..8],
            &hex[8..10],
            &hex[10..12],
            &hex[12..14],
            hex
        );
        let event: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.path().join(PREFIX).join(event)).unwrap())
                .unwrap();
        let retired = event["retired"].as_array().unwrap();
        assert!(retired.len() >= 2);
        let object = |id: &str| format!("objects/{}/{}/{}", &id[..2], &id[2..4], id);
        let absent = object(retired[0].as_str().unwrap());
        let present = object(retired[1].as_str().unwrap());
        io.remove(&absent).unwrap();
        assert!(dir.path().join(PREFIX).join(&present).is_file());
        let budget = MaintenanceBudget {
            items: 1,
            bytes: 1024 * 1024,
        };
        let skipped = db.maintain(budget).unwrap();
        assert_eq!(
            (
                skipped.sequence,
                skipped.item,
                skipped.visited,
                skipped.removed_files
            ),
            (sequence, 1, 1, 0)
        );
        let removed = db.maintain(budget).unwrap();
        assert_eq!(
            (
                removed.sequence,
                removed.item,
                removed.visited,
                removed.removed_files
            ),
            (sequence, 2, 1, 1)
        );
        assert!(!dir.path().join(PREFIX).join(present).exists());
        assert_eq!(db.get("key").unwrap(), Some(b"after".to_vec()));
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn maintenance_present_retirement_refuses_strict_remove_with_bad_sibling() {
        use file_native::{Database, MaintenanceBudget, Transaction};
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(PREFIX)).unwrap();
        let root = root(&dir);
        let state = std::rc::Rc::new(std::cell::RefCell::new((false, None, false)));
        let present_target = std::rc::Rc::new(std::cell::RefCell::new(None));
        let io = FaultAfterAbsent {
            inner: work(&root),
            fixture: dir.path().to_path_buf(),
            state: state.clone(),
            present_target: present_target.clone(),
        };
        let db = Database::create(io, "maintenance-present-fault").unwrap();
        let mut first = Transaction::new(db.version().unwrap(), "first", b"receipt-1".to_vec());
        first.put("key", b"before".to_vec()).unwrap();
        db.publish(first).unwrap();
        assert!(db.maintain(MaintenanceBudget::default()).unwrap().complete);
        let mut second = Transaction::new(db.version().unwrap(), "second", b"receipt-2".to_vec());
        second.put("key", b"after".to_vec()).unwrap();
        db.publish(second).unwrap();
        let sequence = db.version().unwrap().sequence;
        let hex = format!("{sequence:016x}");
        let event = format!(
            "retirements/{}/{}/{}/{}/{}/{}/{}/{}",
            &hex[..2],
            &hex[2..4],
            &hex[4..6],
            &hex[6..8],
            &hex[8..10],
            &hex[10..12],
            &hex[12..14],
            hex
        );
        let event: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.path().join(PREFIX).join(event)).unwrap())
                .unwrap();
        let id = event["retired"].as_array().unwrap()[0].as_str().unwrap();
        let object = format!("objects/{}/{}/{}", &id[..2], &id[2..4], id);
        assert!(dir.path().join(PREFIX).join(&object).is_file());
        let cursor_path = dir.path().join(PREFIX).join("maintenance.json");
        let cursor_before = fs::read(&cursor_path).unwrap();
        *present_target.borrow_mut() = Some(object.clone());
        state.borrow_mut().0 = true;
        let budget = MaintenanceBudget {
            items: 1,
            bytes: 1024 * 1024,
        };
        assert!(db.maintain(budget).is_err());
        assert!(
            state.borrow().2,
            "strict remove must be attempted for the observed present object"
        );
        assert_eq!(fs::read(&cursor_path).unwrap(), cursor_before);
        assert!(dir.path().join(PREFIX).join(&object).is_file());
        fs::remove_file(dir.path().join(".handbook/fault-alias")).unwrap();
        fs::remove_file(dir.path().join(".handbook/fault")).unwrap();
        let progress = db.maintain(budget).unwrap();
        assert_eq!(
            (
                progress.sequence,
                progress.item,
                progress.visited,
                progress.removed_files
            ),
            (sequence, 1, 1, 1)
        );
        assert!(!dir.path().join(PREFIX).join(object).exists());
    }

    #[test]
    fn required_selected_object_absence_refuses_in_database_read() {
        use file_native::{Database, Transaction};
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(PREFIX)).unwrap();
        let root = root(&dir);
        let io = work(&root);
        let db = Database::create(io.clone(), "required-object").unwrap();
        let mut tx = Transaction::new(db.version().unwrap(), "original", b"receipt".to_vec());
        tx.put("key", b"value".to_vec()).unwrap();
        db.publish(tx).unwrap();
        assert_eq!(db.get("key").unwrap(), Some(b"value".to_vec()));
        let selected_path = dir.path().join(PREFIX).join("SELECTED.json");
        let selected_bytes = fs::read(&selected_path).unwrap();
        let selected: serde_json::Value = serde_json::from_slice(&selected_bytes).unwrap();
        let id = selected["version"]["root"].as_str().unwrap();
        let object = format!("objects/{}/{}/{}", &id[..2], &id[2..4], id);
        io.remove(&object).unwrap();
        let error = db.get("key").unwrap_err().to_string();
        assert!(
            error.contains("required immutable object missing"),
            "{error}"
        );
        assert_eq!(fs::read(selected_path).unwrap(), selected_bytes);
    }

    #[test]
    fn health_reports_six_strict_fault_positions_while_selected_read_succeeds() {
        use crate::work_state::{check_work_object_paths_v1, WorkObjectPathHealthTerminalV1};
        for parent in parents() {
            let dir = fixture();
            let fault = dir.path().join(parent).join("unselected");
            fs::write(&fault, b"fault").unwrap();
            fs::hard_link(&fault, dir.path().join("alias")).unwrap();
            let root = root(&dir);
            let io = work(&root);
            assert!(root
                .read_local_owner_optional_bounded(&format!("{PREFIX}/{OBJECT}"), 64)
                .is_err());
            assert_eq!(io.read(OBJECT, 64).unwrap(), Some(b"object".to_vec()));
            let health = check_work_object_paths_v1(dir.path());
            assert_eq!(
                health.terminal,
                WorkObjectPathHealthTerminalV1::Refused,
                "{parent}: {health:?}"
            );
            assert_eq!(health.terminal_scope.as_deref(), Some(parent));
        }
    }
    #[cfg(feature = "test-support")]
    #[derive(Clone)]
    struct FaultDuringAbsentRead<'a> {
        inner: WorkFs<'a>,
        fixture: std::path::PathBuf,
        target: std::rc::Rc<std::cell::RefCell<Option<String>>>,
        observed: std::rc::Rc<std::cell::Cell<bool>>,
    }
    #[cfg(feature = "test-support")]
    impl Storage for FaultDuringAbsentRead<'_> {
        fn validate(&self) -> file_native::Result<()> {
            self.inner.validate()
        }
        fn read(&self, p: &str, n: usize) -> file_native::Result<Option<Vec<u8>>> {
            if self.target.borrow().as_deref() == Some(p) {
                self.target.borrow_mut().take();
                let fault = self.fixture.join(".handbook/fault");
                let alias = self.fixture.join(".handbook/fault-alias");
                fs::write(&fault, b"fault")?;
                fs::hard_link(&fault, &alias)?;
                assert!(self
                    .inner
                    .root
                    .read_local_owner_optional_bounded(&self.inner.path(p), n)
                    .is_err());
                let result = self.inner.read(p, n);
                assert_eq!(result.as_ref().unwrap(), &None);
                let health = crate::work_state::check_work_object_paths_v1(&self.fixture);
                assert_eq!(
                    health.terminal,
                    crate::work_state::WorkObjectPathHealthTerminalV1::Refused
                );
                assert_eq!(health.terminal_scope.as_deref(), Some(".handbook"));
                fs::remove_file(alias)?;
                fs::remove_file(fault)?;
                self.observed.set(true);
                return result;
            }
            self.inner.read(p, n)
        }
        fn mkdir(&self, p: &str) -> file_native::Result<()> {
            self.inner.mkdir(p)
        }
        fn write_new(&self, p: &str, b: &[u8]) -> file_native::Result<()> {
            self.inner.write_new(p, b)
        }
        fn rename_new(&self, a: &str, b: &str) -> file_native::Result<()> {
            self.inner.rename_new(a, b)
        }
        fn displace(&self, a: &str, e: &[u8], b: &str) -> file_native::Result<()> {
            self.inner.displace(a, e, b)
        }
        fn remove(&self, p: &str) -> file_native::Result<()> {
            self.inner.remove(p)
        }
        fn directory_sync_supported(&self) -> bool {
            self.inner.directory_sync_supported()
        }
    }
    #[cfg(feature = "test-support")]
    impl Backend for FaultDuringAbsentRead<'_> {
        type Guard = <WorkFs<'static> as Backend>::Guard;
        fn lock(&self, p: &str) -> file_native::Result<Self::Guard> {
            self.inner.lock(p)
        }
        fn try_lock(&self, p: &str) -> file_native::Result<Option<Self::Guard>> {
            self.inner.try_lock(p)
        }
        fn validate_lock(&self, p: &str, g: &Self::Guard) -> file_native::Result<()> {
            self.inner.validate_lock(p, g)
        }
        fn lock_identity(&self, g: &Self::Guard) -> file_native::Result<String> {
            self.inner.lock_identity(g)
        }
    }
    #[cfg(feature = "test-support")]
    #[test]
    fn maintenance_absence_with_fault_at_actual_read_preserves_cursor_originals_and_reopen() {
        use file_native::{Database, MaintenanceBudget, Transaction};
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(PREFIX)).unwrap();
        let root = root(&dir);
        let io = work(&root);
        let target = std::rc::Rc::new(std::cell::RefCell::new(None));
        let observed = std::rc::Rc::new(std::cell::Cell::new(false));
        let wrapped = FaultDuringAbsentRead {
            inner: io.clone(),
            fixture: dir.path().to_path_buf(),
            target: target.clone(),
            observed: observed.clone(),
        };
        let db = Database::create(wrapped.clone(), "absence-fault").unwrap();
        let mut first = Transaction::new(db.version().unwrap(), "first", b"receipt-1".to_vec());
        first.put("key", b"before".to_vec()).unwrap();
        let first_outcome = db.publish(first.clone()).unwrap();
        assert!(db.maintain(MaintenanceBudget::default()).unwrap().complete);
        let mut second = Transaction::new(db.version().unwrap(), "second", b"receipt-2".to_vec());
        second.put("key", b"after".to_vec()).unwrap();
        let second_outcome = db.publish(second.clone()).unwrap();
        let sequence = db.version().unwrap().sequence;
        let hex = format!("{sequence:016x}");
        let event = format!(
            "retirements/{}/{}/{}/{}/{}/{}/{}/{}",
            &hex[..2],
            &hex[2..4],
            &hex[4..6],
            &hex[6..8],
            &hex[8..10],
            &hex[10..12],
            &hex[12..14],
            hex
        );
        let event: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.path().join(PREFIX).join(event)).unwrap())
                .unwrap();
        let retired = event["retired"].as_array().unwrap();
        assert!(retired.len() >= 2);
        let object = |id: &str| format!("objects/{}/{}/{}", &id[..2], &id[2..4], id);
        let absent = object(retired[0].as_str().unwrap());
        let present = object(retired[1].as_str().unwrap());
        io.remove(&absent).unwrap();
        let cursor = dir.path().join(PREFIX).join("maintenance.json");
        let before = fs::read(&cursor).unwrap();
        *target.borrow_mut() = Some(absent);
        let budget = MaintenanceBudget {
            items: 1,
            bytes: 1024 * 1024,
        };
        let skipped = db.maintain(budget).unwrap();
        assert!(observed.get());
        assert_eq!(
            (
                skipped.sequence,
                skipped.item,
                skipped.visited,
                skipped.removed_files
            ),
            (sequence, 1, 1, 0)
        );
        let after = fs::read(&cursor).unwrap();
        assert_ne!(before, after);
        let saved: serde_json::Value = serde_json::from_slice(&after).unwrap();
        assert_eq!(saved["sequence"], sequence);
        assert_eq!(saved["item"], 1);
        assert!(dir.path().join(PREFIX).join(&present).is_file());
        assert_eq!(db.get("key").unwrap(), Some(b"after".to_vec()));
        assert_eq!(
            db.resolve("first").unwrap(),
            file_native::OriginalResolution::Resolved(first_outcome.clone())
        );
        assert_eq!(
            db.resolve("second").unwrap(),
            file_native::OriginalResolution::Resolved(second_outcome.clone())
        );
        drop(db);
        let reopened = Database::open(wrapped, "absence-fault").unwrap();
        assert_eq!(reopened.publish(first).unwrap(), first_outcome);
        assert_eq!(reopened.publish(second).unwrap(), second_outcome);
        assert_eq!(fs::read(&cursor).unwrap(), after);
        let removed = reopened.maintain(budget).unwrap();
        assert_eq!(
            (
                removed.sequence,
                removed.item,
                removed.visited,
                removed.removed_files
            ),
            (sequence, 2, 1, 1)
        );
        assert!(!dir.path().join(PREFIX).join(present).exists());
        assert_eq!(reopened.get("key").unwrap(), Some(b"after".to_vec()));
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn health_does_not_recover_an_actual_interrupted_publication() {
        use file_native::{Database, PublicationBoundary, Transaction};
        fn snapshot(
            root: &std::path::Path,
            path: &std::path::Path,
            result: &mut Vec<(std::path::PathBuf, bool, Vec<u8>)>,
        ) {
            let mut entries: Vec<_> = fs::read_dir(path)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            entries.sort();
            for entry in entries {
                let meta = fs::symlink_metadata(&entry).unwrap();
                let is_dir = meta.is_dir();
                result.push((
                    entry.strip_prefix(root).unwrap().to_path_buf(),
                    is_dir,
                    if is_dir {
                        Vec::new()
                    } else {
                        fs::read(&entry).unwrap()
                    },
                ));
                if is_dir {
                    snapshot(root, &entry, result);
                }
            }
        }
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(PREFIX)).unwrap();
        let root = root(&dir);
        let db = Database::create(work(&root), "interrupted-health").unwrap();
        let mut seed = Transaction::new(db.version().unwrap(), "seed", b"seed-receipt".to_vec());
        seed.put("seed-key", b"seed-value".to_vec()).unwrap();
        db.publish(seed).unwrap();
        let mut tx = Transaction::new(db.version().unwrap(), "original", b"receipt".to_vec());
        tx.put("key", b"value".to_vec()).unwrap();
        let mut observed = false;
        assert!(db
            .publish_with_boundary(tx, |boundary| {
                if boundary == PublicationBoundary::Owned {
                    observed = true;
                    return Err("test-owned-interruption".into());
                }
                Ok(())
            })
            .is_err());
        assert!(observed);
        assert_eq!(
            db.resolve("original").unwrap(),
            file_native::OriginalResolution::Pending
        );
        let mut before = Vec::new();
        snapshot(dir.path(), dir.path(), &mut before);
        let health = crate::work_state::check_work_object_paths_v1(dir.path());
        assert_eq!(
            health.terminal,
            crate::work_state::WorkObjectPathHealthTerminalV1::Complete
        );
        drop(health);
        let mut after = Vec::new();
        snapshot(dir.path(), dir.path(), &mut after);
        assert_eq!(before, after);
        assert_eq!(
            db.resolve("original").unwrap(),
            file_native::OriginalResolution::Pending
        );
    }
}
