use handbook_sdk::admission_governance::*;
use handbook_sdk::HandbookSdkV1;

#[test]
fn initial_deferred_original_is_resolved_after_database_reopen() {
    let root = tempfile::tempdir().unwrap();
    let sdk = HandbookSdkV1::open(root.path());
    let request = InitialDeferralRequestV1::human_approved(
        "database-original",
        "Approve deferring the exact scope.",
    )
    .unwrap();
    let prepared = sdk
        .prepare_initial_project_governance(&InitialProjectGovernanceV1::Deferred(request))
        .unwrap();
    let locator = ProjectGovernanceLocatorV1::from_json_bytes(
        &prepared.locator().canonical_json_bytes().unwrap(),
    )
    .unwrap();
    let original = match sdk.initialize_project_governance(prepared) {
        ProjectGovernanceExecutionV1::Committed {
            outcome: ProjectGovernanceCommittedV1::InitialDeferred(outcome),
            delivery: GovernanceDeliveryV1::Original,
        } => outcome,
        other => panic!("initial database-backed deferral did not commit: {other:?}"),
    };
    assert!(root
        .path()
        .join(".handbook/admission-governance/v2/database/READY.json")
        .is_file());
    assert!(!root
        .path()
        .join(".handbook/admission-governance/v2/scope-current.json")
        .exists());
    drop(sdk);
    let reopened = HandbookSdkV1::open(root.path());
    assert!(matches!(
        reopened.resolve_project_governance_request(&locator),
        ProjectGovernanceExecutionV1::Committed {
            outcome: ProjectGovernanceCommittedV1::InitialDeferred(outcome),
            delivery: GovernanceDeliveryV1::Replay,
        } if outcome == original
    ));
    let ProjectGovernanceLocatorV1::InitializeDeferred(saved) = &locator else {
        panic!("wrong original locator");
    };
    let selection = GovernanceProjectSelectionV1::InitiallyDeferred(saved.project.clone());
    match reopened
        .resolve_current_project_governance(&selection, ADMISSION_GOVERNANCE_SCOPE_V1, None)
        .unwrap()
    {
        CurrentProjectGovernanceV1::Deferred {
            basis,
            original: observed,
        } => {
            assert_eq!(&observed, saved);
            assert_eq!(basis.outcome_fingerprint, original.outcome_fingerprint);
        }
        other => panic!("expected exact current deferral: {other:?}"),
    }
}

#[cfg(feature = "governance-test-support")]
#[test]
fn preownership_interruption_closes_exact_original_and_fences_positive_submission() {
    use handbook_contracts::project_admission_governance::EstablishmentFaultBoundaryV3;
    use handbook_engine::retained_database::{
        open_governance_database, OriginalDisposition, OriginalResolution,
    };
    use handbook_engine::RepositoryInitializationGuardV1;
    use sha2::{Digest, Sha256};

    let root = tempfile::tempdir().unwrap();
    let sdk = HandbookSdkV1::open(root.path());
    let initial =
        InitialDeferralRequestV1::human_approved("initial", "Approve exact deferral.").unwrap();
    let prepared = sdk
        .prepare_initial_project_governance(&InitialProjectGovernanceV1::Deferred(initial))
        .unwrap();
    let initial_locator = prepared.locator().clone();
    assert!(matches!(
        sdk.initialize_project_governance(prepared),
        ProjectGovernanceExecutionV1::Committed { .. }
    ));
    let ProjectGovernanceLocatorV1::InitializeDeferred(initial_locator) = initial_locator else {
        panic!("wrong locator")
    };
    let selection =
        GovernanceProjectSelectionV1::InitiallyDeferred(initial_locator.project.clone());
    let basis = match sdk
        .resolve_current_project_governance(&selection, ADMISSION_GOVERNANCE_SCOPE_V1, None)
        .unwrap()
    {
        CurrentProjectGovernanceV1::Deferred { basis, .. } => basis,
        other => panic!("expected deferred basis: {other:?}"),
    };
    let predecessor = DeferredRevisionV1 {
        outcome_fingerprint: basis.outcome_fingerprint.clone(),
        relation_fingerprint: basis.relation_fingerprint.clone(),
    };
    let request = GovernanceEstablishmentRequestV1::human_approved(
        initial_locator.project.clone(),
        predecessor.clone(),
        7200,
        "cut-request",
        "Approve exact establishment.",
    )
    .unwrap();
    let prepared = sdk
        .prepare_project_governance_establishment(&request)
        .unwrap();
    let locator = prepared.locator().clone();
    let result = sdk.establish_project_governance_with_fault_for_testing(
        prepared,
        GovernanceTestFaultV1::Establishment(EstablishmentFaultBoundaryV3::Selection),
    );
    assert!(
        matches!(result, ProjectGovernanceExecutionV1::Uncertain { locator: ref observed, .. } if observed == &locator)
    );

    let key_preimage = serde_json::json!({
        "domain": "handbook.s06-request-key@1",
        "content": ["deferred-g", initial_locator.initialization_claim.claim_fingerprint(), request.request_key],
    });
    let id = format!(
        "{:x}",
        Sha256::digest(serde_json_canonicalizer::to_vec(&key_preimage).unwrap())
    );
    let positive_key = format!("governance/original/{id}");
    let closure_key = format!("governance/closure/{id}");
    let guard = RepositoryInitializationGuardV1::acquire_existing_v1(root.path()).unwrap();
    let (database, _) =
        open_governance_database(&guard, &initial_locator.initialization_claim, "open").unwrap();
    assert_eq!(
        database.resolve(&positive_key).unwrap(),
        OriginalResolution::Absent
    );
    assert!(root
        .path()
        .join(".handbook/admission-governance/v2/inflight.json")
        .is_file());
    drop(database);
    drop(guard);
    drop(sdk);

    let sdk = HandbookSdkV1::open(root.path());
    let closed = match sdk.resolve_project_governance_request(&locator) {
        ProjectGovernanceExecutionV1::NotCommitted {
            outcome: ProjectGovernanceNotCommittedV1::EstablishedFromDeferred(outcome),
            delivery: GovernanceDeliveryV1::Replay,
        } => outcome,
        other => panic!("expected exact noncommit: {other:?}"),
    };
    assert!(!closed.activation_committed);
    let guard = RepositoryInitializationGuardV1::acquire_existing_v1(root.path()).unwrap();
    let (database, _) =
        open_governance_database(&guard, &initial_locator.initialization_claim, "open").unwrap();
    assert_eq!(
        database.resolve(&positive_key).unwrap(),
        OriginalResolution::Absent
    );
    let observation = database
        .reconcile_evidence(
            initial_locator.initialization_claim.claim_fingerprint(),
            Some(&closure_key),
        )
        .unwrap();
    let native = observation.original.unwrap();
    assert_eq!(native.outcome.disposition, OriginalDisposition::Selected);
    assert_eq!(
        native.outcome.value,
        serde_json_canonicalizer::to_vec(&closed).unwrap()
    );
    assert_eq!(
        native.evidence.binding.expected,
        native.evidence.binding.predecessor
    );
    assert!(native.evidence.previous.is_some());
    drop(database);
    drop(guard);
    assert!(!root
        .path()
        .join(".handbook/admission-governance/v2/inflight.json")
        .exists());
    assert!(root
        .path()
        .join(format!(
            ".handbook/admission-governance/v2/closure-{id}.json"
        ))
        .is_file());
    assert!(matches!(sdk.resolve_project_governance_request(&locator),
        ProjectGovernanceExecutionV1::NotCommitted { outcome: ProjectGovernanceNotCommittedV1::EstablishedFromDeferred(ref outcome), .. } if outcome == &closed));
    assert!(matches!(
        sdk.resolve_current_project_governance(&selection, ADMISSION_GOVERNANCE_SCOPE_V1, None)
            .unwrap(),
        CurrentProjectGovernanceV1::Deferred { .. }
    ));

    let retry = sdk
        .prepare_project_governance_establishment(&request)
        .unwrap();
    assert!(matches!(sdk.establish_project_governance(retry),
        ProjectGovernanceExecutionV1::NotCommitted { outcome: ProjectGovernanceNotCommittedV1::EstablishedFromDeferred(ref outcome), .. } if outcome == &closed));
    let next = GovernanceEstablishmentRequestV1::human_approved(
        initial_locator.project.clone(),
        predecessor,
        7200,
        "next-request",
        "Approve a new establishment.",
    )
    .unwrap();
    let prepared = sdk.prepare_project_governance_establishment(&next).unwrap();
    assert!(matches!(
        sdk.establish_project_governance(prepared),
        ProjectGovernanceExecutionV1::Committed { .. }
    ));
    assert!(matches!(sdk.resolve_project_governance_request(&locator),
        ProjectGovernanceExecutionV1::NotCommitted { outcome: ProjectGovernanceNotCommittedV1::EstablishedFromDeferred(ref outcome), .. } if outcome == &closed));
}

#[cfg(feature = "governance-test-support")]
#[test]
fn preownership_process_child() {
    use handbook_contracts::project_admission_governance::EstablishmentFaultBoundaryV3;
    let Ok(root) = std::env::var("HANDBOOK_S06_CHILD_ROOT") else {
        return;
    };
    let request: GovernanceEstablishmentRequestV1 =
        serde_json::from_str(&std::env::var("HANDBOOK_S06_CHILD_REQUEST").unwrap()).unwrap();
    let ready = std::path::PathBuf::from(std::env::var("HANDBOOK_S06_CHILD_READY").unwrap());
    let release = std::path::PathBuf::from(std::env::var("HANDBOOK_S06_CHILD_RELEASE").unwrap());
    let sdk = HandbookSdkV1::open(root);
    let prepared = sdk
        .prepare_project_governance_establishment(&request)
        .unwrap();
    let _ = sdk.establish_project_governance_with_fault_for_testing(
        prepared,
        GovernanceTestFaultV1::PauseEstablishment(
            EstablishmentFaultBoundaryV3::Selection,
            ready,
            release,
        ),
    );
    panic!("child unexpectedly resumed after the preownership pause");
}

#[cfg(feature = "governance-test-support")]
#[test]
fn killed_preownership_process_resolves_only_exact_noncommit() {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    let workspace = tempfile::tempdir().unwrap();
    let project_root = workspace.path().join("project");
    let sync_root = workspace.path().join("sync");
    std::fs::create_dir(&project_root).unwrap();
    std::fs::create_dir(&sync_root).unwrap();
    let sdk = HandbookSdkV1::open(&project_root);
    let initial =
        InitialDeferralRequestV1::human_approved("initial-process", "Approve exact deferral.")
            .unwrap();
    let prepared = sdk
        .prepare_initial_project_governance(&InitialProjectGovernanceV1::Deferred(initial))
        .unwrap();
    let initial_locator = prepared.locator().clone();
    assert!(matches!(
        sdk.initialize_project_governance(prepared),
        ProjectGovernanceExecutionV1::Committed { .. }
    ));
    let ProjectGovernanceLocatorV1::InitializeDeferred(initial_locator) = initial_locator else {
        panic!("wrong locator")
    };
    let selection =
        GovernanceProjectSelectionV1::InitiallyDeferred(initial_locator.project.clone());
    let basis = match sdk
        .resolve_current_project_governance(&selection, ADMISSION_GOVERNANCE_SCOPE_V1, None)
        .unwrap()
    {
        CurrentProjectGovernanceV1::Deferred { basis, .. } => basis,
        other => panic!("expected deferred basis: {other:?}"),
    };
    let predecessor = DeferredRevisionV1 {
        outcome_fingerprint: basis.outcome_fingerprint.clone(),
        relation_fingerprint: basis.relation_fingerprint.clone(),
    };
    let request = GovernanceEstablishmentRequestV1::human_approved(
        initial_locator.project.clone(),
        predecessor,
        7200,
        "process-cut",
        "Approve exact establishment.",
    )
    .unwrap();
    let locator = sdk
        .prepare_project_governance_establishment(&request)
        .unwrap()
        .locator()
        .clone();
    let ready = sync_root.join("ready");
    let release = sync_root.join("release");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "preownership_process_child", "--nocapture"])
        .env("HANDBOOK_S06_CHILD_ROOT", &project_root)
        .env(
            "HANDBOOK_S06_CHILD_REQUEST",
            serde_json::to_string(&request).unwrap(),
        )
        .env("HANDBOOK_S06_CHILD_READY", &ready)
        .env("HANDBOOK_S06_CHILD_RELEASE", &release)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let started = Instant::now();
    while !ready.exists() {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("child ended before the durable attempt boundary: {status}");
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "child did not reach the durable attempt boundary"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(project_root
        .join(".handbook/admission-governance/v2/inflight.json")
        .is_file());
    child.kill().unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        !output.status.success(),
        "child unexpectedly exited successfully"
    );
    println!("interrupted child status: {}", output.status);
    println!(
        "interrupted child stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    eprintln!(
        "interrupted child stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let closed = match sdk.resolve_project_governance_request(&locator) {
        ProjectGovernanceExecutionV1::NotCommitted {
            outcome: ProjectGovernanceNotCommittedV1::EstablishedFromDeferred(outcome),
            delivery: GovernanceDeliveryV1::Replay,
        } => outcome,
        other => panic!("expected exact noncommit after process death: {other:?}"),
    };
    assert!(!closed.activation_committed);
    assert!(matches!(
        sdk.resolve_current_project_governance(&selection, ADMISSION_GOVERNANCE_SCOPE_V1, None)
            .unwrap(),
        CurrentProjectGovernanceV1::Deferred { .. }
    ));
    assert!(matches!(sdk.resolve_project_governance_request(&locator),
        ProjectGovernanceExecutionV1::NotCommitted { outcome: ProjectGovernanceNotCommittedV1::EstablishedFromDeferred(ref outcome), .. } if outcome == &closed));
}

#[cfg(feature = "governance-test-support")]
#[test]
fn initial_witness_process_child() {
    use handbook_contracts::project_admission_governance::DeferralFaultBoundaryV2;
    let Ok(root) = std::env::var("HANDBOOK_S06_WITNESS_ROOT") else {
        return;
    };
    let locator_path = std::env::var("HANDBOOK_S06_WITNESS_LOCATOR").unwrap();
    let ready = std::path::PathBuf::from(std::env::var("HANDBOOK_S06_WITNESS_READY").unwrap());
    let release = std::path::PathBuf::from(std::env::var("HANDBOOK_S06_WITNESS_RELEASE").unwrap());
    let sdk = HandbookSdkV1::open(root);
    let request =
        InitialDeferralRequestV1::human_approved("witness-cut", "Approve exact deferral.").unwrap();
    let prepared = sdk
        .prepare_initial_project_governance(&InitialProjectGovernanceV1::Deferred(request))
        .unwrap();
    std::fs::write(
        locator_path,
        prepared.locator().canonical_json_bytes().unwrap(),
    )
    .unwrap();
    let _ = sdk.initialize_project_governance_with_fault_for_testing(
        prepared,
        GovernanceTestFaultV1::PauseDeferred(DeferralFaultBoundaryV2::Terminal, ready, release),
    );
    panic!("child unexpectedly resumed after the witness pause");
}

#[cfg(feature = "governance-test-support")]
#[test]
fn killed_after_witness_rename_completes_exact_receipt_on_reopen() {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path().join("project");
    let sync = workspace.path().join("sync");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&sync).unwrap();
    let locator_path = sync.join("locator.json");
    let ready = sync.join("ready");
    let release = sync.join("release");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "initial_witness_process_child", "--nocapture"])
        .env("HANDBOOK_S06_WITNESS_ROOT", &root)
        .env("HANDBOOK_S06_WITNESS_LOCATOR", &locator_path)
        .env("HANDBOOK_S06_WITNESS_READY", &ready)
        .env("HANDBOOK_S06_WITNESS_RELEASE", &release)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let started = Instant::now();
    while !ready.exists() {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("child ended before the witness boundary: {status}");
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "child did not reach the witness boundary"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let locator =
        ProjectGovernanceLocatorV1::from_json_bytes(&std::fs::read(&locator_path).unwrap())
            .unwrap();
    let witness = root.join(".handbook/admission-governance/v2/initial-terminal.json");
    let prepared = root.join(".handbook/admission-governance/v2/initial-terminal.prepared");
    let receipt = root.join(".handbook-initialization-receipt.v1.json");
    assert!(witness.is_file());
    assert!(!prepared.exists());
    assert!(!receipt.exists());
    let before = std::fs::read(&witness).unwrap();
    child.kill().unwrap();
    let output = child.wait_with_output().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(output.status.signal(), Some(9));
    }
    assert!(!output.status.success());
    println!("witness child status: {}", output.status);
    println!(
        "witness child stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    eprintln!(
        "witness child stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let sdk = HandbookSdkV1::open(&root);
    let result = sdk.resolve_project_governance_request(&locator);
    assert!(matches!(
        result,
        ProjectGovernanceExecutionV1::Committed {
            outcome: ProjectGovernanceCommittedV1::InitialDeferred(_),
            delivery: GovernanceDeliveryV1::Replay,
        }
    ));
    assert!(receipt.is_file());
    assert!(!prepared.exists());
    assert_eq!(std::fs::read(&witness).unwrap(), before);
    assert_eq!(sdk.resolve_project_governance_request(&locator), result);
    std::fs::write(
        sync.join("replayed-original.json"),
        serde_json_canonicalizer::to_vec(&result).unwrap(),
    )
    .unwrap();
    let retained = workspace.keep();
    println!("retained witness workspace: {}", retained.display());
}

#[test]
fn engine_observes_exact_established_from_deferred_basis() {
    use handbook_contracts::project_admission_governance::EstablishedFromDeferredBasisV3;
    use handbook_engine::local_authority::local_check::NativeLocalCheckAuthorityV1;
    let root = tempfile::tempdir().unwrap();
    let sdk = HandbookSdkV1::open(root.path());
    let request =
        InitialDeferralRequestV1::human_approved("engine-capture-d", "Approve the exact deferral.")
            .unwrap();
    let prepared = sdk
        .prepare_initial_project_governance(&InitialProjectGovernanceV1::Deferred(request))
        .unwrap();
    let initial = prepared.locator().clone();
    assert!(matches!(
        sdk.initialize_project_governance(prepared),
        ProjectGovernanceExecutionV1::Committed { .. }
    ));
    let ProjectGovernanceLocatorV1::InitializeDeferred(original) = initial else {
        panic!("expected D")
    };
    let selection = GovernanceProjectSelectionV1::InitiallyDeferred(original.project.clone());
    let d = match sdk
        .resolve_current_project_governance(&selection, ADMISSION_GOVERNANCE_SCOPE_V1, None)
        .unwrap()
    {
        CurrentProjectGovernanceV1::Deferred { basis, .. } => basis,
        other => panic!("expected D: {other:?}"),
    };
    let request = GovernanceEstablishmentRequestV1::human_approved(
        original.project.clone(),
        DeferredRevisionV1 {
            outcome_fingerprint: d.outcome_fingerprint,
            relation_fingerprint: d.relation_fingerprint,
        },
        7200,
        "engine-capture-g",
        "Approve the exact establishment.",
    )
    .unwrap();
    let prepared = sdk
        .prepare_project_governance_establishment(&request)
        .unwrap();
    assert!(matches!(
        sdk.establish_project_governance(prepared),
        ProjectGovernanceExecutionV1::Committed { .. }
    ));
    let basis = match sdk
        .resolve_current_project_governance(&selection, ADMISSION_GOVERNANCE_SCOPE_V1, None)
        .unwrap()
    {
        CurrentProjectGovernanceV1::Established {
            origin: EstablishedGovernanceOriginV1::FromDeferred { basis, .. },
        } => basis,
        other => panic!("expected G: {other:?}"),
    };
    let canonical: EstablishedFromDeferredBasisV3 =
        serde_json::from_value(serde_json::to_value(basis).unwrap()).unwrap();
    let bytes = canonical.canonical_json_bytes().unwrap();
    let expected = handbook_engine::DefinitionFingerprint::from_bytes(&bytes).to_string();
    let retained_root = root.keep();
    eprintln!(
        "exact G diagnostic root retained: {}",
        retained_root.display()
    );
    let actual = NativeLocalCheckAuthorityV1::observe_basis(&retained_root, &expected)
        .unwrap_or_else(|refusal| panic!("exact G capture refused: {refusal:?}"));
    assert_eq!(actual.relation_fingerprint, expected);
}

#[cfg(feature = "governance-test-support")]
#[test]
fn initial_anchor_gap_refuses_and_exact_preownership_fence_closes() {
    use handbook_contracts::project_admission_governance::{
        DeferralFaultBoundaryV2, GovernanceFaultBoundaryV1,
    };
    for deferred in [false, true] {
        for after_anchor in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let sdk = HandbookSdkV1::open(root.path());
            let request = if deferred {
                InitialProjectGovernanceV1::Deferred(
                    InitialDeferralRequestV1::human_approved("initial-fence-d", "Approve exact D.")
                        .unwrap(),
                )
            } else {
                InitialProjectGovernanceV1::Established(
                    InitialEstablishmentRequestV1::standalone(
                        "initial-fence-g",
                        7200,
                        "Approve exact G.",
                    )
                    .unwrap(),
                )
            };
            let prepared = sdk.prepare_initial_project_governance(&request).unwrap();
            let original = prepared.locator().clone();
            let fault = match (deferred, after_anchor) {
                (false, true) => GovernanceTestFaultV1::Initial(GovernanceFaultBoundaryV1::Anchor),
                (false, false) => {
                    GovernanceTestFaultV1::Initial(GovernanceFaultBoundaryV1::Identity)
                }
                (true, true) => GovernanceTestFaultV1::Deferred(DeferralFaultBoundaryV2::Anchor),
                (true, false) => GovernanceTestFaultV1::Deferred(DeferralFaultBoundaryV2::Identity),
            };
            let interrupted =
                sdk.initialize_project_governance_with_fault_for_testing(prepared, fault);
            assert!(
                matches!(interrupted, ProjectGovernanceExecutionV1::Uncertain { locator, .. } if locator == original)
            );
            let reopened = HandbookSdkV1::open(root.path());
            let first = reopened.resolve_project_governance_request(&original);
            if after_anchor {
                assert!(
                    matches!(first, ProjectGovernanceExecutionV1::Uncertain { ref locator, .. } if locator == &original)
                );
            } else {
                assert!(
                    matches!(
                        first,
                        ProjectGovernanceExecutionV1::NotCommitted {
                            delivery: GovernanceDeliveryV1::Replay,
                            ..
                        }
                    ),
                    "{first:?}"
                );
                assert_eq!(
                    HandbookSdkV1::open(root.path()).resolve_project_governance_request(&original),
                    first
                );
                let family = if deferred { "v2" } else { "v1" };
                let prefix = root
                    .path()
                    .join(format!(".handbook/admission-governance/{family}"));
                assert!(prefix.join("initial-noncommit.json").is_file());
                assert!(!prefix.join("initial-noncommit.prepared").exists());
                assert!(!prefix.join("initial-positive.started").exists());
                assert!(root
                    .path()
                    .join(".handbook-initialization-receipt.v1.json")
                    .is_file());
                assert!(HandbookSdkV1::open(root.path())
                    .prepare_initial_project_governance(&request)
                    .is_err());
            }
            let retained = root.keep();
            eprintln!("retained initial fence root: {}", retained.display());
        }
    }
}

#[cfg(feature = "governance-test-support")]
#[test]
fn initial_noncommit_process_child() {
    use handbook_contracts::project_admission_governance::DeferralFaultBoundaryV2;
    let Ok(root) = std::env::var("HANDBOOK_S06_INITIAL_FENCE_ROOT") else {
        return;
    };
    let locator = std::env::var("HANDBOOK_S06_INITIAL_FENCE_LOCATOR").unwrap();
    let ready =
        std::path::PathBuf::from(std::env::var("HANDBOOK_S06_INITIAL_FENCE_READY").unwrap());
    let release =
        std::path::PathBuf::from(std::env::var("HANDBOOK_S06_INITIAL_FENCE_RELEASE").unwrap());
    let sdk = HandbookSdkV1::open(root);
    let input =
        InitialDeferralRequestV1::human_approved("process-initial-fence", "Approve exact D.")
            .unwrap();
    let prepared = sdk
        .prepare_initial_project_governance(&InitialProjectGovernanceV1::Deferred(input))
        .unwrap();
    std::fs::write(locator, prepared.locator().canonical_json_bytes().unwrap()).unwrap();
    let _ = sdk.initialize_project_governance_with_fault_for_testing(
        prepared,
        GovernanceTestFaultV1::PauseDeferred(DeferralFaultBoundaryV2::Identity, ready, release),
    );
    panic!("initial fence child unexpectedly resumed");
}

#[cfg(feature = "governance-test-support")]
#[test]
fn killed_initial_preownership_consumes_exact_fence_and_replays() {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path().join("project");
    let sync = workspace.path().join("sync");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&sync).unwrap();
    let locator_path = sync.join("locator.json");
    let ready = sync.join("ready");
    let release = sync.join("release");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "initial_noncommit_process_child", "--nocapture"])
        .env("HANDBOOK_S06_INITIAL_FENCE_ROOT", &root)
        .env("HANDBOOK_S06_INITIAL_FENCE_LOCATOR", &locator_path)
        .env("HANDBOOK_S06_INITIAL_FENCE_READY", &ready)
        .env("HANDBOOK_S06_INITIAL_FENCE_RELEASE", &release)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let started = Instant::now();
    while !ready.exists() {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("child ended before initial fence: {status}");
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "child failed to reach the initial fence"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let prefix = root.join(".handbook/admission-governance/v2");
    let preimage = std::fs::read(prefix.join("initial-noncommit.prepared")).unwrap();
    assert!(!prefix.join("initial-positive.started").exists());
    child.kill().unwrap();
    let output = child.wait_with_output().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(output.status.signal(), Some(9));
    }
    assert!(!output.status.success());
    println!("interrupted initial child status: {}", output.status);
    println!("child stdout: {}", String::from_utf8_lossy(&output.stdout));
    eprintln!("child stderr: {}", String::from_utf8_lossy(&output.stderr));
    let locator =
        ProjectGovernanceLocatorV1::from_json_bytes(&std::fs::read(&locator_path).unwrap())
            .unwrap();
    let sdk = HandbookSdkV1::open(&root);
    let first = sdk.resolve_project_governance_request(&locator);
    assert!(
        matches!(
            first,
            ProjectGovernanceExecutionV1::NotCommitted {
                outcome: ProjectGovernanceNotCommittedV1::InitialDeferred(_),
                delivery: GovernanceDeliveryV1::Replay
            }
        ),
        "{first:?}"
    );
    assert_eq!(
        std::fs::read(prefix.join("initial-noncommit.json")).unwrap(),
        preimage
    );
    assert!(!prefix.join("initial-noncommit.prepared").exists());
    assert!(!prefix.join("initial-positive.started").exists());
    assert!(root
        .join(".handbook-initialization-receipt.v1.json")
        .is_file());
    assert_eq!(
        HandbookSdkV1::open(&root).resolve_project_governance_request(&locator),
        first
    );
    let new_input =
        InitialDeferralRequestV1::human_approved("process-initial-fence", "Approve exact D.")
            .unwrap();
    assert!(HandbookSdkV1::open(&root)
        .prepare_initial_project_governance(&InitialProjectGovernanceV1::Deferred(new_input))
        .is_err());
    let retained = workspace.keep();
    println!("retained initial process workspace: {}", retained.display());
}

#[allow(dead_code)]
mod local_contract_support;

mod s06_eval_qualification {
    use super::local_contract_support::*;
    use handbook_contracts::*;
    use handbook_dock::*;
    use handbook_engine::local_authority::local_evaluation::{
        local_evaluation_required_checkpoints_v1, LocalEvaluationFinalSetSourceV1,
    };
    use handbook_sdk::admission_governance::*;
    use handbook_sdk::local_evaluation::*;
    use handbook_sdk::local_setup::*;
    use handbook_sdk::HandbookSdkV1;
    use serde_json::{json, Value};
    const HORIZON: &str = "2098-01-01T00:00:00Z";

    fn on_stack(test: impl FnOnce() + Send + 'static) {
        std::thread::Builder::new()
            .stack_size(8 * 1024 * 1024)
            .spawn(test)
            .unwrap()
            .join()
            .unwrap();
    }

    fn read_paths() -> Vec<String> {
        [
            ".handbook-initialization-receipt.v1.json",
            ".handbook-initialization.lock",
            ".handbook-initialization.v1.json",
            ".handbook/**",
            "handbook-docks/**",
            "inputs/*",
        ]
        .map(str::to_owned)
        .to_vec()
    }

    fn engine_reach() -> LocalEvaluationPathReachV1 {
        LocalEvaluationPathReachV1 {
            owner_write_paths: [
                ".handbook/local-operating/local-evaluation-v1",
                ".handbook/state/contracts",
                ".handbook/state/dock",
                ".handbook/state/locks",
            ]
            .map(str::to_owned)
            .to_vec(),
            input_paths: read_paths(),
        }
    }

    fn dock_reach() -> DockLocalEvaluationReachV1 {
        DockLocalEvaluationReachV1 {
            read_paths: vec![".handbook/**".into(), "handbook-docks/**".into()],
            write_subtrees: vec![
                ".handbook/state/dock/**".into(),
                ".handbook/state/locks/**".into(),
            ],
        }
    }

    enum NativeFixtureDirectory {
        Temporary(tempfile::TempDir),
        Retained(std::path::PathBuf),
    }

    fn retain_native_fixture() -> bool {
        std::env::var_os("HANDBOOK_NATIVE_FIXTURE_RETAIN").as_deref()
            == Some(std::ffi::OsStr::new("1"))
    }

    impl NativeFixtureDirectory {
        fn new() -> Self {
            let directory = match std::env::var_os("HANDBOOK_NATIVE_FIXTURE_PARENT") {
                Some(parent) => tempfile::tempdir_in(parent).unwrap(),
                None => tempfile::tempdir().unwrap(),
            };
            Self::Temporary(directory)
        }

        fn retained(path: std::path::PathBuf) -> Self {
            assert!(path.is_absolute() && path.is_dir());
            Self::Retained(path)
        }

        fn path(&self) -> &std::path::Path {
            match self {
                Self::Temporary(directory) => directory.path(),
                Self::Retained(path) => path,
            }
        }
    }

    impl Drop for NativeFixtureDirectory {
        fn drop(&mut self) {
            if std::thread::panicking() || retain_native_fixture() {
                if let Self::Temporary(directory) = self {
                    directory.disable_cleanup(true);
                }
                eprintln!(
                    "native fixture retained at original physical path: {}",
                    self.path().display()
                );
            }
        }
    }

    struct Fixture {
        root: NativeFixtureDirectory,
        sdk: HandbookSdkV1,
        initial: LocalInitialSetupLocatorV1,
        definition: LocalContractDefinitionV3,
        authority: LocalEvaluationAuthorityLocatorV1,
        set_sources:
            std::cell::RefCell<std::collections::BTreeMap<String, LocalEvaluationFinalSetSourceV1>>,
        checkpoint_artifacts: NativeFixtureDirectory,
    }

    impl Fixture {
        fn from_public_handoff(path: &std::path::Path) -> Self {
            let bytes = std::fs::read(path).unwrap();
            let handoff: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(serde_json_canonicalizer::to_vec(&handoff).unwrap(), bytes);
            let root = NativeFixtureDirectory::retained(
                handoff["repository_path"].as_str().unwrap().into(),
            );
            let sdk = HandbookSdkV1::open(root.path());
            Self {
                root,
                sdk,
                initial: serde_json::from_value(handoff["initial"].clone()).unwrap(),
                definition: serde_json::from_value(handoff["definition"].clone()).unwrap(),
                authority: serde_json::from_value(handoff["authority"].clone()).unwrap(),
                set_sources: std::cell::RefCell::new(std::collections::BTreeMap::new()),
                checkpoint_artifacts: NativeFixtureDirectory::retained(
                    path.parent().unwrap().into(),
                ),
            }
        }

        fn new() -> Self {
            Self::new_with_content(supplied_validation_content())
        }

        fn new_with_content(content: Value) -> Self {
            Self::new_with_applicability(content, None)
        }

        fn new_with_applicability(content: Value, _subject_role: Option<&str>) -> Self {
            eprintln!("native fixture: initial setup");
            let root = NativeFixtureDirectory::new();
            let sdk = HandbookSdkV1::open(root.path());
            let mut input = supplied_initial_request();
            input.terms.allowed_paths.extend([
                ".handbook/local-operating/local-evaluation-v1/**".into(),
                ".handbook/state/locks/**".into(),
            ]);
            input.terms.allowed_paths.sort();
            input.terms.allowed_input_paths = read_paths();
            input.terms.approved_content_fingerprint =
                input.terms.fingerprint_approved_content().unwrap();
            let prepared = sdk.prepare_local_initial_setup(&input).unwrap();
            let initial = prepared.locator().clone();
            let established = sdk.establish_local_initial_setup(prepared);
            assert!(established.stopped.is_none(), "{established:?}");
            let original = established.terms.unwrap().outcome.unwrap();
            let mut terms = supplied_successor_terms(&initial, &original.outcome_fingerprint);
            terms.allowed_paths = initial.terms.terms.allowed_paths.clone();
            terms.allowed_input_paths = read_paths();
            terms.approved_content_fingerprint = terms.fingerprint_approved_content().unwrap();
            let prepared = sdk.prepare_local_check_terms(&initial, terms).unwrap();
            let check = prepared.locator().clone();
            let established = sdk.adopt_local_check_terms(prepared);
            let original = established
                .outcome
                .unwrap_or_else(|| panic!("{:?}", established.refusal));
            eprintln!("native fixture: exact definition and lifecycle");
            let (original_intrinsic, stack) = supplied_definition_with_version(
                LocalPermittedUseV2::DecisionSeekingEligible,
                3600,
                author_authority(&original),
                GateEffectV1::Required,
                "2.0.0",
            );
            let document = LocalSchemaDocumentV2::new(
                content["root_document"].as_str().unwrap().into(),
                content["documents"][0]["schema"].clone(),
            )
            .unwrap();
            let root_schema = ExactBindingV1::new(
                ExactRefV1::parse(content["root_schema"]["ref"].as_str().unwrap()).unwrap(),
                document.document_fingerprint.clone(),
            );
            let mut dependencies = original_intrinsic.dependencies().clone();
            dependencies.schema_closure =
                LocalSchemaClosureV2::new(root_schema, document.path.clone(), vec![document])
                    .unwrap();
            let semantic_definition = original_intrinsic.semantic_definition().clone();
            let intrinsic = LocalContractDefinitionV2::new(
                LocalContractDefinitionInputV2 {
                    semantic_definition,
                    permitted_use: original_intrinsic.permitted_use(),
                    dependencies,
                },
                &stack,
            )
            .unwrap();
            let definition = LocalContractDefinitionV3::new(
                LocalContractDefinitionInputV3 {
                    dependencies: LocalDefinitionDependenciesV3::new(
                        intrinsic.dependencies().clone(),
                    )
                    .unwrap(),
                    intrinsic_definition: intrinsic,
                },
                &stack,
            )
            .unwrap();
            let prepared = sdk
                .prepare_local_evaluation_definition(&initial, &check, definition.clone(), &stack)
                .unwrap();
            sdk.append_local_evaluation_definition(&check, prepared, now(), "native-full-author")
                .unwrap();
            for (state, review, key) in [
            (LifecycleStateV1::ReviewReady, None, "native-full-review-ready"),
            (
                LifecycleStateV1::Locked,
                Some(LocalReviewInputV3 {
                    definition: definition.binding(),
                    closure_fingerprint: definition.closure_fingerprint().clone(),
                    permitted_use: definition.permitted_use(),
                    author_participant_ref: "packet2.author".into(),
                    reviewer_participant_ref: "packet2.reviewer".into(),
                    reviewer_actor_ref: "packet2.reviewer".into(),
                    decision: LocalReviewDecisionV2::Approve,
                    source_ref: "review.packet3.illustrative-exact-full-closure".into(),
                    outcome_text: "Illustrative distinct review of this exact full definition and native source, one attempt, finite set, final currentness and advisory truth policies.".into(),
                    semantic_time: now(),
                }),
                "native-full-review",
            ),
            (LifecycleStateV1::Active, None, "native-full-active"),
        ] {
            let head = sdk.current_local_evaluation_lifecycle(&definition.binding()).unwrap();
            let prepared = sdk.prepare_local_evaluation_lifecycle(
                &initial,
                &definition.binding(),
                LocalLifecycleTransitionInputV3 {
                    expected_lifecycle_fingerprint: head.lifecycle_fingerprint().clone(),
                    to_state: state,
                    review: review.clone(),
                    reason: "Supplied test participant requests this exact lifecycle edge.".into(),
                },
            ).unwrap();
            let (actor, participant, time) = review.map(|r| (r.reviewer_actor_ref, r.reviewer_participant_ref, r.semantic_time))
                .unwrap_or_else(|| ("packet2.author".into(), "packet2.author".into(), now()));
            sdk.transition_local_evaluation_lifecycle(&check, prepared, actor, participant, time, key).unwrap();
        }
            let mut terms = LocalEvaluationTermsV1 {
            request_key: "native-full-evaluation-terms".into(),
            rule_ref: LOCAL_EVALUATION_RULE_V1.into(),
            principal: initial.terms.terms.principal.clone(),
            agent: initial.terms.terms.agent.clone(),
            delegation: "Perform the complete exact captured advisory evaluation.".into(),
            instruction: "Form, authorize, assess, attempt once, admit, close and retain the exact local evaluation.".into(),
            approval_source_ref: "decision.packet3.illustrative-full-terms".into(),
            human_approval_asserted: true,
            approved_content_fingerprint: String::new(),
            expected_predecessor_fingerprint: original.outcome_fingerprint,
            expected_charter_fingerprint: initial.charter.canonical_fingerprint.clone(),
            ceiling: initial.terms.terms.ceiling.clone(),
            constraint_inputs: initial.terms.terms.constraint_inputs.clone(),
            allowed_paths: initial.terms.terms.allowed_paths.clone(),
            allowed_input_paths: read_paths(),
            allowed_use_intents: vec![LocalEvaluationUseIntentV1::DecisionSeeking, LocalEvaluationUseIntentV1::Diagnostic],
            required_checkpoints: local_evaluation_required_checkpoints_v1(),
            retention_until_utc: "2099-01-01T00:00:00Z".into(),
            revocation_principal: initial.terms.terms.revocation_principal.clone(),
        };
            terms.approved_content_fingerprint = terms.fingerprint_approved_content().unwrap();
            let prepared = sdk
                .prepare_local_evaluation_terms(
                    &check,
                    terms,
                    sdk.observe_local_check_basis(&initial).unwrap(),
                )
                .unwrap();
            let authority = prepared.locator().clone();
            let adopted = sdk.adopt_local_evaluation_terms(prepared);
            assert!(adopted.outcome.is_some(), "{adopted:?}");
            eprintln!("native fixture: evaluation terms adopted");
            let checkpoint_artifacts = NativeFixtureDirectory::new();
            std::fs::write(
            checkpoint_artifacts.path().join("native-fixture-handoff.json"),
            serde_json_canonicalizer::to_vec(&json!({
                "repository_path":root.path(),"initial":initial,"definition":definition,"authority":authority
            })).unwrap(),
        ).unwrap();
            if retain_native_fixture() {
                let capture = checkpoint_artifacts
                    .path()
                    .join("native-closed-results.jsonl");
                std::fs::File::create(&capture).unwrap();
                eprintln!(
                    "native fixture root: {}; handoff: {}; formed records: {}; closed results: {}",
                    root.path().display(),
                    checkpoint_artifacts
                        .path()
                        .join("native-fixture-handoff.json")
                        .display(),
                    checkpoint_artifacts.path().display(),
                    capture.display()
                );
            }
            Self {
                root,
                sdk,
                initial,
                definition,
                authority,
                set_sources: std::cell::RefCell::new(std::collections::BTreeMap::new()),
                checkpoint_artifacts,
            }
        }

        fn form(
            &self,
            key: &str,
            content: Value,
            requested: ResolutionEnvelopeV1,
            intent: LocalEvaluationUseIntentV1,
        ) -> Formed {
            let manifest = production_manifest();
            let role = &manifest.supported_inputs()[0];
            let capture = DockInlineJsonInputV1::new(
                role.role().clone(),
                role.media_type(),
                role.schema().clone(),
                content,
            )
            .unwrap();
            let subject = capture.captured_evaluation_subject_v1().unwrap();
            let requested_reach = reach_for(&self.authority, &requested);
            let formation = LocalEvaluationFormationRequestV1 {
                subject_ref: subject.subject().reference().into(),
                subject_fingerprint: subject.subject().fingerprint().as_str().into(),
                scope_fingerprint: value_fingerprint(
                    &json!({"scope":"the exact one captured order"}),
                ),
                objective:
                    "Does the exact captured order conform to its exact offline schema closure?"
                        .into(),
                use_intent: intent,
                requested_reach,
                reach: engine_reach(),
                retention_until_utc: HORIZON.into(),
            };
            let prepared = self
                .sdk
                .prepare_local_evaluation(
                    &self.initial,
                    &self.authority,
                    LocalEvaluationPrepareInputV3 {
                        request_key: key.into(),
                        contract: self.definition.binding(),
                        expected_lifecycle_fingerprint: self
                            .sdk
                            .current_local_evaluation_lifecycle(&self.definition.binding())
                            .unwrap()
                            .lifecycle_fingerprint()
                            .clone(),
                        subject,
                        case: capture
                            .captured_evaluation_case_v1(id("case.schema-conformance"))
                            .unwrap(),
                        requested_resolution: requested,
                        formation: formation.clone(),
                    },
                )
                .unwrap();
            let snapshot = self
                .sdk
                .form_local_evaluation(&self.authority, prepared)
                .unwrap();
            assert!(snapshot.run.is_local_evaluation_v3());
            let request = snapshot.authorization_request(
                LocalEvaluationEnvelopeV1::local(
                    &snapshot.purpose.subject_ref,
                    snapshot.plan.selections[0].requested_reach.clone(),
                    &self.authority.terms,
                ),
                engine_reach(),
            );
            let issuance = self
                .sdk
                .local_evaluation_authorization_locator(&self.authority, &request)
                .unwrap();
            let issued = self
                .sdk
                .issue_local_evaluation_authorization(&self.authority, &request);
            assert!(issued.binding.is_some(), "{issued:?}");
            let process_request = (snapshot.run.requested_resolution()
                == manifest.resolution_ceiling())
            .then(|| process_request(&snapshot, capture));
            std::fs::write(
            self.checkpoint_artifacts.path().join(format!("formed-{key}.json")),
            serde_json_canonicalizer::to_vec(&json!({
                "formation":formation,"snapshot":snapshot,"request":request,"issuance":issuance,"process_request":process_request
            })).unwrap(),
        ).unwrap();
            Formed {
                formation,
                snapshot,
                request,
                issuance,
                process_request,
            }
        }

        fn session<'a>(&'a self, formed: &'a Formed) -> LocalEvaluationSessionV1<'a> {
            LocalEvaluationSessionV1 {
                initial: &self.initial,
                authority: &self.authority,
                original_issuance: &formed.issuance,
                authorization_request: &formed.request,
                evaluation: &formed.snapshot.locator,
            }
        }

        fn assess(&self, formed: &Formed) -> LocalEvaluationSnapshotV3 {
            let capability = self
                .sdk
                .observe_local_evaluation_capability(
                    &self.initial,
                    &self.authority,
                    &formed.formation,
                    &dock_reach(),
                )
                .unwrap();
            self.sdk
                .assess_local_evaluation(&self.session(formed), &capability, &dock_reach())
                .unwrap()
        }
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Formed {
        formation: LocalEvaluationFormationRequestV1,
        snapshot: LocalEvaluationSnapshotV3,
        request: LocalEvaluationAuthorizationRequestV1,
        issuance: LocalEvaluationBindingLocatorV1,
        process_request: Option<DockProcessRequestV1>,
    }

    fn now() -> SemanticTimeV1 {
        SemanticTimeV1::owner_observation_now_v1().unwrap()
    }

    fn reach_for(
        authority: &LocalEvaluationAuthorityLocatorV1,
        resolution: &ResolutionEnvelopeV1,
    ) -> LocalEvaluationReachV1 {
        let mut reach = LocalEvaluationReachV1::selected(&authority.terms.ceiling).unwrap();
        let value = serde_json::to_value(resolution).unwrap();
        for (index, (field, prefix)) in [
            ("scope_horizon", "resolution.scope."),
            ("detail_resolution", "resolution.detail."),
            ("temporal_horizon", "resolution.time."),
            ("authority_horizon", "resolution.authority."),
            ("memory_horizon", "resolution.memory."),
            ("validation_horizon", "resolution.validation."),
        ]
        .into_iter()
        .enumerate()
        {
            reach.dimensions[index] = value[field]
                .as_str()
                .unwrap()
                .strip_prefix(prefix)
                .unwrap()
                .replace('-', "_");
        }
        reach.validate().unwrap();
        reach
    }

    fn process_request(
        snapshot: &LocalEvaluationSnapshotV3,
        capture: DockInlineJsonInputV1,
    ) -> DockProcessRequestV1 {
        let manifest = production_manifest();
        let run = &snapshot.run;
        DockProcessRequestV1::new(
            &manifest,
            DockProcessRequestInputV1 {
                run: DockEvaluationRunBindingV1::new(DockEvaluationRunBindingInputV1 {
                    evaluation_run: ContentAddressedBindingV1::new(
                        run.evaluation_run_ref(),
                        run.evaluation_run_fingerprint().clone(),
                    )
                    .unwrap(),
                    evaluation_lifecycle_basis: run.evaluation_lifecycle_basis().clone(),
                    contract: run.contract(),
                    claim_ids: run.claims().iter().map(|c| c.claim_id().clone()).collect(),
                    subject: run.subject().clone(),
                    cases: run.cases().to_vec(),
                    requested_resolution: run.requested_resolution().clone(),
                    semantic_time_utc: run.owner_currentness().semantic_time_utc().clone(),
                    lifecycle_head_fingerprint: run
                        .owner_currentness()
                        .lifecycle_head_fingerprint()
                        .clone(),
                })
                .unwrap(),
                requested_evidence_kinds: vec![id("handbook.evidence.schema-conformance")],
                inputs: vec![capture],
                effective_limits: manifest.limits().clone(),
            },
        )
        .unwrap()
    }

    fn finish(fixture: &Fixture, formed: &Formed) -> LocalEvaluationResultV3 {
        let session = fixture.session(formed);
        fixture
            .sdk
            .admit_local_evaluation_origin(&session, &dock_reach(), "native-origin-admission")
            .unwrap();
        fixture
            .sdk
            .seal_local_evaluation_frontier(&session)
            .unwrap();
        fixture.sdk.close_local_evaluation_set(&session).unwrap();
        let source = ContractOwnerRepositoryV1::open_existing_for_local_use_v3(fixture.root.path())
            .unwrap()
            .local_evaluation_final_set_source_v3(&formed.snapshot.locator)
            .unwrap();
        fixture
            .set_sources
            .borrow_mut()
            .insert(formed.snapshot.locator.request_key.clone(), source);
        let result = fixture
            .sdk
            .close_local_evaluation_result(&session)
            .unwrap()
            .result
            .unwrap();
        if retain_native_fixture() {
            use std::io::Write;
            let mut bytes = serde_json_canonicalizer::to_vec(&formed.snapshot.locator).unwrap();
            bytes.push(b'\n');
            bytes.extend(result.canonical_json_bytes().unwrap());
            bytes.push(b'\n');
            std::fs::OpenOptions::new()
                .append(true)
                .open(
                    fixture
                        .checkpoint_artifacts
                        .path()
                        .join("native-closed-results.jsonl"),
                )
                .unwrap()
                .write_all(&bytes)
                .unwrap();
        }
        result
    }

    #[test]
    fn native_nonaltering_first_formation_to_closed_result_and_governance_drift() {
        on_stack(|| {
            let _package = InstalledProductionPackage::install();
            let fixture = Fixture::new();
            let old_basis = fixture
                .sdk
                .observe_local_check_basis(&fixture.initial)
                .unwrap();
            let first = fixture.form(
                "s06-first-formation",
                supplied_validation_content(),
                production_manifest().resolution_ceiling().clone(),
                LocalEvaluationUseIntentV1::DecisionSeeking,
            );
            eprintln!("s06 qualification: formation and authorization complete");
            assert_eq!(
                fixture.assess(&first).stage,
                LocalEvaluationStageV3::Attemptable
            );
            eprintln!("s06 qualification: assessment complete");
            let session = fixture.session(&first);
            fixture
                .sdk
                .commit_local_evaluation_collection(&session)
                .unwrap();
            eprintln!("s06 qualification: collection committed");
            let outcome = fixture
                .sdk
                .execute_local_evaluation_once(
                    &session,
                    first.process_request.as_ref().unwrap(),
                    &dock_reach(),
                    &DockCancellationV1::new(),
                )
                .unwrap();
            let terminal = match outcome {
                DockLocalEvaluationAttemptOutcomeV1::Terminal {
                    terminal,
                    replayed: false,
                    ..
                } => terminal,
                other => panic!("first native attempt did not commit: {other:?}"),
            };
            assert_eq!(terminal.kind, "completed");
            assert_eq!(terminal.candidates.len(), 1);
            eprintln!("s06 qualification: native execution complete");
            match fixture
                .sdk
                .execute_local_evaluation_once(
                    &session,
                    first.process_request.as_ref().unwrap(),
                    &dock_reach(),
                    &DockCancellationV1::new(),
                )
                .unwrap()
            {
                DockLocalEvaluationAttemptOutcomeV1::Terminal {
                    terminal: replayed,
                    replayed: true,
                    ..
                } => assert_eq!(
                    serde_json_canonicalizer::to_vec(&replayed).unwrap(),
                    serde_json_canonicalizer::to_vec(&terminal).unwrap()
                ),
                other => panic!("exact native replay unavailable: {other:?}"),
            }
            let result = finish(&fixture, &first);
            assert_eq!(result.gate, LocalEvaluationGateV3::Pass);
            assert_eq!(result.evidence_set.members.len(), 1);
            eprintln!("s06 qualification: result closed");
            let reopened = HandbookSdkV1::open(fixture.root.path());
            let history = reopened
                .read_local_evaluation_history(&first.snapshot.locator)
                .unwrap();
            assert_eq!(history.result, result);
            assert!(history.exact_replay_available);
            assert_eq!(
                reopened
                    .close_local_evaluation_result(&fixture.session(&first))
                    .unwrap()
                    .result,
                Some(result.clone())
            );
            eprintln!("s06 qualification: original reopened and replayed");

            let selection = GovernanceProjectSelectionV1::InitiallyDeferred(
                fixture.initial.deferral.project.clone(),
            );
            let d = match reopened
                .resolve_current_project_governance(&selection, ADMISSION_GOVERNANCE_SCOPE_V1, None)
                .unwrap()
            {
                CurrentProjectGovernanceV1::Deferred { basis, .. } => basis,
                other => panic!("expected D: {other:?}"),
            };
            let request = GovernanceEstablishmentRequestV1::human_approved(
                fixture.initial.deferral.project.clone(),
                DeferredRevisionV1 {
                    outcome_fingerprint: d.outcome_fingerprint,
                    relation_fingerprint: d.relation_fingerprint,
                },
                7200,
                "s06-native-governance-g",
                "Approve the exact governance transition.",
            )
            .unwrap();
            let prepared = reopened
                .prepare_project_governance_establishment(&request)
                .unwrap();
            let g_locator = prepared.locator().clone();
            assert!(matches!(
                reopened.establish_project_governance(prepared),
                ProjectGovernanceExecutionV1::Committed {
                    outcome: ProjectGovernanceCommittedV1::EstablishedFromDeferred(_),
                    ..
                }
            ));
            let g_basis = reopened
                .observe_local_check_basis(&fixture.initial)
                .unwrap();
            assert_ne!(old_basis, g_basis);
            assert!(matches!(
                reopened.resolve_project_governance_request(&g_locator),
                ProjectGovernanceExecutionV1::Committed {
                    delivery: GovernanceDeliveryV1::Replay,
                    ..
                }
            ));
            let fresh = fixture.form(
                "s06-fresh-g-admission",
                supplied_validation_content(),
                production_manifest().resolution_ceiling().clone(),
                LocalEvaluationUseIntentV1::DecisionSeeking,
            );
            assert_eq!(
                fixture.assess(&fresh).stage,
                LocalEvaluationStageV3::Attemptable
            );
            eprintln!("s06 qualification: fresh G admission complete");
            let current = reopened
                .read_local_evaluation_terms_history(&fixture.authority)
                .outcome
                .unwrap();
            reopened
                .revoke_local_evaluation_terms(
                    &fixture.authority,
                    &LocalRevokeRequestV1 {
                        request_key: "s06-evaluation-revoke".into(),
                        expected_current_fingerprint: current.outcome_fingerprint,
                        principal: fixture.authority.terms.revocation_principal.clone(),
                        source_ref: "decision.s06.actual-revoke".into(),
                        instruction: "Revoke exact evaluation permission.".into(),
                    },
                    &engine_reach(),
                )
                .unwrap();
            assert!(reopened
                .observe_local_evaluation_capability(
                    &fixture.initial,
                    &fixture.authority,
                    &fresh.formation,
                    &dock_reach()
                )
                .is_err());
            assert_eq!(
                reopened
                    .close_local_evaluation_result(&fixture.session(&first))
                    .unwrap()
                    .result,
                Some(result.clone())
            );
            let history = reopened
                .read_local_evaluation_history(&first.snapshot.locator)
                .unwrap();
            assert_eq!(history.result, result);
            assert!(history.exact_replay_available);
            eprintln!("s06 qualification: revocation and historical replay complete");
        });
    }

    #[test]
    #[ignore = "requires the named retained qualification handoff"]
    fn native_same_root_continuation_fresh_g_revoke_and_closed_history() {
        on_stack(|| {
            let _package = InstalledProductionPackage::install();
            let handoff = std::path::PathBuf::from(
                std::env::var_os("HANDBOOK_S06_CONTINUATION_HANDOFF").unwrap(),
            );
            let fixture = Fixture::from_public_handoff(&handoff);
            let formed: Formed = serde_json::from_slice(
                &std::fs::read(
                    fixture
                        .checkpoint_artifacts
                        .path()
                        .join("formed-s06-first-formation.json"),
                )
                .unwrap(),
            )
            .unwrap();
            let closed = std::fs::read(
                fixture
                    .checkpoint_artifacts
                    .path()
                    .join("native-closed-results.jsonl"),
            )
            .unwrap();
            let lines: Vec<&[u8]> = closed
                .split(|b| *b == b'\n')
                .filter(|line| !line.is_empty())
                .collect();
            assert_eq!(lines.len(), 2);
            assert_eq!(
                serde_json_canonicalizer::to_vec(&formed.snapshot.locator).unwrap(),
                lines[0]
            );
            let saved_result: LocalEvaluationResultV3 = serde_json::from_slice(lines[1]).unwrap();
            assert_eq!(saved_result.canonical_json_bytes().unwrap(), lines[1]);
            let reopened = HandbookSdkV1::open(fixture.root.path());
            let history = reopened
                .read_local_evaluation_history(&formed.snapshot.locator)
                .unwrap();
            assert_eq!(history.result, saved_result);
            assert!(history.exact_replay_available);
            assert_eq!(
                reopened
                    .close_local_evaluation_result(&fixture.session(&formed))
                    .unwrap()
                    .result,
                Some(saved_result.clone())
            );
            eprintln!("s06 continuation: saved original and closed result revalidated");
            let selection = GovernanceProjectSelectionV1::InitiallyDeferred(
                fixture.initial.deferral.project.clone(),
            );
            let current = reopened
                .resolve_current_project_governance(&selection, ADMISSION_GOVERNANCE_SCOPE_V1, None)
                .unwrap();
            assert!(matches!(
                current,
                CurrentProjectGovernanceV1::Established {
                    origin: EstablishedGovernanceOriginV1::FromDeferred { .. }
                }
            ));
            let fresh_basis = reopened
                .observe_local_check_basis(&fixture.initial)
                .unwrap();
            let fresh = fixture.form(
                "s06-fresh-g-admission",
                supplied_validation_content(),
                production_manifest().resolution_ceiling().clone(),
                LocalEvaluationUseIntentV1::DecisionSeeking,
            );
            assert_eq!(
                fixture.assess(&fresh).stage,
                LocalEvaluationStageV3::Attemptable
            );
            eprintln!("s06 continuation: fresh G admission complete");
            let current_terms = reopened
                .read_local_evaluation_terms_history(&fixture.authority)
                .outcome
                .unwrap();
            reopened
                .revoke_local_evaluation_terms(
                    &fixture.authority,
                    &LocalRevokeRequestV1 {
                        request_key: "s06-evaluation-revoke".into(),
                        expected_current_fingerprint: current_terms.outcome_fingerprint,
                        principal: fixture.authority.terms.revocation_principal.clone(),
                        source_ref: "decision.s06.actual-revoke".into(),
                        instruction: "Revoke exact evaluation permission.".into(),
                    },
                    &engine_reach(),
                )
                .unwrap();
            assert!(reopened
                .observe_local_evaluation_capability(
                    &fixture.initial,
                    &fixture.authority,
                    &fresh.formation,
                    &dock_reach()
                )
                .is_err());
            assert_eq!(
                reopened
                    .close_local_evaluation_result(&fixture.session(&formed))
                    .unwrap()
                    .result,
                Some(saved_result.clone())
            );
            let history = reopened
                .read_local_evaluation_history(&formed.snapshot.locator)
                .unwrap();
            assert_eq!(history.result, saved_result);
            assert!(history.exact_replay_available);
            std::fs::write(
                fixture
                    .checkpoint_artifacts
                    .path()
                    .join("s06-continuation-result.json"),
                serde_json_canonicalizer::to_vec(&json!({"fresh_basis":fresh_basis,
                "fresh_locator":fresh.snapshot.locator,"original_result":saved_result}))
                .unwrap(),
            )
            .unwrap();
            eprintln!("s06 continuation: actual revocation and exact original replay complete");
        });
    }
}

#[test]
fn exact_g_changed_key_content_stale_predecessor_and_wrong_root_refuse() {
    let workspace = tempfile::tempdir().unwrap().keep();
    eprintln!("retained G refusal workspace: {}", workspace.display());
    let root = workspace.join("project");
    let other = workspace.join("other");
    let saved = workspace.join("saved");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&other).unwrap();
    std::fs::create_dir(&saved).unwrap();
    let sdk = HandbookSdkV1::open(&root);
    let input = InitialDeferralRequestV1::human_approved(
        "g-refusal-initial",
        "Approve the exact deferral.",
    )
    .unwrap();
    let prepared = sdk
        .prepare_initial_project_governance(&InitialProjectGovernanceV1::Deferred(input))
        .unwrap();
    let d_locator = prepared.locator().clone();
    assert!(matches!(
        sdk.initialize_project_governance(prepared),
        ProjectGovernanceExecutionV1::Committed { .. }
    ));
    let ProjectGovernanceLocatorV1::InitializeDeferred(initial) = &d_locator else {
        panic!("D locator required")
    };
    let selection = GovernanceProjectSelectionV1::InitiallyDeferred(initial.project.clone());
    let d_state = sdk
        .resolve_current_project_governance(&selection, ADMISSION_GOVERNANCE_SCOPE_V1, None)
        .unwrap();
    let d = match &d_state {
        CurrentProjectGovernanceV1::Deferred { basis, .. } => basis,
        other => panic!("{other:?}"),
    };
    let expected = DeferredRevisionV1 {
        outcome_fingerprint: d.outcome_fingerprint.clone(),
        relation_fingerprint: d.relation_fingerprint.clone(),
    };
    let mut stale = expected.clone();
    stale.relation_fingerprint =
        handbook_contracts::FingerprintV1::parse(&format!("sha256:{}", "0".repeat(64))).unwrap();
    let stale_request = GovernanceEstablishmentRequestV1::human_approved(
        initial.project.clone(),
        stale,
        7200,
        "g-refusal-stale",
        "Approve the exact stale input.",
    )
    .unwrap();
    assert!(sdk
        .prepare_project_governance_establishment(&stale_request)
        .is_err());
    assert!(sdk
        .resolve_current_project_governance(&selection, "contracts.unsupported/root", None)
        .is_err());
    assert_eq!(
        sdk.resolve_current_project_governance(&selection, ADMISSION_GOVERNANCE_SCOPE_V1, None)
            .unwrap(),
        d_state
    );
    let first = GovernanceEstablishmentRequestV1::human_approved(
        initial.project.clone(),
        expected.clone(),
        7200,
        "g-refusal-same-key",
        "Approve exact first terms.",
    )
    .unwrap();
    let changed = GovernanceEstablishmentRequestV1::human_approved(
        initial.project.clone(),
        expected.clone(),
        3600,
        "g-refusal-same-key",
        "Approve different terms.",
    )
    .unwrap();
    let first_prepared = sdk
        .prepare_project_governance_establishment(&first)
        .unwrap();
    let first_locator = first_prepared.locator().clone();
    let changed_prepared = sdk
        .prepare_project_governance_establishment(&changed)
        .unwrap();
    let changed_locator = changed_prepared.locator().clone();
    assert_ne!(first_locator, changed_locator);
    std::fs::write(
        saved.join("initial-locator.json"),
        d_locator.canonical_json_bytes().unwrap(),
    )
    .unwrap();
    std::fs::write(
        saved.join("first-locator.json"),
        first_locator.canonical_json_bytes().unwrap(),
    )
    .unwrap();
    std::fs::write(
        saved.join("changed-locator.json"),
        changed_locator.canonical_json_bytes().unwrap(),
    )
    .unwrap();
    let committed = sdk.establish_project_governance(first_prepared);
    let outcome = match &committed {
        ProjectGovernanceExecutionV1::Committed {
            outcome,
            delivery: GovernanceDeliveryV1::Original,
        } => outcome.clone(),
        other => panic!("{other:?}"),
    };
    assert!(matches!(
        sdk.establish_project_governance(changed_prepared),
        ProjectGovernanceExecutionV1::Refused { .. }
    ));
    assert!(matches!(
        sdk.resolve_project_governance_request(&changed_locator),
        ProjectGovernanceExecutionV1::Refused { .. }
    ));
    assert!(
        matches!(sdk.resolve_project_governance_request(&first_locator),
        ProjectGovernanceExecutionV1::Committed { outcome: replay, delivery:GovernanceDeliveryV1::Replay } if replay == outcome)
    );
    let wrong = HandbookSdkV1::open(&other).resolve_project_governance_request(&first_locator);
    assert!(!matches!(
        wrong,
        ProjectGovernanceExecutionV1::Committed { .. }
    ));
    assert!(!other.join(".handbook").exists());
    assert!(sdk
        .resolve_current_project_governance(
            &selection,
            ADMISSION_GOVERNANCE_SCOPE_V1,
            Some(&ExpectedCurrentGovernanceV1::Deferred(expected))
        )
        .is_err());
    let current = sdk
        .resolve_current_project_governance(&selection, ADMISSION_GOVERNANCE_SCOPE_V1, None)
        .unwrap();
    assert!(matches!(
        current,
        CurrentProjectGovernanceV1::Established {
            origin: EstablishedGovernanceOriginV1::FromDeferred { .. }
        }
    ));
    std::fs::write(
        saved.join("committed.json"),
        serde_json_canonicalizer::to_vec(&committed).unwrap(),
    )
    .unwrap();
    std::fs::write(
        saved.join("current.json"),
        serde_json_canonicalizer::to_vec(&current).unwrap(),
    )
    .unwrap();
    std::fs::write(
        saved.join("wrong-root-result.json"),
        serde_json_canonicalizer::to_vec(&wrong).unwrap(),
    )
    .unwrap();
}
#[cfg(feature = "governance-test-support")]
#[allow(dead_code)]
mod work_state_support;

#[cfg(feature = "governance-test-support")]
mod s06_integrated_contention {
    use super::work_state_support::{establish_initial, ordinary_scope, supplied_successor_terms};
    use super::*;
    use handbook_contracts::project_admission_governance::EstablishmentFaultBoundaryV3;
    use handbook_engine::retained_database::{open_governance_database, MaintenanceBudget};
    use handbook_engine::work_state::{
        NativeWorkStateV1, WorkWriteBoundaryV1, WORK_STATE_FULL_OWNER_REACH_V1,
    };
    use handbook_engine::RepositoryInitializationGuardV1;
    use handbook_sdk::local_check::*;
    use handbook_sdk::work_state::*;
    use std::sync::{mpsc, Arc, Barrier};

    #[test]
    fn sdk_governance_work_pin_readers_and_maintenance_share_one_retained_root() {
        let workspace = tempfile::tempdir().unwrap().keep();
        eprintln!(
            "retained integrated contention workspace: {}",
            workspace.display()
        );
        let root = workspace.join("project");
        let saved = workspace.join("saved");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&saved).unwrap();
        let sdk = HandbookSdkV1::open(&root);
        let initial = establish_initial(&sdk);
        std::fs::write(
            saved.join("initial-locator.json"),
            initial.canonical_json_bytes().unwrap(),
        )
        .unwrap();
        let initial_original = sdk
            .resolve_local_initial_setup_request(&initial)
            .unwrap()
            .terms
            .unwrap()
            .outcome
            .unwrap();
        let prepared_check = sdk
            .prepare_local_check_terms(
                &initial,
                supplied_successor_terms(&initial, &initial_original.outcome_fingerprint),
            )
            .unwrap();
        let check = prepared_check.locator().clone();
        assert!(sdk
            .adopt_local_check_terms(prepared_check)
            .outcome
            .is_some());
        let selection =
            GovernanceProjectSelectionV1::InitiallyDeferred(initial.deferral.project.clone());
        let d_state = sdk
            .resolve_current_project_governance(&selection, ADMISSION_GOVERNANCE_SCOPE_V1, None)
            .unwrap();
        let d = match &d_state {
            CurrentProjectGovernanceV1::Deferred { basis, .. } => basis.clone(),
            other => panic!("exact D required: {other:?}"),
        };
        let revision = DeferredRevisionV1 {
            outcome_fingerprint: d.outcome_fingerprint.clone(),
            relation_fingerprint: d.relation_fingerprint.clone(),
        };
        let mut early = None;
        for n in 0..35 {
            let request = GovernanceEstablishmentRequestV1::human_approved(
                initial.deferral.project.clone(),
                revision.clone(),
                7200,
                format!("finite-closure-{n:03}"),
                "Approve the exact scoped establishment.",
            )
            .unwrap();
            let prepared = sdk
                .prepare_project_governance_establishment(&request)
                .unwrap();
            let locator = prepared.locator().clone();
            let interrupted = sdk.establish_project_governance_with_fault_for_testing(
                prepared,
                GovernanceTestFaultV1::Establishment(EstablishmentFaultBoundaryV3::Selection),
            );
            assert!(
                matches!(interrupted, ProjectGovernanceExecutionV1::Uncertain { locator: ref observed, .. } if observed == &locator)
            );
            let closed = sdk.resolve_project_governance_request(&locator);
            assert!(
                matches!(closed, ProjectGovernanceExecutionV1::NotCommitted { .. }),
                "{closed:?}"
            );
            if n == 0 {
                early = Some((locator, closed));
            }
        }
        eprintln!("integrated contention: 35 exact closures retained");
        let (early_locator, early_outcome) = early.unwrap();
        std::fs::write(
            saved.join("early-locator.json"),
            early_locator.canonical_json_bytes().unwrap(),
        )
        .unwrap();
        std::fs::write(
            saved.join("early-noncommit.json"),
            serde_json_canonicalizer::to_vec(&early_outcome).unwrap(),
        )
        .unwrap();
        let mut terms = WorkRegistrationTermsV1 {
            request_key: "contention-work-grant".into(),
            rule_ref: WORK_REGISTRATION_RULE_V1.into(),
            mode: "local_advisory".into(),
            principal: check.terms.principal.clone(),
            agent: check.terms.agent.clone(),
            instruction: "Register ordinary leaves".into(),
            delegation: "same-project leaf registration".into(),
            approval_source_ref: "human.work".into(),
            human_approval_asserted: true,
            approved_content_fingerprint: String::new(),
            effect: "register_open_leaf".into(),
            scope: ordinary_scope(),
            owner_write_reach: WORK_STATE_FULL_OWNER_REACH_V1.into(),
            owner_read_reach: WORK_STATE_FULL_OWNER_REACH_V1.into(),
            reserved_decisions: vec![
                "composition_change".into(),
                "terms_change".into(),
                "close".into(),
            ],
            revocation_principal: check.terms.principal.clone(),
            retention: "retain_original_history".into(),
        };
        terms.approved_content_fingerprint = terms.fingerprint_approved_content().unwrap();
        let grant_prepared = sdk
            .prepare_work_registration_terms(
                &initial,
                &check,
                terms,
                WorkTermsTransitionV1::Initial,
            )
            .unwrap();
        let grant = grant_prepared.locator().clone();
        std::fs::write(
            saved.join("grant-locator.json"),
            grant.canonical_json_bytes().unwrap(),
        )
        .unwrap();
        assert_eq!(
            sdk.activate_work_registration_terms(grant_prepared)
                .disposition,
            WorkDispositionV1::Committed
        );
        let work_input = WorkRegistrationInputV1 {
            request_key: "contention-work-request".into(),
            item_key: "contention-item".into(),
            label: "Leaf".into(),
            question: "Exact bounded work question".into(),
            actor: grant.terms.agent.clone(),
            expected_state: "absent".into(),
            composition: WorkCompositionV1::ordinary_leaf().into(),
            display_level: None,
        };
        let work_prepared = sdk
            .prepare_work_registration(&initial, &grant, work_input)
            .unwrap();
        let work_locator = work_prepared.locator().clone();
        std::fs::write(
            saved.join("work-locator.json"),
            work_locator.canonical_json_bytes().unwrap(),
        )
        .unwrap();

        let guard = RepositoryInitializationGuardV1::acquire_existing_v1(&root).unwrap();
        let (writer, reader) =
            open_governance_database(&guard, &initial.deferral.initialization_claim, "open")
                .unwrap();
        let pin = reader.snapshot().unwrap();
        let pinned_current = pin
            .get("governance/current/contracts.evidence-freshness-policy/root")
            .unwrap()
            .unwrap();
        std::fs::write(saved.join("pinned-current.json"), &pinned_current).unwrap();
        let mut cursor = None;
        let mut pages = 0;
        let mut records = Vec::new();
        loop {
            let page = pin.page(cursor.as_deref(), 8).unwrap();
            pages += 1;
            records.extend(page.records);
            if page.complete {
                break;
            }
            let next = page.next.expect("incomplete page has continuation");
            assert_ne!(cursor.as_deref(), Some(next.as_str()));
            cursor = Some(next);
            assert!(pages < 64, "bounded page continuation");
        }
        assert!(pages > 1);
        assert!(
            records
                .iter()
                .filter(|(k, _)| k.starts_with("governance/history/"))
                .count()
                >= 35
        );
        eprintln!("integrated contention: pinned older snapshot crossed {pages} pages");
        drop(writer);
        drop(guard);
        let mut candidates = Vec::new();
        for n in 0..4 {
            let request = GovernanceEstablishmentRequestV1::human_approved(
                initial.deferral.project.clone(),
                revision.clone(),
                7200,
                format!("concurrent-g-request-{n}"),
                "Approve the exact scoped establishment.",
            )
            .unwrap();
            let prepared = sdk
                .prepare_project_governance_establishment(&request)
                .unwrap();
            let locator = prepared.locator().clone();
            candidates.push((prepared, locator));
        }
        let (work_ready_tx, work_ready_rx) = mpsc::channel();
        let (work_release_tx, work_release_rx) = mpsc::channel();
        let work_root = root.clone();
        let work_thread = std::thread::spawn(move || {
            let mut boundary = |b| {
                if b == WorkWriteBoundaryV1::Snapshot {
                    work_ready_tx.send(()).unwrap();
                    work_release_rx.recv().unwrap();
                }
                Ok(())
            };
            NativeWorkStateV1::register_with_boundary_for_test(
                &work_root,
                work_prepared,
                &mut boundary,
            )
        });
        work_ready_rx.recv().unwrap();
        eprintln!("integrated contention: Work callback holds original guard");
        let barrier = Arc::new(Barrier::new(10)); // four callers, three current readers, pinned reader, maintainer, controller
        let (launched_tx, launched_rx) = mpsc::channel();
        let (winner_tx, winner_rx) = mpsc::channel();
        let mut callers = Vec::new();
        for (prepared, locator) in candidates {
            let b = barrier.clone();
            let root = root.clone();
            let launched = launched_tx.clone();
            let winner = winner_tx.clone();
            callers.push(std::thread::spawn(move || {
                let sdk = HandbookSdkV1::open(root);
                b.wait();
                launched.send(()).unwrap();
                let result = sdk.establish_project_governance(prepared);
                if matches!(result, ProjectGovernanceExecutionV1::Committed { .. }) {
                    winner.send(()).unwrap();
                }
                (locator, result)
            }));
        }
        drop(launched_tx);
        drop(winner_tx);
        let mut readers = Vec::new();
        for _ in 0..3 {
            let b = barrier.clone();
            let root = root.clone();
            let selection = selection.clone();
            readers.push(std::thread::spawn(move || {
                b.wait();
                HandbookSdkV1::open(root).resolve_current_project_governance(
                    &selection,
                    ADMISSION_GOVERNANCE_SCOPE_V1,
                    None,
                )
            }));
        }
        let (pin_release_tx, pin_release_rx) = mpsc::channel();
        let b = barrier.clone();
        let pinned_thread = std::thread::spawn(move || {
            b.wait();
            let before = pin
                .get("governance/current/contracts.evidence-freshness-policy/root")
                .unwrap()
                .unwrap();
            pin_release_rx.recv().unwrap();
            let after = pin
                .get("governance/current/contracts.evidence-freshness-policy/root")
                .unwrap()
                .unwrap();
            assert_eq!(before, after);
            assert_eq!(before, pinned_current);
        });
        let b = barrier.clone();
        let maintenance_root = root.clone();
        let claim = initial.deferral.initialization_claim.clone();
        let maintainer = std::thread::spawn(move || {
            b.wait();
            winner_rx.recv().unwrap();
            let guard =
                RepositoryInitializationGuardV1::acquire_existing_v1(&maintenance_root).unwrap();
            let (db, _) = open_governance_database(&guard, &claim, "open").unwrap();
            let mut result = None;
            for _ in 0..64 {
                let progress = db.maintain(MaintenanceBudget::default()).unwrap();
                if progress.blocked_by_reader {
                    result = Some(progress);
                    break;
                }
                assert!(
                    !progress.complete,
                    "a pinned older reader must protect later retirement"
                );
            }
            result.expect("maintenance reached pinned reader boundary")
        });
        barrier.wait();
        for _ in 0..4 {
            launched_rx.recv().unwrap();
        }
        work_release_tx.send(()).unwrap();
        let work = work_thread.join().unwrap();
        assert_eq!(work.disposition, WorkDispositionV1::Committed, "{work:?}");
        let mut outcomes = Vec::new();
        for thread in callers {
            outcomes.push(thread.join().unwrap());
        }
        assert_eq!(
            outcomes
                .iter()
                .filter(|(_, o)| matches!(o, ProjectGovernanceExecutionV1::Committed { .. }))
                .count(),
            1
        );
        assert_eq!(
            outcomes
                .iter()
                .filter(|(_, o)| matches!(o, ProjectGovernanceExecutionV1::Refused { .. }))
                .count(),
            3
        );
        let final_state = sdk
            .resolve_current_project_governance(&selection, ADMISSION_GOVERNANCE_SCOPE_V1, None)
            .unwrap();
        assert!(matches!(
            final_state,
            CurrentProjectGovernanceV1::Established {
                origin: EstablishedGovernanceOriginV1::FromDeferred { .. }
            }
        ));
        for thread in readers {
            let observed = thread.join().unwrap().unwrap();
            assert!(
                observed == d_state || observed == final_state,
                "reader observed another current relation"
            );
        }
        let blocked = maintainer.join().unwrap();
        assert!(blocked.blocked_by_reader);
        eprintln!("integrated contention: one G selected and maintenance reached pinned reader");
        pin_release_tx.send(()).unwrap();
        pinned_thread.join().unwrap();
        let guard = RepositoryInitializationGuardV1::acquire_existing_v1(&root).unwrap();
        let (db, _) =
            open_governance_database(&guard, &initial.deferral.initialization_claim, "open")
                .unwrap();
        let mut complete = false;
        for _ in 0..128 {
            let progress = db.maintain(MaintenanceBudget::default()).unwrap();
            if progress.complete {
                complete = true;
                break;
            }
            assert!(!progress.blocked_by_reader);
        }
        assert!(complete, "bounded maintenance drains after pin release");
        drop(db);
        drop(guard);
        let reopened = HandbookSdkV1::open(&root);
        assert_eq!(
            reopened.resolve_project_governance_request(&early_locator),
            early_outcome
        );
        let original_work = reopened.resolve_work_registration_request(&work_locator);
        assert_eq!(original_work.outcome, work.outcome);
        for (index, (locator, result)) in outcomes.iter().enumerate() {
            std::fs::write(
                saved.join(format!("caller-{index}-locator.json")),
                locator.canonical_json_bytes().unwrap(),
            )
            .unwrap();
            std::fs::write(
                saved.join(format!("caller-{index}-result.json")),
                serde_json_canonicalizer::to_vec(result).unwrap(),
            )
            .unwrap();
            if let ProjectGovernanceExecutionV1::Committed { outcome, .. } = result {
                assert!(
                    matches!(reopened.resolve_project_governance_request(locator),
                    ProjectGovernanceExecutionV1::Committed { outcome: replay, delivery:GovernanceDeliveryV1::Replay } if &replay == outcome)
                );
            }
        }
        std::fs::write(
            saved.join("work-original.json"),
            serde_json_canonicalizer::to_vec(&work).unwrap(),
        )
        .unwrap();

        eprintln!("integrated contention: maintenance drained and originals replayed");
    }

    #[test]
    fn killed_eligible_governance_attempt_and_work_survive_actual_sdk_reset() {
        use handbook_sdk::{SetupMode, SetupRequest};
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};
        let workspace = tempfile::tempdir().unwrap().keep();
        eprintln!(
            "retained interrupted reset workspace: {}",
            workspace.display()
        );
        let root = workspace.join("project");
        let saved = workspace.join("saved");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&saved).unwrap();
        let sdk = HandbookSdkV1::open(&root);
        let initial = establish_initial(&sdk);
        let initial_original = sdk
            .resolve_local_initial_setup_request(&initial)
            .unwrap()
            .terms
            .unwrap()
            .outcome
            .unwrap();
        let check_prepared = sdk
            .prepare_local_check_terms(
                &initial,
                supplied_successor_terms(&initial, &initial_original.outcome_fingerprint),
            )
            .unwrap();
        let check = check_prepared.locator().clone();
        assert!(sdk
            .adopt_local_check_terms(check_prepared)
            .outcome
            .is_some());
        let mut terms = WorkRegistrationTermsV1 {
            request_key: "interrupted-reset-work-grant".into(),
            rule_ref: WORK_REGISTRATION_RULE_V1.into(),
            mode: "local_advisory".into(),
            principal: check.terms.principal.clone(),
            agent: check.terms.agent.clone(),
            instruction: "Register ordinary leaves".into(),
            delegation: "same-project leaf registration".into(),
            approval_source_ref: "human.work".into(),
            human_approval_asserted: true,
            approved_content_fingerprint: String::new(),
            effect: "register_open_leaf".into(),
            scope: ordinary_scope(),
            owner_write_reach: WORK_STATE_FULL_OWNER_REACH_V1.into(),
            owner_read_reach: WORK_STATE_FULL_OWNER_REACH_V1.into(),
            reserved_decisions: vec![
                "composition_change".into(),
                "terms_change".into(),
                "close".into(),
            ],
            revocation_principal: check.terms.principal.clone(),
            retention: "retain_original_history".into(),
        };
        terms.approved_content_fingerprint = terms.fingerprint_approved_content().unwrap();
        let prepared = sdk
            .prepare_work_registration_terms(
                &initial,
                &check,
                terms,
                WorkTermsTransitionV1::Initial,
            )
            .unwrap();
        let grant = prepared.locator().clone();
        assert_eq!(
            sdk.activate_work_registration_terms(prepared).disposition,
            WorkDispositionV1::Committed
        );
        let input = WorkRegistrationInputV1 {
            request_key: "interrupted-reset-work".into(),
            item_key: "interrupted-reset-item".into(),
            label: "Leaf".into(),
            question: "Exact bounded work question".into(),
            actor: grant.terms.agent.clone(),
            expected_state: "absent".into(),
            composition: WorkCompositionV1::ordinary_leaf().into(),
            display_level: None,
        };
        let prepared = sdk
            .prepare_work_registration(&initial, &grant, input)
            .unwrap();
        let work_locator = prepared.locator().clone();
        let work = sdk.register_work_item(prepared);
        assert_eq!(work.disposition, WorkDispositionV1::Committed);
        let item = sdk
            .resolve_current_work_item(&grant, "interrupted-reset-item")
            .unwrap();
        let selection =
            GovernanceProjectSelectionV1::InitiallyDeferred(initial.deferral.project.clone());
        let d_state = sdk
            .resolve_current_project_governance(&selection, ADMISSION_GOVERNANCE_SCOPE_V1, None)
            .unwrap();
        let d = match &d_state {
            CurrentProjectGovernanceV1::Deferred { basis, .. } => basis,
            other => panic!("{other:?}"),
        };
        let request = GovernanceEstablishmentRequestV1::human_approved(
            initial.deferral.project.clone(),
            DeferredRevisionV1 {
                outcome_fingerprint: d.outcome_fingerprint.clone(),
                relation_fingerprint: d.relation_fingerprint.clone(),
            },
            7200,
            "interrupted-reset-governance",
            "Approve the exact scoped establishment.",
        )
        .unwrap();
        let prepared = sdk
            .prepare_project_governance_establishment(&request)
            .unwrap();
        let locator = prepared.locator().clone();
        drop(prepared);
        std::fs::write(
            saved.join("initial-locator.json"),
            initial.canonical_json_bytes().unwrap(),
        )
        .unwrap();
        std::fs::write(
            saved.join("work-locator.json"),
            work_locator.canonical_json_bytes().unwrap(),
        )
        .unwrap();
        std::fs::write(
            saved.join("grant-locator.json"),
            grant.canonical_json_bytes().unwrap(),
        )
        .unwrap();
        std::fs::write(
            saved.join("governance-locator.json"),
            locator.canonical_json_bytes().unwrap(),
        )
        .unwrap();
        let fixed = [
            ".handbook-initialization.v1.json",
            ".handbook-initialization-receipt.v1.json",
            ".handbook/repository-identity.v1",
            ".handbook/admission-governance-project.v2.json",
            ".handbook/admission-governance/v2/initial-terminal.json",
            ".handbook/admission-governance/v2/initial-positive.started",
        ];
        let before: Vec<Vec<u8>> = fixed
            .iter()
            .map(|p| std::fs::read(root.join(p)).unwrap())
            .collect();
        let ready = saved.join("ready");
        let release = saved.join("release");
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "preownership_process_child", "--nocapture"])
            .env("HANDBOOK_S06_CHILD_ROOT", &root)
            .env(
                "HANDBOOK_S06_CHILD_REQUEST",
                serde_json::to_string(&request).unwrap(),
            )
            .env("HANDBOOK_S06_CHILD_READY", &ready)
            .env("HANDBOOK_S06_CHILD_RELEASE", &release)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let started = Instant::now();
        while !ready.exists() {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("child ended before saved attempt: {status}");
            }
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "child did not reach preownership"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let pending = root.join(".handbook/admission-governance/v2/inflight.json");
        let pending_before = std::fs::read(&pending).unwrap();
        child.kill().unwrap();
        let output = child.wait_with_output().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(output.status.signal(), Some(9));
        }
        println!("interrupted reset child status: {}", output.status);
        println!("child stdout: {}", String::from_utf8_lossy(&output.stdout));
        eprintln!("child stderr: {}", String::from_utf8_lossy(&output.stderr));
        std::fs::write(saved.join("pending-before.json"), &pending_before).unwrap();
        std::fs::write(saved.join("reset-before.json"),serde_json_canonicalizer::to_vec(&serde_json::json!({
            "fixed_paths":fixed,"fixed_bytes":before,"current":d_state,"work_outcome":work.outcome,"item":item
        })).unwrap()).unwrap();
        let reset = sdk
            .run_setup(&SetupRequest {
                mode: SetupMode::Refresh,
                rewrite: false,
                reset_state: true,
            })
            .unwrap();
        assert!(
            reset.reset_applied,
            "actual SDK reset must complete on eligible interrupted root"
        );
        let reopened = HandbookSdkV1::open(&root);
        for (path, bytes) in fixed.iter().zip(&before) {
            assert_eq!(&std::fs::read(root.join(path)).unwrap(), bytes);
        }
        assert_eq!(std::fs::read(&pending).unwrap(), pending_before);
        assert_eq!(
            reopened
                .resolve_current_project_governance(&selection, ADMISSION_GOVERNANCE_SCOPE_V1, None)
                .unwrap(),
            d_state
        );
        assert_eq!(
            reopened
                .resolve_work_registration_request(&work_locator)
                .outcome,
            work.outcome
        );
        assert_eq!(
            reopened
                .resolve_current_work_item(&grant, "interrupted-reset-item")
                .unwrap(),
            item
        );
        let closed = reopened.resolve_project_governance_request(&locator);
        assert!(
            matches!(
                closed,
                ProjectGovernanceExecutionV1::NotCommitted {
                    outcome: ProjectGovernanceNotCommittedV1::EstablishedFromDeferred(_),
                    delivery: GovernanceDeliveryV1::Replay
                }
            ),
            "{closed:?}"
        );
        assert_eq!(
            HandbookSdkV1::open(&root).resolve_project_governance_request(&locator),
            closed
        );
        let retry = reopened
            .prepare_project_governance_establishment(&request)
            .unwrap();
        assert_eq!(reopened.establish_project_governance(retry), closed);
        assert!(!pending.exists());
        std::fs::write(
            saved.join("reset-after.json"),
            serde_json_canonicalizer::to_vec(&serde_json::json!({
                "reset_applied":reset.reset_applied,"closed":closed,"current":d_state,
                "work_outcome":work.outcome,"item":item
            }))
            .unwrap(),
        )
        .unwrap();
        eprintln!("eligible interrupted reset reopened and exact closure replayed");
    }

    #[test]
    #[ignore = "requires the named retained integrated contention workspace"]
    fn retained_completed_governance_and_work_survive_actual_sdk_reset() {
        use handbook_sdk::local_setup::LocalInitialSetupLocatorV1;
        use handbook_sdk::{SetupMode, SetupRequest};
        let workspace = std::path::PathBuf::from(std::env::var_os("S06_RESET_WORKSPACE").unwrap());
        let root = workspace.join("project");
        let saved = workspace.join("saved");
        let initial = LocalInitialSetupLocatorV1::from_json_bytes(
            &std::fs::read(saved.join("initial-locator.json")).unwrap(),
        )
        .unwrap();
        let work_locator = WorkRequestLocatorV1::from_json_bytes(
            &std::fs::read(saved.join("work-locator.json")).unwrap(),
        )
        .unwrap();
        let grant = WorkGrantLocatorV1::from_json_bytes(
            &std::fs::read(saved.join("grant-locator.json")).unwrap(),
        )
        .unwrap();
        let early = ProjectGovernanceLocatorV1::from_json_bytes(
            &std::fs::read(saved.join("early-locator.json")).unwrap(),
        )
        .unwrap();
        let early_saved: ProjectGovernanceExecutionV1 =
            serde_json::from_slice(&std::fs::read(saved.join("early-noncommit.json")).unwrap())
                .unwrap();
        let work_saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(saved.join("work-original.json")).unwrap())
                .unwrap();
        let mut winner = None;
        for i in 0..4 {
            let execution: ProjectGovernanceExecutionV1 = serde_json::from_slice(
                &std::fs::read(saved.join(format!("caller-{i}-result.json"))).unwrap(),
            )
            .unwrap();
            if let ProjectGovernanceExecutionV1::Committed { outcome, .. } = execution {
                let locator = ProjectGovernanceLocatorV1::from_json_bytes(
                    &std::fs::read(saved.join(format!("caller-{i}-locator.json"))).unwrap(),
                )
                .unwrap();
                assert!(winner.replace((locator, outcome)).is_none());
            }
        }
        let (g_locator, g_outcome) = winner.expect("one exact selected G");
        let fixed = [
            ".handbook-initialization.v1.json",
            ".handbook-initialization-receipt.v1.json",
            ".handbook/repository-identity.v1",
            ".handbook/admission-governance-project.v2.json",
            ".handbook/admission-governance/v2/initial-terminal.json",
            ".handbook/admission-governance/v2/initial-positive.started",
        ];
        let before: Vec<Vec<u8>> = fixed
            .iter()
            .map(|p| std::fs::read(root.join(p)).unwrap())
            .collect();
        let sdk = HandbookSdkV1::open(&root);
        let selection =
            GovernanceProjectSelectionV1::InitiallyDeferred(initial.deferral.project.clone());
        let current = sdk
            .resolve_current_project_governance(&selection, ADMISSION_GOVERNANCE_SCOPE_V1, None)
            .unwrap();
        assert!(matches!(
            current,
            CurrentProjectGovernanceV1::Established {
                origin: EstablishedGovernanceOriginV1::FromDeferred { .. }
            }
        ));
        assert_eq!(sdk.resolve_project_governance_request(&early), early_saved);
        let work = sdk.resolve_work_registration_request(&work_locator);
        assert_eq!(
            serde_json::to_value(&work.outcome).unwrap(),
            work_saved["outcome"]
        );
        let item = sdk
            .resolve_current_work_item(&grant, "contention-item")
            .unwrap();
        let capture = serde_json_canonicalizer::to_vec(&serde_json::json!({"fixed_paths":fixed,
            "fixed_bytes":before,"current":current,"work_outcome":work.outcome,"item":item}))
        .unwrap();
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(saved.join("reset-before.json"))
            .unwrap();
        file.write_all(&capture).unwrap();
        let reset = sdk
            .run_setup(&SetupRequest {
                mode: SetupMode::Refresh,
                rewrite: false,
                reset_state: true,
            })
            .unwrap();
        assert!(reset.reset_applied, "actual SDK reset must complete");
        let reopened = HandbookSdkV1::open(&root);
        for (path, bytes) in fixed.iter().zip(&before) {
            assert_eq!(&std::fs::read(root.join(path)).unwrap(), bytes);
        }
        assert_eq!(
            reopened
                .resolve_current_project_governance(&selection, ADMISSION_GOVERNANCE_SCOPE_V1, None)
                .unwrap(),
            current
        );
        assert_eq!(
            reopened.resolve_project_governance_request(&early),
            early_saved
        );
        assert!(
            matches!(reopened.resolve_project_governance_request(&g_locator),
            ProjectGovernanceExecutionV1::Committed { outcome, delivery:GovernanceDeliveryV1::Replay } if outcome == g_outcome)
        );
        let replay = reopened.resolve_work_registration_request(&work_locator);
        assert_eq!(
            serde_json::to_value(&replay.outcome).unwrap(),
            work_saved["outcome"]
        );
        assert_eq!(
            reopened
                .resolve_current_work_item(&grant, "contention-item")
                .unwrap(),
            item
        );
        let mut after = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(saved.join("reset-after.json"))
            .unwrap();
        after.write_all(&serde_json_canonicalizer::to_vec(&serde_json::json!({
            "reset_applied":reset.reset_applied,"current":current,"early":early_saved,"work_outcome":replay.outcome,"item":item
        })).unwrap()).unwrap();
        eprintln!("retained completed reset root reopened: {}", root.display());
    }
}

#[cfg(feature = "governance-test-support")]
#[test]
fn d06_owner_file_case_child() {
    use handbook_contracts::project_admission_governance::DeferralFaultBoundaryV2;
    let Ok(root) = std::env::var("HANDBOOK_S06_D06_ROOT") else {
        return;
    };
    let ready = std::path::PathBuf::from(std::env::var("HANDBOOK_S06_D06_READY").unwrap());
    let release = std::path::PathBuf::from(std::env::var("HANDBOOK_S06_D06_RELEASE").unwrap());
    let boundary = match std::env::var("HANDBOOK_S06_D06_CUT").unwrap().as_str() {
        "anchor" => DeferralFaultBoundaryV2::Anchor,
        "identity" => DeferralFaultBoundaryV2::Identity,
        "terminal" => DeferralFaultBoundaryV2::Terminal,
        _ => panic!("unknown D06 boundary"),
    };
    let sdk = HandbookSdkV1::open(root);
    let request =
        InitialDeferralRequestV1::human_approved("d06-owner-file-case", "Approve exact deferral.")
            .unwrap();
    let prepared = sdk
        .prepare_initial_project_governance(&InitialProjectGovernanceV1::Deferred(request))
        .unwrap();
    std::fs::write(
        std::env::var("HANDBOOK_S06_D06_LOCATOR").unwrap(),
        prepared.locator().canonical_json_bytes().unwrap(),
    )
    .unwrap();
    let result = sdk.initialize_project_governance_with_fault_for_testing(
        prepared,
        GovernanceTestFaultV1::PauseDeferred(boundary, ready, release),
    );
    panic!("paused child unexpectedly returned: {result:?}");
}

#[cfg(feature = "governance-test-support")]
#[test]
#[ignore = "requires a precreated stable D06 case parent"]
fn d06_owner_file_uncertainty_cases_preserve_roots() {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    let parent = std::env::var_os("HANDBOOK_S06_CASE_PARENT")
        .expect("precreated stable D06 case parent required");
    let workspace = tempfile::tempdir_in(parent).unwrap().keep();
    let cases = ["anchor", "identity", "terminal", "receipt"];
    for name in cases {
        std::fs::create_dir_all(workspace.join(name).join("project")).unwrap();
        std::fs::create_dir_all(workspace.join(name).join("saved")).unwrap();
    }
    println!("D06 retained workspace: {}", workspace.display());
    let paths = [
        ".handbook-initialization.v1.json",
        ".handbook-initialization-receipt.v1.json",
        ".handbook/admission-governance/v2/initial-noncommit.prepared",
        ".handbook/admission-governance/v2/initial-positive.started",
        ".handbook/admission-governance/v2/initial-noncommit.json",
        ".handbook/admission-governance/v2/initial-terminal.prepared",
        ".handbook/admission-governance/v2/initial-terminal.json",
    ];
    for name in cases {
        let root = workspace.join(name).join("project");
        let saved = workspace.join(name).join("saved");
        let locator_path = saved.join("locator.json");
        if name == "receipt" {
            let sdk = HandbookSdkV1::open(&root);
            let request = InitialDeferralRequestV1::human_approved(
                "d06-owner-file-case",
                "Approve exact deferral.",
            )
            .unwrap();
            let prepared = sdk
                .prepare_initial_project_governance(&InitialProjectGovernanceV1::Deferred(request))
                .unwrap();
            std::fs::write(
                &locator_path,
                prepared.locator().canonical_json_bytes().unwrap(),
            )
            .unwrap();
            let original = sdk.initialize_project_governance(prepared);
            assert!(
                matches!(original, ProjectGovernanceExecutionV1::Committed { .. }),
                "{original:?}"
            );
            std::fs::write(
                saved.join("original.json"),
                serde_json_canonicalizer::to_vec(&original).unwrap(),
            )
            .unwrap();
        } else {
            let ready = saved.join("ready");
            let release = saved.join("release");
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "d06_owner_file_case_child", "--nocapture"])
                .env("HANDBOOK_S06_D06_ROOT", &root)
                .env("HANDBOOK_S06_D06_LOCATOR", &locator_path)
                .env("HANDBOOK_S06_D06_READY", &ready)
                .env("HANDBOOK_S06_D06_RELEASE", &release)
                .env("HANDBOOK_S06_D06_CUT", name)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let start = Instant::now();
            while !ready.exists() {
                if let Some(status) = child.try_wait().unwrap() {
                    panic!("{name} child ended before cut: {status}");
                }
                assert!(
                    start.elapsed() < Duration::from_secs(30),
                    "{name} child did not reach cut"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            child.kill().unwrap();
            let output = child.wait_with_output().unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                assert_eq!(output.status.signal(), Some(9));
            }
            std::fs::write(saved.join("child.stdout"), output.stdout).unwrap();
            std::fs::write(saved.join("child.stderr"), output.stderr).unwrap();
        }
        let locator =
            ProjectGovernanceLocatorV1::from_json_bytes(&std::fs::read(&locator_path).unwrap())
                .unwrap();
        let snapshot = || {
            paths
                .iter()
                .map(|p| ((*p).to_owned(), std::fs::read(root.join(p)).ok()))
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let before = snapshot();
        std::fs::write(
            saved.join("before.json"),
            serde_json_canonicalizer::to_vec(&before).unwrap(),
        )
        .unwrap();
        let prefix = root.join(".handbook/admission-governance/v2");
        let receipt = root.join(".handbook-initialization-receipt.v1.json");
        match name {
            "anchor" => {
                assert!(!prefix.join("initial-noncommit.prepared").exists());
                assert!(!receipt.exists());
            }
            "identity" => {
                assert!(prefix.join("initial-noncommit.prepared").is_file());
                assert!(!receipt.exists());
                std::fs::write(prefix.join("initial-noncommit.prepared"), b"{}").unwrap();
            }
            "terminal" => {
                assert!(prefix.join("initial-terminal.json").is_file());
                assert!(!prefix.join("initial-terminal.prepared").exists());
                assert!(!receipt.exists());
                std::fs::remove_file(prefix.join("initial-terminal.json")).unwrap();
            }
            "receipt" => {
                assert!(prefix.join("initial-terminal.json").is_file());
                assert!(receipt.is_file());
                std::fs::remove_file(prefix.join("initial-terminal.json")).unwrap();
            }
            _ => unreachable!(),
        }
        let altered = snapshot();
        std::fs::write(
            saved.join("altered.json"),
            serde_json_canonicalizer::to_vec(&altered).unwrap(),
        )
        .unwrap();
        let result = HandbookSdkV1::open(&root).resolve_project_governance_request(&locator);
        std::fs::write(
            saved.join("resolution.json"),
            serde_json_canonicalizer::to_vec(&result).unwrap(),
        )
        .unwrap();
        let after = snapshot();
        std::fs::write(
            saved.join("after.json"),
            serde_json_canonicalizer::to_vec(&after).unwrap(),
        )
        .unwrap();
        assert!(
            matches!(result, ProjectGovernanceExecutionV1::Uncertain { locator: ref found, .. } if found == &locator),
            "{name}: {result:?}"
        );
        assert!(
            !prefix.join("initial-terminal.json").exists(),
            "{name}: witness recreated"
        );
        assert!(
            !prefix.join("initial-terminal.prepared").exists(),
            "{name}: terminal preimage recreated"
        );
        assert!(
            !prefix.join("initial-noncommit.json").exists(),
            "{name}: noncommit manufactured"
        );
        assert_eq!(
            before.get(".handbook-initialization-receipt.v1.json"),
            after.get(".handbook-initialization-receipt.v1.json"),
            "{name}: receipt changed"
        );
        if name == "anchor" || name == "identity" {
            assert!(
                !prefix.join("initial-positive.started").exists(),
                "{name}: positive publication started"
            );
            assert!(
                !prefix.join("database").exists(),
                "{name}: positive database created"
            );
        }
        if name == "identity" {
            assert_eq!(
                std::fs::read(prefix.join("initial-noncommit.prepared")).unwrap(),
                b"{}"
            );
        }
        println!(
            "D06 {name}: one resolution was uncertain; retained {}",
            root.display()
        );
    }
}

#[cfg(feature = "governance-test-support")]
#[test]
fn d06_native_cut_child() {
    use handbook_contracts::project_admission_governance::{
        DeferralFaultBoundaryV2 as D, EstablishmentFaultBoundaryV3 as T,
        GovernanceFaultBoundaryV1 as G,
    };
    use handbook_engine::retained_database::{CreationBoundary as C, PublicationBoundary as P};
    let Ok(root) = std::env::var("HANDBOOK_S06_NATIVE_ROOT") else {
        return;
    };
    let locator_path = std::env::var("HANDBOOK_S06_NATIVE_LOCATOR").unwrap();
    let ready = std::path::PathBuf::from(std::env::var("HANDBOOK_S06_NATIVE_READY").unwrap());
    let release = std::path::PathBuf::from(std::env::var("HANDBOOK_S06_NATIVE_RELEASE").unwrap());
    let case = std::env::var("HANDBOOK_S06_NATIVE_CASE").unwrap();
    let sdk = HandbookSdkV1::open(&root);
    if case.starts_with("closure-") {
        let locator =
            ProjectGovernanceLocatorV1::from_json_bytes(&std::fs::read(&locator_path).unwrap())
                .unwrap();
        let fault = match case.as_str() {
            "closure-g" => {
                GovernanceTestFaultV1::PauseInitial(G::NativeClosure(P::Owned), ready, release)
            }
            "closure-d" => {
                GovernanceTestFaultV1::PauseDeferred(D::NativeClosure(P::Owned), ready, release)
            }
            "closure-t" => GovernanceTestFaultV1::PauseEstablishment(
                T::NativeClosure(P::Owned),
                ready,
                release,
            ),
            _ => panic!("unknown closure case"),
        };
        let result = sdk.resolve_project_governance_request_with_fault_for_testing(&locator, fault);
        panic!("closure cut unexpectedly returned: {result:?}");
    }
    if case.starts_with("t-") {
        let initial = InitialDeferralRequestV1::human_approved(
            "native-cut-initial-d",
            "Approve exact deferral.",
        )
        .unwrap();
        let prepared = sdk
            .prepare_initial_project_governance(&InitialProjectGovernanceV1::Deferred(initial))
            .unwrap();
        let initial_locator = prepared.locator().clone();
        assert!(matches!(
            sdk.initialize_project_governance(prepared),
            ProjectGovernanceExecutionV1::Committed { .. }
        ));
        std::fs::write(
            std::env::var("HANDBOOK_S06_NATIVE_INITIAL").unwrap(),
            initial_locator.canonical_json_bytes().unwrap(),
        )
        .unwrap();
        let ProjectGovernanceLocatorV1::InitializeDeferred(original) = initial_locator else {
            panic!("wrong D locator")
        };
        let selection = GovernanceProjectSelectionV1::InitiallyDeferred(original.project.clone());
        let basis = match sdk
            .resolve_current_project_governance(&selection, ADMISSION_GOVERNANCE_SCOPE_V1, None)
            .unwrap()
        {
            CurrentProjectGovernanceV1::Deferred { basis, .. } => basis,
            other => panic!("missing current D: {other:?}"),
        };
        let request = GovernanceEstablishmentRequestV1::human_approved(
            original.project,
            DeferredRevisionV1 {
                outcome_fingerprint: basis.outcome_fingerprint,
                relation_fingerprint: basis.relation_fingerprint,
            },
            7200,
            "native-cut-transition",
            "Approve exact establishment.",
        )
        .unwrap();
        let prepared = sdk
            .prepare_project_governance_establishment(&request)
            .unwrap();
        std::fs::write(
            &locator_path,
            prepared.locator().canonical_json_bytes().unwrap(),
        )
        .unwrap();
        let at = match case.as_str() {
            "t-displaced" => P::SelectorDisplaced,
            "t-selected" => P::Selected,
            "t-closure-source" => P::BeforeOwnership,
            _ => panic!("unknown transition cut"),
        };
        let result = sdk.establish_project_governance_with_fault_for_testing(
            prepared,
            GovernanceTestFaultV1::PauseEstablishment(T::NativePublish(at), ready, release),
        );
        panic!("transition cut unexpectedly returned: {result:?}");
    }
    let is_g = case.starts_with("g-");
    let request = if is_g {
        InitialProjectGovernanceV1::Established(
            InitialEstablishmentRequestV1::standalone(
                "native-cut-initial-g",
                7200,
                "Approve exact G.",
            )
            .unwrap(),
        )
    } else {
        InitialProjectGovernanceV1::Deferred(
            InitialDeferralRequestV1::human_approved(
                "native-cut-initial-d",
                "Approve exact deferral.",
            )
            .unwrap(),
        )
    };
    let prepared = sdk.prepare_initial_project_governance(&request).unwrap();
    std::fs::write(
        &locator_path,
        prepared.locator().canonical_json_bytes().unwrap(),
    )
    .unwrap();
    if case == "d-before-claim" {
        std::fs::write(&ready, b"ready").unwrap();
        while !release.exists() {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("before-claim child unexpectedly resumed");
    }
    let fault = match case.as_str() {
        "d-claim" => GovernanceTestFaultV1::PauseDeferred(D::Claim, ready, release),
        "d-reservation" => GovernanceTestFaultV1::PauseDeferred(D::Reservation, ready, release),
        "d-create-store" => {
            GovernanceTestFaultV1::PauseDeferred(D::NativeCreate(C::Store), ready, release)
        }
        "d-create-selector" => {
            GovernanceTestFaultV1::PauseDeferred(D::NativeCreate(C::Selector), ready, release)
        }
        "g-before" | "g-closure-source" => GovernanceTestFaultV1::PauseInitial(
            G::NativePublish(P::BeforeOwnership),
            ready,
            release,
        ),
        "g-selected" => {
            GovernanceTestFaultV1::PauseInitial(G::NativePublish(P::Selected), ready, release)
        }
        "d-owned" => {
            GovernanceTestFaultV1::PauseDeferred(D::NativePublish(P::Owned), ready, release)
        }
        "d-preselection" => GovernanceTestFaultV1::PauseDeferred(
            D::NativePublish(P::BeforeSelection),
            ready,
            release,
        ),
        "d-closure-source" => GovernanceTestFaultV1::PauseDeferred(
            D::NativePublish(P::BeforeOwnership),
            ready,
            release,
        ),
        _ => panic!("unknown initial cut"),
    };
    let result = sdk.initialize_project_governance_with_fault_for_testing(prepared, fault);
    panic!("initial cut unexpectedly returned: {result:?}");
}

#[cfg(feature = "governance-test-support")]
#[test]
#[ignore = "requires a precreated stable native-cut parent"]
fn d06_native_cuts_recover_exact_originals() {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    let parent = std::env::var_os("HANDBOOK_S06_NATIVE_PARENT")
        .expect("precreated native cut parent required");
    let workspace = tempfile::tempdir_in(parent).unwrap().keep();
    let cases = [
        "d-before-claim",
        "d-claim",
        "d-reservation",
        "d-create-store",
        "d-create-selector",
        "g-before",
        "d-owned",
        "d-preselection",
        "t-displaced",
        "t-selected",
        "g-selected",
        "g-closure-source",
        "d-closure-source",
        "t-closure-source",
    ];
    for case in cases {
        std::fs::create_dir_all(workspace.join(case).join("project")).unwrap();
        std::fs::create_dir_all(workspace.join(case).join("saved")).unwrap();
    }
    println!("D06 native-cut retained workspace: {}", workspace.display());
    let selected_case = std::env::var("HANDBOOK_S06_NATIVE_ONLY").ok();
    if let Some(selected) = &selected_case {
        assert!(
            cases.contains(&selected.as_str()),
            "unknown or empty native-cut case"
        );
    }
    println!("D06 requested native cut: {:?}", selected_case);
    for case in cases {
        if selected_case
            .as_deref()
            .is_some_and(|selected| selected != case)
        {
            continue;
        }
        println!("D06 executing native cut: {case}");
        let root = workspace.join(case).join("project");
        let saved = workspace.join(case).join("saved");
        let locator_path = saved.join("locator.json");
        let run_cut = |child_case: &str, suffix: &str| {
            let ready = saved.join(format!("ready-{suffix}"));
            let release = saved.join(format!("release-{suffix}"));
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "d06_native_cut_child", "--nocapture"])
                .env("HANDBOOK_S06_NATIVE_ROOT", &root)
                .env("HANDBOOK_S06_NATIVE_LOCATOR", &locator_path)
                .env("HANDBOOK_S06_NATIVE_INITIAL", saved.join("initial.json"))
                .env("HANDBOOK_S06_NATIVE_READY", &ready)
                .env("HANDBOOK_S06_NATIVE_RELEASE", &release)
                .env("HANDBOOK_S06_NATIVE_CASE", child_case)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let start = Instant::now();
            while !ready.exists() {
                if let Some(status) = child.try_wait().unwrap() {
                    panic!("{child_case} ended before cut: {status}");
                }
                if start.elapsed() >= Duration::from_secs(30) {
                    child.kill().unwrap();
                    let _ = child.wait();
                    panic!("{child_case} did not reach cut");
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            child.kill().unwrap();
            let output = child.wait_with_output().unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                assert_eq!(output.status.signal(), Some(9));
            }
            std::fs::write(saved.join(format!("child-{suffix}.stdout")), output.stdout).unwrap();
            std::fs::write(saved.join(format!("child-{suffix}.stderr")), output.stderr).unwrap();
        };
        run_cut(case, "positive");
        let locator =
            ProjectGovernanceLocatorV1::from_json_bytes(&std::fs::read(&locator_path).unwrap())
                .unwrap();
        if case.ends_with("closure-source") {
            let closure = if case.starts_with("g-") {
                "closure-g"
            } else if case.starts_with("d-") {
                "closure-d"
            } else {
                "closure-t"
            };
            run_cut(closure, "closure");
        }
        let first = HandbookSdkV1::open(&root).resolve_project_governance_request(&locator);
        std::fs::write(
            saved.join("resolution.json"),
            serde_json_canonicalizer::to_vec(&first).unwrap(),
        )
        .unwrap();
        if case == "d-before-claim" {
            assert!(
                matches!(first, ProjectGovernanceExecutionV1::Uncertain { locator: ref saved, .. } if saved == &locator),
                "{case}: {first:?}"
            );
            assert!(!root.join(".handbook-initialization.v1.json").exists());
            println!("{case}: absent claim remained uncertain");
            continue;
        }
        let selected = case.ends_with("selected");
        if selected {
            assert!(
                matches!(
                    first,
                    ProjectGovernanceExecutionV1::Committed {
                        delivery: GovernanceDeliveryV1::Replay,
                        ..
                    }
                ),
                "{case}: {first:?}"
            );
        } else {
            assert!(
                matches!(
                    first,
                    ProjectGovernanceExecutionV1::NotCommitted {
                        delivery: GovernanceDeliveryV1::Replay,
                        ..
                    }
                ),
                "{case}: {first:?}"
            );
        }
        let replay = HandbookSdkV1::open(&root).resolve_project_governance_request(&locator);
        assert_eq!(first, replay, "{case}: original replay changed");
        std::fs::write(
            saved.join("replay.json"),
            serde_json_canonicalizer::to_vec(&replay).unwrap(),
        )
        .unwrap();
        if case.starts_with("t-") {
            let initial = ProjectGovernanceLocatorV1::from_json_bytes(
                &std::fs::read(saved.join("initial.json")).unwrap(),
            )
            .unwrap();
            let ProjectGovernanceLocatorV1::InitializeDeferred(initial) = initial else {
                panic!("wrong saved initial")
            };
            let selection = GovernanceProjectSelectionV1::InitiallyDeferred(initial.project);
            let current = HandbookSdkV1::open(&root)
                .resolve_current_project_governance(&selection, ADMISSION_GOVERNANCE_SCOPE_V1, None)
                .unwrap();
            if selected {
                assert!(
                    matches!(current, CurrentProjectGovernanceV1::Established { .. }),
                    "{case}: {current:?}"
                );
            } else {
                assert!(
                    matches!(current, CurrentProjectGovernanceV1::Deferred { .. }),
                    "{case}: {current:?}"
                );
            }
            std::fs::write(
                saved.join("current.json"),
                serde_json_canonicalizer::to_vec(&current).unwrap(),
            )
            .unwrap();
        }
        println!(
            "{case}: exact replay {}, retained {}",
            if selected {
                "committed"
            } else {
                "noncommitted"
            },
            root.display()
        );
    }
}

#[test]
#[ignore = "requires a precreated stable direct-G refusal parent"]
fn d07_direct_initial_g_public_engine_consumer_refuses_without_mutation() {
    use handbook_contracts::project_admission_governance::ActiveGovernanceBasisV1;
    use handbook_engine::local_authority::local_check::NativeLocalCheckAuthorityV1;
    use sha2::{Digest, Sha256};
    use std::collections::BTreeMap;
    use std::path::Path;

    fn inventory(root: &Path, relative: &Path, out: &mut BTreeMap<String, String>) {
        let mut entries: Vec<_> = std::fs::read_dir(root.join(relative))
            .unwrap()
            .map(|entry| entry.unwrap())
            .collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = relative.join(entry.file_name());
            let key = path.to_str().unwrap().to_owned();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                out.insert(key, "directory".into());
                inventory(root, &path, out);
            } else {
                assert!(
                    kind.is_file(),
                    "unexpected non-regular fixture entry: {}",
                    path.display()
                );
                out.insert(
                    key,
                    format!(
                        "sha256:{:x}",
                        Sha256::digest(std::fs::read(entry.path()).unwrap())
                    ),
                );
            }
        }
    }

    let parent = std::env::var_os("HANDBOOK_S06_DIRECT_G_PARENT")
        .expect("precreated stable direct-G parent required");
    let workspace = tempfile::tempdir_in(parent).unwrap().keep();
    let root = workspace.join("project");
    let saved = workspace.join("saved");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&saved).unwrap();
    println!("D07 retained direct-G workspace: {}", workspace.display());
    let sdk = HandbookSdkV1::open(&root);
    let request = InitialEstablishmentRequestV1::standalone(
        "direct-g-engine-refusal",
        7200,
        "Approve exact direct governance.",
    )
    .unwrap();
    let prepared = sdk
        .prepare_initial_project_governance(&InitialProjectGovernanceV1::Established(request))
        .unwrap();
    let locator = prepared.locator().clone();
    std::fs::write(
        saved.join("locator.json"),
        locator.canonical_json_bytes().unwrap(),
    )
    .unwrap();
    let committed = sdk.initialize_project_governance(prepared);
    let ProjectGovernanceExecutionV1::Committed {
        outcome: ProjectGovernanceCommittedV1::InitialEstablished(ref outcome),
        delivery: GovernanceDeliveryV1::Original,
    } = committed
    else {
        panic!("exact direct-G original required: {committed:?}")
    };
    let ProjectGovernanceLocatorV1::InitializeEstablished(ref original) = locator else {
        panic!("wrong locator")
    };
    assert_eq!(&outcome.locator, original);
    let selection = GovernanceProjectSelectionV1::InitiallyEstablished(original.project.clone());
    let current = sdk
        .resolve_current_project_governance(&selection, ADMISSION_GOVERNANCE_SCOPE_V1, None)
        .unwrap();
    let CurrentProjectGovernanceV1::Established {
        origin:
            EstablishedGovernanceOriginV1::Initial {
                ref basis,
                original: ref verified,
            },
    } = current
    else {
        panic!("exact current direct-G required: {current:?}")
    };
    assert_eq!(verified, original);
    assert_eq!(basis.outcome_fingerprint, outcome.outcome_fingerprint);
    let owner: ActiveGovernanceBasisV1 =
        serde_json::from_value(serde_json::to_value(basis).unwrap()).unwrap();
    assert_eq!(
        serde_json::to_value(&owner).unwrap(),
        serde_json::to_value(basis).unwrap()
    );
    let canonical = serde_json_canonicalizer::to_vec(&owner).unwrap();
    let relation = handbook_engine::DefinitionFingerprint::from_bytes(&canonical).to_string();
    std::fs::write(saved.join("owner-basis.json"), &canonical).unwrap();
    std::fs::write(saved.join("relation-fingerprint.txt"), relation.as_bytes()).unwrap();
    std::fs::write(
        saved.join("original.json"),
        serde_json_canonicalizer::to_vec(&committed).unwrap(),
    )
    .unwrap();
    std::fs::write(
        saved.join("current.json"),
        serde_json_canonicalizer::to_vec(&current).unwrap(),
    )
    .unwrap();
    assert!(!root
        .join(".handbook/admission-governance-project.v2.json")
        .exists());
    let mut before = BTreeMap::new();
    inventory(&root, Path::new(""), &mut before);
    std::fs::write(
        saved.join("before.json"),
        serde_json_canonicalizer::to_vec(&before).unwrap(),
    )
    .unwrap();
    let refusal = NativeLocalCheckAuthorityV1::observe_basis(&root, relation).unwrap_err();
    std::fs::write(saved.join("refusal.txt"), format!("{refusal:?}\n")).unwrap();
    assert_eq!(refusal.code, "required_state_missing", "{refusal:?}");
    let mut after = BTreeMap::new();
    inventory(&root, Path::new(""), &mut after);
    std::fs::write(
        saved.join("after.json"),
        serde_json_canonicalizer::to_vec(&after).unwrap(),
    )
    .unwrap();
    assert_eq!(
        before, after,
        "public Engine refusal changed retained project files"
    );
    assert!(!root
        .join(".handbook/admission-governance-project.v2.json")
        .exists());
    println!("D07 genuine SDK direct-G public Engine observation refused without file changes");
}

#[cfg(all(target_os = "linux", feature = "governance-test-support"))]
mod s06_cross_process_wait {
    use super::work_state_support::{establish_initial, ordinary_scope, supplied_successor_terms};
    use super::*;
    use handbook_engine::work_state::{
        NativeWorkStateV1, WorkWriteBoundaryV1, WORK_STATE_FULL_OWNER_REACH_V1,
    };
    use handbook_sdk::local_setup::LocalInitialSetupLocatorV1;
    use handbook_sdk::work_state::*;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    struct OwnedChild(Child);
    impl Drop for OwnedChild {
        fn drop(&mut self) {
            if matches!(self.0.try_wait(), Ok(None)) {
                let _ = self.0.kill();
            }
            let _ = self.0.wait();
        }
    }

    fn wait_for_child(child: &mut Child, label: &str) -> std::process::ExitStatus {
        let start = Instant::now();
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return status;
            }
            assert!(
                start.elapsed() < Duration::from_secs(120),
                "{label} child did not complete"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn spawn_child(root: &Path, saved: &Path, mode: &str) -> OwnedChild {
        let stdout = std::fs::File::create(saved.join(format!("{mode}-child.stdout"))).unwrap();
        let stderr = std::fs::File::create(saved.join(format!("{mode}-child.stderr"))).unwrap();
        OwnedChild(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "s06_cross_process_wait::sdk_child",
                    "--ignored",
                    "--nocapture",
                ])
                .env("HANDBOOK_D10_ROOT", root)
                .env("HANDBOOK_D10_SAVED", saved)
                .env("HANDBOOK_D10_MODE", mode)
                .env("RUST_MIN_STACK", "33554432")
                .stdout(Stdio::from(stdout))
                .stderr(Stdio::from(stderr))
                .spawn()
                .unwrap(),
        )
    }

    #[test]
    #[ignore = "invoked only by the bounded D10 process test"]
    fn sdk_child() {
        let root = PathBuf::from(std::env::var_os("HANDBOOK_D10_ROOT").unwrap());
        let saved = PathBuf::from(std::env::var_os("HANDBOOK_D10_SAVED").unwrap());
        let sdk = HandbookSdkV1::open(&root);
        match std::env::var("HANDBOOK_D10_MODE").unwrap().as_str() {
            "work" => {
                let initial = LocalInitialSetupLocatorV1::from_json_bytes(
                    &std::fs::read(saved.join("initial.json")).unwrap(),
                )
                .unwrap();
                let grant = WorkGrantLocatorV1::from_json_bytes(
                    &std::fs::read(saved.join("grant.json")).unwrap(),
                )
                .unwrap();
                let input: WorkRegistrationInputV1 =
                    serde_json::from_slice(&std::fs::read(saved.join("work-input.json")).unwrap())
                        .unwrap();
                let prepared = sdk
                    .prepare_work_registration(&initial, &grant, input)
                    .unwrap();
                std::fs::write(
                    saved.join("work-locator.json"),
                    prepared.locator().canonical_json_bytes().unwrap(),
                )
                .unwrap();
                let mut boundary = |at| {
                    if at == WorkWriteBoundaryV1::Snapshot {
                        std::fs::write(saved.join("work-ready"), b"snapshot").unwrap();
                        let start = Instant::now();
                        while !saved.join("work-release").exists() {
                            assert!(
                                start.elapsed() < Duration::from_secs(120),
                                "Work release unavailable"
                            );
                            std::thread::sleep(Duration::from_millis(10));
                        }
                    }
                    Ok(())
                };
                let result = NativeWorkStateV1::register_with_boundary_for_test(
                    &root,
                    prepared,
                    &mut boundary,
                );
                std::fs::write(
                    saved.join("work-result.json"),
                    serde_json_canonicalizer::to_vec(&result).unwrap(),
                )
                .unwrap();
                assert_eq!(
                    result.disposition,
                    WorkDispositionV1::Committed,
                    "{result:?}"
                );
                std::fs::write(
                    saved.join("work-receipt.json"),
                    serde_json_canonicalizer::to_vec(&result.outcome.unwrap()).unwrap(),
                )
                .unwrap();
            }
            "governance" => {
                let request: GovernanceEstablishmentRequestV1 = serde_json::from_slice(
                    &std::fs::read(saved.join("governance-request.json")).unwrap(),
                )
                .unwrap();
                let prepared = sdk
                    .prepare_project_governance_establishment(&request)
                    .unwrap();
                std::fs::write(
                    saved.join("governance-locator.json"),
                    prepared.locator().canonical_json_bytes().unwrap(),
                )
                .unwrap();
                let result = sdk.establish_project_governance(prepared);
                std::fs::write(
                    saved.join("governance-result.json"),
                    serde_json_canonicalizer::to_vec(&result).unwrap(),
                )
                .unwrap();
                assert!(
                    matches!(
                        result,
                        ProjectGovernanceExecutionV1::Committed {
                            outcome: ProjectGovernanceCommittedV1::EstablishedFromDeferred(_),
                            ..
                        }
                    ),
                    "{result:?}"
                );
            }
            mode => panic!("unexpected D10 child mode: {mode}"),
        }
    }

    // Parse only a row already matched to the exact device/inode and owned PIDs.
    fn exact_lock_row(
        line: &str,
        major: u64,
        minor: u64,
        inode: u64,
        pid: u32,
    ) -> Option<(String, bool)> {
        let fields: Vec<_> = line.split_whitespace().collect();
        let waiting = fields.get(1) == Some(&"->");
        let offset = if waiting { 2 } else { 1 };
        if fields.len() < offset + 7
            || fields[offset] != "FLOCK"
            || fields[offset + 1] != "ADVISORY"
            || fields[offset + 2] != "WRITE"
            || fields[offset + 3].parse::<u32>().ok()? != pid
        {
            return None;
        }
        let mut identity = fields[offset + 4].split(':');
        let found_major = u64::from_str_radix(identity.next()?, 16).ok()?;
        let found_minor = u64::from_str_radix(identity.next()?, 16).ok()?;
        let found_inode = identity.next()?.parse::<u64>().ok()?;
        if identity.next().is_some()
            || (found_major, found_minor, found_inode) != (major, minor, inode)
        {
            return None;
        }
        Some((fields[0].strip_suffix(':')?.to_owned(), waiting))
    }

    #[test]
    #[ignore = "requires a precreated stable D10 fixture parent"]
    fn real_sdk_governance_waits_on_work_initialization_guard() {
        let parent =
            std::env::var_os("HANDBOOK_D10_PARENT").expect("precreated stable D10 parent required");
        let workspace = tempfile::tempdir_in(parent).unwrap().keep();
        let root = workspace.join("project");
        let saved = workspace.join("saved");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&saved).unwrap();
        println!("D10 retained workspace: {}", workspace.display());

        let sdk = HandbookSdkV1::open(&root);
        let initial = establish_initial(&sdk);
        let initial_outcome = sdk
            .resolve_local_initial_setup_request(&initial)
            .unwrap()
            .terms
            .unwrap()
            .outcome
            .unwrap();
        let prepared_check = sdk
            .prepare_local_check_terms(
                &initial,
                supplied_successor_terms(&initial, &initial_outcome.outcome_fingerprint),
            )
            .unwrap();
        let check = prepared_check.locator().clone();
        assert!(sdk
            .adopt_local_check_terms(prepared_check)
            .outcome
            .is_some());
        let selection =
            GovernanceProjectSelectionV1::InitiallyDeferred(initial.deferral.project.clone());
        let deferred = match sdk
            .resolve_current_project_governance(&selection, ADMISSION_GOVERNANCE_SCOPE_V1, None)
            .unwrap()
        {
            CurrentProjectGovernanceV1::Deferred { basis, .. } => basis,
            other => panic!("exact current D required: {other:?}"),
        };
        let request = GovernanceEstablishmentRequestV1::human_approved(
            initial.deferral.project.clone(),
            DeferredRevisionV1 {
                outcome_fingerprint: deferred.outcome_fingerprint,
                relation_fingerprint: deferred.relation_fingerprint,
            },
            7200,
            "d10-cross-process-governance",
            "Approve exact deferred establishment.",
        )
        .unwrap();
        let mut terms = WorkRegistrationTermsV1 {
            request_key: "d10-cross-process-grant".into(),
            rule_ref: WORK_REGISTRATION_RULE_V1.into(),
            mode: "local_advisory".into(),
            principal: check.terms.principal.clone(),
            agent: check.terms.agent.clone(),
            instruction: "Register ordinary leaves".into(),
            delegation: "same-project leaf registration".into(),
            approval_source_ref: "human.work".into(),
            human_approval_asserted: true,
            approved_content_fingerprint: String::new(),
            effect: "register_open_leaf".into(),
            scope: ordinary_scope(),
            owner_write_reach: WORK_STATE_FULL_OWNER_REACH_V1.into(),
            owner_read_reach: WORK_STATE_FULL_OWNER_REACH_V1.into(),
            reserved_decisions: vec![
                "composition_change".into(),
                "terms_change".into(),
                "close".into(),
            ],
            revocation_principal: check.terms.principal.clone(),
            retention: "retain_original_history".into(),
        };
        terms.approved_content_fingerprint = terms.fingerprint_approved_content().unwrap();
        let prepared = sdk
            .prepare_work_registration_terms(
                &initial,
                &check,
                terms,
                WorkTermsTransitionV1::Initial,
            )
            .unwrap();
        let grant = prepared.locator().clone();
        assert_eq!(
            sdk.activate_work_registration_terms(prepared).disposition,
            WorkDispositionV1::Committed
        );
        let input = WorkRegistrationInputV1 {
            request_key: "d10-cross-process-work".into(),
            item_key: "d10-cross-process-item".into(),
            label: "Leaf".into(),
            question: "Exact bounded work question".into(),
            actor: grant.terms.agent.clone(),
            expected_state: "absent".into(),
            composition: WorkCompositionV1::ordinary_leaf().into(),
            display_level: None,
        };
        std::fs::write(
            saved.join("initial.json"),
            initial.canonical_json_bytes().unwrap(),
        )
        .unwrap();
        std::fs::write(
            saved.join("grant.json"),
            grant.canonical_json_bytes().unwrap(),
        )
        .unwrap();
        std::fs::write(
            saved.join("work-input.json"),
            serde_json_canonicalizer::to_vec(&input).unwrap(),
        )
        .unwrap();
        std::fs::write(
            saved.join("governance-request.json"),
            serde_json_canonicalizer::to_vec(&request).unwrap(),
        )
        .unwrap();

        let mut work = spawn_child(&root, &saved, "work");
        let ready_start = Instant::now();
        while !saved.join("work-ready").exists() {
            if let Some(status) = work.0.try_wait().unwrap() {
                panic!("Work child exited before Snapshot: {status}");
            }
            assert!(
                ready_start.elapsed() < Duration::from_secs(120),
                "Work Snapshot was not reached"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let metadata = std::fs::metadata(root.join(".handbook-initialization.lock")).unwrap();
        let major = u64::from(libc::major(metadata.dev()));
        let minor = u64::from(libc::minor(metadata.dev()));
        let inode = metadata.ino();
        let mut governance = spawn_child(&root, &saved, "governance");
        let work_pid = work.0.id();
        let governance_pid = governance.0.id();
        assert_ne!(work_pid, governance_pid);
        let binding = serde_json::json!({"path": root.join(".handbook-initialization.lock"),
            "device_major": major, "device_minor": minor, "inode": inode,
            "work_pid": work_pid, "governance_pid": governance_pid});
        std::fs::write(
            saved.join("lock-binding.json"),
            serde_json_canonicalizer::to_vec(&binding).unwrap(),
        )
        .unwrap();

        let start = Instant::now();
        let mut last_matched = Vec::new();
        let matched = loop {
            let listing =
                std::fs::read_to_string("/proc/locks").expect("Linux lock observer unavailable");
            let mut holder = None;
            let mut waiter = None;
            last_matched.clear();
            for line in listing.lines() {
                if let Some((id, waiting)) = exact_lock_row(line, major, minor, inode, work_pid) {
                    last_matched.push(line.to_owned());
                    if !waiting {
                        holder = Some((id, line.to_owned()));
                    }
                }
                if let Some((id, waiting)) =
                    exact_lock_row(line, major, minor, inode, governance_pid)
                {
                    last_matched.push(line.to_owned());
                    if waiting {
                        waiter = Some((id, line.to_owned()));
                    }
                }
            }
            if let (Some((holder_id, holder_row)), Some((waiter_id, waiter_row))) = (holder, waiter)
            {
                if holder_id == waiter_id {
                    break Some((holder_row, waiter_row));
                }
            }
            if let Some(status) = governance.0.try_wait().unwrap() {
                std::fs::write(saved.join("matched-lock-rows.txt"), last_matched.join("\n"))
                    .unwrap();
                panic!("governance child exited before observed lock wait: {status}");
            }
            if let Some(status) = work.0.try_wait().unwrap() {
                std::fs::write(saved.join("matched-lock-rows.txt"), last_matched.join("\n"))
                    .unwrap();
                panic!("Work child exited before observed lock wait: {status}");
            }
            if start.elapsed() >= Duration::from_secs(120) {
                break None;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let Some((holder, waiter)) = matched else {
            std::fs::write(saved.join("matched-lock-rows.txt"), last_matched.join("\n")).unwrap();
            panic!("exact owned Work holder and governance waiter were not jointly observable");
        };
        std::fs::write(
            saved.join("matched-lock-rows.txt"),
            format!("{holder}\n{waiter}\n"),
        )
        .unwrap();
        println!(
            "D10 exact Work holder and governance waiter observed on retained initialization lock"
        );
        std::fs::write(saved.join("work-release"), b"release").unwrap();
        let work_status = wait_for_child(&mut work.0, "Work");
        let governance_status = wait_for_child(&mut governance.0, "governance");
        assert!(work_status.success(), "Work child failed: {work_status}");
        assert!(
            governance_status.success(),
            "governance child failed: {governance_status}"
        );
        let work_locator = WorkRequestLocatorV1::from_json_bytes(
            &std::fs::read(saved.join("work-locator.json")).unwrap(),
        )
        .unwrap();
        let receipt: WorkRegistrationReceiptV1 =
            serde_json::from_slice(&std::fs::read(saved.join("work-receipt.json")).unwrap())
                .unwrap();
        assert_eq!(receipt.locator, work_locator);
        let governance_locator = ProjectGovernanceLocatorV1::from_json_bytes(
            &std::fs::read(saved.join("governance-locator.json")).unwrap(),
        )
        .unwrap();
        let governance_result: ProjectGovernanceExecutionV1 =
            serde_json::from_slice(&std::fs::read(saved.join("governance-result.json")).unwrap())
                .unwrap();
        let ProjectGovernanceExecutionV1::Committed {
            outcome: ref original,
            ..
        } = governance_result
        else {
            panic!("exact governance commit missing: {governance_result:?}");
        };
        let reopened = HandbookSdkV1::open(&root);
        let current = reopened
            .resolve_current_project_governance(&selection, ADMISSION_GOVERNANCE_SCOPE_V1, None)
            .unwrap();
        assert!(
            matches!(
                current,
                CurrentProjectGovernanceV1::Established {
                    origin: EstablishedGovernanceOriginV1::FromDeferred { .. }
                }
            ),
            "{current:?}"
        );
        let replay = reopened.resolve_project_governance_request(&governance_locator);
        assert!(
            matches!(replay, ProjectGovernanceExecutionV1::Committed {
            outcome: ref replayed, delivery: GovernanceDeliveryV1::Replay
        } if replayed == original),
            "{replay:?}"
        );
        let work_replay = reopened.resolve_work_registration_request(&work_locator);
        assert_eq!(work_replay.outcome, Some(receipt));
        std::fs::write(
            saved.join("governance-current.json"),
            serde_json_canonicalizer::to_vec(&current).unwrap(),
        )
        .unwrap();
        std::fs::write(
            saved.join("governance-replay.json"),
            serde_json_canonicalizer::to_vec(&replay).unwrap(),
        )
        .unwrap();
        std::fs::write(
            saved.join("work-replay.json"),
            serde_json_canonicalizer::to_vec(&work_replay).unwrap(),
        )
        .unwrap();
        println!("D10 Work and G committed; exact originals replayed after reopen");
    }
}

#[cfg(all(windows, feature = "governance-test-support"))]
#[path = "support/s06_windows_wait_control.rs"]
mod s06_windows_wait_control;

#[cfg(all(windows, feature = "governance-test-support"))]
mod s06_windows_cross_process_wait {
    use super::s06_windows_wait_control as control;
    use super::work_state_support::{establish_initial, ordinary_scope, supplied_successor_terms};
    use super::*;
    use handbook_engine::work_state::{
        NativeWorkStateV1, WorkWriteBoundaryV1, WORK_STATE_FULL_OWNER_REACH_V1,
    };
    use handbook_sdk::local_setup::LocalInitialSetupLocatorV1;
    use handbook_sdk::work_state::*;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    struct OwnedChild(Child);
    impl Drop for OwnedChild {
        fn drop(&mut self) {
            if matches!(self.0.try_wait(), Ok(None)) {
                let _ = self.0.kill();
            }
            let _ = self.0.wait();
        }
    }

    fn wait_for_child(child: &mut Child, label: &str) -> std::process::ExitStatus {
        let start = Instant::now();
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return status;
            }
            assert!(
                start.elapsed() < Duration::from_secs(120),
                "{label} child did not complete"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn spawn_child(root: &Path, saved: &Path, mode: &str) -> OwnedChild {
        let gate = saved.join(format!("{mode}-gate"));
        std::fs::create_dir(&gate).unwrap();
        let stdout = std::fs::File::create(saved.join(format!("{mode}-child.stdout"))).unwrap();
        let stderr = std::fs::File::create(saved.join(format!("{mode}-child.stderr"))).unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "s06_windows_cross_process_wait::sdk_child",
                "--ignored",
                "--nocapture",
            ])
            .env("HANDBOOK_D16_ROOT", root)
            .env("HANDBOOK_D16_SAVED", saved)
            .env("HANDBOOK_D16_MODE", mode)
            .env("HANDBOOK_D16_GATE_DIR", &gate)
            .env("HANDBOOK_D16_GATE_ROOT", root)
            .env("HANDBOOK_D16_GATE_ROLE", mode)
            .env("RUST_MIN_STACK", "33554432")
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr))
            .spawn()
            .unwrap();
        OwnedChild(child)
    }

    #[test]
    #[ignore = "invoked only by the bounded D16 process test"]
    fn sdk_child() {
        let root = PathBuf::from(std::env::var_os("HANDBOOK_D16_ROOT").unwrap());
        let saved = PathBuf::from(std::env::var_os("HANDBOOK_D16_SAVED").unwrap());
        let sdk = HandbookSdkV1::open(&root);
        match std::env::var("HANDBOOK_D16_MODE").unwrap().as_str() {
            "work" => {
                let initial = LocalInitialSetupLocatorV1::from_json_bytes(
                    &std::fs::read(saved.join("initial.json")).unwrap(),
                )
                .unwrap();
                let grant = WorkGrantLocatorV1::from_json_bytes(
                    &std::fs::read(saved.join("grant.json")).unwrap(),
                )
                .unwrap();
                let input: WorkRegistrationInputV1 =
                    serde_json::from_slice(&std::fs::read(saved.join("work-input.json")).unwrap())
                        .unwrap();
                let prepared = sdk
                    .prepare_work_registration(&initial, &grant, input)
                    .unwrap();
                std::fs::write(
                    saved.join("work-locator.json"),
                    prepared.locator().canonical_json_bytes().unwrap(),
                )
                .unwrap();
                let mut boundary = |at| {
                    if at == WorkWriteBoundaryV1::Snapshot {
                        std::fs::write(saved.join("work-ready"), b"snapshot").unwrap();
                        let start = Instant::now();
                        while !saved.join("work-release").exists() {
                            assert!(
                                start.elapsed() < Duration::from_secs(120),
                                "Work release unavailable"
                            );
                            std::thread::sleep(Duration::from_millis(10));
                        }
                    }
                    Ok(())
                };
                std::fs::write(
                    PathBuf::from(std::env::var_os("HANDBOOK_D16_GATE_DIR").unwrap()).join("arm"),
                    b"armed",
                )
                .unwrap();
                let result = NativeWorkStateV1::register_with_boundary_for_test(
                    &root,
                    prepared,
                    &mut boundary,
                );
                std::fs::write(
                    saved.join("work-result.json"),
                    serde_json_canonicalizer::to_vec(&result).unwrap(),
                )
                .unwrap();
                assert_eq!(
                    result.disposition,
                    WorkDispositionV1::Committed,
                    "{result:?}"
                );
                std::fs::write(
                    saved.join("work-receipt.json"),
                    serde_json_canonicalizer::to_vec(&result.outcome.unwrap()).unwrap(),
                )
                .unwrap();
            }
            "governance" => {
                let request: GovernanceEstablishmentRequestV1 = serde_json::from_slice(
                    &std::fs::read(saved.join("governance-request.json")).unwrap(),
                )
                .unwrap();
                std::fs::write(
                    PathBuf::from(std::env::var_os("HANDBOOK_D16_GATE_DIR").unwrap()).join("arm"),
                    b"armed",
                )
                .unwrap();
                let prepared = sdk
                    .prepare_project_governance_establishment(&request)
                    .unwrap();
                std::fs::write(
                    saved.join("governance-locator.json"),
                    prepared.locator().canonical_json_bytes().unwrap(),
                )
                .unwrap();
                let result = sdk.establish_project_governance(prepared);
                std::fs::write(
                    saved.join("governance-result.json"),
                    serde_json_canonicalizer::to_vec(&result).unwrap(),
                )
                .unwrap();
                assert!(
                    matches!(
                        result,
                        ProjectGovernanceExecutionV1::Committed {
                            outcome: ProjectGovernanceCommittedV1::EstablishedFromDeferred(_),
                            ..
                        }
                    ),
                    "{result:?}"
                );
            }
            mode => panic!("unexpected D16 child mode: {mode}"),
        }
    }

    #[derive(Debug)]
    struct Binding {
        pid: u32,
        tid: u32,
        handle: usize,
        volume: u64,
        id: [u8; 16],
    }
    fn binding(path: &Path) -> Binding {
        let data = std::fs::read_to_string(path).unwrap();
        let fields: std::collections::BTreeMap<_, _> = data
            .split_whitespace()
            .map(|s| s.split_once('=').unwrap())
            .collect();
        let id = fields["fileid"];
        assert_eq!(id.len(), 32);
        let mut bytes = [0u8; 16];
        for i in 0..16 {
            bytes[i] = u8::from_str_radix(&id[2 * i..2 * i + 2], 16).unwrap();
        }
        Binding {
            pid: fields["pid"].parse().unwrap(),
            tid: fields["tid"].parse().unwrap(),
            handle: usize::from_str_radix(fields["handle"], 16).unwrap(),
            volume: u64::from_str_radix(fields["volume"], 16).unwrap(),
            id: bytes,
        }
    }
    fn bindings(dir: &Path, role: &str) -> Vec<PathBuf> {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|v| v.unwrap().path())
            .filter(|p| {
                p.file_name().unwrap().to_string_lossy().starts_with(role)
                    && p.extension().is_some_and(|x| x == "binding")
            })
            .collect();
        entries.sort();
        entries
    }
    fn wait_marker(path: &Path, child: &mut Child) {
        let start = Instant::now();
        while !path.is_file() {
            if let Some(s) = child.try_wait().unwrap() {
                panic!("child exited before {}: {s}", path.display())
            }
            assert!(
                start.elapsed() < Duration::from_secs(25),
                "missing {}",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    #[ignore = "requires a precreated stable D16 fixture parent"]
    fn real_sdk_governance_waits_on_work_initialization_guard() {
        let gate = PathBuf::from(
            std::env::var_os("HANDBOOK_D16_SUPERVISOR_GATE")
                .expect("external supervisor gate required"),
        );
        let gate_start = Instant::now();
        while !gate.is_file() {
            assert!(
                gate_start.elapsed() < Duration::from_secs(25),
                "external supervisor gate timed out"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let parent =
            std::env::var_os("HANDBOOK_D16_PARENT").expect("precreated stable D16 parent required");
        let workspace = tempfile::tempdir_in(parent).unwrap().keep();
        let root = workspace.join("project");
        let saved = workspace.join("saved");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&saved).unwrap();
        println!("D16 retained workspace: {}", workspace.display());

        let sdk = HandbookSdkV1::open(&root);
        let initial = establish_initial(&sdk);
        let initial_outcome = sdk
            .resolve_local_initial_setup_request(&initial)
            .unwrap()
            .terms
            .unwrap()
            .outcome
            .unwrap();
        let prepared_check = sdk
            .prepare_local_check_terms(
                &initial,
                supplied_successor_terms(&initial, &initial_outcome.outcome_fingerprint),
            )
            .unwrap();
        let check = prepared_check.locator().clone();
        assert!(sdk
            .adopt_local_check_terms(prepared_check)
            .outcome
            .is_some());
        let selection =
            GovernanceProjectSelectionV1::InitiallyDeferred(initial.deferral.project.clone());
        let deferred = match sdk
            .resolve_current_project_governance(&selection, ADMISSION_GOVERNANCE_SCOPE_V1, None)
            .unwrap()
        {
            CurrentProjectGovernanceV1::Deferred { basis, .. } => basis,
            other => panic!("exact current D required: {other:?}"),
        };
        let request = GovernanceEstablishmentRequestV1::human_approved(
            initial.deferral.project.clone(),
            DeferredRevisionV1 {
                outcome_fingerprint: deferred.outcome_fingerprint,
                relation_fingerprint: deferred.relation_fingerprint,
            },
            7200,
            "d16-cross-process-governance",
            "Approve exact deferred establishment.",
        )
        .unwrap();
        let mut terms = WorkRegistrationTermsV1 {
            request_key: "d16-cross-process-grant".into(),
            rule_ref: WORK_REGISTRATION_RULE_V1.into(),
            mode: "local_advisory".into(),
            principal: check.terms.principal.clone(),
            agent: check.terms.agent.clone(),
            instruction: "Register ordinary leaves".into(),
            delegation: "same-project leaf registration".into(),
            approval_source_ref: "human.work".into(),
            human_approval_asserted: true,
            approved_content_fingerprint: String::new(),
            effect: "register_open_leaf".into(),
            scope: ordinary_scope(),
            owner_write_reach: WORK_STATE_FULL_OWNER_REACH_V1.into(),
            owner_read_reach: WORK_STATE_FULL_OWNER_REACH_V1.into(),
            reserved_decisions: vec![
                "composition_change".into(),
                "terms_change".into(),
                "close".into(),
            ],
            revocation_principal: check.terms.principal.clone(),
            retention: "retain_original_history".into(),
        };
        terms.approved_content_fingerprint = terms.fingerprint_approved_content().unwrap();
        let prepared = sdk
            .prepare_work_registration_terms(
                &initial,
                &check,
                terms,
                WorkTermsTransitionV1::Initial,
            )
            .unwrap();
        let grant = prepared.locator().clone();
        assert_eq!(
            sdk.activate_work_registration_terms(prepared).disposition,
            WorkDispositionV1::Committed
        );
        let input = WorkRegistrationInputV1 {
            request_key: "d16-cross-process-work".into(),
            item_key: "d16-cross-process-item".into(),
            label: "Leaf".into(),
            question: "Exact bounded work question".into(),
            actor: grant.terms.agent.clone(),
            expected_state: "absent".into(),
            composition: WorkCompositionV1::ordinary_leaf().into(),
            display_level: None,
        };
        std::fs::write(
            saved.join("initial.json"),
            initial.canonical_json_bytes().unwrap(),
        )
        .unwrap();
        std::fs::write(
            saved.join("grant.json"),
            grant.canonical_json_bytes().unwrap(),
        )
        .unwrap();
        std::fs::write(
            saved.join("work-input.json"),
            serde_json_canonicalizer::to_vec(&input).unwrap(),
        )
        .unwrap();
        std::fs::write(
            saved.join("governance-request.json"),
            serde_json_canonicalizer::to_vec(&request).unwrap(),
        )
        .unwrap();

        let mut work = spawn_child(&root, &saved, "work");
        let ready_start = Instant::now();
        while !saved.join("work-ready").exists() {
            if let Some(status) = work.0.try_wait().unwrap() {
                panic!("Work child exited before Snapshot: {status}");
            }
            assert!(
                ready_start.elapsed() < Duration::from_secs(120),
                "Work Snapshot was not reached"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let work_gate = saved.join("work-gate");
        let work_bindings = bindings(&work_gate, "work-");
        let holder = binding(
            work_bindings
                .last()
                .expect("Snapshot has no prebound initialization File"),
        );
        assert_eq!(holder.pid, work.0.id());
        let actual_holder = control::holder_identity(&work.0, holder.handle);
        assert_eq!(actual_holder, (holder.volume, holder.id));
        let mut governance = spawn_child(&root, &saved, "governance");
        let gov_gate = saved.join("governance-gate");
        let binding_path = gov_gate.join("governance-0000.binding");
        wait_marker(&binding_path, &mut governance.0);
        // The record is create-new and flushed before the child enters its bounded gate.
        let waiter = binding(&binding_path);
        assert_eq!(waiter.pid, governance.0.id());
        assert_ne!(waiter.pid, holder.pid);
        assert_eq!((waiter.volume, waiter.id), (holder.volume, holder.id));
        std::fs::write(
            saved.join("lock-binding.txt"),
            format!("holder={holder:?} waiter={waiter:?}\n"),
        )
        .unwrap();
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/support/s06_windows_wait_observer.ps1");
        let stdout = std::fs::File::create(saved.join("observer.stdout")).unwrap();
        let stderr = std::fs::File::create(saved.join("observer.stderr")).unwrap();
        let mut observer = OwnedChild(
            Command::new("pwsh")
                .args(["-NoProfile", "-File"])
                .arg(script)
                .args([
                    "-ChildPid",
                    &waiter.pid.to_string(),
                    "-Tid",
                    &waiter.tid.to_string(),
                    "-RawHandle",
                    &format!("{:x}", waiter.handle),
                    "-EvidenceDir",
                ])
                .arg(&saved)
                .stdout(Stdio::from(stdout))
                .stderr(Stdio::from(stderr))
                .spawn()
                .unwrap(),
        );
        wait_marker(&saved.join("negative.ready"), &mut observer.0);
        assert!(work.0.try_wait().unwrap().is_none());
        assert!(governance.0.try_wait().unwrap().is_none());
        std::fs::write(gov_gate.join("go"), b"go").unwrap();
        std::thread::sleep(Duration::from_millis(500));
        std::fs::write(saved.join("positive.go"), b"observe").unwrap();
        let observer_status = wait_for_child(&mut observer.0, "observer");
        assert!(
            observer_status.success(),
            "observer failed: {}",
            std::fs::read_to_string(saved.join("observer.stdout")).unwrap_or_default()
        );
        let observation = std::fs::read_to_string(saved.join("observer.stdout")).unwrap();
        assert_eq!(observation.matches("PssWalkMarkerFree=0").count(), 2);
        assert_eq!(observation.matches("PssFreeSnapshot=0").count(), 2);
        assert!(work.0.try_wait().unwrap().is_none());
        assert!(governance.0.try_wait().unwrap().is_none());
        assert!(!saved.join("governance-result.json").exists());
        assert!(!saved.join("work-result.json").exists());
        assert_eq!(
            bindings(&gov_gate, "governance-").len(),
            1,
            "unexpected second pending acquisition"
        );
        println!("D16 same file, negative/positive PSS, and held Work observed before release");
        std::fs::write(saved.join("work-release"), b"release").unwrap();
        let work_status = wait_for_child(&mut work.0, "Work");
        let governance_status = wait_for_child(&mut governance.0, "governance");
        assert!(work_status.success(), "Work child failed: {work_status}");
        assert!(
            governance_status.success(),
            "governance child failed: {governance_status}"
        );
        let work_locator = WorkRequestLocatorV1::from_json_bytes(
            &std::fs::read(saved.join("work-locator.json")).unwrap(),
        )
        .unwrap();
        let receipt: WorkRegistrationReceiptV1 =
            serde_json::from_slice(&std::fs::read(saved.join("work-receipt.json")).unwrap())
                .unwrap();
        assert_eq!(receipt.locator, work_locator);
        let governance_locator = ProjectGovernanceLocatorV1::from_json_bytes(
            &std::fs::read(saved.join("governance-locator.json")).unwrap(),
        )
        .unwrap();
        let governance_result: ProjectGovernanceExecutionV1 =
            serde_json::from_slice(&std::fs::read(saved.join("governance-result.json")).unwrap())
                .unwrap();
        let ProjectGovernanceExecutionV1::Committed {
            outcome: ref original,
            ..
        } = governance_result
        else {
            panic!("exact governance commit missing: {governance_result:?}");
        };
        let reopened = HandbookSdkV1::open(&root);
        let current = reopened
            .resolve_current_project_governance(&selection, ADMISSION_GOVERNANCE_SCOPE_V1, None)
            .unwrap();
        assert!(
            matches!(
                current,
                CurrentProjectGovernanceV1::Established {
                    origin: EstablishedGovernanceOriginV1::FromDeferred { .. }
                }
            ),
            "{current:?}"
        );
        let replay = reopened.resolve_project_governance_request(&governance_locator);
        assert!(
            matches!(replay, ProjectGovernanceExecutionV1::Committed {
            outcome: ref replayed, delivery: GovernanceDeliveryV1::Replay
        } if replayed == original),
            "{replay:?}"
        );
        let work_replay = reopened.resolve_work_registration_request(&work_locator);
        assert_eq!(work_replay.outcome, Some(receipt));
        std::fs::write(
            saved.join("governance-current.json"),
            serde_json_canonicalizer::to_vec(&current).unwrap(),
        )
        .unwrap();
        std::fs::write(
            saved.join("governance-replay.json"),
            serde_json_canonicalizer::to_vec(&replay).unwrap(),
        )
        .unwrap();
        std::fs::write(
            saved.join("work-replay.json"),
            serde_json_canonicalizer::to_vec(&work_replay).unwrap(),
        )
        .unwrap();
        println!("D16 Work and G committed; exact originals replayed after reopen");
    }
}
