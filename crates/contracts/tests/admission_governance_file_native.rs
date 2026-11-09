//! Focused tests for the retained-root governance database capability.
use handbook_engine::{
    retained_database::{
        open_governance_database, OriginalDisposition, OriginalResolution, Transaction,
    },
    RepositoryInitializationClaimV1, RepositoryInitializationGuardV1,
};

#[test]
fn capability_binds_claim_and_root_and_retains_an_exact_original_on_reopen() {
    let root = tempfile::tempdir().unwrap();
    let guard = RepositoryInitializationGuardV1::acquire(root.path()).unwrap();
    let identity = format!("sha256:{}", "1".repeat(64));
    let request = format!("sha256:{}", "2".repeat(64));
    let claim = RepositoryInitializationClaimV1::prepare(
        root.path(),
        guard.root(),
        "handbook-contracts.admission-deferral.v2",
        &request,
        &identity,
    )
    .unwrap();
    guard.retain_native_claim(&claim).unwrap();
    let (db, _) = open_governance_database(&guard, &claim, "create").unwrap();
    let mut transaction =
        Transaction::new(db.version().unwrap(), "exact-original", b"outcome".to_vec());
    transaction
        .put("test-record", b"exact-record".to_vec())
        .unwrap();
    let outcome = db.publish(transaction).unwrap();
    assert_eq!(outcome.disposition, OriginalDisposition::Selected);
    drop(db);
    drop(guard);

    let guard = RepositoryInitializationGuardV1::acquire_existing_v1(root.path()).unwrap();
    let (db, _) = open_governance_database(&guard, &claim, "open").unwrap();
    assert_eq!(
        db.get("test-record").unwrap().as_deref(),
        Some(b"exact-record".as_slice())
    );
    assert_eq!(
        db.resolve("exact-original").unwrap(),
        OriginalResolution::Resolved(outcome)
    );
    drop(db);

    let different_request = format!("sha256:{}", "3".repeat(64));
    let different_claim = RepositoryInitializationClaimV1::prepare(
        root.path(),
        guard.root(),
        "handbook-contracts.admission-deferral.v2",
        &different_request,
        &identity,
    )
    .unwrap();
    assert!(open_governance_database(&guard, &different_claim, "open").is_err());

    let other_root = tempfile::tempdir().unwrap();
    let other_guard = RepositoryInitializationGuardV1::acquire(other_root.path()).unwrap();
    assert!(open_governance_database(&other_guard, &claim, "open").is_err());
}

#[test]
fn detached_pin_does_not_hold_initialization_lock_or_allow_publication() {
    let root = tempfile::tempdir().unwrap();
    let guard = RepositoryInitializationGuardV1::acquire(root.path()).unwrap();
    let identity = format!("sha256:{}", "4".repeat(64));
    let request = format!("sha256:{}", "5".repeat(64));
    let claim = RepositoryInitializationClaimV1::prepare(
        root.path(),
        guard.root(),
        "handbook-contracts.admission-deferral.v2",
        &request,
        &identity,
    )
    .unwrap();
    guard.retain_native_claim(&claim).unwrap();
    let (writer, reader) = open_governance_database(&guard, &claim, "create").unwrap();
    let mut first = Transaction::new(writer.version().unwrap(), "first", b"first".to_vec());
    first.put("value", b"old".to_vec()).unwrap();
    writer.publish(first).unwrap();
    let pinned = reader.snapshot().unwrap();
    drop(writer);
    drop(guard);

    let guard = RepositoryInitializationGuardV1::acquire_existing_v1(root.path()).unwrap();
    let (writer, _) = open_governance_database(&guard, &claim, "open").unwrap();
    let mut next = Transaction::new(writer.version().unwrap(), "second", b"second".to_vec());
    next.put("value", b"new".to_vec()).unwrap();
    writer.publish(next).unwrap();
    assert_eq!(
        pinned.get("value").unwrap().as_deref(),
        Some(b"old".as_slice())
    );
    assert_eq!(
        reader.get("value").unwrap().as_deref(),
        Some(b"new".as_slice())
    );

    let mut forged = Transaction::new(reader.version().unwrap(), "forged", Vec::new());
    forged.put("value", b"forged".to_vec()).unwrap();
    assert!(reader.publish(forged).is_err());
    assert!(reader.recover().is_err());
    assert!(reader.maintain(Default::default()).is_err());
    assert_eq!(
        writer.resolve("forged").unwrap(),
        OriginalResolution::Absent
    );
    assert_eq!(
        writer.get("value").unwrap().as_deref(),
        Some(b"new".as_slice())
    );
}
