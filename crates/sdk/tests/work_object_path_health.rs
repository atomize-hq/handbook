use handbook_sdk::{
    contract_membrane::{ContractLimits, UseCaseResponseV1},
    HandbookSdkV1,
};
#[test]
fn typed_health_produces_a_valid_use_case_for_absent_scope() {
    let dir = tempfile::tempdir().unwrap();
    let sdk = HandbookSdkV1::open(dir.path());
    let report = sdk.check_work_object_paths();
    let result = UseCaseResponseV1::work_object_path_health(&report, &ContractLimits::packet0());
    assert!(result.is_ok(), "health {report:?}: {result:?}");
}

#[test]
fn typed_projection_rejects_inconsistent_shard_counts() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(
        dir.path()
            .join(".handbook/work-state/v1/database/objects/ab"),
    )
    .unwrap();
    let sdk = HandbookSdkV1::open(dir.path());
    let observation = sdk.check_work_object_paths();
    let mut report = (*observation).clone();
    assert_eq!(
        (report.planned_shards, report.completed_shard_count),
        (Some(1), 1)
    );
    report.completed_shard_count = 0;
    assert!(
        UseCaseResponseV1::work_object_path_health(&report, &ContractLimits::packet0()).is_err()
    );
}
