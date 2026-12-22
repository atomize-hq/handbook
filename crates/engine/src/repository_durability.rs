//! Retained-root filesystem primitives for repository-owned durable state.
//!
//! Every operation starts from one retained physical repository directory and
//! accepts only a normalized repository-relative UTF-8 path. The module keeps
//! native identities and paths private so callers cannot turn them into
//! ambient authority.

use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, VecDeque};
use std::error::Error;
use std::fmt;
#[cfg(windows)]
use std::fs::OpenOptions;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

const MAX_RELATIVE_PATH_BYTES: usize = 4096;
const MAX_RELATIVE_COMPONENTS: usize = 32;
const MAX_COMPONENT_BYTES: usize = 255;
const MAX_STRICT_READ_BYTES: usize = 16 * 1024 * 1024;
const MAX_DIRECTORY_ENTRIES: usize = 4096;
#[cfg(test)]
type WorkObjectGate = (
    String,
    std::sync::mpsc::Sender<()>,
    std::sync::mpsc::Receiver<()>,
);
#[cfg(test)]
thread_local! {
    pub(crate) static WORK_OBJECT_OBSERVATIONS: std::cell::RefCell<Vec<(String, String)>> = const { std::cell::RefCell::new(Vec::new()) };
    pub(crate) static WORK_OBJECT_GATE: std::cell::RefCell<Option<WorkObjectGate>> = const { std::cell::RefCell::new(None) };
    static WORK_OBJECT_INJECT: std::cell::RefCell<WorkObjectInjection> = std::cell::RefCell::new(WorkObjectInjection::default());
}
#[cfg(test)]
#[derive(Default)]
struct WorkObjectInjection {
    error_at: Option<usize>,
    error_after_match: bool,
    malformed_at: Option<(usize, bool)>, // true means invalid encoding, false lexical invalidity
    carrier: Option<String>,
}
#[cfg(test)]
fn work_object_inject_error(count: usize) -> bool {
    WORK_OBJECT_INJECT.with(|injection| {
        let mut injection = injection.borrow_mut();
        let matched = WORK_OBJECT_OBSERVATIONS
            .with(|events| events.borrow().iter().any(|event| event.0 == "metadata"));
        if injection.error_at == Some(count) || (injection.error_after_match && matched) {
            injection.error_at = None;
            injection.error_after_match = false;
            true
        } else {
            false
        }
    })
}
#[cfg(test)]
fn work_object_inject_name(count: usize) -> Option<bool> {
    WORK_OBJECT_INJECT.with(|injection| {
        let mut injection = injection.borrow_mut();
        if injection
            .malformed_at
            .as_ref()
            .is_some_and(|(at, _)| *at == count)
        {
            injection
                .malformed_at
                .take()
                .map(|(_, invalid_encoding)| invalid_encoding)
        } else {
            None
        }
    })
}
#[cfg(test)]
fn work_object_is_carrier(name: &str) -> bool {
    WORK_OBJECT_INJECT.with(|injection| injection.borrow().carrier.as_deref() == Some(name))
}
#[cfg(test)]
fn work_object_observe(operation: &str, detail: &str) {
    WORK_OBJECT_OBSERVATIONS
        .with(|events| events.borrow_mut().push((operation.into(), detail.into())));
    if operation == "metadata" || operation == "classified" {
        WORK_OBJECT_GATE.with(|gate| {
            let mut gate = gate.borrow_mut();
            if gate.as_ref().is_some_and(|(name, _, _)| {
                (operation == "metadata" && name == detail)
                    || (operation == "classified" && name == &format!("classified:{detail}"))
            }) {
                let (_, started, resumed) = gate.take().unwrap();
                started.send(()).unwrap();
                resumed
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .unwrap();
            }
        });
    }
}
const MAX_RETAINED_TREE_BYTES: u64 = 256 * 1024 * 1024;

// These commitments cover the exact canonical bytes selected for each Cargo
// target. Updating a shipped native manifest requires a coordinated Engine
// commitment update. Engine does not read another crate's source or assets.
const MAX_NATIVE_MANIFEST_BYTES: usize = 1024 * 1024;
const MAX_NATIVE_MEMBER_BYTES: u64 = 64 * 1024 * 1024;
const MAX_NATIVE_MANIFEST_MEMBERS: usize = 256;

#[derive(Clone, Debug)]
struct RepositoryNativeManifestMemberV1 {
    path: String,
    length: u64,
    sha256: [u8; 32],
}

/// Opaque authority over the members of the exact compile-target manifest.
/// Its fields are private and it cannot be constructed from member claims.
#[derive(Clone, Debug)]
pub struct RepositoryNativeManifestAdmissionV1 {
    members: Vec<RepositoryNativeManifestMemberV1>,
}

impl RepositoryNativeManifestAdmissionV1 {
    fn native_member_v1(
        &self,
        relative: &str,
    ) -> Result<&RepositoryNativeManifestMemberV1, RepositoryDurabilityErrorV1> {
        self.members
            .iter()
            .find(|member| member.path == relative)
            .ok_or_else(|| mismatch("path is not an admitted native manifest member"))
    }
}

fn parse_native_manifest_sha256_v1(value: &str) -> Result<[u8; 32], RepositoryDurabilityErrorV1> {
    let hex = value
        .strip_prefix("sha256:")
        .ok_or_else(|| mismatch("native manifest fingerprint is malformed"))?;
    if hex.len() != 64
        || !hex
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(mismatch("native manifest fingerprint is malformed"));
    }
    let mut digest = [0_u8; 32];
    for (index, output) in digest.iter_mut().enumerate() {
        *output = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16)
            .map_err(|_| mismatch("native manifest fingerprint is malformed"))?;
    }
    Ok(digest)
}

/// Admits only the bounded, exact canonical manifest committed for Cargo's
/// complete compile target. No filesystem observation or mutation occurs here.
pub fn admit_native_production_manifest_v1(
    bytes: &[u8],
) -> Result<RepositoryNativeManifestAdmissionV1, RepositoryDurabilityErrorV1> {
    if bytes.is_empty() || bytes.len() > MAX_NATIVE_MANIFEST_BYTES {
        return Err(bound("native manifest exceeds its byte bound"));
    }
    let target = env!("HANDBOOK_ENGINE_COMPILE_TARGET_V1");
    let expected = match target {
        "x86_64-unknown-linux-gnu" => {
            "ed896174fdaf405e7afb7a316fa8a97c5a72879789e5a9a924099efef5ac367e"
        }
        "x86_64-pc-windows-msvc" => {
            "534e21f4f60965c65d5243bcf04b4f8aa5eb2b4cf783e2654778c710fce31540"
        }
        "aarch64-apple-darwin" => {
            "0666ecfc0902d10c668d20b533a19a45e2827535f987a420d4911b760e3f67cb"
        }
        _ => return Err(mismatch("native manifest target is unsupported")),
    };
    if format!("{:x}", Sha256::digest(bytes)) != expected {
        return Err(mismatch(
            "native manifest does not match the target commitment",
        ));
    }
    let manifest: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|_| mismatch("native manifest cannot be parsed"))?;
    let bundle = &manifest["implementation_bundle"];
    if bundle["target"].as_str() != Some(target) {
        return Err(mismatch("native manifest target does not match"));
    }
    let bundle_fingerprint = bundle["bundle_fingerprint"]
        .as_str()
        .ok_or_else(|| mismatch("native bundle fingerprint is absent"))?;
    parse_native_manifest_sha256_v1(bundle_fingerprint)?;
    let package_root = format!(
        ".handbook/state/dock/local-evaluation-v1/packages/{}",
        &bundle_fingerprint[7..]
    );
    let files = bundle["files"]
        .as_array()
        .ok_or_else(|| mismatch("native manifest members are absent"))?;
    if files.is_empty() || files.len() > MAX_NATIVE_MANIFEST_MEMBERS {
        return Err(bound("native manifest member count is outside its bound"));
    }
    let mut members = Vec::with_capacity(files.len());
    let mut total = 0_u64;
    let mut previous = None::<String>;
    for file in files {
        let relative = file["path"]
            .as_str()
            .ok_or_else(|| mismatch("native manifest member path is absent"))?;
        if relative == "manifest.json"
            || relative.contains(':')
            || previous.as_deref().is_some_and(|old| old >= relative)
        {
            return Err(mismatch(
                "native manifest member path is invalid or unordered",
            ));
        }
        let path = format!("{package_root}/{relative}");
        ValidatedRelativePath::parse(&path, false)?;
        let length = file["length"]
            .as_u64()
            .ok_or_else(|| mismatch("native manifest member length is absent"))?;
        if length > MAX_NATIVE_MEMBER_BYTES {
            return Err(bound("native manifest member exceeds its byte bound"));
        }
        total = total
            .checked_add(length)
            .ok_or_else(|| bound("native manifest member bytes overflowed"))?;
        if total > MAX_RETAINED_TREE_BYTES {
            return Err(bound(
                "native manifest members exceed their aggregate bound",
            ));
        }
        let sha256 = parse_native_manifest_sha256_v1(
            file["sha256"]
                .as_str()
                .ok_or_else(|| mismatch("native manifest member fingerprint is absent"))?,
        )?;
        members.push(RepositoryNativeManifestMemberV1 {
            path,
            length,
            sha256,
        });
        previous = Some(relative.to_owned());
    }
    Ok(RepositoryNativeManifestAdmissionV1 { members })
}

/// Closed refusal categories for retained-root durability operations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RepositoryDurabilityErrorKindV1 {
    InvalidRelativePath,
    UnsafeFilesystem,
    BoundExceeded,
    AlreadyExists,
    NotFound,
    CurrentValueMismatch,
    LockUnavailable,
    DurabilityUncertain,
    UnsupportedPlatform,
}

// Private evidence for the native production-source observer only. Existing
// repository consumers continue to see the original public kind and detail.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum NativeSourceObservationEvidenceV1 {
    Missing,
    Unobservable,
    DetectedUnsafe,
}

/// A bounded durability refusal that exposes neither native IDs nor raw paths.
#[derive(Clone)]
pub struct RepositoryDurabilityErrorV1 {
    kind: RepositoryDurabilityErrorKindV1,
    detail: &'static str,
    native_source_evidence: Option<NativeSourceObservationEvidenceV1>,
}

// Match the pre-existing derived Debug/Eq behavior: private source evidence is
// not a new public error category and does not alter ordinary comparisons.
impl fmt::Debug for RepositoryDurabilityErrorV1 {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RepositoryDurabilityErrorV1")
            .field("kind", &self.kind)
            .field("detail", &self.detail)
            .finish()
    }
}

impl PartialEq for RepositoryDurabilityErrorV1 {
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind && self.detail == other.detail
    }
}
impl Eq for RepositoryDurabilityErrorV1 {}

impl RepositoryDurabilityErrorV1 {
    pub(crate) fn initialization_refusal(
        kind: RepositoryDurabilityErrorKindV1,
        detail: &'static str,
    ) -> Self {
        Self {
            kind,
            detail,
            native_source_evidence: None,
        }
    }
    pub(crate) fn prepared_identity_occupied() -> Self {
        Self {
            kind: RepositoryDurabilityErrorKindV1::AlreadyExists,
            detail: "prepared repository identity path is already occupied",
            native_source_evidence: None,
        }
    }

    pub(crate) fn prepared_identity_unverified() -> Self {
        Self {
            kind: RepositoryDurabilityErrorKindV1::DurabilityUncertain,
            detail: "prepared repository identity publication could not be verified exactly",
            native_source_evidence: None,
        }
    }

    pub fn kind(&self) -> RepositoryDurabilityErrorKindV1 {
        self.kind
    }

    pub fn detail(&self) -> &str {
        self.detail
    }
}

impl fmt::Display for RepositoryDurabilityErrorV1 {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.detail)
    }
}

impl Error for RepositoryDurabilityErrorV1 {}

/// Typed result for an exact, bounded regular-file read.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RepositoryReadV1 {
    Absent,
    Found(Vec<u8>),
}

/// Admitted directory-entry kinds. Links and special files are refused.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum RepositoryDirectoryEntryKindV1 {
    RegularFile,
    Directory,
}

/// One bounded directory entry. Only its simple UTF-8 child name is exposed.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct RepositoryDirectoryEntryV1 {
    name: String,
    kind: RepositoryDirectoryEntryKindV1,
}

impl RepositoryDirectoryEntryV1 {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn kind(&self) -> RepositoryDirectoryEntryKindV1 {
        self.kind
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum PhysicalDirectoryIdentity {
    #[cfg(unix)]
    Unix { device: u64, inode: u64 },
    #[cfg(windows)]
    Windows { volume: u64, file_id: [u8; 16] },
}

/// Opaque retained authority over one exact physical repository directory.
pub struct RetainedRepositoryRootV1 {
    root: File,
    identity: PhysicalDirectoryIdentity,
    root_path: PathBuf,
    #[cfg(target_os = "linux")]
    linux_journal: Option<std::sync::Mutex<linux_path_guard::Journal>>,
    #[cfg(unix)]
    ancestor_epochs: Vec<RetainedDirectoryEpoch>,
    #[cfg(windows)]
    _ancestor_guards: Vec<File>,
}

#[cfg(unix)]
struct RetainedDirectoryEpoch {
    directory: File,
    identity: PhysicalDirectoryIdentity,
    modified_seconds: i64,
    modified_nanoseconds: i64,
    changed_seconds: i64,
    changed_nanoseconds: i64,
}

struct RetainedTreeDirectory {
    relative: String,
    directory: File,
    snapshot: DirectorySnapshot,
}

struct RetainedTreeFile {
    relative: String,
    file: File,
    snapshot: RegularFileSnapshot,
    content_fingerprint: [u8; 32],
    native_member: Option<RepositoryNativeManifestMemberV1>,
}

pub(crate) struct RetainedRepositoryTreeGuardV1<'root> {
    root: &'root RetainedRepositoryRootV1,
    directories: Vec<RetainedTreeDirectory>,
    files: Vec<RetainedTreeFile>,
}

/// Pins exactly the supplied immutable source files on the retained root.
pub struct RepositoryExactFilesCheckpointV1<'root> {
    inner: RetainedRepositoryTreeGuardV1<'root>,
}

impl RepositoryExactFilesCheckpointV1<'_> {
    pub fn validate(&self) -> Result<(), RepositoryDurabilityErrorV1> {
        self.inner.validate()
    }
    /// Metadata for binding actual pinned reads to a consuming admission.
    /// These names alone supply no authority or currentness proof.
    pub fn pinned_file_paths(&self) -> impl Iterator<Item = &str> {
        self.inner.files.iter().map(|file| file.relative.as_str())
    }
    /// Requires each selected path to belong to this current native checkpoint
    /// on the consuming root. The owning module still checks semantic content.
    pub fn require_file_membership(
        &self,
        root: &RetainedRepositoryRootV1,
        required: &[&str],
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        self.validate()?;
        if !self.inner.root.same_physical_root(root) {
            return Err(unsafe_fs(
                "source checkpoint belongs to another physical root",
            ));
        }
        if required.is_empty() || required.len() > 256 {
            return Err(bound(
                "required source path set is outside checkpoint bounds",
            ));
        }
        let mut observed = std::collections::BTreeSet::new();
        for relative in required {
            let path = ValidatedRelativePath::parse(relative, false)?;
            if !observed.insert(path.as_str().to_owned())
                || !self
                    .inner
                    .files
                    .iter()
                    .any(|file| file.relative == path.as_str())
            {
                return Err(unsafe_fs(
                    "required native source file is not uniquely pinned",
                ));
            }
        }
        self.validate()
    }
    /// Requires these exact bytes to be one of this checkpoint's pinned native
    /// files on the consuming root. Unrelated files cannot supply source proof.
    pub fn require_exact_file(
        &self,
        root: &RetainedRepositoryRootV1,
        relative: &str,
        expected: &[u8],
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        self.validate()?;
        if !self.inner.root.same_physical_root(root) {
            return Err(unsafe_fs(
                "source checkpoint belongs to another physical root",
            ));
        }
        let path = ValidatedRelativePath::parse(relative, false)?;
        let retained = self
            .inner
            .files
            .iter()
            .find(|file| file.relative == path.as_str())
            .ok_or_else(|| unsafe_fs("required native source file is not pinned"))?;
        let expected_fingerprint: [u8; 32] = Sha256::digest(expected).into();
        if retained.snapshot.length != expected.len() as u64
            || retained.content_fingerprint != expected_fingerprint
        {
            return Err(unsafe_fs(
                "pinned native source bytes differ from consuming content",
            ));
        }
        self.validate()
    }

    /// Requires a pinned file to carry this admission's exact member witness.
    pub fn require_native_manifest_member_v1(
        &self,
        root: &RetainedRepositoryRootV1,
        admission: &RepositoryNativeManifestAdmissionV1,
        relative: &str,
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        self.validate()?;
        if !self.inner.root.same_physical_root(root) {
            return Err(unsafe_fs(
                "source checkpoint belongs to another physical root",
            ));
        }
        let expected = admission.native_member_v1(relative)?;
        let retained = self
            .inner
            .files
            .iter()
            .find(|file| file.relative == relative)
            .ok_or_else(|| unsafe_fs("required native member is not pinned"))?;
        let member = retained
            .native_member
            .as_ref()
            .ok_or_else(|| unsafe_fs("pinned file lacks native manifest admission"))?;
        if member.path != expected.path
            || member.length != expected.length
            || member.sha256 != expected.sha256
            || retained.snapshot.length != expected.length
            || retained.content_fingerprint != expected.sha256
        {
            return Err(unsafe_fs(
                "pinned native member differs from manifest admission",
            ));
        }
        self.validate()
    }
}

impl RetainedRepositoryTreeGuardV1<'_> {
    pub(crate) fn validate(&self) -> Result<(), RepositoryDurabilityErrorV1> {
        self.root.require_stable_path_epoch()?;
        for guard in &self.directories {
            let retained_now = directory_snapshot(&guard.directory)?;
            let relative = ValidatedRelativePath::parse(&guard.relative, false)?;
            let current = platform::open_retained_directory(self.root, &relative)?;
            let current_now = directory_snapshot(&current)?;
            let owner_mutable = guard.relative == ".handbook/state/contracts"
                || guard.relative.starts_with(".handbook/state/contracts/");
            if retained_now.identity != guard.snapshot.identity
                || current_now.identity != guard.snapshot.identity
                || (!owner_mutable
                    && (retained_now.version != guard.snapshot.version
                        || current_now.version != guard.snapshot.version))
            {
                return Err(unsafe_fs(
                    "retained repository state tree changed during authority use",
                ));
            }
        }
        for guard in &self.files {
            let retained_now = regular_file_snapshot(&guard.file)?;
            let relative = ValidatedRelativePath::parse(&guard.relative, false)?;
            let current = self
                .root
                .open_regular_optional(&relative, false)?
                .ok_or_else(|| unsafe_fs("retained state file disappeared during authority use"))?;
            let current_now = regular_file_snapshot(&current)?;
            if retained_now != guard.snapshot || current_now != guard.snapshot {
                return Err(unsafe_fs(
                    "retained state file identity or version changed during authority use",
                ));
            }
            if let Some(member) = &guard.native_member {
                if retained_native_file_fingerprint_v1(&guard.file, member)?
                    != guard.content_fingerprint
                    || retained_native_file_fingerprint_v1(&current, member)?
                        != guard.content_fingerprint
                {
                    return Err(unsafe_fs(
                        "retained native member content changed during authority use",
                    ));
                }
            } else if !guard.relative.ends_with(".lock")
                && (retained_file_fingerprint(&guard.file, guard.snapshot.length)?
                    != guard.content_fingerprint
                    || retained_file_fingerprint(&current, guard.snapshot.length)?
                        != guard.content_fingerprint)
            {
                return Err(unsafe_fs(
                    "retained state file content changed during authority use",
                ));
            }
        }
        self.root.require_stable_path_epoch()?;
        Ok(())
    }

    // Returned ambient-path observations remain quarantined until the final
    // native path journal and exact authority-file validations succeed.
    pub(crate) fn with_stable_path<R>(
        &self,
        use_path: impl FnOnce(&Path) -> R,
    ) -> Result<R, RepositoryDurabilityErrorV1> {
        self.validate()?;
        let result = use_path(&self.root.root_path);
        self.validate()?;
        Ok(result)
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct DirectorySnapshot {
    identity: PhysicalDirectoryIdentity,
    version: NativeFileVersion,
}

/// Classification scoped only to observing the exact native production source.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RepositoryNativeSourceFailureV1 {
    Missing,
    Unavailable,
    Unsafe,
}

fn classify_native_source_error_v1(
    error: RepositoryDurabilityErrorV1,
    witnessed: bool,
) -> RepositoryNativeSourceFailureV1 {
    match error.native_source_evidence {
        Some(NativeSourceObservationEvidenceV1::Missing) => {
            if witnessed {
                RepositoryNativeSourceFailureV1::Unsafe
            } else {
                RepositoryNativeSourceFailureV1::Missing
            }
        }
        Some(NativeSourceObservationEvidenceV1::Unobservable) => {
            RepositoryNativeSourceFailureV1::Unavailable
        }
        Some(NativeSourceObservationEvidenceV1::DetectedUnsafe) => {
            RepositoryNativeSourceFailureV1::Unsafe
        }
        None => match error.kind {
            RepositoryDurabilityErrorKindV1::NotFound => {
                if witnessed {
                    RepositoryNativeSourceFailureV1::Unsafe
                } else {
                    RepositoryNativeSourceFailureV1::Missing
                }
            }
            RepositoryDurabilityErrorKindV1::UnsafeFilesystem
            | RepositoryDurabilityErrorKindV1::InvalidRelativePath
            | RepositoryDurabilityErrorKindV1::BoundExceeded
            | RepositoryDurabilityErrorKindV1::CurrentValueMismatch => {
                RepositoryNativeSourceFailureV1::Unsafe
            }
            _ => RepositoryNativeSourceFailureV1::Unavailable,
        },
    }
}

/// Retains the exact native production package or bundle root.
pub struct RepositoryNativeSourceRootV1 {
    root: RetainedRepositoryRootV1,
}

/// Retains one admitted source file and its parent directory witnesses.
pub struct RepositoryNativeSourceFileV1<'root> {
    root: &'root RepositoryNativeSourceRootV1,
    relative: ValidatedRelativePath,
    file: std::sync::Mutex<File>,
    snapshot: RegularFileSnapshot,
    expected: RepositoryNativeManifestMemberV1,
    parents: Vec<RetainedTreeDirectory>,
}

/// Opens a source root without creating or changing anything.
pub fn open_production_source_root_v1(
    path: impl AsRef<Path>,
) -> Result<RepositoryNativeSourceRootV1, RepositoryNativeSourceFailureV1> {
    let root = RetainedRepositoryRootV1::open_exact(path)
        .map_err(|error| classify_native_source_error_v1(error, false))?;
    let source = RepositoryNativeSourceRootV1 { root };
    source.validate_production_source_root_v1()?;
    Ok(source)
}

impl RepositoryNativeSourceRootV1 {
    /// Revalidates the original path witness without reducing failure to bool.
    pub fn validate_production_source_root_v1(
        &self,
    ) -> Result<(), RepositoryNativeSourceFailureV1> {
        validate_production_source_root_v1(&self.root)
            .map_err(|error| classify_native_source_error_v1(error, true))
    }

    /// Reads and retains only the exact target-selected canonical manifest.
    pub fn read_production_source_manifest_v1(
        &self,
        expected: &[u8],
    ) -> Result<(Vec<u8>, RepositoryNativeSourceFileV1<'_>), RepositoryNativeSourceFailureV1> {
        admit_native_production_manifest_v1(expected)
            .map_err(|error| classify_native_source_error_v1(error, false))?;
        let member = RepositoryNativeManifestMemberV1 {
            path: "manifest.json".to_owned(),
            length: expected.len() as u64,
            sha256: Sha256::digest(expected).into(),
        };
        capture_production_source_file_v1(self, "manifest.json", member)
    }

    /// Reads only a member named by the sealed production manifest admission.
    pub fn read_production_source_member_v1(
        &self,
        admission: &RepositoryNativeManifestAdmissionV1,
        relative: &str,
    ) -> Result<(Vec<u8>, RepositoryNativeSourceFileV1<'_>), RepositoryNativeSourceFailureV1> {
        const PREFIX: &str = ".handbook/state/dock/local-evaluation-v1/packages/";
        let member = admission
            .members
            .iter()
            .find(|member| {
                member
                    .path
                    .strip_prefix(PREFIX)
                    .and_then(|tail| tail.split_once('/').map(|(_, relative)| relative))
                    == Some(relative)
            })
            .cloned()
            .ok_or(RepositoryNativeSourceFailureV1::Unsafe)?;
        capture_production_source_file_v1(self, relative, member)
    }
}

/// An inventory observation was refused; no cause is asserted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RepositoryNativeSourceInventoryRefusedV1;

/// Retains the manifest-derived native source directory inventory.
pub struct RepositoryNativeSourceInventoryV1<'root> {
    root: &'root RepositoryNativeSourceRootV1,
    root_snapshot: DirectorySnapshot,
    directories: Vec<RetainedTreeDirectory>,
}

fn production_source_inventory_expected_v1(
    admission: &RepositoryNativeManifestAdmissionV1,
) -> Result<
    std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<String, RepositoryDirectoryEntryKindV1>,
    >,
    RepositoryNativeSourceInventoryRefusedV1,
> {
    const PREFIX: &str = ".handbook/state/dock/local-evaluation-v1/packages/";
    let mut expected: std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<String, RepositoryDirectoryEntryKindV1>,
    > = std::collections::BTreeMap::new();
    expected.insert(String::new(), std::collections::BTreeMap::new());
    for member in &admission.members {
        let relative = member
            .path
            .strip_prefix(PREFIX)
            .and_then(|tail| tail.split_once('/').map(|(_, relative)| relative))
            .ok_or(RepositoryNativeSourceInventoryRefusedV1)?;
        let path = ValidatedRelativePath::parse(relative, false)
            .map_err(|_| RepositoryNativeSourceInventoryRefusedV1)?;
        let parts: Vec<_> = path.as_str().split('/').collect();
        let mut parent = String::new();
        for (index, part) in parts.iter().enumerate() {
            let last = index + 1 == parts.len();
            let kind = if last {
                RepositoryDirectoryEntryKindV1::RegularFile
            } else {
                RepositoryDirectoryEntryKindV1::Directory
            };
            let previous = expected
                .entry(parent.clone())
                .or_default()
                .insert((*part).to_owned(), kind);
            if previous.is_some_and(|prior| prior != kind || last) {
                return Err(RepositoryNativeSourceInventoryRefusedV1);
            }
            if !last {
                if !parent.is_empty() {
                    parent.push('/');
                }
                parent.push_str(part);
                expected.entry(parent.clone()).or_default();
            }
        }
    }
    Ok(expected)
}

fn validate_source_inventory_root_v1(
    root: &RepositoryNativeSourceRootV1,
    expected: DirectorySnapshot,
) -> Result<(), RepositoryNativeSourceInventoryRefusedV1> {
    root.validate_production_source_root_v1()
        .map_err(|_| RepositoryNativeSourceInventoryRefusedV1)?;
    if directory_snapshot(&root.root.root).map_err(|_| RepositoryNativeSourceInventoryRefusedV1)?
        != expected
    {
        return Err(RepositoryNativeSourceInventoryRefusedV1);
    }
    root.validate_production_source_root_v1()
        .map_err(|_| RepositoryNativeSourceInventoryRefusedV1)
}

impl RepositoryNativeSourceRootV1 {
    /// Pins and checks only directories and files named by the admitted manifest.
    pub fn retain_production_source_inventory_v1(
        &self,
        admission: &RepositoryNativeManifestAdmissionV1,
    ) -> Result<RepositoryNativeSourceInventoryV1<'_>, RepositoryNativeSourceInventoryRefusedV1>
    {
        let expected = production_source_inventory_expected_v1(admission)?;
        self.validate_production_source_root_v1()
            .map_err(|_| RepositoryNativeSourceInventoryRefusedV1)?;
        let root_snapshot = directory_snapshot(&self.root.root)
            .map_err(|_| RepositoryNativeSourceInventoryRefusedV1)?;
        let mut guard = RepositoryNativeSourceInventoryV1 {
            root: self,
            root_snapshot,
            directories: Vec::new(),
        };
        let mut pending = VecDeque::from([String::new()]);
        while let Some(relative) = pending.pop_front() {
            if !relative.is_empty() {
                let path = ValidatedRelativePath::parse(&relative, false)
                    .map_err(|_| RepositoryNativeSourceInventoryRefusedV1)?;
                let directory = platform::open_retained_directory(&self.root, &path)
                    .map_err(|_| RepositoryNativeSourceInventoryRefusedV1)?;
                let snapshot = directory_snapshot(&directory)
                    .map_err(|_| RepositoryNativeSourceInventoryRefusedV1)?;
                guard.directories.push(RetainedTreeDirectory {
                    relative: relative.clone(),
                    directory,
                    snapshot,
                });
            }
            let validate_current = || -> Result<(), RepositoryNativeSourceInventoryRefusedV1> {
                validate_source_inventory_root_v1(self, root_snapshot)?;
                if !relative.is_empty() {
                    let current = guard
                        .directories
                        .last()
                        .ok_or(RepositoryNativeSourceInventoryRefusedV1)?;
                    validate_source_parent_guards_v1(&self.root, std::slice::from_ref(current))
                        .map_err(|_| RepositoryNativeSourceInventoryRefusedV1)?;
                }
                validate_source_inventory_root_v1(self, root_snapshot)
            };
            let children = expected
                .get(&relative)
                .ok_or(RepositoryNativeSourceInventoryRefusedV1)?;
            if children.len() > MAX_NATIVE_MANIFEST_MEMBERS {
                return Err(RepositoryNativeSourceInventoryRefusedV1);
            }
            let limit = children
                .len()
                .checked_add(1)
                .ok_or(RepositoryNativeSourceInventoryRefusedV1)?;
            validate_current()?;
            // Unix reopens the name; Windows lists a pinned path. Retained and
            // current directory witnesses bracket the existing listing call.
            let entries = self
                .root
                .list_directory_bounded(&relative, limit)
                .map_err(|_| RepositoryNativeSourceInventoryRefusedV1)?;
            #[cfg(all(test, target_os = "linux"))]
            native_listing_race_test::after_source_listing_v1();
            validate_current()?;
            if entries.len() != children.len() {
                return Err(RepositoryNativeSourceInventoryRefusedV1);
            }
            let mut seen = BTreeSet::new();
            for entry in entries {
                if children.get(entry.name()) != Some(&entry.kind())
                    || !seen.insert(entry.name().to_owned())
                {
                    return Err(RepositoryNativeSourceInventoryRefusedV1);
                }
                if entry.kind() == RepositoryDirectoryEntryKindV1::Directory {
                    let child = if relative.is_empty() {
                        entry.name().to_owned()
                    } else {
                        format!("{}/{}", relative, entry.name())
                    };
                    pending.push_back(child);
                }
            }
        }
        guard.validate_production_source_inventory_v1()?;
        Ok(guard)
    }
}

impl RepositoryNativeSourceInventoryV1<'_> {
    /// Checks retained and current directory identities and versions.
    pub fn validate_production_source_inventory_v1(
        &self,
    ) -> Result<(), RepositoryNativeSourceInventoryRefusedV1> {
        validate_source_inventory_root_v1(self.root, self.root_snapshot)?;
        validate_source_parent_guards_v1(&self.root.root, &self.directories)
            .map_err(|_| RepositoryNativeSourceInventoryRefusedV1)?;
        validate_source_inventory_root_v1(self.root, self.root_snapshot)
    }
}

fn validate_production_source_root_v1(
    root: &RetainedRepositoryRootV1,
) -> Result<(), RepositoryDurabilityErrorV1> {
    #[cfg(target_os = "linux")]
    if let Some(journal) = &root.linux_journal {
        return journal
            .lock()
            .map_err(|_| uncertain("repository relevant-entry journal mutex poisoned"))?
            .validate(&root.root, root.identity);
    }
    #[cfg(unix)]
    {
        for retained in &root.ancestor_epochs {
            let current = unix_directory_epoch(&retained.directory)?;
            if current.identity != retained.identity
                || current.modified_seconds != retained.modified_seconds
                || current.modified_nanoseconds != retained.modified_nanoseconds
                || current.changed_seconds != retained.changed_seconds
                || current.changed_nanoseconds != retained.changed_nanoseconds
            {
                return Err(unsafe_fs(
                    "repository root ancestor changed during retained operation",
                ));
            }
        }
        // Preserve the existing fallback reopen and identity checks, while
        // retaining the reason for a failed observation instead of a bool.
        let current = RetainedRepositoryRootV1::open_exact(&root.root_path)?;
        if current.identity != root.identity
            || directory_identity(&root.root)? != root.identity
            || directory_identity(&current.root)? != root.identity
        {
            return Err(unsafe_fs(
                "repository path no longer names the retained physical root",
            ));
        }
    }
    #[cfg(windows)]
    require_root_unchanged(root)?;
    Ok(())
}

// A missing previously retained path is a changed witness, not initial absence.
fn after_native_source_witness_v1(
    mut error: RepositoryDurabilityErrorV1,
) -> RepositoryDurabilityErrorV1 {
    if error.native_source_evidence == Some(NativeSourceObservationEvidenceV1::Missing)
        || (error.native_source_evidence.is_none()
            && error.kind == RepositoryDurabilityErrorKindV1::NotFound)
    {
        error.native_source_evidence = Some(NativeSourceObservationEvidenceV1::DetectedUnsafe);
    }
    error
}

fn source_parent_guards_v1(
    root: &RetainedRepositoryRootV1,
    relative: &ValidatedRelativePath,
) -> Result<Vec<RetainedTreeDirectory>, RepositoryDurabilityErrorV1> {
    let parts = relative.as_str().split('/').collect::<Vec<_>>();
    let mut path = String::new();
    let mut guards = Vec::new();
    for part in parts.iter().take(parts.len().saturating_sub(1)) {
        if !path.is_empty() {
            path.push('/');
        }
        path.push_str(part);
        let validated = ValidatedRelativePath::parse(&path, false)?;
        let directory = match platform::open_retained_directory(root, &validated) {
            Ok(directory) => directory,
            Err(error) => {
                // Preserve the original failure only if all earlier witnessed
                // root and parent identities still validate.
                validate_production_source_root_v1(root).map_err(after_native_source_witness_v1)?;
                validate_source_parent_guards_v1(root, &guards)
                    .map_err(after_native_source_witness_v1)?;
                return Err(error);
            }
        };
        let snapshot = directory_snapshot(&directory)?;
        guards.push(RetainedTreeDirectory {
            relative: path.clone(),
            directory,
            snapshot,
        });
    }
    Ok(guards)
}

fn validate_source_parent_guards_v1(
    root: &RetainedRepositoryRootV1,
    guards: &[RetainedTreeDirectory],
) -> Result<(), RepositoryDurabilityErrorV1> {
    for guard in guards {
        let retained = directory_snapshot(&guard.directory)?;
        let relative = ValidatedRelativePath::parse(&guard.relative, false)?;
        let current = platform::open_retained_directory(root, &relative)?;
        if retained != guard.snapshot || directory_snapshot(&current)? != guard.snapshot {
            return Err(unsafe_fs(
                "native source parent identity or version changed",
            ));
        }
    }
    Ok(())
}

fn capture_production_source_file_v1<'root>(
    root: &'root RepositoryNativeSourceRootV1,
    relative: &str,
    expected: RepositoryNativeManifestMemberV1,
) -> Result<(Vec<u8>, RepositoryNativeSourceFileV1<'root>), RepositoryNativeSourceFailureV1> {
    let path = ValidatedRelativePath::parse(relative, false)
        .map_err(|error| classify_native_source_error_v1(error, false))?;
    root.validate_production_source_root_v1()?;
    let parents = source_parent_guards_v1(&root.root, &path)
        .map_err(|error| classify_native_source_error_v1(error, false))?;
    let mut file = platform::open_native_source_optional_v1(&root.root, &path)
        .map_err(|error| classify_native_source_error_v1(error, true))?
        .ok_or(RepositoryNativeSourceFailureV1::Missing)?;
    let snapshot = regular_file_snapshot(&file)
        .map_err(|error| classify_native_source_error_v1(error, false))?;
    if snapshot.length != expected.length || expected.length > MAX_NATIVE_MEMBER_BYTES {
        return Err(RepositoryNativeSourceFailureV1::Unsafe);
    }
    let limit = expected
        .length
        .checked_add(1)
        .ok_or(RepositoryNativeSourceFailureV1::Unsafe)?;
    let mut bytes = Vec::new();
    (&mut file)
        .take(limit)
        .read_to_end(&mut bytes)
        .map_err(|_| RepositoryNativeSourceFailureV1::Unavailable)?;
    let fingerprint: [u8; 32] = Sha256::digest(&bytes).into();
    if bytes.len() as u64 != expected.length || fingerprint != expected.sha256 {
        return Err(RepositoryNativeSourceFailureV1::Unsafe);
    }
    let guard = RepositoryNativeSourceFileV1 {
        root,
        relative: path,
        file: std::sync::Mutex::new(file),
        snapshot,
        expected,
        parents,
    };
    guard.validate_production_source_file_v1()?;
    Ok((bytes, guard))
}

impl RepositoryNativeSourceFileV1<'_> {
    /// Revalidates retained and named handles, including parents and root.
    pub fn validate_production_source_file_v1(
        &self,
    ) -> Result<(), RepositoryNativeSourceFailureV1> {
        self.root.validate_production_source_root_v1()?;
        validate_source_parent_guards_v1(&self.root.root, &self.parents)
            .map_err(|error| classify_native_source_error_v1(error, true))?;
        let file = self
            .file
            .lock()
            .map_err(|_| RepositoryNativeSourceFailureV1::Unavailable)?;
        if regular_file_snapshot(&file)
            .map_err(|error| classify_native_source_error_v1(error, true))?
            != self.snapshot
        {
            return Err(RepositoryNativeSourceFailureV1::Unsafe);
        }
        #[cfg(all(test, target_os = "linux"))]
        native_source_tests::before_source_named_reopen_v1();
        let current = platform::open_native_source_optional_v1(&self.root.root, &self.relative)
            .map_err(|error| classify_native_source_error_v1(error, true))?
            .ok_or(RepositoryNativeSourceFailureV1::Unsafe)?;
        if regular_file_snapshot(&current)
            .map_err(|error| classify_native_source_error_v1(error, true))?
            != self.snapshot
        {
            return Err(RepositoryNativeSourceFailureV1::Unsafe);
        }
        retained_native_file_fingerprint_v1(&file, &self.expected)
            .map_err(|error| classify_native_source_error_v1(error, true))?;
        retained_native_file_fingerprint_v1(&current, &self.expected)
            .map_err(|error| classify_native_source_error_v1(error, true))?;
        validate_source_parent_guards_v1(&self.root.root, &self.parents)
            .map_err(|error| classify_native_source_error_v1(error, true))?;
        self.root.validate_production_source_root_v1()
    }

    /// Returns permissions from the retained file between currentness checks.
    pub fn production_source_file_permissions_v1(
        &self,
    ) -> Result<fs::Permissions, RepositoryNativeSourceFailureV1> {
        self.validate_production_source_file_v1()?;
        let permissions = self
            .file
            .lock()
            .map_err(|_| RepositoryNativeSourceFailureV1::Unavailable)?
            .metadata()
            .map_err(|_| RepositoryNativeSourceFailureV1::Unavailable)?
            .permissions();
        self.validate_production_source_file_v1()?;
        Ok(permissions)
    }
}

/// A process/native exclusive lock held until this guard is dropped.
pub struct RepositoryExclusiveLockV1 {
    file: Option<File>,
    snapshot: RegularFileSnapshot,
    #[cfg(windows)]
    _parent_guards: Vec<File>,
}

impl Drop for RepositoryExclusiveLockV1 {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            let _ = file.unlock();
        }
    }
}

impl RepositoryExclusiveLockV1 {
    /// Verifies that the retained empty lock still names the exact regular file
    /// at the retained-root path. No lock-content read is needed on Windows.
    pub fn validate_at(
        &self,
        root: &RetainedRepositoryRootV1,
        relative: &str,
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        root.require_stable_path_epoch()?;
        let relative = ValidatedRelativePath::parse(relative, false)?;
        let retained = self
            .file
            .as_ref()
            .ok_or_else(|| uncertain("repository lock was already released"))?;
        let retained_snapshot = regular_file_snapshot(retained)?;
        let current = root
            .open_regular_optional(&relative, false)?
            .ok_or_else(|| unsafe_fs("retained initialization lock is absent"))?;
        let current_snapshot = regular_file_snapshot(&current)?;
        if retained_snapshot != self.snapshot
            || current_snapshot != self.snapshot
            || retained_snapshot.length != 0
            || current_snapshot.length != 0
        {
            return Err(unsafe_fs(
                "retained initialization lock was substituted or modified",
            ));
        }
        root.require_stable_path_epoch()
    }

    /// Confirms the selected initialization lock's file and parent durability
    /// without replacing the identity/version captured at native acquisition.
    pub(crate) fn confirm_initialization_durable_at(
        &self,
        root: &RetainedRepositoryRootV1,
        relative: &str,
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        self.validate_at(root, relative)?;
        let path = ValidatedRelativePath::parse(relative, false)?;
        self.file
            .as_ref()
            .ok_or_else(|| uncertain("repository lock was already released"))?
            .sync_all()
            .map_err(|_| uncertain("retained initialization lock flush failed"))?;
        platform::sync_lock_parent(root, &path)?;
        self.validate_at(root, relative)
    }

    /// Opaque exact native file/generation binding for an immutable lock record.
    /// Native lock acquisition, metadata reads and fsync do not alter this value.
    pub fn physical_fingerprint_v1(&self) -> Result<String, RepositoryDurabilityErrorV1> {
        let file = self
            .file
            .as_ref()
            .ok_or_else(|| uncertain("repository lock was already released"))?;
        if regular_file_snapshot(file)? != self.snapshot || self.snapshot.length != 0 {
            return Err(unsafe_fs("retained repository lock generation changed"));
        }
        native_lock_physical_fingerprint_v1(&self.snapshot)
    }
    /// Explicitly releases the native lock so a caller can refuse its receipt
    /// when release certainty is required. Drop remains a best-effort fallback.
    pub fn release(mut self) -> Result<(), RepositoryDurabilityErrorV1> {
        let file = self
            .file
            .take()
            .ok_or_else(|| uncertain("repository lock was already released"))?;
        file.unlock()
            .map_err(|_| uncertain("exclusive repository lock release was uncertain"))
    }
}

fn native_lock_physical_fingerprint_v1(
    snapshot: &RegularFileSnapshot,
) -> Result<String, RepositoryDurabilityErrorV1> {
    if snapshot.length != 0 {
        return Err(unsafe_fs("native lock is not empty"));
    }
    let mut digest = Sha256::new();
    digest.update(b"handbook.repository-native-lock-physical-generation@1.0\0");
    match snapshot.identity {
        #[cfg(unix)]
        PhysicalFileIdentity::Unix {
            device,
            inode,
            links,
        } => {
            digest.update(b"unix\0");
            digest.update(device.to_be_bytes());
            digest.update(inode.to_be_bytes());
            digest.update(links.to_be_bytes());
        }
        #[cfg(windows)]
        PhysicalFileIdentity::Windows {
            volume,
            file_id,
            links,
        } => {
            digest.update(b"windows\0");
            digest.update(volume.to_be_bytes());
            digest.update(file_id);
            digest.update(links.to_be_bytes());
        }
    }
    match snapshot.version {
        #[cfg(unix)]
        NativeFileVersion::Unix {
            modified_seconds,
            modified_nanoseconds,
            changed_seconds,
            changed_nanoseconds,
        } => {
            digest.update(modified_seconds.to_be_bytes());
            digest.update(modified_nanoseconds.to_be_bytes());
            digest.update(changed_seconds.to_be_bytes());
            digest.update(changed_nanoseconds.to_be_bytes());
        }
        #[cfg(windows)]
        NativeFileVersion::Windows {
            creation_time,
            last_write_time,
            change_time,
        } => {
            digest.update(creation_time.to_be_bytes());
            digest.update(last_write_time.to_be_bytes());
            digest.update(change_time.to_be_bytes());
        }
    }
    Ok(format!("sha256:{:x}", digest.finalize()))
}

impl RetainedRepositoryRootV1 {
    /// Read-only lock identity observation. Callers retain their consuming owner
    /// lock; this method neither acquires a second lock nor creates missing state.
    pub fn existing_lock_physical_fingerprint_v1(
        &self,
        relative: &str,
    ) -> Result<String, RepositoryDurabilityErrorV1> {
        self.require_stable_path_epoch()?;
        let relative = ValidatedRelativePath::parse(relative, false)?;
        let file = self
            .open_regular_optional(&relative, false)?
            .ok_or_else(|| unsafe_fs("required existing lock is absent"))?;
        let snapshot = regular_file_snapshot(&file)?;
        let fingerprint = native_lock_physical_fingerprint_v1(&snapshot)?;
        let current = self
            .open_regular_optional(&relative, false)?
            .ok_or_else(|| unsafe_fs("existing lock disappeared"))?;
        if regular_file_snapshot(&file)? != snapshot || regular_file_snapshot(&current)? != snapshot
        {
            return Err(unsafe_fs(
                "existing lock changed during retained observation",
            ));
        }
        self.require_stable_path_epoch()?;
        Ok(fingerprint)
    }

    /// Read-only physical binding for native initialization receipt consumers.
    /// This intentionally takes no lock; the caller retains its owner guards.
    pub(crate) fn initialization_lock_physical_fingerprint_v1(
        &self,
    ) -> Result<String, RepositoryDurabilityErrorV1> {
        self.require_stable_path_epoch()?;
        let relative = ValidatedRelativePath::parse(
            crate::repository_initialization::REPOSITORY_INITIALIZATION_LOCK_PATH_V1,
            false,
        )?;
        let file = self
            .open_regular_optional(&relative, false)?
            .ok_or_else(|| unsafe_fs("initialization lock is absent"))?;
        let snapshot = regular_file_snapshot(&file)?;
        let fingerprint = native_lock_physical_fingerprint_v1(&snapshot)?;
        let current = self
            .open_regular_optional(&relative, false)?
            .ok_or_else(|| unsafe_fs("initialization lock disappeared"))?;
        if regular_file_snapshot(&file)? != snapshot || regular_file_snapshot(&current)? != snapshot
        {
            return Err(unsafe_fs(
                "initialization lock changed during retained observation",
            ));
        }
        self.require_stable_path_epoch()?;
        Ok(fingerprint)
    }
    pub(crate) fn initialization_root_path(&self) -> &Path {
        &self.root_path
    }

    pub(crate) fn initialization_regular_file_exists(
        &self,
        relative: &str,
        limit: usize,
    ) -> Result<bool, RepositoryDurabilityErrorV1> {
        self.require_stable_path_epoch()?;
        let relative = ValidatedRelativePath::parse(relative, false)?;
        let Some(file) = self.open_regular_optional(&relative, false)? else {
            return Ok(false);
        };
        if regular_file_snapshot(&file)?.length > limit as u64 {
            return Err(bound("initialization record exceeds its byte bound"));
        }
        self.require_stable_path_epoch()?;
        Ok(true)
    }

    pub(crate) fn initialization_handbook_exists(
        &self,
    ) -> Result<bool, RepositoryDurabilityErrorV1> {
        self.require_stable_path_epoch()?;
        let exists = match fs::symlink_metadata(self.root_path.join(".handbook")) {
            Ok(metadata)
                if metadata.is_dir()
                    && !metadata.file_type().is_symlink()
                    && !metadata_is_reparse(&metadata) =>
            {
                true
            }
            Ok(_) => {
                return Err(unsafe_fs(
                    "initialization root is not a link-free directory",
                ))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(_) => return Err(unsafe_fs("initialization root could not be inspected")),
        };
        self.require_stable_path_epoch()?;
        Ok(exists)
    }

    /// Local owner reads distinguish a never-created parent from unsafe parent
    /// substitution. This performs no directory or lock creation.
    pub(crate) fn read_local_owner_optional_bounded(
        &self,
        relative: &str,
        maximum: usize,
    ) -> Result<RepositoryReadV1, RepositoryDurabilityErrorV1> {
        let path = ValidatedRelativePath::parse(relative, false)?;
        let parts = path.as_str().split('/').collect::<Vec<_>>();
        if parts.first() != Some(&".handbook") {
            return self.read_regular_bounded(relative, maximum);
        }
        if !self.initialization_handbook_exists()? {
            return Ok(RepositoryReadV1::Absent);
        }
        let mut parent = ".handbook".to_owned();
        for part in parts.iter().skip(1).take(parts.len().saturating_sub(2)) {
            let entries = self.list_directory_bounded(&parent, MAX_DIRECTORY_ENTRIES)?;
            match entries.iter().find(|entry| entry.name() == *part) {
                None => return Ok(RepositoryReadV1::Absent),
                Some(entry) if entry.kind() == RepositoryDirectoryEntryKindV1::Directory => {}
                Some(_) => return Err(unsafe_fs("local owner parent is not a native directory")),
            }
            parent.push('/');
            parent.push_str(part);
        }
        self.read_regular_bounded(relative, maximum)
    }

    // Only the live Work database's validated immutable object path uses this
    // route. Every directory name is still observed and validated; only the
    // selected child is admitted by native metadata and identity checks.
    pub(crate) fn read_work_object_optional_bounded(
        &self,
        relative: &str,
        maximum: usize,
    ) -> Result<RepositoryReadV1, RepositoryDurabilityErrorV1> {
        let path = ValidatedRelativePath::parse(relative, false)?;
        let parts = path.as_str().split('/').collect::<Vec<_>>();
        if parts.len() != 8
            || parts[..5] != [".handbook", "work-state", "v1", "database", "objects"]
            || parts[7].len() != 64
            || !parts[7]
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || parts[5] != &parts[7][..2]
            || parts[6] != &parts[7][2..4]
        {
            return Err(invalid_path("live work object path required"));
        }
        if !self.initialization_handbook_exists()? {
            return Ok(RepositoryReadV1::Absent);
        }
        let mut parent = ".handbook".to_owned();
        for part in &parts[1..7] {
            let relative_parent = ValidatedRelativePath::parse(&parent, true)?;
            match platform::list_selected_child(self, &relative_parent, part)? {
                None => return Ok(RepositoryReadV1::Absent),
                Some(RepositoryDirectoryEntryKindV1::Directory) => {}
                Some(_) => return Err(unsafe_fs("local owner parent is not a native directory")),
            }
            parent.push('/');
            parent.push_str(part);
        }
        self.read_regular_bounded(relative, maximum)
    }
    /// Opaque versioned binding to the retained physical root for admission
    /// governance. Reopening the same root retains this value; copying its
    /// files to another physical root does not. This proves root identity only,
    /// not fresh-project eligibility or governance authority.
    pub fn governance_physical_root_fingerprint_v1(
        &self,
    ) -> Result<String, RepositoryDurabilityErrorV1> {
        self.require_stable_path_epoch()?;
        let mut hasher = Sha256::new();
        hasher.update(b"handbook.admission-governance-physical-repository-root@1.0\0");
        hasher.update(self.opaque_physical_root_fingerprint().as_bytes());
        let fingerprint = format!("sha256:{:x}", hasher.finalize());
        self.require_stable_path_epoch()?;
        Ok(fingerprint)
    }

    /// Opens an absolute, lexically normalized, link-free repository root and
    /// retains its native physical identity for the lifetime of this guard.
    pub fn open_exact(repo_root: impl AsRef<Path>) -> Result<Self, RepositoryDurabilityErrorV1> {
        ensure_supported_platform()?;
        let root_path = validate_root_path(repo_root.as_ref())?;
        #[cfg(target_os = "linux")]
        if let Some((root, identity, journal)) = linux_path_guard::capture(&root_path)? {
            let retained = Self {
                root,
                identity,
                root_path,
                ancestor_epochs: Vec::new(),
                linux_journal: Some(std::sync::Mutex::new(journal)),
            };
            retained.require_stable_path_epoch()?;
            return Ok(retained);
        }

        #[cfg(unix)]
        {
            use rustix::fs::{open, Mode, OFlags};
            let root = open(
                &root_path,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW,
                Mode::empty(),
            )
            .map_err(|error| {
                source_directory_open_error_v1("repository root no-follow open failed", error)
            })?;
            let root = File::from(root);
            let identity = directory_identity(&root)?;
            let ancestor_epochs = retain_unix_ancestor_epochs(&root_path)?;
            Ok(Self {
                root,
                identity,
                root_path,
                ancestor_epochs,
                #[cfg(target_os = "linux")]
                linux_journal: None,
            })
        }

        #[cfg(windows)]
        {
            let mut guards = pin_windows_directory_chain(&root_path)?;
            let root = guards
                .pop()
                .ok_or_else(|| unsafe_fs("repository root could not be retained"))?;
            let identity = directory_identity(&root)?;
            Ok(Self {
                root,
                identity,
                root_path,
                _ancestor_guards: guards,
            })
        }

        #[cfg(all(not(unix), not(windows)))]
        unreachable!()
    }

    pub(crate) fn same_physical_root(&self, other: &Self) -> bool {
        self.identity == other.identity
            && directory_identity(&self.root).is_ok_and(|identity| identity == self.identity)
            && directory_identity(&other.root).is_ok_and(|identity| identity == other.identity)
    }

    pub(crate) fn opaque_physical_root_fingerprint(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"handbook.snapshot-physical-repository-root@1.0\0");
        match self.identity {
            #[cfg(unix)]
            PhysicalDirectoryIdentity::Unix { device, inode } => {
                hasher.update(b"unix\0");
                hasher.update(device.to_be_bytes());
                hasher.update(inode.to_be_bytes());
            }
            #[cfg(windows)]
            PhysicalDirectoryIdentity::Windows { volume, file_id } => {
                hasher.update(b"windows\0");
                hasher.update(volume.to_be_bytes());
                hasher.update(file_id);
            }
        }
        format!("sha256:{:x}", hasher.finalize())
    }

    pub(crate) fn path_still_names_same_physical_root(&self, path: &Path) -> bool {
        #[cfg(target_os = "linux")]
        if path == self.root_path && self.linux_journal.is_some() {
            return self.require_stable_path_epoch().is_ok();
        }
        Self::open_exact(path).is_ok_and(|current| self.same_physical_root(&current))
    }

    #[cfg(test)]
    pub(crate) fn retain_tree_guard(
        &self,
        relative_root: &str,
        directory_limit: usize,
    ) -> Result<RetainedRepositoryTreeGuardV1<'_>, RepositoryDurabilityErrorV1> {
        if directory_limit == 0 || directory_limit > MAX_DIRECTORY_ENTRIES {
            return Err(bound(
                "retained directory-tree limit is outside the admitted bound",
            ));
        }
        self.require_stable_path_epoch()?;
        let (directories, files) = self.retain_directory_tree(relative_root, directory_limit)?;
        let guard = RetainedRepositoryTreeGuardV1 {
            root: self,
            directories,
            files,
        };
        guard.validate()?;
        Ok(guard)
    }

    pub(crate) fn retain_authority_tree_guard(
        &self,
        inventory_limit: usize,
    ) -> Result<RetainedRepositoryTreeGuardV1<'_>, RepositoryDurabilityErrorV1> {
        const RECURSIVE_ROOTS: &[&str] = &[
            ".handbook/state/transactions/registry",
            ".handbook/state/transactions/approvals",
            ".handbook/state/registry-states",
            ".handbook/state/registry-transitions",
            ".handbook/state/authenticator-registrations",
            ".handbook/state/authenticator-make-credential-responses",
            ".handbook/state/authenticator-use-heads",
        ];
        const EXACT_FILES: &[&str] = &[
            ".handbook/state/locks/promotion.lock",
            ".handbook/state/locks/registry.lock",
        ];
        if inventory_limit == 0 || inventory_limit > MAX_DIRECTORY_ENTRIES {
            return Err(bound(
                "retained authority inventory limit is outside the admitted bound",
            ));
        }
        self.require_stable_path_epoch()?;
        let (directories, files) =
            self.retain_selected_tree(RECURSIVE_ROOTS, EXACT_FILES, inventory_limit)?;
        let guard = RetainedRepositoryTreeGuardV1 {
            root: self,
            directories,
            files,
        };
        guard.validate()?;
        Ok(guard)
    }

    /// Retain exactly the native local authority partitions and their physical
    /// registration/current-Charter/current-governance dependencies through use.
    pub(crate) fn retain_local_authority_tree_guard(
        &self,
    ) -> Result<RetainedRepositoryTreeGuardV1<'_>, RepositoryDurabilityErrorV1> {
        self.require_stable_path_epoch()?;
        let (directories, files) = self.retain_selected_tree(
            &[".handbook/local-charter/v1", ".handbook/local-operating/v1"],
            &[
                ".handbook/project/charter.yaml",
                ".handbook/admission-governance-project.v2.json",
                ".handbook/admission-governance/v2/initial-terminal.json",
                ".handbook/admission-governance/v2/initial-positive.started",
                ".handbook/admission-governance.lock",
                ".handbook/repository-identity.v1",
                ".handbook-initialization.v1.json",
                ".handbook-initialization-receipt.v1.json",
            ],
            1024,
        )?;
        let guard = RetainedRepositoryTreeGuardV1 {
            root: self,
            directories,
            files,
        };
        guard.validate()?;
        Ok(guard)
    }

    pub(crate) fn retain_local_check_authority_tree_guard(
        &self,
    ) -> Result<RetainedRepositoryTreeGuardV1<'_>, RepositoryDurabilityErrorV1> {
        self.require_stable_path_epoch()?;
        let (directories, files) = self.retain_selected_tree(
            &[
                ".handbook/local-charter/v1",
                ".handbook/local-operating/v1",
                ".handbook/local-operating/local-check-v1",
            ],
            &[
                ".handbook/project/charter.yaml",
                ".handbook/admission-governance-project.v2.json",
                ".handbook/admission-governance/v2/initial-terminal.json",
                ".handbook/admission-governance/v2/initial-positive.started",
                ".handbook/admission-governance.lock",
                ".handbook/repository-identity.v1",
                ".handbook-initialization.v1.json",
                ".handbook-initialization-receipt.v1.json",
            ],
            4096,
        )?;
        let guard = RetainedRepositoryTreeGuardV1 {
            root: self,
            directories,
            files,
        };
        guard.validate()?;
        Ok(guard)
    }

    /// Pins the additive work owner's versioned history and ancestor directories.
    /// The held native owner lock validates its own identity and generation;
    /// rereading that locked file through a second handle is unsafe on Windows.
    /// No operating state or current authority is a historical dependency.
    #[allow(dead_code, reason = "Preserve the bounded internal work-history guard")]
    pub(crate) fn retain_work_history_tree_guard_v1(
        &self,
    ) -> Result<RetainedRepositoryTreeGuardV1<'_>, RepositoryDurabilityErrorV1> {
        self.require_stable_path_epoch()?;
        let (directories, files) =
            self.retain_selected_tree(&[".handbook/work-state/v1"], &[], 4096)?;
        let guard = RetainedRepositoryTreeGuardV1 {
            root: self,
            directories,
            files,
        };
        guard.validate()?;
        Ok(guard)
    }

    /// Read-only: creates no files, locks, or recovery state.
    pub fn retain_exact_files_checkpoint_v1(
        &self,
        paths: &[&str],
    ) -> Result<RepositoryExactFilesCheckpointV1<'_>, RepositoryDurabilityErrorV1> {
        if paths.is_empty() || paths.len() > 256 || paths.windows(2).any(|p| p[0] >= p[1]) {
            return Err(bound(
                "source files must be nonempty, sorted, unique and bounded",
            ));
        }
        self.require_stable_path_epoch()?;
        let mut files = Vec::new();
        let mut total = 0_u64;
        for path in paths {
            let relative = ValidatedRelativePath::parse(path, false)?;
            let file = self
                .open_regular_optional(&relative, false)?
                .ok_or_else(|| not_found("required immutable source file is absent"))?;
            let snapshot = regular_file_snapshot(&file)?;
            total = total
                .checked_add(snapshot.length)
                .ok_or_else(|| bound("source byte population overflow"))?;
            if total > MAX_RETAINED_TREE_BYTES {
                return Err(bound(
                    "source file population exceeds the retained byte bound",
                ));
            }
            let content_fingerprint = retained_file_fingerprint(&file, snapshot.length)?;
            files.push(RetainedTreeFile {
                relative: relative.as_str().to_owned(),
                file,
                snapshot,
                content_fingerprint,
                native_member: None,
            });
        }
        let checkpoint = RepositoryExactFilesCheckpointV1 {
            inner: RetainedRepositoryTreeGuardV1 {
                root: self,
                directories: Vec::new(),
                files,
            },
        };
        checkpoint.validate()?;
        Ok(checkpoint)
    }

    /// Pins exact admitted members and ordinary files under one aggregate bound.
    pub fn retain_exact_files_with_native_manifest_v1(
        &self,
        paths: &[&str],
        admission: &RepositoryNativeManifestAdmissionV1,
    ) -> Result<RepositoryExactFilesCheckpointV1<'_>, RepositoryDurabilityErrorV1> {
        if paths.is_empty() || paths.len() > 256 || paths.windows(2).any(|p| p[0] >= p[1]) {
            return Err(bound(
                "source files must be nonempty, sorted, unique and bounded",
            ));
        }
        self.require_stable_path_epoch()?;
        let mut files = Vec::new();
        let mut total = 0_u64;
        for path in paths {
            let relative = ValidatedRelativePath::parse(path, false)?;
            let file = self
                .open_regular_optional(&relative, false)?
                .ok_or_else(|| not_found("required immutable source file is absent"))?;
            let snapshot = regular_file_snapshot(&file)?;
            total = total
                .checked_add(snapshot.length)
                .ok_or_else(|| bound("source byte population overflow"))?;
            if total > MAX_RETAINED_TREE_BYTES {
                return Err(bound(
                    "source file population exceeds the retained byte bound",
                ));
            }
            let native_member = admission
                .members
                .iter()
                .find(|member| member.path == relative.as_str())
                .cloned();
            let content_fingerprint = if let Some(member) = &native_member {
                retained_native_file_fingerprint_v1(&file, member)?
            } else {
                retained_file_fingerprint(&file, snapshot.length)?
            };
            files.push(RetainedTreeFile {
                relative: relative.as_str().to_owned(),
                file,
                snapshot,
                content_fingerprint,
                native_member,
            });
        }
        let checkpoint = RepositoryExactFilesCheckpointV1 {
            inner: RetainedRepositoryTreeGuardV1 {
                root: self,
                directories: Vec::new(),
                files,
            },
        };
        checkpoint.validate()?;
        Ok(checkpoint)
    }

    fn retain_selected_tree(
        &self,
        recursive_roots: &[&str],
        exact_files: &[&str],
        inventory_limit: usize,
    ) -> Result<(Vec<RetainedTreeDirectory>, Vec<RetainedTreeFile>), RepositoryDurabilityErrorV1>
    {
        let mut queue = VecDeque::from([(".handbook".to_owned(), false)]);
        let mut seen = BTreeSet::new();
        let mut directories = Vec::new();
        let mut files = Vec::new();
        let mut total_bytes = 0_u64;
        while let Some((relative, recursive)) = queue.pop_front() {
            if !seen.insert(relative.clone()) {
                continue;
            }
            if directories.len().saturating_add(files.len()) == inventory_limit {
                return Err(bound("retained authority inventory exceeds its bound"));
            }
            let validated = ValidatedRelativePath::parse(&relative, false)?;
            let directory = platform::open_retained_directory(self, &validated)?;
            let snapshot = directory_snapshot(&directory)?;
            directories.push(RetainedTreeDirectory {
                relative: relative.clone(),
                directory,
                snapshot,
            });
            for entry in self.list_directory_bounded(&relative, MAX_DIRECTORY_ENTRIES)? {
                let child = format!("{relative}/{}", entry.name());
                match entry.kind() {
                    RepositoryDirectoryEntryKindV1::Directory => {
                        let child_recursive =
                            recursive || recursive_roots.contains(&child.as_str());
                        let selected_prefix = recursive_roots
                            .iter()
                            .any(|root| root.starts_with(&format!("{child}/")))
                            || exact_files
                                .iter()
                                .any(|file| file.starts_with(&format!("{child}/")));
                        if child_recursive || selected_prefix {
                            queue.push_back((child, child_recursive));
                        }
                    }
                    RepositoryDirectoryEntryKindV1::RegularFile
                        if recursive || exact_files.contains(&child.as_str()) =>
                    {
                        if directories.len().saturating_add(files.len()) == inventory_limit {
                            return Err(bound("retained authority inventory exceeds its bound"));
                        }
                        let child = ValidatedRelativePath::parse(&child, false)?;
                        let file = self.open_regular_optional(&child, false)?.ok_or_else(|| {
                            unsafe_fs("authority file disappeared during retained inventory")
                        })?;
                        let snapshot = regular_file_snapshot(&file)?;
                        total_bytes = total_bytes
                            .checked_add(snapshot.length)
                            .ok_or_else(|| bound("retained authority byte inventory overflowed"))?;
                        if total_bytes > MAX_RETAINED_TREE_BYTES {
                            return Err(bound(
                                "retained authority closure exceeds its total byte bound",
                            ));
                        }
                        let content_fingerprint =
                            retained_file_fingerprint(&file, snapshot.length)?;
                        files.push(RetainedTreeFile {
                            relative: child.as_str().to_owned(),
                            file,
                            snapshot,
                            content_fingerprint,
                            native_member: None,
                        });
                    }
                    RepositoryDirectoryEntryKindV1::RegularFile => {}
                }
            }
        }
        Ok((directories, files))
    }

    #[cfg(test)]
    fn retain_directory_tree(
        &self,
        relative_root: &str,
        directory_limit: usize,
    ) -> Result<(Vec<RetainedTreeDirectory>, Vec<RetainedTreeFile>), RepositoryDurabilityErrorV1>
    {
        let root = ValidatedRelativePath::parse(relative_root, false)?;
        let mut prefix = String::new();
        let mut queue = VecDeque::new();
        for component in root.as_str().split('/') {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(component);
            queue.push_back(prefix.clone());
        }
        let mut seen = BTreeSet::new();
        let mut directories = Vec::new();
        let mut files = Vec::new();
        let mut total_bytes = 0_u64;
        while let Some(relative) = queue.pop_front() {
            if !seen.insert(relative.clone()) {
                continue;
            }
            if directories.len().saturating_add(files.len()) == directory_limit {
                return Err(bound(
                    "retained authority state inventory exceeds its bound",
                ));
            }
            let validated = ValidatedRelativePath::parse(&relative, false)?;
            let directory = platform::open_retained_directory(self, &validated)?;
            let snapshot = directory_snapshot(&directory)?;
            directories.push(RetainedTreeDirectory {
                relative: relative.clone(),
                directory,
                snapshot,
            });
            for entry in self.list_directory_bounded(&relative, MAX_DIRECTORY_ENTRIES)? {
                let child = format!("{relative}/{}", entry.name());
                match entry.kind() {
                    RepositoryDirectoryEntryKindV1::Directory => queue.push_back(child),
                    RepositoryDirectoryEntryKindV1::RegularFile => {
                        if directories.len().saturating_add(files.len()) == directory_limit {
                            return Err(bound(
                                "retained authority state inventory exceeds its bound",
                            ));
                        }
                        let child = ValidatedRelativePath::parse(&child, false)?;
                        let file = self.open_regular_optional(&child, false)?.ok_or_else(|| {
                            unsafe_fs("state file disappeared during retained inventory")
                        })?;
                        let snapshot = regular_file_snapshot(&file)?;
                        total_bytes =
                            total_bytes.checked_add(snapshot.length).ok_or_else(|| {
                                bound("retained authority state byte inventory overflowed")
                            })?;
                        if total_bytes > MAX_RETAINED_TREE_BYTES {
                            return Err(bound(
                                "retained authority state exceeds its total byte bound",
                            ));
                        }
                        let content_fingerprint =
                            retained_file_fingerprint(&file, snapshot.length)?;
                        files.push(RetainedTreeFile {
                            relative: child.as_str().to_owned(),
                            file,
                            snapshot,
                            content_fingerprint,
                            native_member: None,
                        });
                    }
                }
            }
        }
        Ok((directories, files))
    }

    #[cfg_attr(
        not(feature = "test-support"),
        allow(
            clippy::unused_enumerate_index,
            reason = "The index is used by the test-support ancestor diagnostic"
        )
    )]
    fn require_stable_path_epoch(&self) -> Result<(), RepositoryDurabilityErrorV1> {
        #[cfg(target_os = "linux")]
        if let Some(journal) = &self.linux_journal {
            return journal
                .lock()
                .map_err(|_| uncertain("repository relevant-entry journal mutex poisoned"))?
                .validate(&self.root, self.identity);
        }
        #[cfg(unix)]
        {
            for (_index, retained) in self.ancestor_epochs.iter().enumerate() {
                let current = unix_directory_epoch(&retained.directory)?;
                if current.identity != retained.identity
                    || current.modified_seconds != retained.modified_seconds
                    || current.modified_nanoseconds != retained.modified_nanoseconds
                    || current.changed_seconds != retained.changed_seconds
                    || current.changed_nanoseconds != retained.changed_nanoseconds
                {
                    #[cfg(feature = "test-support")]
                    {
                        let PhysicalDirectoryIdentity::Unix {
                            device: expected_device,
                            inode: expected_inode,
                        } = retained.identity;
                        let PhysicalDirectoryIdentity::Unix {
                            device: observed_device,
                            inode: observed_inode,
                        } = current.identity;
                        let _ = std::io::Write::write_fmt(
                            &mut std::io::stderr(),
                            format_args!(
                                "repository root ancestor witness; ancestor_index={_index}; root_path={}; expected_identity={expected_device}:{expected_inode}; observed_identity={observed_device}:{observed_inode}; expected_mtime={}.{:09}; observed_mtime={}.{:09}; expected_ctime={}.{:09}; observed_ctime={}.{:09}\n",
                                self.root_path.display(),
                                retained.modified_seconds,
                                retained.modified_nanoseconds,
                                current.modified_seconds,
                                current.modified_nanoseconds,
                                retained.changed_seconds,
                                retained.changed_nanoseconds,
                                current.changed_seconds,
                                current.changed_nanoseconds,
                            ),
                        );
                    }
                    return Err(unsafe_fs(
                        "repository root ancestor changed during retained operation",
                    ));
                }
            }
            if !self.path_still_names_same_physical_root(&self.root_path) {
                return Err(unsafe_fs(
                    "repository path no longer names the retained physical root",
                ));
            }
        }
        #[cfg(windows)]
        require_root_unchanged(self)?;
        Ok(())
    }

    /// Reads one regular, single-link file without following links. Absence is
    /// distinct from an unsafe or uncertain observation.
    pub fn read_regular_bounded(
        &self,
        relative: &str,
        byte_limit: usize,
    ) -> Result<RepositoryReadV1, RepositoryDurabilityErrorV1> {
        if byte_limit > MAX_STRICT_READ_BYTES {
            return Err(bound("strict read limit exceeds the repository maximum"));
        }
        let relative = ValidatedRelativePath::parse(relative, false)?;
        let Some(mut file) = self.open_regular_optional(&relative, false)? else {
            return Ok(RepositoryReadV1::Absent);
        };
        let before = regular_file_snapshot(&file)?;
        let mut bytes = Vec::new();
        (&mut file)
            .take((byte_limit as u64).saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|_| uncertain("strict retained read failed"))?;
        if bytes.len() > byte_limit {
            return Err(bound("strict retained read exceeded its byte limit"));
        }
        let after = regular_file_snapshot(&file)?;
        if before != after {
            return Err(unsafe_fs("regular file changed during retained read"));
        }
        Ok(RepositoryReadV1::Found(bytes))
    }

    /// Reads only an exact admitted native member, bounded by its declared
    /// length, while retaining the named-file and repository-root witnesses.
    pub fn read_native_manifest_member_v1(
        &self,
        admission: &RepositoryNativeManifestAdmissionV1,
        relative: &str,
    ) -> Result<RepositoryReadV1, RepositoryDurabilityErrorV1> {
        let member = admission.native_member_v1(relative)?;
        let path = ValidatedRelativePath::parse(relative, false)?;
        self.require_stable_path_epoch()?;
        let Some(mut file) = self.open_regular_optional(&path, false)? else {
            self.require_stable_path_epoch()?;
            return Ok(RepositoryReadV1::Absent);
        };
        let before = regular_file_snapshot(&file)?;
        if before.length != member.length {
            return Err(mismatch("native manifest member length differs"));
        }
        let limit = member
            .length
            .checked_add(1)
            .ok_or_else(|| bound("native manifest member read bound overflowed"))?;
        let mut bytes = Vec::new();
        (&mut file)
            .take(limit)
            .read_to_end(&mut bytes)
            .map_err(|_| uncertain("native manifest member read failed"))?;
        let after = regular_file_snapshot(&file)?;
        let current = self
            .open_regular_optional(&path, false)?
            .ok_or_else(|| unsafe_fs("native manifest member disappeared during read"))?;
        if before != after || regular_file_snapshot(&current)? != before {
            return Err(unsafe_fs("native manifest member changed during read"));
        }
        let fingerprint: [u8; 32] = Sha256::digest(&bytes).into();
        if bytes.len() as u64 != member.length || fingerprint != member.sha256 {
            return Err(mismatch("native manifest member bytes differ"));
        }
        self.require_stable_path_epoch()?;
        Ok(RepositoryReadV1::Found(bytes))
    }

    /// Durably creates one exact admitted member without replacing a file.
    /// The caller retains the owner lock and resolves uncertain writes normally.
    pub fn write_native_manifest_member_new_durable_v1(
        &self,
        admission: &RepositoryNativeManifestAdmissionV1,
        relative: &str,
        bytes: &[u8],
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        let member = admission.native_member_v1(relative)?;
        if bytes.len() as u64 != member.length {
            return Err(mismatch("native manifest member length differs"));
        }
        let fingerprint: [u8; 32] = Sha256::digest(bytes).into();
        if fingerprint != member.sha256 {
            return Err(mismatch("native manifest member fingerprint differs"));
        }
        let path = ValidatedRelativePath::parse(relative, false)?;
        self.require_stable_path_epoch()?;
        platform::write_new(self, &path, bytes)?;
        self.require_stable_path_epoch()
    }

    /// Lists a directory in stable name order, refusing links, special files,
    /// non-UTF-8 children, and caller bounds outside the repository maximum.
    pub fn list_directory_bounded(
        &self,
        relative: &str,
        entry_limit: usize,
    ) -> Result<Vec<RepositoryDirectoryEntryV1>, RepositoryDurabilityErrorV1> {
        if entry_limit > MAX_DIRECTORY_ENTRIES {
            return Err(bound(
                "directory entry limit exceeds the repository maximum",
            ));
        }
        let relative = ValidatedRelativePath::parse(relative, true)?;
        platform::list_directory(self, &relative, entry_limit)
    }

    /// Creates every absent directory component, flushing each created parent.
    pub fn create_directories(&self, relative: &str) -> Result<(), RepositoryDurabilityErrorV1> {
        let relative = ValidatedRelativePath::parse(relative, false)?;
        platform::create_directories(self, &relative)
    }

    /// Creates exactly one new directory below an existing retained parent.
    pub fn create_directory_new_durable(
        &self,
        relative: &str,
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        let relative = ValidatedRelativePath::parse(relative, false)?;
        platform::create_directory_new(self, &relative)
    }

    /// Creates and durably writes exactly one new regular file.
    pub fn write_new_durable(
        &self,
        relative: &str,
        bytes: &[u8],
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        if bytes.len() > MAX_STRICT_READ_BYTES {
            return Err(bound("durable file exceeds the repository byte maximum"));
        }
        let relative = ValidatedRelativePath::parse(relative, false)?;
        platform::write_new(self, &relative, bytes)
    }

    /// Atomically renames one retained regular file without replacing a target.
    pub fn rename_noreplace_durable(
        &self,
        source: &str,
        target: &str,
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        let source = ValidatedRelativePath::parse(source, false)?;
        let target = ValidatedRelativePath::parse(target, false)?;
        platform::rename_noreplace(self, &source, &target)
    }

    /// Atomically renames one retained directory without replacing a target.
    pub fn rename_directory_noreplace_durable(
        &self,
        source: &str,
        target: &str,
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        let source = ValidatedRelativePath::parse(source, false)?;
        let target = ValidatedRelativePath::parse(target, false)?;
        platform::rename_directory_noreplace(self, &source, &target)
    }

    /// Replaces one exact current file using caller-owned prepared and
    /// displaced paths. Both publications are no-replace renames. If the
    /// second publication is interrupted or refused, the explicit displaced
    /// and prepared paths remain available for deterministic recovery.
    pub fn replace_exact_durable(
        &self,
        current: &str,
        expected_bytes: &[u8],
        prepared: &str,
        displaced: &str,
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        if expected_bytes.len() > MAX_STRICT_READ_BYTES {
            return Err(bound(
                "expected current file exceeds the repository byte maximum",
            ));
        }
        let current = ValidatedRelativePath::parse(current, false)?;
        let prepared = ValidatedRelativePath::parse(prepared, false)?;
        let displaced = ValidatedRelativePath::parse(displaced, false)?;
        if current.as_str() == prepared.as_str()
            || current.as_str() == displaced.as_str()
            || prepared.as_str() == displaced.as_str()
        {
            return Err(invalid_path("exact replacement paths must be distinct"));
        }
        self.displace_exact_durable(current.as_str(), expected_bytes, displaced.as_str())?;
        platform::rename_noreplace_expected(self, &prepared, &current, None)
    }

    /// Durably moves one exact current file to a distinct no-replace displaced
    /// path. Current is then absent. The caller must retain its owner locks and
    /// exact decision/prepared evidence until publication and recovery are closed.
    /// This step alone selects no replacement or recovery outcome.
    pub fn displace_exact_durable(
        &self,
        current: &str,
        expected_bytes: &[u8],
        displaced: &str,
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        if expected_bytes.len() > MAX_STRICT_READ_BYTES {
            return Err(bound(
                "expected current file exceeds the repository byte maximum",
            ));
        }
        let current = ValidatedRelativePath::parse(current, false)?;
        let displaced = ValidatedRelativePath::parse(displaced, false)?;
        if current.as_str() == displaced.as_str() {
            return Err(invalid_path("exact displacement paths must be distinct"));
        }
        let mut retained_current = self
            .open_regular_optional(&current, false)?
            .ok_or_else(|| not_found("exact replacement current file is absent"))?;
        let current_snapshot = regular_file_snapshot(&retained_current)?;
        require_retained_bytes(&mut retained_current, expected_bytes)?;
        platform::rename_noreplace_expected(self, &current, &displaced, Some(current_snapshot))
    }

    /// Removes exactly one retained regular, single-link file and flushes its parent.
    pub fn remove_regular_durable(
        &self,
        relative: &str,
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        let relative = ValidatedRelativePath::parse(relative, false)?;
        platform::remove_regular(self, &relative)
    }

    /// Removes exactly one empty retained directory and flushes its parent.
    pub fn remove_empty_directory_durable(
        &self,
        relative: &str,
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        let relative = ValidatedRelativePath::parse(relative, false)?;
        platform::remove_empty_directory(self, &relative)
    }

    /// Acquires an exclusive native lock on an existing regular file, creating
    /// an empty durable lock file first when absent.
    pub fn acquire_exclusive_lock(
        &self,
        relative: &str,
    ) -> Result<RepositoryExclusiveLockV1, RepositoryDurabilityErrorV1> {
        let relative = ValidatedRelativePath::parse(relative, false)?;
        if self.open_regular_optional(&relative, true)?.is_none() {
            match platform::write_new_lock(self, &relative) {
                Ok(()) => {}
                Err(error) if error.kind() == RepositoryDurabilityErrorKindV1::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        self.lock_existing(&relative)
    }

    /// Strict acquisition cannot recreate missing read/consumption lock state.
    pub fn acquire_existing_exclusive_lock_v1(
        &self,
        relative: &str,
    ) -> Result<RepositoryExclusiveLockV1, RepositoryDurabilityErrorV1> {
        self.lock_existing(&ValidatedRelativePath::parse(relative, false)?)
    }

    /// Tries an existing retained empty native lock without waiting. Contention
    /// alone is None; missing/substituted state and IO errors remain refusals.
    pub fn try_acquire_existing_exclusive_lock_v1(
        &self,
        relative: &str,
    ) -> Result<Option<RepositoryExclusiveLockV1>, RepositoryDurabilityErrorV1> {
        self.require_stable_path_epoch()?;
        let relative = ValidatedRelativePath::parse(relative, false)?;
        let file = self
            .open_regular_optional(&relative, true)?
            .ok_or_else(|| not_found("lock file disappeared before try acquisition"))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(_) => return Err(lock_unavailable("native try lock failed")),
        }
        let snapshot = regular_file_snapshot(&file)?;
        #[cfg(windows)]
        let parent_guards = self.pin_windows_parent(&relative)?;
        let guard = RepositoryExclusiveLockV1 {
            file: Some(file),
            snapshot,
            #[cfg(windows)]
            _parent_guards: parent_guards,
        };
        guard.validate_at(self, relative.as_str())?;
        Ok(Some(guard))
    }

    fn lock_existing(
        &self,
        relative: &ValidatedRelativePath,
    ) -> Result<RepositoryExclusiveLockV1, RepositoryDurabilityErrorV1> {
        let file = self
            .open_regular_optional(relative, true)?
            .ok_or_else(|| not_found("lock file disappeared before acquisition"))?;
        #[cfg(all(windows, feature = "test-support"))]
        s06_windows_test_lock_gate(self, relative, &file)?;
        file.lock()
            .map_err(|_| lock_unavailable("exclusive repository lock acquisition failed"))?;
        let snapshot = regular_file_snapshot(&file)?;
        #[cfg(windows)]
        let parent_guards = self.pin_windows_parent(relative)?;
        Ok(RepositoryExclusiveLockV1 {
            file: Some(file),
            snapshot,
            #[cfg(windows)]
            _parent_guards: parent_guards,
        })
    }

    fn open_regular_optional(
        &self,
        relative: &ValidatedRelativePath,
        writable: bool,
    ) -> Result<Option<File>, RepositoryDurabilityErrorV1> {
        platform::open_regular_optional(self, relative, writable)
    }

    #[cfg(windows)]
    fn absolute(&self, relative: &ValidatedRelativePath) -> PathBuf {
        self.root_path.join(relative.as_path())
    }

    #[cfg(windows)]
    fn pin_windows_parent(
        &self,
        relative: &ValidatedRelativePath,
    ) -> Result<Vec<File>, RepositoryDurabilityErrorV1> {
        require_root_unchanged(self)?;
        let mut guards = Vec::new();
        let mut current = self.root_path.clone();
        let parent = relative.as_path().parent().unwrap_or(Path::new(""));
        for component in parent.components() {
            let Component::Normal(component) = component else {
                return Err(invalid_path("repository path is not normalized"));
            };
            current.push(component);
            guards.push(open_windows_directory(&current)?);
        }
        require_root_unchanged(self)?;
        Ok(guards)
    }
}

#[cfg(all(windows, feature = "test-support"))]
#[allow(
    unsafe_code,
    reason = "test-only binding of the retained File to the current Windows thread"
)]
fn s06_windows_test_lock_gate(
    root: &RetainedRepositoryRootV1,
    relative: &ValidatedRelativePath,
    file: &File,
) -> Result<(), RepositoryDurabilityErrorV1> {
    use std::os::windows::io::AsRawHandle;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThreadId() -> u32;
    }
    static SEQUENCE: AtomicUsize = AtomicUsize::new(0);
    let Some(saved) = std::env::var_os("HANDBOOK_D16_GATE_DIR") else {
        return Ok(());
    };
    let saved = PathBuf::from(saved);
    let Some(expected_root) = std::env::var_os("HANDBOOK_D16_GATE_ROOT") else {
        return Ok(());
    };
    if root.root_path != PathBuf::from(expected_root)
        || relative.as_str()
            != crate::repository_initialization::REPOSITORY_INITIALIZATION_LOCK_PATH_V1
        || !saved.join("arm").is_file()
    {
        return Ok(());
    }
    let role = std::env::var("HANDBOOK_D16_GATE_ROLE")
        .map_err(|_| lock_unavailable("D16 test role missing"))?;
    if role != "work" && role != "governance" {
        return Err(lock_unavailable("D16 test role invalid"));
    }
    let (identity, _, _, _) = windows_handle_info(file)?;
    let PhysicalDirectoryIdentity::Windows { volume, file_id } = identity else {
        unreachable!()
    };
    let hex = file_id
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let sequence = SEQUENCE.fetch_add(1, Ordering::SeqCst);
    let record = format!(
        "pid={} tid={} handle={:x} volume={:x} fileid={} sequence={}\n",
        std::process::id(),
        unsafe { GetCurrentThreadId() },
        file.as_raw_handle() as usize,
        volume,
        hex,
        sequence
    );
    let path = saved.join(format!("{role}-{sequence:04}.binding"));
    let temporary = saved.join(format!("{role}-{sequence:04}.temporary"));
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(|_| lock_unavailable("D16 binding create failed"))?;
    std::io::Write::write_all(&mut out, record.as_bytes())
        .map_err(|_| lock_unavailable("D16 binding write failed"))?;
    std::io::Write::flush(&mut out).map_err(|_| lock_unavailable("D16 binding flush failed"))?;
    drop(out);
    std::fs::rename(temporary, path).map_err(|_| lock_unavailable("D16 binding publish failed"))?;
    if role == "governance" {
        let started = Instant::now();
        while !saved.join("go").is_file() {
            if started.elapsed() >= Duration::from_secs(30) {
                return Err(lock_unavailable("D16 gate timeout"));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    Ok(())
}

#[derive(Clone)]
struct ValidatedRelativePath {
    text: String,
    path: PathBuf,
}

impl ValidatedRelativePath {
    fn parse(value: &str, allow_empty: bool) -> Result<Self, RepositoryDurabilityErrorV1> {
        if value.len() > MAX_RELATIVE_PATH_BYTES
            || value.as_bytes().contains(&0)
            || value.contains('\\')
            || value.starts_with('/')
            || value.ends_with('/')
            || (!allow_empty && value.is_empty())
        {
            return Err(invalid_path("repository-relative path is malformed"));
        }
        if value.is_empty() {
            return Ok(Self {
                text: String::new(),
                path: PathBuf::new(),
            });
        }
        let parts = value.split('/').collect::<Vec<_>>();
        if parts.len() > MAX_RELATIVE_COMPONENTS
            || parts.iter().any(|part| {
                part.is_empty() || *part == "." || *part == ".." || part.len() > MAX_COMPONENT_BYTES
            })
        {
            return Err(invalid_path(
                "repository-relative path is not lexically bounded and normalized",
            ));
        }
        let path = Path::new(value);
        if path.is_absolute()
            || path
                .components()
                .any(|component| !matches!(component, Component::Normal(_)))
        {
            return Err(invalid_path(
                "repository-relative path contains an unsafe component",
            ));
        }
        Ok(Self {
            text: value.to_owned(),
            path: path.to_path_buf(),
        })
    }

    fn as_str(&self) -> &str {
        &self.text
    }

    fn as_path(&self) -> &Path {
        &self.path
    }

    #[cfg(unix)]
    fn parent_and_name(&self) -> Result<(&Path, &Path), RepositoryDurabilityErrorV1> {
        Ok((
            self.path.parent().unwrap_or(Path::new("")),
            Path::new(
                self.path
                    .file_name()
                    .ok_or_else(|| invalid_path("repository-relative path has no child name"))?,
            ),
        ))
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct RegularFileSnapshot {
    identity: PhysicalFileIdentity,
    length: u64,
    version: NativeFileVersion,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum NativeFileVersion {
    #[cfg(unix)]
    Unix {
        modified_seconds: i64,
        modified_nanoseconds: i64,
        changed_seconds: i64,
        changed_nanoseconds: i64,
    },
    #[cfg(windows)]
    Windows {
        creation_time: i64,
        last_write_time: i64,
        change_time: i64,
    },
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum PhysicalFileIdentity {
    #[cfg(unix)]
    Unix { device: u64, inode: u64, links: u64 },
    #[cfg(windows)]
    Windows {
        volume: u64,
        file_id: [u8; 16],
        links: u32,
    },
}

fn regular_file_snapshot(file: &File) -> Result<RegularFileSnapshot, RepositoryDurabilityErrorV1> {
    let metadata = file
        .metadata()
        .map_err(|_| uncertain("retained file metadata observation failed"))?;
    if !metadata.is_file() {
        return Err(unsafe_fs(
            "retained repository object is not a regular file",
        ));
    }
    let identity = regular_file_identity(file)?;
    Ok(RegularFileSnapshot {
        identity,
        length: metadata.len(),
        version: native_file_version(file)?,
    })
}

fn directory_snapshot(file: &File) -> Result<DirectorySnapshot, RepositoryDurabilityErrorV1> {
    Ok(DirectorySnapshot {
        identity: directory_identity(file)?,
        version: native_file_version(file)?,
    })
}

fn require_retained_bytes(
    file: &mut File,
    expected: &[u8],
) -> Result<(), RepositoryDurabilityErrorV1> {
    let before = regular_file_snapshot(file)?;
    let mut observed = Vec::new();
    (&mut *file)
        .take((expected.len() as u64).saturating_add(1))
        .read_to_end(&mut observed)
        .map_err(|_| uncertain("exact current retained read failed"))?;
    let after = regular_file_snapshot(file)?;
    if before != after {
        return Err(unsafe_fs("exact current file changed during retained read"));
    }
    if observed != expected {
        return Err(mismatch("exact current file bytes do not match"));
    }
    Ok(())
}

fn retained_file_fingerprint(
    file: &File,
    expected_length: u64,
) -> Result<[u8; 32], RepositoryDurabilityErrorV1> {
    if expected_length > MAX_STRICT_READ_BYTES as u64 {
        return Err(bound(
            "retained authority file exceeds the per-file byte bound",
        ));
    }
    let before = regular_file_snapshot(file)?;
    if before.length != expected_length {
        return Err(unsafe_fs(
            "retained authority file length changed before fingerprinting",
        ));
    }
    let mut reader = file;
    reader
        .seek(SeekFrom::Start(0))
        .map_err(|_| uncertain("retained authority file seek failed"))?;
    let mut remaining = expected_length;
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 8192];
    while remaining != 0 {
        let requested = usize::try_from(remaining.min(buffer.len() as u64))
            .expect("bounded read size fits usize");
        let read = reader
            .read(&mut buffer[..requested])
            .map_err(|_| uncertain("retained authority file read failed"))?;
        if read == 0 {
            return Err(unsafe_fs(
                "retained authority file ended before its admitted length",
            ));
        }
        digest.update(&buffer[..read]);
        remaining -= read as u64;
    }
    let mut extra = [0_u8; 1];
    if reader
        .read(&mut extra)
        .map_err(|_| uncertain("retained authority file terminal read failed"))?
        != 0
    {
        return Err(unsafe_fs(
            "retained authority file exceeds its admitted length",
        ));
    }
    reader
        .seek(SeekFrom::Start(0))
        .map_err(|_| uncertain("retained authority file reset failed"))?;
    if regular_file_snapshot(file)? != before {
        return Err(unsafe_fs(
            "retained authority file changed while fingerprinting",
        ));
    }
    Ok(digest.finalize().into())
}

fn retained_native_file_fingerprint_v1(
    file: &File,
    member: &RepositoryNativeManifestMemberV1,
) -> Result<[u8; 32], RepositoryDurabilityErrorV1> {
    let expected_length = member.length;
    if expected_length > MAX_NATIVE_MEMBER_BYTES {
        return Err(bound(
            "retained authority file exceeds the per-file byte bound",
        ));
    }
    let before = regular_file_snapshot(file)?;
    if before.length != expected_length {
        return Err(unsafe_fs(
            "retained authority file length changed before fingerprinting",
        ));
    }
    let mut reader = file;
    reader
        .seek(SeekFrom::Start(0))
        .map_err(|_| uncertain("retained authority file seek failed"))?;
    let mut remaining = expected_length;
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 8192];
    while remaining != 0 {
        let requested = usize::try_from(remaining.min(buffer.len() as u64))
            .expect("bounded read size fits usize");
        let read = reader
            .read(&mut buffer[..requested])
            .map_err(|_| uncertain("retained authority file read failed"))?;
        if read == 0 {
            return Err(unsafe_fs(
                "retained authority file ended before its admitted length",
            ));
        }
        digest.update(&buffer[..read]);
        remaining -= read as u64;
    }
    let mut extra = [0_u8; 1];
    if reader
        .read(&mut extra)
        .map_err(|_| uncertain("retained authority file terminal read failed"))?
        != 0
    {
        return Err(unsafe_fs(
            "retained authority file exceeds its admitted length",
        ));
    }
    reader
        .seek(SeekFrom::Start(0))
        .map_err(|_| uncertain("retained authority file reset failed"))?;
    if regular_file_snapshot(file)? != before {
        return Err(unsafe_fs(
            "retained authority file changed while fingerprinting",
        ));
    }
    let fingerprint: [u8; 32] = digest.finalize().into();
    if fingerprint != member.sha256 {
        return Err(mismatch("native manifest member fingerprint differs"));
    }
    Ok(fingerprint)
}

fn validate_root_path(path: &Path) -> Result<PathBuf, RepositoryDurabilityErrorV1> {
    if !path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::CurDir | Component::ParentDir))
    {
        return Err(invalid_path(
            "repository root must be absolute and lexically normalized",
        ));
    }
    for ancestor in path.ancestors() {
        let metadata = fs::symlink_metadata(ancestor).map_err(|error| {
            source_metadata_error_v1("repository root ancestor metadata admission failed", &error)
        })?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() || metadata_is_reparse(&metadata)
        {
            return Err(unsafe_fs(
                "repository root contains a link, reparse point, or non-directory ancestor",
            ));
        }
    }
    Ok(path.to_path_buf())
}

fn ensure_supported_platform() -> Result<(), RepositoryDurabilityErrorV1> {
    if cfg!(any(unix, windows)) {
        Ok(())
    } else {
        Err(refusal(
            RepositoryDurabilityErrorKindV1::UnsupportedPlatform,
            "retained repository durability requires Unix or Windows primitives",
        ))
    }
}

#[cfg(unix)]
fn directory_identity(
    file: &File,
) -> Result<PhysicalDirectoryIdentity, RepositoryDurabilityErrorV1> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file
        .metadata()
        .map_err(|_| uncertain("retained root metadata observation failed"))?;
    if !metadata.is_dir() {
        return Err(unsafe_fs(
            "retained repository root is no longer a directory",
        ));
    }
    Ok(PhysicalDirectoryIdentity::Unix {
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}

#[cfg(target_os = "linux")]
mod linux_path_guard {
    use super::*;
    use rustix::fd::OwnedFd;
    use rustix::fs::{inotify, open, openat, Mode, OFlags};
    use std::collections::BTreeMap;
    use std::ffi::{OsStr, OsString};
    use std::mem::MaybeUninit;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;

    const KERNEL_RECORD_LIMIT: usize = 1024 * 1024;
    const JOURNAL_BUDGET: usize = 64 * 1024;
    const MAX_EVENT_CHARGE: usize = 272;

    struct ProcView {
        process: File,
        fdinfo: File,
    }

    impl ProcView {
        fn open() -> Option<Self> {
            let proc = File::from(open("/proc", dir_flags(), Mode::empty()).ok()?);
            if rustix::fs::fstatfs(&proc).ok()?.f_type as u64 != 0x9fa0 {
                return None;
            }
            let process = File::from(
                openat(
                    &proc,
                    std::process::id().to_string(),
                    dir_flags(),
                    Mode::empty(),
                )
                .ok()?,
            );
            let fdinfo = File::from(openat(&process, "fdinfo", dir_flags(), Mode::empty()).ok()?);
            Some(Self { process, fdinfo })
        }

        fn mounts(&self) -> Option<Vec<u8>> {
            let file = File::from(
                openat(
                    &self.process,
                    "mountinfo",
                    OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                    Mode::empty(),
                )
                .ok()?,
            );
            bounded_kernel_read(file)
        }

        fn descriptor(&self, fd: i32) -> Option<Vec<u8>> {
            let file = File::from(
                openat(
                    &self.fdinfo,
                    fd.to_string(),
                    OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                    Mode::empty(),
                )
                .ok()?,
            );
            bounded_kernel_read(file)
        }
    }

    fn dir_flags() -> OFlags {
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW
    }

    fn bounded_kernel_read(file: File) -> Option<Vec<u8>> {
        let mut bytes = Vec::new();
        file.take((KERNEL_RECORD_LIMIT + 1) as u64)
            .read_to_end(&mut bytes)
            .ok()?;
        (bytes.len() <= KERNEL_RECORD_LIMIT).then_some(bytes)
    }

    fn mount_id(bytes: &[u8]) -> Option<u64> {
        let mut found = None;
        for line in std::str::from_utf8(bytes).ok()?.lines() {
            if let Some(value) = line.strip_prefix("mnt_id:") {
                if found.is_some() {
                    return None;
                }
                found = Some(value.trim().parse().ok()?);
            }
        }
        found
    }

    #[derive(Clone, Copy)]
    struct Profile {
        mount: u64,
        device: u64,
    }

    // The magic alone also identifies ext2/ext3. Require the retained FD's
    // mount ID to resolve to an explicit ext4 root mount, with matching device.
    fn ext4_root_mount(bytes: &[u8], profile: Profile) -> Option<()> {
        let mut found = false;
        for line in std::str::from_utf8(bytes).ok()?.lines() {
            let (left, right) = line.split_once(" - ")?;
            let fields = left.split_whitespace().collect::<Vec<_>>();
            if fields.len() < 6 {
                return None;
            }
            if fields[0].parse::<u64>().ok()? != profile.mount {
                continue;
            }
            if found || fields[3] != "/" || fields[4] != "/" {
                return None;
            }
            let (major, minor) = fields[2].split_once(':')?;
            if major.parse::<u32>().ok()? != rustix::fs::major(profile.device)
                || minor.parse::<u32>().ok()? != rustix::fs::minor(profile.device)
                || right.split_whitespace().next()? != "ext4"
            {
                return None;
            }
            found = true;
        }
        found.then_some(())
    }

    struct Node {
        name: Option<OsString>,
        directory: File,
        identity: PhysicalDirectoryIdentity,
    }

    fn node(name: Option<OsString>, directory: File) -> Result<Node, RepositoryDurabilityErrorV1> {
        let identity = directory_identity(&directory)?;
        Ok(Node {
            name,
            directory,
            identity,
        })
    }

    fn open_child(parent: &File, name: &OsStr) -> Result<File, RepositoryDurabilityErrorV1> {
        openat(parent, name, dir_flags(), Mode::empty())
            .map(File::from)
            .map_err(|error| {
                source_directory_open_error_v1(
                    "repository path component no-follow open failed",
                    error,
                )
            })
    }

    fn probe_chain(path: &Path) -> Result<Vec<Node>, RepositoryDurabilityErrorV1> {
        let slash = open("/", dir_flags(), Mode::empty())
            .map(File::from)
            .map_err(|error| {
                source_directory_open_error_v1("repository filesystem root open failed", error)
            })?;
        let mut nodes = vec![node(None, slash)?];
        for part in path.components().skip(1) {
            let name = part.as_os_str();
            let directory = open_child(&nodes.last().unwrap().directory, name)?;
            nodes.push(node(Some(name.to_os_string()), directory)?);
        }
        Ok(nodes)
    }

    fn profile(proc: &ProcView, nodes: &[Node], mounts: &[u8]) -> Option<Profile> {
        let first = nodes.first()?;
        let profile = Profile {
            mount: mount_id(&proc.descriptor(first.directory.as_raw_fd())?)?,
            device: first.directory.metadata().ok()?.dev(),
        };
        ext4_root_mount(mounts, profile)?;
        for node in nodes {
            if rustix::fs::fstatfs(&node.directory).ok()?.f_type as u64 != 0xef53
                || node.directory.metadata().ok()?.dev() != profile.device
                || mount_id(&proc.descriptor(node.directory.as_raw_fd())?)? != profile.mount
            {
                return None;
            }
        }
        Some(profile)
    }

    struct Watch {
        inode: u64,
        device: u64,
        names: BTreeSet<Vec<u8>>,
    }

    fn charge_event(charged: &mut usize) -> Result<(), RepositoryDurabilityErrorV1> {
        *charged += MAX_EVENT_CHARGE;
        if *charged > JOURNAL_BUDGET {
            return Err(uncertain(
                "repository relevant-entry journal drain budget exceeded",
            ));
        }
        Ok(())
    }

    pub(super) struct Journal {
        fd: OwnedFd,
        nodes: Vec<Node>,
        watches: BTreeMap<i32, Watch>,
        invalid: Option<RepositoryDurabilityErrorV1>,
        #[cfg_attr(
            not(test),
            allow(
                dead_code,
                reason = "The qualified profile is observed by the native profile test"
            )
        )]
        profile: Profile,
    }

    fn encoded_device(device: u64) -> u64 {
        let major = u64::from(rustix::fs::major(device));
        let minor = u64::from(rustix::fs::minor(device));
        (major << 20) | minor
    }

    // Read only our own kernel FDinfo, through the retained procfs capability.
    // Registration's pathname success is not proof of the watched object.
    fn watch_records(bytes: &[u8]) -> Option<BTreeMap<i32, (u64, u64)>> {
        let mut result = BTreeMap::new();
        for line in std::str::from_utf8(bytes).ok()?.lines() {
            if !line.starts_with("inotify ") {
                continue;
            }
            let mut wd = None;
            let mut inode = None;
            let mut device = None;
            for field in line.split_whitespace().skip(1) {
                let (key, value) = field.split_once(':')?;
                match key {
                    "wd" if wd.is_none() => wd = Some(i32::from_str_radix(value, 16).ok()?),
                    "ino" if inode.is_none() => inode = Some(u64::from_str_radix(value, 16).ok()?),
                    "sdev" if device.is_none() => {
                        device = Some(u64::from_str_radix(value, 16).ok()?)
                    }
                    "wd" | "ino" | "sdev" => return None,
                    _ => {}
                }
            }
            if result.insert(wd?, (inode?, device?)).is_some() {
                return None;
            }
        }
        Some(result)
    }

    impl Journal {
        fn arm(
            &mut self,
            proc: &ProcView,
            directory: &File,
            name: Option<&OsStr>,
        ) -> Result<(), RepositoryDurabilityErrorV1> {
            let mask = inotify::WatchFlags::ONLYDIR
                | inotify::WatchFlags::CREATE
                | inotify::WatchFlags::DELETE
                | inotify::WatchFlags::MOVED_FROM
                | inotify::WatchFlags::MOVED_TO
                | inotify::WatchFlags::MOVE_SELF
                | inotify::WatchFlags::DELETE_SELF;
            let wd = inotify::add_watch(
                &self.fd,
                format!("/proc/self/fd/{}", directory.as_raw_fd()),
                mask,
            )
            .map_err(|_| uncertain("repository relevant-entry watch could not be armed"))?;
            let metadata = directory
                .metadata()
                .map_err(|_| uncertain("watched directory metadata unavailable"))?;
            let expected = (metadata.ino(), encoded_device(metadata.dev()));
            let watch = self.watches.entry(wd).or_insert_with(|| Watch {
                inode: expected.0,
                device: expected.1,
                names: BTreeSet::new(),
            });
            if (watch.inode, watch.device) != expected {
                return Err(unsafe_fs(
                    "repository watch descriptor aliases another physical object",
                ));
            }
            if let Some(name) = name {
                watch.names.insert(name.as_bytes().to_vec());
            }
            let bytes = proc
                .descriptor(self.fd.as_raw_fd())
                .ok_or_else(|| uncertain("repository physical watch correspondence unavailable"))?;
            let actual = watch_records(&bytes).ok_or_else(|| {
                uncertain("repository physical watch correspondence unrecognized")
            })?;
            if actual.len() != self.watches.len()
                || self
                    .watches
                    .iter()
                    .any(|(wd, w)| actual.get(wd) != Some(&(w.inode, w.device)))
            {
                return Err(unsafe_fs(
                    "repository watch does not bind the retained physical directory",
                ));
            }
            Ok(())
        }

        fn classify(
            &self,
            wd: i32,
            flags: inotify::ReadFlags,
            name: Option<&[u8]>,
        ) -> Result<(), RepositoryDurabilityErrorV1> {
            use inotify::ReadFlags as F;
            if flags.intersects(F::QUEUE_OVERFLOW | F::IGNORED | F::UNMOUNT) {
                return Err(uncertain("repository relevant-entry journal lost coverage"));
            }
            let watch = self.watches.get(&wd).ok_or_else(|| {
                uncertain("repository relevant-entry journal returned an unknown watch")
            })?;
            if flags.intersects(F::MOVE_SELF | F::DELETE_SELF) {
                return Err(unsafe_fs(
                    "retained repository path directory moved or disappeared",
                ));
            }
            let namespace = F::CREATE | F::DELETE | F::MOVED_FROM | F::MOVED_TO;
            let known = namespace | F::MOVE_SELF | F::DELETE_SELF | F::ISDIR | F::ATTRIB;
            if flags.bits() & !known.bits() != 0 {
                return Err(uncertain(
                    "repository relevant-entry journal returned unknown events",
                ));
            }
            // ATTRIB alone (including nlink/ctime from sibling directories) is
            // not evidence of a named-edge replacement. Authority file metadata
            // and content/version checks are retained separately.
            if flags.intersects(namespace) {
                let name =
                    name.ok_or_else(|| uncertain("repository namespace event has no raw name"))?;
                if name.len() > MAX_COMPONENT_BYTES {
                    return Err(uncertain(
                        "repository namespace event exceeds the name bound",
                    ));
                }
                if watch.names.contains(name) {
                    return Err(unsafe_fs(
                        "repository relevant path entry changed during retained operation",
                    ));
                }
            }
            Ok(())
        }

        fn remember(
            &mut self,
            result: Result<(), RepositoryDurabilityErrorV1>,
        ) -> Result<(), RepositoryDurabilityErrorV1> {
            if let Err(error) = &result {
                self.invalid = Some(error.clone());
            }
            result
        }

        fn drain(&mut self) -> Result<(), RepositoryDurabilityErrorV1> {
            if let Some(error) = &self.invalid {
                return Err(error.clone());
            }
            let result = (|| {
                let mut buffer = [MaybeUninit::<u8>::uninit(); 4096];
                let mut reader = inotify::Reader::new(&self.fd, &mut buffer);
                let mut charged = 0_usize;
                loop {
                    let event = match reader.next() {
                        Ok(event) => event,
                        Err(error) if error == rustix::io::Errno::AGAIN => return Ok(()),
                        Err(_) => {
                            return Err(uncertain("repository relevant-entry journal read failed"))
                        }
                    };
                    charge_event(&mut charged)?;
                    self.classify(
                        event.wd(),
                        event.events(),
                        event.file_name().map(|n| n.to_bytes()),
                    )?;
                }
            })();
            self.remember(result)
        }

        fn chain(
            &self,
            root: &File,
            identity: PhysicalDirectoryIdentity,
        ) -> Result<(), RepositoryDurabilityErrorV1> {
            let mut current =
                File::from(open("/", dir_flags(), Mode::empty()).map_err(|error| {
                    source_directory_open_error_v1(
                        "current repository filesystem root unavailable",
                        error,
                    )
                })?);
            for (index, retained) in self.nodes.iter().enumerate() {
                if index != 0 {
                    current = open_child(&current, retained.name.as_ref().unwrap())?;
                }
                if directory_identity(&retained.directory)? != retained.identity
                    || directory_identity(&current)? != retained.identity
                {
                    return Err(unsafe_fs(
                        "repository path no longer names the retained physical chain",
                    ));
                }
            }
            if directory_identity(root)? != identity || directory_identity(&current)? != identity {
                return Err(unsafe_fs(
                    "repository path no longer names the retained physical root",
                ));
            }
            Ok(())
        }

        pub(super) fn validate(
            &mut self,
            root: &File,
            identity: PhysicalDirectoryIdentity,
        ) -> Result<(), RepositoryDurabilityErrorV1> {
            self.drain()?;
            let result = self.chain(root, identity);
            self.remember(result)?;
            self.drain()
        }
    }

    pub(super) fn capture(
        path: &Path,
    ) -> Result<Option<(File, PhysicalDirectoryIdentity, Journal)>, RepositoryDurabilityErrorV1>
    {
        capture_with(path, &mut |_, _| {})
    }

    fn capture_with(
        path: &Path,
        hook: &mut impl FnMut(&Path, &OsStr),
    ) -> Result<Option<(File, PhysicalDirectoryIdentity, Journal)>, RepositoryDurabilityErrorV1>
    {
        if path.as_os_str().as_bytes().len() > MAX_RELATIVE_PATH_BYTES
            || path.components().count() > MAX_RELATIVE_COMPONENTS
        {
            return Ok(None);
        }
        let proc = match ProcView::open() {
            Some(proc) => proc,
            None => return Ok(None),
        };
        let probed = probe_chain(path)?;
        let mounts = match proc.mounts() {
            Some(mounts) => mounts,
            None => return Ok(None),
        };
        let qualified = match profile(&proc, &probed, &mounts) {
            Some(profile) => profile,
            None => return Ok(None),
        };
        if proc.mounts().as_deref() != Some(mounts.as_slice()) {
            return Ok(None);
        }
        let fd = inotify::init(inotify::CreateFlags::NONBLOCK | inotify::CreateFlags::CLOEXEC)
            .map_err(|_| uncertain("repository relevant-entry journal unavailable"))?;
        let mut journal = Journal {
            fd,
            nodes: Vec::new(),
            watches: BTreeMap::new(),
            invalid: None,
            profile: qualified,
        };
        let slash = File::from(open("/", dir_flags(), Mode::empty()).map_err(|error| {
            source_directory_open_error_v1("repository capture root unavailable", error)
        })?);
        journal.nodes.push(node(None, slash)?);
        let mut parent_path = PathBuf::from("/");
        for observed in probed.iter().skip(1) {
            let name = observed.name.as_ref().unwrap();
            let parent = journal
                .nodes
                .last()
                .unwrap()
                .directory
                .try_clone()
                .map_err(|_| uncertain("repository parent capability duplication failed"))?;
            journal.arm(&proc, &parent, Some(name))?;
            hook(&parent_path, name);
            let directory = open_child(&parent, name)?;
            let child = node(Some(name.clone()), directory)?;
            if child.identity != observed.identity {
                return Err(unsafe_fs("repository child changed during path capture"));
            }
            journal.nodes.push(child);
            parent_path.push(name);
        }
        let root = journal
            .nodes
            .last()
            .unwrap()
            .directory
            .try_clone()
            .map_err(|_| uncertain("repository root capability duplication failed"))?;
        journal.arm(&proc, &root, None)?;
        if profile(&proc, &journal.nodes, &mounts).is_none()
            || proc.mounts().as_deref() != Some(mounts.as_slice())
        {
            return Err(uncertain(
                "repository filesystem profile changed during path capture",
            ));
        }
        let identity = directory_identity(&root)?;
        journal.validate(&root, identity)?;
        Ok(Some((root, identity, journal)))
    }

    #[cfg(test)]
    pub(super) fn capture_for_test(
        path: &Path,
        hook: &mut impl FnMut(&Path, &OsStr),
    ) -> Result<Option<(File, PhysicalDirectoryIdentity, Journal)>, RepositoryDurabilityErrorV1>
    {
        capture_with(path, hook)
    }

    #[cfg(test)]
    pub(super) fn lose_watch_for_test(journal: &mut Journal) {
        inotify::remove_watch(&journal.fd, *journal.watches.keys().next().unwrap()).unwrap();
    }

    #[cfg(test)]
    pub(super) fn classify_failure_for_test(journal: &mut Journal, flags: inotify::ReadFlags) {
        let result = journal.classify(*journal.watches.keys().next().unwrap(), flags, None);
        journal.remember(result).unwrap_err();
    }

    #[cfg(test)]
    pub(super) fn budget_failure_for_test(journal: &mut Journal) {
        // Exercise the actual charging branch without a global queue storm.
        let mut charged = 0;
        for _ in 0..=(JOURNAL_BUDGET / MAX_EVENT_CHARGE) {
            if let Err(error) = charge_event(&mut charged) {
                journal.remember(Err(error)).unwrap_err();
                return;
            }
        }
        panic!("journal budget did not refuse");
    }

    #[cfg(test)]
    pub(super) fn profile_for_test(journal: &Journal) -> (u64, u64, usize) {
        (
            journal.profile.mount,
            journal.profile.device,
            journal.watches.len(),
        )
    }
    #[cfg(test)]
    #[test]
    fn profile_selector_does_not_admit_remote_or_other_root_mounts() {
        let local = Profile {
            mount: 34,
            device: 66306,
        };
        let original = "34 2 259:2 / / rw,noatime - ext4 /dev/test rw\n";
        assert!(ext4_root_mount(original.as_bytes(), local).is_some());
        for other in [
            "34 2 259:2 / / rw - nfs server:/share rw\n",
            "34 2 259:2 / / rw - ext3 /dev/test rw\n",
            "34 2 259:2 /subdirectory / rw - ext4 /dev/test rw\n",
            "34 2 0:1 / / rw - ext4 /dev/test rw\n",
            "35 2 259:2 / / rw - ext4 /dev/test rw\n",
        ] {
            assert!(ext4_root_mount(other.as_bytes(), local).is_none());
        }
        // A real mixed root/procfs chain remains unqualified, before any watch.
        let proc = ProcView::open().unwrap();
        let mounts = proc.mounts().unwrap();
        let nodes = vec![
            node(
                None,
                File::from(open("/", dir_flags(), Mode::empty()).unwrap()),
            )
            .unwrap(),
            node(
                Some(OsString::from("proc")),
                File::from(open("/proc", dir_flags(), Mode::empty()).unwrap()),
            )
            .unwrap(),
        ];
        assert!(profile(&proc, &nodes, &mounts).is_none());
        println!("native mixed ext4/procfs chain unqualified; remote/other-root rows are synthetic predicate checks");
    }
}

#[cfg(unix)]
fn retain_unix_ancestor_epochs(
    root_path: &Path,
) -> Result<Vec<RetainedDirectoryEpoch>, RepositoryDurabilityErrorV1> {
    use rustix::fs::{open, Mode, OFlags};
    let mut ancestors = root_path.ancestors().skip(1).collect::<Vec<_>>();
    ancestors.reverse();
    ancestors
        .into_iter()
        .map(|path| {
            let directory = open(
                path,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW,
                Mode::empty(),
            )
            .map(File::from)
            .map_err(|error| {
                source_directory_open_error_v1(
                    "repository root ancestor no-follow open failed",
                    error,
                )
            })?;
            unix_directory_epoch(&directory)
        })
        .collect()
}

#[cfg(unix)]
fn unix_directory_epoch(
    directory: &File,
) -> Result<RetainedDirectoryEpoch, RepositoryDurabilityErrorV1> {
    use std::os::unix::fs::MetadataExt;
    let metadata = directory
        .metadata()
        .map_err(|_| uncertain("retained ancestor metadata observation failed"))?;
    if !metadata.is_dir() {
        return Err(unsafe_fs("retained repository ancestor is not a directory"));
    }
    Ok(RetainedDirectoryEpoch {
        directory: directory
            .try_clone()
            .map_err(|_| uncertain("retained ancestor handle duplication failed"))?,
        identity: PhysicalDirectoryIdentity::Unix {
            device: metadata.dev(),
            inode: metadata.ino(),
        },
        modified_seconds: metadata.mtime(),
        modified_nanoseconds: metadata.mtime_nsec(),
        changed_seconds: metadata.ctime(),
        changed_nanoseconds: metadata.ctime_nsec(),
    })
}

#[cfg(unix)]
fn regular_file_identity(file: &File) -> Result<PhysicalFileIdentity, RepositoryDurabilityErrorV1> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file
        .metadata()
        .map_err(|_| uncertain("retained regular-file identity observation failed"))?;
    if metadata.nlink() != 1 {
        return Err(unsafe_fs("retained regular file has a hard-link alias"));
    }
    Ok(PhysicalFileIdentity::Unix {
        device: metadata.dev(),
        inode: metadata.ino(),
        links: metadata.nlink(),
    })
}

#[cfg(unix)]
fn native_file_version(file: &File) -> Result<NativeFileVersion, RepositoryDurabilityErrorV1> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file
        .metadata()
        .map_err(|_| uncertain("retained regular-file version observation failed"))?;
    Ok(NativeFileVersion::Unix {
        modified_seconds: metadata.mtime(),
        modified_nanoseconds: metadata.mtime_nsec(),
        changed_seconds: metadata.ctime(),
        changed_nanoseconds: metadata.ctime_nsec(),
    })
}

#[cfg(windows)]
fn metadata_is_reparse(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    metadata.file_attributes() & 0x0000_0400 != 0
}

#[cfg(not(windows))]
fn metadata_is_reparse(_metadata: &fs::Metadata) -> bool {
    false
}

#[cfg(windows)]
#[allow(
    unsafe_code,
    reason = "physical repository binding requires the exact retained Win32 FILE_ID_INFO"
)]
fn windows_handle_info(
    file: &File,
) -> Result<(PhysicalDirectoryIdentity, u32, bool, bool), RepositoryDurabilityErrorV1> {
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::os::windows::io::AsRawHandle;
    use std::ptr;

    #[repr(C)]
    struct FileId128 {
        identifier: [u8; 16],
    }
    #[repr(C)]
    struct FileIdInfo {
        volume_serial_number: u64,
        file_id: FileId128,
    }
    #[repr(C)]
    struct FileStandardInfo {
        allocation_size: i64,
        end_of_file: i64,
        number_of_links: u32,
        delete_pending: u8,
        directory: u8,
    }
    #[repr(C)]
    struct FileAttributeTagInfo {
        file_attributes: u32,
        reparse_tag: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandleEx(
            file: *mut c_void,
            class: i32,
            information: *mut c_void,
            information_size: u32,
        ) -> i32;
    }
    const FILE_STANDARD_INFO_CLASS: i32 = 1;
    const FILE_ATTRIBUTE_TAG_INFO_CLASS: i32 = 9;
    const FILE_ID_INFO_CLASS: i32 = 18;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

    let mut id = FileIdInfo {
        volume_serial_number: 0,
        file_id: FileId128 {
            identifier: [0; 16],
        },
    };
    let mut standard = FileStandardInfo {
        allocation_size: 0,
        end_of_file: 0,
        number_of_links: 0,
        delete_pending: 0,
        directory: 0,
    };
    let mut tag = FileAttributeTagInfo {
        file_attributes: 0,
        reparse_tag: 0,
    };
    // SAFETY: `file` owns the handle for all calls and every output pointer
    // names one initialized, correctly sized `repr(C)` buffer.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FILE_ID_INFO_CLASS,
            ptr::from_mut(&mut id).cast(),
            size_of::<FileIdInfo>() as u32,
        ) != 0
            && GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FILE_STANDARD_INFO_CLASS,
                ptr::from_mut(&mut standard).cast(),
                size_of::<FileStandardInfo>() as u32,
            ) != 0
            && GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FILE_ATTRIBUTE_TAG_INFO_CLASS,
                ptr::from_mut(&mut tag).cast(),
                size_of::<FileAttributeTagInfo>() as u32,
            ) != 0
    };
    if !ok {
        return Err(with_native_source_evidence_v1(
            unsafe_fs("retained Windows information query failed"),
            NativeSourceObservationEvidenceV1::Unobservable,
        ));
    }
    if id.file_id.identifier == [0; 16] || id.file_id.identifier == [u8::MAX; 16] {
        return Err(with_native_source_evidence_v1(
            unsafe_fs("retained Windows file identity is unavailable"),
            NativeSourceObservationEvidenceV1::Unobservable,
        ));
    }
    if standard.delete_pending != 0 {
        return Err(unsafe_fs("retained Windows object is pending deletion"));
    }
    Ok((
        PhysicalDirectoryIdentity::Windows {
            volume: id.volume_serial_number,
            file_id: id.file_id.identifier,
        },
        standard.number_of_links,
        standard.directory != 0,
        tag.file_attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 || tag.reparse_tag != 0,
    ))
}

#[cfg(windows)]
fn directory_identity(
    file: &File,
) -> Result<PhysicalDirectoryIdentity, RepositoryDurabilityErrorV1> {
    let (identity, _, directory, reparse) = windows_handle_info(file)?;
    if !directory || reparse {
        return Err(unsafe_fs("retained Windows directory is unsafe"));
    }
    Ok(identity)
}

#[cfg(windows)]
fn regular_file_identity(file: &File) -> Result<PhysicalFileIdentity, RepositoryDurabilityErrorV1> {
    let (identity, links, directory, reparse) = windows_handle_info(file)?;
    if directory || reparse || links != 1 {
        return Err(unsafe_fs("retained Windows regular file is unsafe"));
    }
    let PhysicalDirectoryIdentity::Windows { volume, file_id } = identity;
    Ok(PhysicalFileIdentity::Windows {
        volume,
        file_id,
        links,
    })
}

#[cfg(windows)]
#[allow(
    unsafe_code,
    reason = "stable retained reads require the exact Win32 FILE_BASIC_INFO change-time fields"
)]
fn native_file_version(file: &File) -> Result<NativeFileVersion, RepositoryDurabilityErrorV1> {
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::os::windows::io::AsRawHandle;
    use std::ptr;

    #[repr(C)]
    struct FileBasicInfo {
        creation_time: i64,
        last_access_time: i64,
        last_write_time: i64,
        change_time: i64,
        file_attributes: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandleEx(
            file: *mut c_void,
            class: i32,
            information: *mut c_void,
            information_size: u32,
        ) -> i32;
    }
    const FILE_BASIC_INFO_CLASS: i32 = 0;
    let mut basic = FileBasicInfo {
        creation_time: 0,
        last_access_time: 0,
        last_write_time: 0,
        change_time: 0,
        file_attributes: 0,
    };
    // SAFETY: `file` retains the handle and `basic` is one initialized,
    // correctly sized `repr(C)` output buffer for `FileBasicInfo`.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FILE_BASIC_INFO_CLASS,
            ptr::from_mut(&mut basic).cast(),
            size_of::<FileBasicInfo>() as u32,
        )
    } == 0
    {
        return Err(uncertain(
            "retained Windows regular-file version observation failed",
        ));
    }
    Ok(NativeFileVersion::Windows {
        creation_time: basic.creation_time,
        last_write_time: basic.last_write_time,
        change_time: basic.change_time,
    })
}

#[cfg(windows)]
fn open_windows_directory(path: &Path) -> Result<File, RepositoryDurabilityErrorV1> {
    let file = open_windows_directory_guard(path)?;
    directory_identity(&file)?;
    Ok(file)
}

#[cfg(windows)]
fn open_windows_directory_guard(path: &Path) -> Result<File, RepositoryDurabilityErrorV1> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|error| {
            source_metadata_error_v1("Windows directory could not be pinned", &error)
        })?;
    let metadata = file.metadata().map_err(|error| {
        source_metadata_error_v1("Windows pinned directory metadata failed", &error)
    })?;
    if !metadata.is_dir() || metadata_is_reparse(&metadata) {
        return Err(unsafe_fs("Windows pinned directory is unsafe"));
    }
    Ok(file)
}

#[cfg(windows)]
fn open_windows_deletable_directory(path: &Path) -> Result<File, RepositoryDurabilityErrorV1> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_SHARE_DELETE: u32 = 0x0000_0004;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|_| unsafe_fs("Windows directory could not be retained for deletion"))?;
    directory_identity(&file)?;
    Ok(file)
}

#[cfg(windows)]
fn pin_windows_directory_chain(path: &Path) -> Result<Vec<File>, RepositoryDurabilityErrorV1> {
    let mut paths = path.ancestors().collect::<Vec<_>>();
    paths.reverse();
    let mut guards = Vec::with_capacity(paths.len());
    let final_index = paths.len().saturating_sub(1);
    for (index, ancestor) in paths.into_iter().enumerate() {
        guards.push(if index == final_index {
            open_windows_directory(ancestor)?
        } else {
            open_windows_directory_guard(ancestor)?
        });
    }
    Ok(guards)
}

#[cfg(windows)]
fn require_root_unchanged(
    root: &RetainedRepositoryRootV1,
) -> Result<(), RepositoryDurabilityErrorV1> {
    let current_path = open_windows_directory(&root.root_path)?;
    if directory_identity(&root.root)? != root.identity
        || directory_identity(&current_path)? != root.identity
    {
        return Err(unsafe_fs("retained repository root identity changed"));
    }
    Ok(())
}

fn refusal(
    kind: RepositoryDurabilityErrorKindV1,
    detail: &'static str,
) -> RepositoryDurabilityErrorV1 {
    RepositoryDurabilityErrorV1 {
        kind,
        detail,
        native_source_evidence: None,
    }
}

// Record only evidence obtained at the same native operation. In particular,
// permission or sharing failure is not evidence that the object is safe.
fn with_native_source_evidence_v1(
    mut error: RepositoryDurabilityErrorV1,
    evidence: NativeSourceObservationEvidenceV1,
) -> RepositoryDurabilityErrorV1 {
    error.native_source_evidence = Some(evidence);
    error
}

fn source_metadata_error_v1(
    detail: &'static str,
    error: &std::io::Error,
) -> RepositoryDurabilityErrorV1 {
    let evidence = if error.kind() == std::io::ErrorKind::NotFound {
        NativeSourceObservationEvidenceV1::Missing
    } else {
        NativeSourceObservationEvidenceV1::Unobservable
    };
    with_native_source_evidence_v1(unsafe_fs(detail), evidence)
}

#[cfg(unix)]
fn source_directory_open_error_v1(
    detail: &'static str,
    error: rustix::io::Errno,
) -> RepositoryDurabilityErrorV1 {
    let evidence = if error == rustix::io::Errno::NOENT {
        NativeSourceObservationEvidenceV1::Missing
    } else if error == rustix::io::Errno::LOOP || error == rustix::io::Errno::NOTDIR {
        NativeSourceObservationEvidenceV1::DetectedUnsafe
    } else {
        NativeSourceObservationEvidenceV1::Unobservable
    };
    with_native_source_evidence_v1(unsafe_fs(detail), evidence)
}

#[cfg(unix)]
fn source_file_open_error_v1(
    detail: &'static str,
    error: rustix::io::Errno,
) -> RepositoryDurabilityErrorV1 {
    let evidence = if error == rustix::io::Errno::NOENT {
        NativeSourceObservationEvidenceV1::Missing
    } else if error == rustix::io::Errno::LOOP || error == rustix::io::Errno::NOTDIR {
        NativeSourceObservationEvidenceV1::DetectedUnsafe
    } else {
        NativeSourceObservationEvidenceV1::Unobservable
    };
    with_native_source_evidence_v1(unsafe_fs(detail), evidence)
}

fn invalid_path(detail: &'static str) -> RepositoryDurabilityErrorV1 {
    refusal(RepositoryDurabilityErrorKindV1::InvalidRelativePath, detail)
}

fn unsafe_fs(detail: &'static str) -> RepositoryDurabilityErrorV1 {
    refusal(RepositoryDurabilityErrorKindV1::UnsafeFilesystem, detail)
}

fn bound(detail: &'static str) -> RepositoryDurabilityErrorV1 {
    refusal(RepositoryDurabilityErrorKindV1::BoundExceeded, detail)
}

fn already_exists(detail: &'static str) -> RepositoryDurabilityErrorV1 {
    refusal(RepositoryDurabilityErrorKindV1::AlreadyExists, detail)
}

fn not_found(detail: &'static str) -> RepositoryDurabilityErrorV1 {
    refusal(RepositoryDurabilityErrorKindV1::NotFound, detail)
}

fn mismatch(detail: &'static str) -> RepositoryDurabilityErrorV1 {
    refusal(
        RepositoryDurabilityErrorKindV1::CurrentValueMismatch,
        detail,
    )
}

fn lock_unavailable(detail: &'static str) -> RepositoryDurabilityErrorV1 {
    refusal(RepositoryDurabilityErrorKindV1::LockUnavailable, detail)
}

fn uncertain(detail: &'static str) -> RepositoryDurabilityErrorV1 {
    refusal(RepositoryDurabilityErrorKindV1::DurabilityUncertain, detail)
}

#[cfg(unix)]
mod platform {
    use super::*;
    use rustix::fd::OwnedFd;
    use rustix::fs::{
        mkdirat, openat, renameat_with, statat, unlinkat, AtFlags, Dir, FileType, Mode, OFlags,
        RenameFlags,
    };

    #[cfg(test)]
    struct ObservedDir(Option<Dir>);
    #[cfg(test)]
    impl std::ops::Deref for ObservedDir {
        type Target = Dir;
        fn deref(&self) -> &Dir {
            self.0.as_ref().unwrap()
        }
    }
    #[cfg(test)]
    impl std::ops::DerefMut for ObservedDir {
        fn deref_mut(&mut self) -> &mut Dir {
            self.0.as_mut().unwrap()
        }
    }
    #[cfg(test)]
    impl Drop for ObservedDir {
        fn drop(&mut self) {
            drop(self.0.take());
            work_object_observe("iterator-drop", "unix");
        }
    }

    const DIRECTORY_FLAGS: OFlags = OFlags::RDONLY
        .union(OFlags::CLOEXEC)
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW);

    fn duplicate_root(
        root: &RetainedRepositoryRootV1,
    ) -> Result<OwnedFd, RepositoryDurabilityErrorV1> {
        rustix::io::dup(&root.root).map_err(|_| {
            with_native_source_evidence_v1(
                unsafe_fs("retained repository root duplication failed"),
                NativeSourceObservationEvidenceV1::Unobservable,
            )
        })
    }

    fn open_directory(
        root: &RetainedRepositoryRootV1,
        relative: &Path,
    ) -> Result<OwnedFd, RepositoryDurabilityErrorV1> {
        let mut current = duplicate_root(root)?;
        for component in relative.components() {
            let Component::Normal(component) = component else {
                return Err(invalid_path("repository directory path is not normalized"));
            };
            current = openat(
                &current,
                Path::new(component),
                DIRECTORY_FLAGS,
                Mode::empty(),
            )
            .map_err(|error| {
                source_directory_open_error_v1(
                    "repository directory component failed no-follow admission",
                    error,
                )
            })?;
        }
        Ok(current)
    }

    pub(super) fn open_retained_directory(
        root: &RetainedRepositoryRootV1,
        relative: &ValidatedRelativePath,
    ) -> Result<File, RepositoryDurabilityErrorV1> {
        Ok(File::from(open_directory(root, relative.as_path())?))
    }

    fn open_parent<'a>(
        root: &RetainedRepositoryRootV1,
        relative: &'a ValidatedRelativePath,
    ) -> Result<(OwnedFd, &'a Path), RepositoryDurabilityErrorV1> {
        let (parent, name) = relative.parent_and_name()?;
        Ok((open_directory(root, parent)?, name))
    }

    pub(super) fn open_regular_optional(
        root: &RetainedRepositoryRootV1,
        relative: &ValidatedRelativePath,
        writable: bool,
    ) -> Result<Option<File>, RepositoryDurabilityErrorV1> {
        let (parent, name) = open_parent(root, relative)?;
        let access = if writable {
            OFlags::RDWR
        } else {
            OFlags::RDONLY
        };
        match openat(
            &parent,
            name,
            access | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        ) {
            Ok(file) => {
                let file = File::from(file);
                regular_file_snapshot(&file)?;
                Ok(Some(file))
            }
            Err(rustix::io::Errno::NOENT) => Ok(None),
            Err(_) => Err(unsafe_fs(
                "repository regular file failed no-follow admission",
            )),
        }
    }

    // Source-only opener. The descriptor is nonblocking before its type is
    // inspected, so a FIFO cannot wait for a writer during acquisition.
    pub(super) fn open_native_source_optional_v1(
        root: &RetainedRepositoryRootV1,
        relative: &ValidatedRelativePath,
    ) -> Result<Option<File>, RepositoryDurabilityErrorV1> {
        let (parent, name) = open_parent(root, relative)?;
        match openat(
            &parent,
            name,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        ) {
            Ok(file) => {
                let file = File::from(file);
                regular_file_snapshot(&file)?;
                Ok(Some(file))
            }
            Err(rustix::io::Errno::NOENT) => Ok(None),
            Err(error) => Err(source_file_open_error_v1(
                "native source no-follow open failed",
                error,
            )),
        }
    }

    pub(super) fn list_directory(
        root: &RetainedRepositoryRootV1,
        relative: &ValidatedRelativePath,
        entry_limit: usize,
    ) -> Result<Vec<RepositoryDirectoryEntryV1>, RepositoryDurabilityErrorV1> {
        let directory = open_directory(root, relative.as_path())?;
        let mut stream = Dir::read_from(&directory)
            .map_err(|_| uncertain("retained directory stream could not be opened"))?;
        let mut entries = Vec::new();
        while let Some(entry) = stream.read() {
            let entry = entry.map_err(|_| uncertain("retained directory listing failed"))?;
            let name = entry.file_name().to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            if entries.len() == entry_limit {
                return Err(bound("retained directory listing exceeded its entry limit"));
            }
            let name = std::str::from_utf8(name)
                .map_err(|_| unsafe_fs("repository directory contains a non-UTF-8 child"))?;
            ValidatedRelativePath::parse(name, false)?;
            let stat = statat(&directory, Path::new(name), AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|_| uncertain("directory child metadata observation failed"))?;
            let kind = match FileType::from_raw_mode(stat.st_mode) {
                FileType::RegularFile if stat.st_nlink == 1 => {
                    RepositoryDirectoryEntryKindV1::RegularFile
                }
                FileType::RegularFile => {
                    return Err(unsafe_fs(
                        "repository directory contains a hard-linked regular file",
                    ))
                }
                FileType::Directory => RepositoryDirectoryEntryKindV1::Directory,
                _ => {
                    return Err(unsafe_fs(
                        "repository directory contains a link or special file",
                    ))
                }
            };
            entries.push(RepositoryDirectoryEntryV1 {
                name: name.to_owned(),
                kind,
            });
        }
        entries.sort();
        Ok(entries)
    }

    pub(super) fn list_selected_child(
        root: &RetainedRepositoryRootV1,
        relative: &ValidatedRelativePath,
        selected: &str,
    ) -> Result<Option<RepositoryDirectoryEntryKindV1>, RepositoryDurabilityErrorV1> {
        #[cfg(test)]
        work_object_observe("list", relative.as_str());
        let directory = open_directory(root, relative.as_path())?;
        #[cfg_attr(
            test,
            expect(
                unused_mut,
                reason = "the test wrapper owns the stream; non-test traversal reads it directly"
            )
        )]
        let mut stream = Dir::read_from(&directory)
            .map_err(|_| uncertain("retained directory stream could not be opened"))?;
        #[cfg(test)]
        let mut stream = ObservedDir(Some(stream));
        let mut count = 0;
        let mut result = None;
        while let Some(entry) = stream.read() {
            #[cfg(test)]
            let entry = if work_object_inject_error(count) {
                Err(rustix::io::Errno::IO)
            } else {
                entry
            };
            let entry = entry.map_err(|_| uncertain("retained directory listing failed"))?;
            let name = entry.file_name().to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            if count == MAX_DIRECTORY_ENTRIES {
                return Err(bound("retained directory listing exceeded its entry limit"));
            }
            count += 1;
            #[cfg(test)]
            let name = match work_object_inject_name(count) {
                Some(true) => &b"\xff"[..],
                Some(false) => &b"bad\\name"[..],
                None => name,
            };
            let name = std::str::from_utf8(name)
                .map_err(|_| unsafe_fs("repository directory contains a non-UTF-8 child"))?;
            ValidatedRelativePath::parse(name, false)?;
            #[cfg(test)]
            let name = if work_object_is_carrier(name) {
                selected
            } else {
                name
            };
            if name != selected {
                continue;
            }
            #[cfg(test)]
            work_object_observe("metadata", name);
            let stat = statat(&directory, Path::new(name), AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|_| uncertain("directory child metadata observation failed"))?;
            let kind = match FileType::from_raw_mode(stat.st_mode) {
                FileType::RegularFile if stat.st_nlink == 1 => {
                    RepositoryDirectoryEntryKindV1::RegularFile
                }
                FileType::RegularFile => {
                    return Err(unsafe_fs(
                        "repository directory contains a hard-linked regular file",
                    ))
                }
                FileType::Directory => RepositoryDirectoryEntryKindV1::Directory,
                _ => {
                    return Err(unsafe_fs(
                        "repository directory contains a link or special file",
                    ))
                }
            };
            #[cfg(test)]
            work_object_observe("classified", name);
            result = Some(result.map_or(kind, |old: RepositoryDirectoryEntryKindV1| old.min(kind)));
        }
        Ok(result)
    }

    pub(super) fn create_directories(
        root: &RetainedRepositoryRootV1,
        relative: &ValidatedRelativePath,
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        let mut current = duplicate_root(root)?;
        for component in relative.as_path().components() {
            let Component::Normal(component) = component else {
                return Err(invalid_path("repository directory path is not normalized"));
            };
            let created = match mkdirat(
                &current,
                Path::new(component),
                Mode::RUSR | Mode::WUSR | Mode::XUSR,
            ) {
                Ok(()) => true,
                Err(rustix::io::Errno::EXIST) => false,
                Err(_) => return Err(uncertain("descriptor-relative directory creation failed")),
            };
            let next = openat(
                &current,
                Path::new(component),
                DIRECTORY_FLAGS,
                Mode::empty(),
            )
            .map_err(|_| unsafe_fs("created directory failed no-follow admission"))?;
            if created {
                rustix::fs::fsync(&current)
                    .map_err(|_| uncertain("created directory parent flush failed"))?;
                rustix::fs::fsync(&next)
                    .map_err(|_| uncertain("created directory flush failed"))?;
            }
            current = next;
        }
        Ok(())
    }

    pub(super) fn create_directory_new(
        root: &RetainedRepositoryRootV1,
        relative: &ValidatedRelativePath,
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        let (parent, name) = open_parent(root, relative)?;
        match mkdirat(&parent, name, Mode::RUSR | Mode::WUSR | Mode::XUSR) {
            Ok(()) => {}
            Err(rustix::io::Errno::EXIST) => {
                return Err(already_exists("repository directory already exists"))
            }
            Err(_) => return Err(uncertain("descriptor-relative directory creation failed")),
        }
        let child = openat(&parent, name, DIRECTORY_FLAGS, Mode::empty())
            .map_err(|_| unsafe_fs("new repository directory failed no-follow admission"))?;
        rustix::fs::fsync(&child)
            .map_err(|_| uncertain("new repository directory flush failed"))?;
        rustix::fs::fsync(&parent)
            .map_err(|_| uncertain("new repository directory parent flush failed"))
    }

    pub(super) fn write_new_lock(
        root: &RetainedRepositoryRootV1,
        relative: &ValidatedRelativePath,
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        write_new(root, relative, &[])
    }

    pub(super) fn sync_lock_parent(
        root: &RetainedRepositoryRootV1,
        relative: &ValidatedRelativePath,
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        let (parent, _) = open_parent(root, relative)?;
        rustix::fs::fsync(&parent)
            .map_err(|_| uncertain("retained repository lock parent flush failed"))
    }

    pub(super) fn write_new(
        root: &RetainedRepositoryRootV1,
        relative: &ValidatedRelativePath,
        bytes: &[u8],
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        let (parent, name) = open_parent(root, relative)?;
        let file = match openat(
            &parent,
            name,
            OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::CREATE | OFlags::EXCL,
            Mode::RUSR | Mode::WUSR,
        ) {
            Ok(file) => file,
            Err(rustix::io::Errno::EXIST) => {
                return Err(already_exists("repository file already exists"))
            }
            Err(_) => return Err(uncertain("descriptor-relative durable create-new failed")),
        };
        let mut file = File::from(file);
        file.write_all(bytes)
            .map_err(|_| uncertain("durable repository write failed"))?;
        file.sync_all()
            .map_err(|_| uncertain("durable repository file flush failed"))?;
        rustix::fs::fsync(&parent).map_err(|_| uncertain("durable repository parent flush failed"))
    }

    pub(super) fn rename_noreplace(
        root: &RetainedRepositoryRootV1,
        source: &ValidatedRelativePath,
        target: &ValidatedRelativePath,
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        rename_noreplace_expected(root, source, target, None)
    }

    pub(super) fn rename_noreplace_expected(
        root: &RetainedRepositoryRootV1,
        source: &ValidatedRelativePath,
        target: &ValidatedRelativePath,
        expected_source: Option<RegularFileSnapshot>,
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        let retained = open_regular_optional(root, source, false)?
            .ok_or_else(|| not_found("rename source is absent"))?;
        let expected = regular_file_snapshot(&retained)?;
        if expected_source.is_some_and(|identity| identity != expected) {
            return Err(unsafe_fs(
                "rename source changed after exact retained admission",
            ));
        }
        let (source_parent, source_name) = open_parent(root, source)?;
        let (target_parent, target_name) = open_parent(root, target)?;
        match renameat_with(
            &source_parent,
            source_name,
            &target_parent,
            target_name,
            RenameFlags::NOREPLACE,
        ) {
            Ok(()) => {}
            Err(rustix::io::Errno::EXIST) => {
                return Err(already_exists("rename target already exists"))
            }
            Err(rustix::io::Errno::NOENT) => {
                return Err(not_found("rename source or parent disappeared"))
            }
            Err(_) => return Err(uncertain("descriptor-relative no-replace rename failed")),
        }
        rustix::fs::fsync(&source_parent)
            .map_err(|_| uncertain("rename source parent flush failed"))?;
        rustix::fs::fsync(&target_parent)
            .map_err(|_| uncertain("rename target parent flush failed"))?;
        let installed = open_regular_optional(root, target, false)?
            .ok_or_else(|| uncertain("renamed target is absent after publication"))?;
        let installed = regular_file_snapshot(&installed)?;
        if installed.identity != expected.identity || installed.length != expected.length {
            return Err(unsafe_fs(
                "renamed target is not the retained source identity",
            ));
        }
        Ok(())
    }

    pub(super) fn rename_directory_noreplace(
        root: &RetainedRepositoryRootV1,
        source: &ValidatedRelativePath,
        target: &ValidatedRelativePath,
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        let retained = File::from(open_directory(root, source.as_path())?);
        let expected = directory_identity(&retained)?;
        let (source_parent, source_name) = open_parent(root, source)?;
        let (target_parent, target_name) = open_parent(root, target)?;
        match renameat_with(
            &source_parent,
            source_name,
            &target_parent,
            target_name,
            RenameFlags::NOREPLACE,
        ) {
            Ok(()) => {}
            Err(rustix::io::Errno::EXIST) => {
                return Err(already_exists("directory rename target already exists"))
            }
            Err(rustix::io::Errno::NOENT) => {
                return Err(not_found("directory rename source or parent disappeared"))
            }
            Err(_) => return Err(uncertain("descriptor-relative directory rename failed")),
        }
        rustix::fs::fsync(&source_parent)
            .map_err(|_| uncertain("directory rename source parent flush failed"))?;
        rustix::fs::fsync(&target_parent)
            .map_err(|_| uncertain("directory rename target parent flush failed"))?;
        let installed = File::from(open_directory(root, target.as_path())?);
        if directory_identity(&installed)? != expected {
            return Err(unsafe_fs(
                "renamed directory is not the retained source identity",
            ));
        }
        Ok(())
    }

    pub(super) fn remove_regular(
        root: &RetainedRepositoryRootV1,
        relative: &ValidatedRelativePath,
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        let retained = open_regular_optional(root, relative, false)?
            .ok_or_else(|| not_found("repository file is absent"))?;
        let expected = regular_file_snapshot(&retained)?;
        let (parent, name) = open_parent(root, relative)?;
        let current = openat(
            &parent,
            name,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map(File::from)
        .map_err(|_| unsafe_fs("repository file changed before removal"))?;
        if regular_file_snapshot(&current)? != expected {
            return Err(unsafe_fs("repository file identity changed before removal"));
        }
        unlinkat(&parent, name, AtFlags::empty())
            .map_err(|_| uncertain("descriptor-relative regular-file removal failed"))?;
        rustix::fs::fsync(&parent).map_err(|_| uncertain("removed file parent flush failed"))
    }

    pub(super) fn remove_empty_directory(
        root: &RetainedRepositoryRootV1,
        relative: &ValidatedRelativePath,
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        let (parent, name) = open_parent(root, relative)?;
        let retained = openat(&parent, name, DIRECTORY_FLAGS, Mode::empty())
            .map_err(|_| not_found("repository directory is absent or unsafe"))?;
        unlinkat(&parent, name, AtFlags::REMOVEDIR)
            .map_err(|_| uncertain("descriptor-relative empty-directory removal failed"))?;
        rustix::fs::fsync(&parent)
            .map_err(|_| uncertain("removed directory parent flush failed"))?;
        drop(retained);
        Ok(())
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;

    #[cfg(test)]
    struct ObservedReadDir(Option<fs::ReadDir>);
    #[cfg(test)]
    impl Iterator for ObservedReadDir {
        type Item = std::io::Result<fs::DirEntry>;
        fn next(&mut self) -> Option<Self::Item> {
            self.0.as_mut().unwrap().next()
        }
    }
    #[cfg(test)]
    impl Drop for ObservedReadDir {
        fn drop(&mut self) {
            drop(self.0.take());
            work_object_observe("iterator-drop", "windows");
        }
    }

    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_SHARE_DELETE: u32 = 0x0000_0004;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_FLAG_WRITE_THROUGH: u32 = 0x8000_0000;

    pub(super) fn sync_lock_parent(
        root: &RetainedRepositoryRootV1,
        relative: &ValidatedRelativePath,
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        let _guards = root.pin_windows_parent(relative)?;
        sync_windows_directory(
            root.absolute(relative)
                .parent()
                .ok_or_else(|| invalid_path("repository lock has no parent"))?,
        )
    }

    pub(super) fn write_new_lock(
        root: &RetainedRepositoryRootV1,
        relative: &ValidatedRelativePath,
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        let _guards = root.pin_windows_parent(relative)?;
        let path = root.absolute(relative);
        // Empty lock bootstrap permits competing writable handles while its
        // creator flushes. The native lock serializes subsequent callers.
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_WRITE_THROUGH)
            .open(&path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(already_exists("repository lock already exists"))
            }
            Err(_) => return Err(uncertain("Windows durable lock create-new failed")),
        };
        file.sync_all()
            .map_err(|_| uncertain("Windows durable repository lock flush failed"))?;
        regular_file_snapshot(&file)?;
        sync_windows_directory(
            path.parent()
                .ok_or_else(|| invalid_path("repository lock has no parent"))?,
        )
    }

    pub(super) fn open_retained_directory(
        root: &RetainedRepositoryRootV1,
        relative: &ValidatedRelativePath,
    ) -> Result<File, RepositoryDurabilityErrorV1> {
        let _parents = root.pin_windows_parent(relative)?;
        open_windows_directory(&root.absolute(relative))
    }

    pub(super) fn open_regular_optional(
        root: &RetainedRepositoryRootV1,
        relative: &ValidatedRelativePath,
        writable: bool,
    ) -> Result<Option<File>, RepositoryDurabilityErrorV1> {
        let _guards = root.pin_windows_parent(relative)?;
        let mut options = OpenOptions::new();
        options
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE);
        if writable {
            options.write(true);
        }
        let file = match options
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(root.absolute(relative))
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(unsafe_fs("Windows regular file retained open failed")),
        };
        regular_file_snapshot(&file)?;
        Ok(Some(file))
    }

    // Keep the established Windows no-follow and sharing policy. The source
    // observer records the original open failure before it is discarded.
    pub(super) fn open_native_source_optional_v1(
        root: &RetainedRepositoryRootV1,
        relative: &ValidatedRelativePath,
    ) -> Result<Option<File>, RepositoryDurabilityErrorV1> {
        let _guards = root.pin_windows_parent(relative)?;
        let file = match OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(root.absolute(relative))
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(source_metadata_error_v1(
                    "Windows native source open failed",
                    &error,
                ))
            }
        };
        regular_file_snapshot(&file)?;
        Ok(Some(file))
    }

    pub(super) fn list_directory(
        root: &RetainedRepositoryRootV1,
        relative: &ValidatedRelativePath,
        entry_limit: usize,
    ) -> Result<Vec<RepositoryDirectoryEntryV1>, RepositoryDurabilityErrorV1> {
        let _parents = root.pin_windows_parent(relative)?;
        let path = root.absolute(relative);
        let directory = open_windows_directory_guard(&path)?;
        let expected = directory_identity(&directory)?;
        let mut entries = Vec::new();
        let listing = fs::read_dir(&path)
            .map_err(|_| uncertain("Windows retained directory listing failed"))?;
        for entry in listing {
            if entries.len() == entry_limit {
                return Err(bound("retained directory listing exceeded its entry limit"));
            }
            let entry =
                entry.map_err(|_| uncertain("Windows directory entry observation failed"))?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| unsafe_fs("repository directory contains a non-UTF-8 child"))?;
            ValidatedRelativePath::parse(&name, false)?;
            let metadata = fs::symlink_metadata(entry.path())
                .map_err(|_| uncertain("Windows directory child metadata observation failed"))?;
            if metadata.file_type().is_symlink() || metadata_is_reparse(&metadata) {
                return Err(unsafe_fs(
                    "repository directory contains a link or reparse point",
                ));
            }
            let kind = if metadata.is_file() {
                // Query the exact no-follow child handle under the retained
                // directory guards. The same native identity check used by
                // retained reads rejects aliases, reparses and non-files.
                let child = OpenOptions::new()
                    .read(true)
                    .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                    .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                    .open(entry.path())
                    .map_err(|_| unsafe_fs("Windows directory child retained open failed"))?;
                regular_file_identity(&child)?;
                RepositoryDirectoryEntryKindV1::RegularFile
            } else if metadata.is_dir() {
                RepositoryDirectoryEntryKindV1::Directory
            } else {
                return Err(unsafe_fs("repository directory contains a special file"));
            };
            entries.push(RepositoryDirectoryEntryV1 { name, kind });
        }
        if directory_identity(&directory)? != expected {
            return Err(unsafe_fs(
                "Windows directory changed identity during listing",
            ));
        }
        entries.sort();
        Ok(entries)
    }

    pub(super) fn list_selected_child(
        root: &RetainedRepositoryRootV1,
        relative: &ValidatedRelativePath,
        selected: &str,
    ) -> Result<Option<RepositoryDirectoryEntryKindV1>, RepositoryDurabilityErrorV1> {
        #[cfg(test)]
        work_object_observe("list", relative.as_str());
        let _parents = root.pin_windows_parent(relative)?;
        #[cfg(test)]
        work_object_observe("guard", relative.as_str());
        let path = root.absolute(relative);
        let directory = open_windows_directory_guard(&path)?;
        let expected = directory_identity(&directory)?;
        let mut count = 0;
        let mut result = None;
        {
            let listing = fs::read_dir(&path)
                .map_err(|_| uncertain("Windows retained directory listing failed"))?;
            #[cfg(test)]
            let listing = ObservedReadDir(Some(listing));
            for entry in listing {
                #[cfg(test)]
                let entry = if work_object_inject_error(count) {
                    Err(std::io::Error::other("injected listing error"))
                } else {
                    entry
                };
                if count == MAX_DIRECTORY_ENTRIES {
                    return Err(bound("retained directory listing exceeded its entry limit"));
                }
                let entry =
                    entry.map_err(|_| uncertain("Windows directory entry observation failed"))?;
                count += 1;
                #[cfg(not(test))]
                let name = entry
                    .file_name()
                    .into_string()
                    .map_err(|_| unsafe_fs("repository directory contains a non-UTF-8 child"))?;
                #[cfg(test)]
                let name = entry.file_name();
                #[cfg(test)]
                let name = match work_object_inject_name(count) {
                    Some(true) => {
                        use std::os::windows::ffi::OsStringExt;
                        std::ffi::OsString::from_wide(&[0xd800])
                    }
                    Some(false) => std::ffi::OsString::from("bad\\name"),
                    None => name,
                };
                #[cfg(test)]
                let name = name
                    .into_string()
                    .map_err(|_| unsafe_fs("repository directory contains a non-UTF-8 child"))?;
                ValidatedRelativePath::parse(&name, false)?;
                #[cfg(test)]
                let carrier = work_object_is_carrier(&name);
                #[cfg(test)]
                let name = if carrier { selected.to_owned() } else { name };
                if name != selected {
                    continue;
                }
                #[cfg(test)]
                work_object_observe("metadata", &name);
                #[cfg(test)]
                let child_path = if carrier {
                    path.join(selected)
                } else {
                    entry.path()
                };
                #[cfg(test)]
                let metadata = fs::symlink_metadata(&child_path).map_err(|_| {
                    uncertain("Windows directory child metadata observation failed")
                })?;
                #[cfg(not(test))]
                let metadata = fs::symlink_metadata(entry.path()).map_err(|_| {
                    uncertain("Windows directory child metadata observation failed")
                })?;
                if metadata.file_type().is_symlink() || metadata_is_reparse(&metadata) {
                    return Err(unsafe_fs(
                        "repository directory contains a link or reparse point",
                    ));
                }
                let kind = if metadata.is_file() {
                    #[cfg(test)]
                    let child = OpenOptions::new()
                        .read(true)
                        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                        .open(&child_path)
                        .map_err(|_| unsafe_fs("Windows directory child retained open failed"))?;
                    #[cfg(not(test))]
                    let child = OpenOptions::new()
                        .read(true)
                        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                        .open(entry.path())
                        .map_err(|_| unsafe_fs("Windows directory child retained open failed"))?;
                    regular_file_identity(&child)?;
                    RepositoryDirectoryEntryKindV1::RegularFile
                } else if metadata.is_dir() {
                    RepositoryDirectoryEntryKindV1::Directory
                } else {
                    return Err(unsafe_fs("repository directory contains a special file"));
                };
                #[cfg(test)]
                work_object_observe("classified", &name);
                result =
                    Some(result.map_or(kind, |old: RepositoryDirectoryEntryKindV1| old.min(kind)));
            }
        }
        #[cfg(test)]
        work_object_observe("postcheck", relative.as_str());
        if directory_identity(&directory)? != expected {
            return Err(unsafe_fs(
                "Windows directory changed identity during listing",
            ));
        }
        Ok(result)
    }

    pub(super) fn create_directories(
        root: &RetainedRepositoryRootV1,
        relative: &ValidatedRelativePath,
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        let mut current = root.root_path.clone();
        let mut guards = Vec::new();
        for component in relative.as_path().components() {
            let Component::Normal(component) = component else {
                return Err(invalid_path("repository directory path is not normalized"));
            };
            let parent = current.clone();
            current.push(component);
            let created = match fs::create_dir(&current) {
                Ok(()) => true,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
                Err(_) => return Err(uncertain("Windows repository directory creation failed")),
            };
            guards.push(open_windows_directory(&current)?);
            if created {
                sync_windows_directory(&current)?;
                sync_windows_directory(&parent)?;
            }
        }
        require_root_unchanged(root)
    }

    pub(super) fn create_directory_new(
        root: &RetainedRepositoryRootV1,
        relative: &ValidatedRelativePath,
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        let _guards = root.pin_windows_parent(relative)?;
        let path = root.absolute(relative);
        match fs::create_dir(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(already_exists("repository directory already exists"))
            }
            Err(_) => return Err(uncertain("Windows repository directory creation failed")),
        }
        open_windows_directory(&path)?;
        sync_windows_directory(&path)?;
        sync_windows_directory(
            path.parent()
                .ok_or_else(|| invalid_path("repository directory has no parent"))?,
        )
    }

    pub(super) fn write_new(
        root: &RetainedRepositoryRootV1,
        relative: &ValidatedRelativePath,
        bytes: &[u8],
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        let _guards = root.pin_windows_parent(relative)?;
        let path = root.absolute(relative);
        let mut file = match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_WRITE_THROUGH)
            .open(&path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(already_exists("repository file already exists"))
            }
            Err(_) => return Err(uncertain("Windows durable create-new failed")),
        };
        file.write_all(bytes)
            .map_err(|_| uncertain("Windows durable repository write failed"))?;
        file.sync_all()
            .map_err(|_| uncertain("Windows durable repository file flush failed"))?;
        regular_file_snapshot(&file)?;
        sync_windows_directory(
            path.parent()
                .ok_or_else(|| invalid_path("repository file has no parent"))?,
        )
    }

    pub(super) fn rename_noreplace(
        root: &RetainedRepositoryRootV1,
        source: &ValidatedRelativePath,
        target: &ValidatedRelativePath,
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        rename_noreplace_expected(root, source, target, None)
    }

    pub(super) fn rename_noreplace_expected(
        root: &RetainedRepositoryRootV1,
        source: &ValidatedRelativePath,
        target: &ValidatedRelativePath,
        expected_source: Option<RegularFileSnapshot>,
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        let source_guards = root.pin_windows_parent(source)?;
        let target_guards = root.pin_windows_parent(target)?;
        let retained = open_regular_optional(root, source, false)?
            .ok_or_else(|| not_found("rename source is absent"))?;
        let expected = regular_file_snapshot(&retained)?;
        if expected_source.is_some_and(|identity| identity != expected) {
            return Err(unsafe_fs(
                "rename source changed after exact retained admission",
            ));
        }
        let source_path = root.absolute(source);
        let target_path = root.absolute(target);
        if fs::symlink_metadata(&target_path).is_ok() {
            return Err(already_exists("rename target already exists"));
        }
        fs::rename(&source_path, &target_path)
            .map_err(|_| uncertain("Windows pinned no-replace rename failed"))?;
        let installed = open_regular_optional(root, target, false)?
            .ok_or_else(|| uncertain("renamed target is absent after publication"))?;
        let installed = regular_file_snapshot(&installed)?;
        if installed.identity != expected.identity || installed.length != expected.length {
            return Err(unsafe_fs(
                "renamed target is not the retained source identity",
            ));
        }
        sync_windows_directory(
            source_path
                .parent()
                .ok_or_else(|| invalid_path("rename source has no parent"))?,
        )?;
        sync_windows_directory(
            target_path
                .parent()
                .ok_or_else(|| invalid_path("rename target has no parent"))?,
        )?;
        drop((source_guards, target_guards));
        Ok(())
    }

    pub(super) fn rename_directory_noreplace(
        root: &RetainedRepositoryRootV1,
        source: &ValidatedRelativePath,
        target: &ValidatedRelativePath,
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        let source_guards = root.pin_windows_parent(source)?;
        let target_guards = root.pin_windows_parent(target)?;
        let source_path = root.absolute(source);
        let target_path = root.absolute(target);
        let retained = open_windows_deletable_directory(&source_path)?;
        let expected = directory_identity(&retained)?;
        if fs::symlink_metadata(&target_path).is_ok() {
            return Err(already_exists("directory rename target already exists"));
        }
        fs::rename(&source_path, &target_path)
            .map_err(|_| uncertain("Windows pinned directory no-replace rename failed"))?;
        let installed = open_windows_directory(&target_path)?;
        if directory_identity(&installed)? != expected {
            return Err(unsafe_fs(
                "renamed directory is not the retained source identity",
            ));
        }
        sync_windows_directory(
            source_path
                .parent()
                .ok_or_else(|| invalid_path("directory rename source has no parent"))?,
        )?;
        sync_windows_directory(
            target_path
                .parent()
                .ok_or_else(|| invalid_path("directory rename target has no parent"))?,
        )?;
        drop((source_guards, target_guards, retained));
        Ok(())
    }

    pub(super) fn remove_regular(
        root: &RetainedRepositoryRootV1,
        relative: &ValidatedRelativePath,
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        let _guards = root.pin_windows_parent(relative)?;
        let retained = open_regular_optional(root, relative, false)?
            .ok_or_else(|| not_found("repository file is absent"))?;
        let expected = regular_file_snapshot(&retained)?;
        let path = root.absolute(relative);
        let current = open_regular_optional(root, relative, false)?
            .ok_or_else(|| not_found("repository file disappeared before removal"))?;
        if regular_file_snapshot(&current)? != expected {
            return Err(unsafe_fs("repository file identity changed before removal"));
        }
        fs::remove_file(&path)
            .map_err(|_| uncertain("Windows retained regular-file removal failed"))?;
        sync_windows_directory(
            path.parent()
                .ok_or_else(|| invalid_path("repository file has no parent"))?,
        )
    }

    pub(super) fn remove_empty_directory(
        root: &RetainedRepositoryRootV1,
        relative: &ValidatedRelativePath,
    ) -> Result<(), RepositoryDurabilityErrorV1> {
        let _parents = root.pin_windows_parent(relative)?;
        let path = root.absolute(relative);
        let retained = open_windows_deletable_directory(&path)?;
        fs::remove_dir(&path)
            .map_err(|_| uncertain("Windows retained empty-directory removal failed"))?;
        sync_windows_directory(
            path.parent()
                .ok_or_else(|| invalid_path("repository directory has no parent"))?,
        )?;
        drop(retained);
        Ok(())
    }

    fn sync_windows_directory(path: &Path) -> Result<(), RepositoryDurabilityErrorV1> {
        let directory = OpenOptions::new()
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .map_err(|_| uncertain("Windows directory durable-open failed"))?;
        directory
            .sync_all()
            .map_err(|_| uncertain("Windows directory durable flush failed"))
    }
}

#[cfg(all(not(unix), not(windows)))]
mod platform {
    compile_error!("repository durability is supported only on Unix and Windows");
}

#[cfg(all(test, target_os = "linux"))]
#[path = "repository_native_source_tests.rs"]
mod native_source_tests;

#[cfg(all(test, target_os = "linux"))]
#[path = "repository_native_inventory_tests.rs"]
mod native_inventory_tests;

#[cfg(all(test, target_os = "linux"))]
#[path = "repository_native_listing_race_test.rs"]
mod native_listing_race_test;

#[cfg(test)]
mod tests {
    use super::*;

    fn selected_listing(
        root: &RetainedRepositoryRootV1,
        name: &str,
    ) -> Result<Option<RepositoryDirectoryEntryKindV1>, RepositoryDurabilityErrorV1> {
        let relative = ValidatedRelativePath::parse("entries", true).unwrap();
        platform::list_selected_child(root, &relative, name)
    }
    fn reset_listing_injection() {
        WORK_OBJECT_INJECT
            .with(|injection| *injection.borrow_mut() = WorkObjectInjection::default());
        WORK_OBJECT_OBSERVATIONS.with(|events| events.borrow_mut().clear());
    }
    fn listing_events() -> Vec<(String, String)> {
        WORK_OBJECT_OBSERVATIONS.with(|events| events.borrow().clone())
    }
    fn assert_iterator_dropped(events: &[(String, String)], expect_postcheck: bool) {
        let drops: Vec<_> = events
            .iter()
            .enumerate()
            .filter(|(_, event)| event.0 == "iterator-drop")
            .map(|(index, _)| index)
            .collect();
        assert_eq!(drops.len(), 1);
        #[cfg(windows)]
        {
            let postcheck = events.iter().position(|event| event.0 == "postcheck");
            assert_eq!(postcheck.is_some(), expect_postcheck);
            if let Some(postcheck) = postcheck {
                assert!(drops[0] < postcheck);
            }
        }
        #[cfg(unix)]
        let _ = expect_postcheck;
    }

    #[test]
    fn selected_loop_rejects_injected_late_iterator_error() {
        let dir = tempfile::tempdir().unwrap();
        let entries = dir.path().join("entries");
        fs::create_dir(&entries).unwrap();
        for name in ["first", "second", "third"] {
            fs::create_dir(entries.join(name)).unwrap();
        }
        let selected = fs::read_dir(&entries)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .file_name()
            .into_string()
            .unwrap();
        let root = RetainedRepositoryRootV1::open_exact(dir.path()).unwrap();
        reset_listing_injection();
        WORK_OBJECT_INJECT.with(|injection| injection.borrow_mut().error_after_match = true);
        let error = selected_listing(&root, &selected).unwrap_err();
        assert_eq!(
            error.kind(),
            RepositoryDurabilityErrorKindV1::DurabilityUncertain
        );
        let events = listing_events();
        assert!(events
            .iter()
            .any(|event| event.0 == "metadata" && event.1 == selected));
        assert_iterator_dropped(&events, false);
    }

    #[test]
    fn selected_loop_validates_synthetic_native_names() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("entries/selected")).unwrap();
        let root = RetainedRepositoryRootV1::open_exact(dir.path()).unwrap();
        for (invalid_encoding, expected) in [
            (true, RepositoryDurabilityErrorKindV1::UnsafeFilesystem),
            (false, RepositoryDurabilityErrorKindV1::InvalidRelativePath),
        ] {
            reset_listing_injection();
            WORK_OBJECT_INJECT.with(|injection| {
                injection.borrow_mut().malformed_at = Some((1, invalid_encoding))
            });
            let error = selected_listing(&root, "selected").unwrap_err();
            assert_eq!(error.kind(), expected);
            assert_iterator_dropped(&listing_events(), false);
        }
    }

    #[test]
    fn selected_loop_counts_all_entries_and_preserves_error_precedence() {
        let dir = tempfile::tempdir().unwrap();
        let entries = dir.path().join("entries");
        fs::create_dir_all(entries.join("selected")).unwrap();
        for n in 0..4095 {
            fs::write(entries.join(format!("sibling-{n:04}")), b"").unwrap();
        }
        let root = RetainedRepositoryRootV1::open_exact(dir.path()).unwrap();
        reset_listing_injection();
        WORK_OBJECT_INJECT
            .with(|injection| injection.borrow_mut().carrier = Some("sibling-0000".into()));
        assert_eq!(
            selected_listing(&root, "selected").unwrap(),
            Some(RepositoryDirectoryEntryKindV1::Directory)
        );
        assert_eq!(
            listing_events()
                .iter()
                .filter(|event| event.0 == "metadata" && event.1 == "selected")
                .count(),
            2
        );
        assert_iterator_dropped(&listing_events(), true);
        fs::write(entries.join("extra"), b"").unwrap();
        reset_listing_injection();
        WORK_OBJECT_INJECT.with(|injection| injection.borrow_mut().error_at = Some(4096));
        let error = selected_listing(&root, "selected").unwrap_err();
        #[cfg(windows)]
        assert_eq!(error.kind(), RepositoryDurabilityErrorKindV1::BoundExceeded);
        #[cfg(unix)]
        assert_eq!(
            error.kind(),
            RepositoryDurabilityErrorKindV1::DurabilityUncertain
        );
        assert_iterator_dropped(&listing_events(), false);
    }

    #[test]
    fn synthetic_duplicate_entries_classify_both_and_choose_minimum_kind() {
        for first_is_directory in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let entries = dir.path().join("entries");
            fs::create_dir(&entries).unwrap();
            let selected = entries.join("selected");
            let moved = entries.join("moved-outside-the-listing");
            let moved = dir.path().join(moved.file_name().unwrap());
            if first_is_directory {
                fs::create_dir(&selected).unwrap();
            } else {
                fs::write(&selected, b"file").unwrap();
            }
            fs::write(entries.join("carrier"), b"carrier").unwrap();
            let root = RetainedRepositoryRootV1::open_exact(dir.path()).unwrap();
            reset_listing_injection();
            WORK_OBJECT_INJECT
                .with(|injection| injection.borrow_mut().carrier = Some("carrier".into()));
            let (started_tx, started_rx) = std::sync::mpsc::channel();
            let (resumed_tx, resumed_rx) = std::sync::mpsc::channel();
            WORK_OBJECT_GATE.with(|gate| {
                *gate.borrow_mut() = Some(("classified:selected".into(), started_tx, resumed_rx))
            });
            let worker = std::thread::spawn(move || {
                started_rx
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .unwrap();
                let result = fs::rename(&selected, &moved).and_then(|_| {
                    if first_is_directory {
                        fs::write(&selected, b"file")
                    } else {
                        fs::create_dir(&selected)
                    }
                });
                resumed_tx.send(()).unwrap();
                result
            });
            let result = selected_listing(&root, "selected");
            worker.join().unwrap().unwrap();
            assert_eq!(
                result.unwrap(),
                Some(RepositoryDirectoryEntryKindV1::RegularFile)
            );
            let events = listing_events();
            assert_eq!(
                events
                    .iter()
                    .filter(|event| event.0 == "metadata" && event.1 == "selected")
                    .count(),
                2
            );
            assert_iterator_dropped(&events, true);
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_listing_native_children_are_sorted_and_bounded() {
        let repository = tempfile::tempdir().unwrap();
        let entries = repository.path().join("entries");
        fs::create_dir(&entries).unwrap();
        fs::create_dir(entries.join("middle")).unwrap();
        fs::write(entries.join("z-last"), b"last").unwrap();
        fs::write(entries.join("a-first"), b"first").unwrap();
        let root = RetainedRepositoryRootV1::open_exact(repository.path()).unwrap();

        let listed = root.list_directory_bounded("entries", 3).unwrap();
        assert_eq!(
            listed
                .iter()
                .map(|entry| (entry.name(), entry.kind()))
                .collect::<Vec<_>>(),
            vec![
                ("a-first", RepositoryDirectoryEntryKindV1::RegularFile),
                ("middle", RepositoryDirectoryEntryKindV1::Directory),
                ("z-last", RepositoryDirectoryEntryKindV1::RegularFile),
            ]
        );
        assert_eq!(
            root.list_directory_bounded("entries", 2)
                .unwrap_err()
                .kind(),
            RepositoryDurabilityErrorKindV1::BoundExceeded
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_listing_refuses_hard_links_and_observes_restoration() {
        let repository = tempfile::tempdir().unwrap();
        let entries = repository.path().join("entries");
        fs::create_dir(&entries).unwrap();
        let original = entries.join("record");
        let alias = repository.path().join("alias");
        fs::write(&original, b"original").unwrap();
        fs::hard_link(&original, &alias).unwrap();
        let root = RetainedRepositoryRootV1::open_exact(repository.path()).unwrap();
        assert_eq!(
            root.list_directory_bounded("entries", 16)
                .unwrap_err()
                .kind(),
            RepositoryDurabilityErrorKindV1::UnsafeFilesystem
        );
        fs::remove_file(alias).unwrap();
        assert_eq!(root.list_directory_bounded("entries", 16).unwrap().len(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn windows_listing_refuses_file_and_directory_reparse_links() {
        let repository = tempfile::tempdir().unwrap();
        let entries = repository.path().join("entries");
        fs::create_dir(&entries).unwrap();
        let target = repository.path().join("target-file");
        fs::write(&target, b"target").unwrap();
        let link = entries.join("link");
        std::os::windows::fs::symlink_file(&target, &link).unwrap();
        let root = RetainedRepositoryRootV1::open_exact(repository.path()).unwrap();
        assert_eq!(
            root.list_directory_bounded("entries", 16)
                .unwrap_err()
                .kind(),
            RepositoryDurabilityErrorKindV1::UnsafeFilesystem
        );
        fs::remove_file(&link).unwrap();
        let target = repository.path().join("target-directory");
        fs::create_dir(&target).unwrap();
        std::os::windows::fs::symlink_dir(&target, &link).unwrap();
        assert_eq!(
            root.list_directory_bounded("entries", 16)
                .unwrap_err()
                .kind(),
            RepositoryDurabilityErrorKindV1::UnsafeFilesystem
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_listing_refuses_read_sharing_denial_and_observes_restoration() {
        use std::os::windows::fs::OpenOptionsExt;
        let repository = tempfile::tempdir().unwrap();
        let entries = repository.path().join("entries");
        fs::create_dir(&entries).unwrap();
        let record = entries.join("record");
        fs::write(&record, b"original").unwrap();
        let root = RetainedRepositoryRootV1::open_exact(repository.path()).unwrap();
        let denied = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&record)
            .unwrap();
        assert_eq!(
            root.list_directory_bounded("entries", 16)
                .unwrap_err()
                .kind(),
            RepositoryDurabilityErrorKindV1::UnsafeFilesystem
        );
        drop(denied);
        assert_eq!(root.list_directory_bounded("entries", 16).unwrap().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn stable_tree_epoch_refuses_intermediate_authority_directory_aba() {
        let repository = tempfile::tempdir().unwrap();
        let state = repository.path().join(".handbook/state");
        let authority = state.join("authority");
        let substitute = state.join("substitute");
        let parked = state.join("parked");
        std::fs::create_dir_all(&authority).unwrap();
        std::fs::create_dir(&substitute).unwrap();
        let root = RetainedRepositoryRootV1::open_exact(repository.path()).unwrap();

        let guard = root.retain_tree_guard(".handbook/state", 16).unwrap();
        let result = guard.with_stable_path(|_| {
            std::fs::rename(&authority, &parked).unwrap();
            std::fs::rename(&substitute, &authority).unwrap();
            std::fs::rename(&authority, &substitute).unwrap();
            std::fs::rename(&parked, &authority).unwrap();
        });

        assert_eq!(
            result.unwrap_err().kind(),
            RepositoryDurabilityErrorKindV1::UnsafeFilesystem
        );
    }

    #[cfg(windows)]
    #[test]
    fn retained_windows_root_cannot_be_renamed_while_guarded() {
        let parent = tempfile::tempdir().unwrap();
        let authority = parent.path().join("authority");
        let moved = parent.path().join("moved");
        std::fs::create_dir(&authority).unwrap();
        let root = RetainedRepositoryRootV1::open_exact(&authority).unwrap();

        assert!(std::fs::rename(&authority, &moved).is_err());
        root.require_stable_path_epoch().unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn retained_windows_tree_prevents_intermediate_directory_substitution() {
        let repository = tempfile::tempdir().unwrap();
        let authority = repository.path().join(".handbook/state/authority");
        let moved = repository.path().join(".handbook/state/moved");
        std::fs::create_dir_all(&authority).unwrap();
        let root = RetainedRepositoryRootV1::open_exact(repository.path()).unwrap();

        root.retain_tree_guard(".handbook/state", 16)
            .unwrap()
            .with_stable_path(|_| {
                assert!(std::fs::rename(&authority, &moved).is_err());
            })
            .unwrap();
    }

    #[test]
    fn retained_tree_refuses_in_place_regular_file_mutation() {
        let repository = tempfile::tempdir().unwrap();
        let head = repository
            .path()
            .join(".handbook/state/authority/head.json");
        std::fs::create_dir_all(head.parent().unwrap()).unwrap();
        std::fs::write(&head, b"original").unwrap();
        let root = RetainedRepositoryRootV1::open_exact(repository.path()).unwrap();
        let guard = root.retain_tree_guard(".handbook/state", 16).unwrap();

        std::fs::write(&head, b"mutated!").unwrap();

        assert_eq!(
            guard.validate().unwrap_err().kind(),
            RepositoryDurabilityErrorKindV1::UnsafeFilesystem
        );
    }

    #[test]
    fn authority_guard_excludes_owner_mutable_contract_subtree() {
        let repository = tempfile::tempdir().unwrap();
        let contract = repository
            .path()
            .join(".handbook/state/contracts/v1/head.json");
        let locks = repository.path().join(".handbook/state/locks");
        std::fs::create_dir_all(contract.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&locks).unwrap();
        std::fs::write(&contract, b"old-head").unwrap();
        std::fs::write(locks.join("promotion.lock"), b"").unwrap();
        std::fs::write(locks.join("registry.lock"), b"").unwrap();
        let root = RetainedRepositoryRootV1::open_exact(repository.path()).unwrap();
        let guard = root.retain_authority_tree_guard(32).unwrap();

        std::fs::write(&contract, b"new-head").unwrap();

        guard.validate().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_guard_unrelated_file_and_directory_siblings_preserve_consumption() {
        let parent = tempfile::tempdir().unwrap();
        let project = parent.path().join("project");
        let state = project.join(".handbook/state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(state.join("head"), b"exact original authority").unwrap();
        let root = RetainedRepositoryRootV1::open_exact(&project).unwrap();
        let guard = root.retain_tree_guard(".handbook/state", 16).unwrap();
        let result = guard.with_stable_path(|path| {
            let sibling = parent.path().join("unrelated-file");
            let renamed = parent.path().join("renamed-file");
            std::fs::write(&sibling, b"unrelated").unwrap();
            std::fs::rename(&sibling, &renamed).unwrap();
            std::fs::remove_file(&renamed).unwrap();
            let directory = parent.path().join("unrelated-directory");
            let moved = parent.path().join("renamed-directory");
            std::fs::create_dir(&directory).unwrap();
            std::fs::rename(&directory, &moved).unwrap();
            std::fs::remove_dir(&moved).unwrap();
            std::fs::read(path.join(".handbook/state/head")).unwrap()
        });
        assert_eq!(result.unwrap(), b"exact original authority");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_guard_profile_and_physical_watch_correspondence_are_admitted() {
        let parent = tempfile::tempdir().unwrap();
        let project = parent.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let root = RetainedRepositoryRootV1::open_exact(&project).unwrap();
        let journal = root
            .linux_journal
            .as_ref()
            .expect("test requires the positively qualified ext4 profile")
            .lock()
            .unwrap();
        let (mount, device, watches) = linux_path_guard::profile_for_test(&journal);
        assert!(mount > 0);
        assert!(watches > 0);
        use std::os::unix::fs::MetadataExt;
        assert_eq!(device, root.root.metadata().unwrap().dev());
        println!("admitted ext4 root mount={mount} device={device} physical_watches={watches}; each kernel FDinfo wd/inode/sdev verified");
        drop(journal);
        root.require_stable_path_epoch().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_guard_capture_refuses_relevant_rename_and_symlink_restore() {
        use std::os::unix::fs::symlink;
        for link in [false, true] {
            let parent = tempfile::tempdir().unwrap();
            let ancestor = parent.path().join("ancestor");
            let project = ancestor.join("project");
            std::fs::create_dir_all(&project).unwrap();
            let target = if link {
                project.clone()
            } else {
                ancestor.clone()
            };
            let parked = parent.path().join("parked");
            let substitute = parent.path().join("substitute");
            std::fs::create_dir(&substitute).unwrap();
            let mut injected = false;
            let result = linux_path_guard::capture_for_test(&project, &mut |directory, name| {
                if directory.join(name) != target {
                    return;
                }
                injected = true;
                std::fs::rename(&target, &parked).unwrap();
                if link {
                    symlink(&substitute, &target).unwrap();
                    std::fs::remove_file(&target).unwrap();
                } else {
                    std::fs::rename(&substitute, &target).unwrap();
                    std::fs::rename(&target, &substitute).unwrap();
                }
                std::fs::rename(&parked, &target).unwrap();
            });
            assert!(
                injected,
                "qualified capture must reach the armed-before-child boundary"
            );
            assert!(
                result.is_err(),
                "restored endpoint identity cannot erase a capture event"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_guard_callback_quarantines_root_ancestor_and_link_substitutes() {
        use std::os::unix::fs::symlink;
        for role in ["root", "ancestor", "link"] {
            let parent = tempfile::tempdir().unwrap();
            let ancestor = parent.path().join("ancestor");
            let project = ancestor.join("project");
            let original = project.join(".handbook/state");
            std::fs::create_dir_all(&original).unwrap();
            std::fs::write(original.join("head"), b"original").unwrap();
            let victim = if role == "ancestor" {
                ancestor.clone()
            } else {
                project.clone()
            };
            let parked = parent.path().join("parked");
            let substitute = parent.path().join("substitute");
            let substituted_project = if role == "ancestor" {
                substitute.join("project")
            } else {
                substitute.clone()
            };
            std::fs::create_dir_all(substituted_project.join(".handbook/state")).unwrap();
            std::fs::write(
                substituted_project.join(".handbook/state/head"),
                b"substituted",
            )
            .unwrap();
            let root = RetainedRepositoryRootV1::open_exact(&project).unwrap();
            assert!(root.linux_journal.is_some());
            let guard = root.retain_tree_guard(".handbook/state", 16).unwrap();
            let mut observed_substitute = false;
            let result = guard.with_stable_path(|path| {
                std::fs::rename(&victim, &parked).unwrap();
                if role == "link" {
                    symlink(&substitute, &victim).unwrap();
                } else {
                    std::fs::rename(&substitute, &victim).unwrap();
                }
                let bytes = std::fs::read(path.join(".handbook/state/head")).unwrap();
                observed_substitute = bytes == b"substituted";
                if role == "link" {
                    std::fs::remove_file(&victim).unwrap();
                } else {
                    std::fs::rename(&victim, &substitute).unwrap();
                }
                std::fs::rename(&parked, &victim).unwrap();
                bytes
            });
            assert!(
                observed_substitute,
                "exercise the actual ambient-path consuming window"
            );
            assert_eq!(
                result.unwrap_err().kind(),
                RepositoryDurabilityErrorKindV1::UnsafeFilesystem
            );
            assert!(
                root.require_stable_path_epoch().is_err(),
                "failure remains sticky after restore"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_guard_relevant_event_is_sticky_across_concurrent_drains() {
        use std::sync::{Arc, Barrier};
        let parent = tempfile::tempdir().unwrap();
        let project = parent.path().join("project");
        let parked = parent.path().join("parked");
        std::fs::create_dir(&project).unwrap();
        let root = Arc::new(RetainedRepositoryRootV1::open_exact(&project).unwrap());
        assert!(root.linux_journal.is_some());
        std::fs::rename(&project, &parked).unwrap();
        std::fs::rename(&parked, &project).unwrap();
        let barrier = Arc::new(Barrier::new(3));
        std::thread::scope(|scope| {
            for _ in 0..2 {
                let root = root.clone();
                let barrier = barrier.clone();
                scope.spawn(move || {
                    barrier.wait();
                    for _ in 0..3 {
                        assert!(root.require_stable_path_epoch().is_err());
                    }
                });
            }
            barrier.wait();
        });
        assert!(root.require_stable_path_epoch().is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_guard_native_watch_loss_and_synthetic_failures_remain_uncertain() {
        use rustix::fs::inotify::ReadFlags;
        for mode in [
            "native-watch-loss",
            "synthetic-overflow",
            "synthetic-budget",
        ] {
            let parent = tempfile::tempdir().unwrap();
            let root = RetainedRepositoryRootV1::open_exact(parent.path()).unwrap();
            {
                let mut journal = root.linux_journal.as_ref().unwrap().lock().unwrap();
                match mode {
                    "native-watch-loss" => linux_path_guard::lose_watch_for_test(&mut journal),
                    "synthetic-overflow" => linux_path_guard::classify_failure_for_test(
                        &mut journal,
                        ReadFlags::QUEUE_OVERFLOW,
                    ),
                    _ => linux_path_guard::budget_failure_for_test(&mut journal),
                }
            }
            for _ in 0..2 {
                assert_eq!(
                    root.require_stable_path_epoch().unwrap_err().kind(),
                    RepositoryDurabilityErrorKindV1::DurabilityUncertain
                );
            }
            println!("sticky uncertainty: {mode}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_guard_original_empty_lock_generation_refuses_named_replacement() {
        let parent = tempfile::tempdir().unwrap();
        let root = RetainedRepositoryRootV1::open_exact(parent.path()).unwrap();
        root.write_new_durable("generation.lock", &[]).unwrap();
        let lock = root
            .acquire_existing_exclusive_lock_v1("generation.lock")
            .unwrap();
        let original = lock.physical_fingerprint_v1().unwrap();
        lock.validate_at(&root, "generation.lock").unwrap();
        std::fs::rename(
            parent.path().join("generation.lock"),
            parent.path().join("parked.lock"),
        )
        .unwrap();
        root.write_new_durable("generation.lock", &[]).unwrap();
        assert!(!original.is_empty());
        assert_eq!(
            lock.validate_at(&root, "generation.lock")
                .unwrap_err()
                .kind(),
            RepositoryDurabilityErrorKindV1::UnsafeFilesystem
        );
        assert!(parent.path().join("parked.lock").is_file());
        assert_eq!(
            std::fs::read(parent.path().join("generation.lock")).unwrap(),
            b""
        );
    }
}
