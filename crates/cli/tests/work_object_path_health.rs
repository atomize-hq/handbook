use handbook_sdk::contract_membrane::{parse_canonical_json, ContractLimits};
use std::fs;
use std::path::Path;
use std::process::Command;

const OBJECTS: &str = ".handbook/work-state/v1/database/objects";
fn invoke(root: &Path, json: bool) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_handbook"));
    command.args([
        "health",
        "check",
        "--scope",
        "work-object-paths",
        "--repo-root",
    ]);
    command.arg(root);
    if json {
        command.arg("--json");
    }
    command.output().unwrap()
}
fn check_machine(output: &std::process::Output) -> serde_json::Value {
    assert!(output.stderr.is_empty());
    assert!(output.stdout.ends_with(b"\n"));
    let bytes = &output.stdout[..output.stdout.len() - 1];
    let value: serde_json::Value = parse_canonical_json(bytes, &ContractLimits::packet0()).unwrap();
    let schema: serde_json::Value = serde_json::from_slice(include_bytes!(
        "../../sdk/schemas/2020-12/handbook.invocation-response/1.0.0.schema.json"
    ))
    .unwrap();
    jsonschema::validator_for(&schema)
        .unwrap()
        .validate(&value)
        .unwrap();
    assert_eq!(value["schema"]["ref"], "handbook.invocation-response@1.0.0");
    assert_eq!(
        value["response"]["use_case"]["ref"],
        "handbook.use-case.work-object-path-health@1.0.0"
    );
    value
}
#[test]
fn real_entrypoint_reports_complete_absent_and_refusal_with_typed_machine_output() {
    let dir = tempfile::tempdir().unwrap();
    let absent = invoke(dir.path(), true);
    assert!(!absent.status.success());
    let absent = check_machine(&absent);
    assert_eq!(absent["response"]["status"], "blocked");
    assert_eq!(
        absent["response"]["blockers"][0]["details"]["terminal"],
        "absent"
    );
    assert!(absent["response"]["blockers"][0]["details"]["planned_shards"].is_null());
    assert_eq!(
        absent["response"]["blockers"][0]["details"]["completed_shard_count"],
        0
    );
    fs::create_dir_all(dir.path().join(OBJECTS).join("ab")).unwrap();
    let clean = invoke(dir.path(), true);
    assert!(clean.status.success());
    let clean = check_machine(&clean);
    assert_eq!(clean["response"]["status"], "ok");
    assert_eq!(clean["response"]["data"]["fixed_completed"], 5);
    assert_eq!(clean["response"]["data"]["planned_shards"], 1);
    assert_eq!(clean["response"]["data"]["completed_shard_count"], 1);
    assert_eq!(clean["response"]["data"]["discovered_shards"], "ab");
    let human = invoke(dir.path(), false);
    assert!(human.status.success());
    assert!(String::from_utf8(human.stdout)
        .unwrap()
        .contains("No findings in the Work object path directories inspected"));
    let fault = dir.path().join(OBJECTS).join("ab/fault");
    fs::write(&fault, b"fault").unwrap();
    fs::hard_link(&fault, dir.path().join("alias")).unwrap();
    let refused = invoke(dir.path(), true);
    assert!(!refused.status.success());
    let refused = check_machine(&refused);
    assert_eq!(refused["response"]["status"], "refused");
    assert_eq!(
        refused["response"]["refusals"][0]["details"]["terminal_scope"],
        ".handbook/work-state/v1/database/objects/ab"
    );
    let human = invoke(dir.path(), false);
    assert!(!human.status.success());
    assert!(String::from_utf8(human.stdout)
        .unwrap()
        .contains(".handbook/work-state/v1/database/objects/ab"));
}

#[allow(dead_code)]
#[path = "../../sdk/tests/work_kind_support/mod.rs"]
mod work_kind_support;

#[test]
fn actual_pending_handbook_work_remains_pending_after_sdk_and_cli_observation() {
    use handbook_engine::work_state::{NativeWorkStateV1, WorkWriteBoundaryV1};
    use handbook_sdk::work_state::{WorkDispositionV1, WorkObjectPathHealthTerminalV1};
    use handbook_sdk::HandbookSdkV1;
    type InventoryRow = (String, bool, Vec<u8>, u64, u64, u32);
    fn inventory(root: &Path, directory: &Path, rows: &mut Vec<InventoryRow>) {
        let mut paths: Vec<_> = fs::read_dir(directory)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        paths.sort();
        for path in paths {
            let meta = fs::symlink_metadata(&path).unwrap();
            let is_dir = meta.is_dir();
            #[cfg(unix)]
            let (id, links, mode) = {
                use std::os::unix::fs::MetadataExt;
                (meta.ino(), meta.nlink(), meta.mode())
            };
            #[cfg(not(unix))]
            let (id, links, mode) = (0, 0, 0);
            rows.push((
                path.strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
                is_dir,
                if is_dir {
                    Vec::new()
                } else {
                    fs::read(&path).unwrap()
                },
                id,
                links,
                mode,
            ));
            if is_dir {
                inventory(root, &path, rows);
            }
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let sdk = HandbookSdkV1::open(dir.path());
    let (initial, check) = work_kind_support::setup(&sdk);
    work_kind_support::establish_kind(&sdk, &initial, &check, "seed", "project.kind.leaf@1.0.0");
    let definition = work_kind_support::definition("project.kind.leaf@2.0.0");
    let prepared = sdk
        .prepare_work_kind_establishment(
            &initial,
            &check,
            definition.clone(),
            work_kind_support::approval(&sdk, &initial, &check, &definition, "pending-health"),
        )
        .unwrap();
    let locator = prepared.locator().clone();
    let interrupted = NativeWorkStateV1::establish_kind_with_boundary_for_test(
        dir.path(),
        prepared,
        work_kind_support::fault(WorkWriteBoundaryV1::Snapshot),
    );
    assert!(interrupted.outcome.is_none());
    assert_eq!(
        sdk.resolve_work_kind_request(&locator).disposition,
        WorkDispositionV1::Pending
    );
    let mut before = Vec::new();
    inventory(dir.path(), dir.path(), &mut before);
    #[cfg(target_os = "linux")]
    let mut observer = std::env::var_os("HANDBOOK_HEALTH_WATCHER").map(|path| {
        use std::io::BufRead;
        use std::process::Stdio;
        let mut child = Command::new("/usr/bin/python3.14")
            .arg(path)
            .arg(dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut ready = String::new();
        stdout.read_line(&mut ready).unwrap();
        assert_eq!(ready.trim(), "READY");
        (child, stdout)
    });
    // Windows native proof supplies both the PowerShell executable and observer script.
    #[cfg(windows)]
    let mut observer = match (
        std::env::var_os("HANDBOOK_HEALTH_WATCHER_POWERSHELL"),
        std::env::var_os("HANDBOOK_HEALTH_WATCHER_SCRIPT"),
    ) {
        (None, None) => None,
        (Some(powershell), Some(script)) => {
            use std::io::BufRead;
            use std::process::Stdio;
            let mut child = Command::new(powershell)
                .args(["-NoProfile", "-File"])
                .arg(script)
                .arg(dir.path())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
            let mut ready = String::new();
            stdout.read_line(&mut ready).unwrap();
            assert_eq!(ready.trim(), "READY");
            Some((child, stdout))
        }
        _ => panic!("Windows health watcher requires both PowerShell and script paths"),
    };
    let observing_sdk = HandbookSdkV1::open(dir.path());
    let observation = observing_sdk.check_work_object_paths();
    assert_eq!(
        observation.terminal,
        WorkObjectPathHealthTerminalV1::Complete
    );
    drop(observation);
    drop(observing_sdk);
    let output = invoke(dir.path(), true);
    assert!(output.status.success());
    let value = check_machine(&output);
    assert_eq!(value["response"]["data"]["terminal"], "complete");
    #[cfg(target_os = "linux")]
    if let Some((mut child, mut stdout)) = observer.take() {
        use std::io::{Read, Write};
        child.stdin.take().unwrap().write_all(b"stop\n").unwrap();
        let mut evidence = String::new();
        stdout.read_to_string(&mut evidence).unwrap();
        assert!(child.wait().unwrap().success(), "observer: {evidence}");
        let value: serde_json::Value = serde_json::from_str(&evidence).unwrap();
        assert_eq!(value["events"], serde_json::json!([]));
        assert_eq!(value["inventory_equal"], true);
        assert_eq!(value["acl_equal"], true);
        println!("PENDING_READ_ONLY_OBSERVATION {evidence}");
    }
    #[cfg(windows)]
    if let Some((mut child, mut stdout)) = observer.take() {
        use std::io::{Read, Write};
        child.stdin.take().unwrap().write_all(b"stop\n").unwrap();
        let mut evidence = String::new();
        stdout.read_to_string(&mut evidence).unwrap();
        assert!(child.wait().unwrap().success(), "observer: {evidence}");
        let value: serde_json::Value = serde_json::from_str(&evidence).unwrap();
        assert_eq!(value["events"], serde_json::json!([]));
        assert_eq!(value["watcher_errors"], serde_json::json!([]));
        assert_eq!(value["inventory_equal"], true);
        assert_eq!(value["acl_equal"], true);
        println!("PENDING_READ_ONLY_OBSERVATION {evidence}");
    }
    let mut after = Vec::new();
    inventory(dir.path(), dir.path(), &mut after);
    assert_eq!(before, after);
    assert_eq!(
        sdk.resolve_work_kind_request(&locator).disposition,
        WorkDispositionV1::Pending
    );
}

#[test]
fn machine_result_covers_all_256_canonical_first_level_shards() {
    let dir = tempfile::tempdir().unwrap();
    for n in 0..=255 {
        fs::create_dir_all(dir.path().join(OBJECTS).join(format!("{n:02x}"))).unwrap();
    }
    let output = invoke(dir.path(), true);
    assert!(output.status.success());
    let value = check_machine(&output);
    let data = &value["response"]["data"];
    assert_eq!(data["planned_shards"], 256);
    assert_eq!(data["completed_shard_count"], 256);
    assert_eq!(data["discovered_shards"].as_str().unwrap().len(), 512);
    assert_eq!(data["discovered_shards"], data["completed_shards"]);
}

#[test]
fn invocation_schema_rejects_success_with_an_incomplete_health_report() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join(OBJECTS)).unwrap();
    let output = invoke(dir.path(), true);
    assert!(output.status.success());
    let mut value = check_machine(&output);
    value["response"]["data"]["terminal"] = "incomplete".into();
    let schema: serde_json::Value = serde_json::from_slice(include_bytes!(
        "../../sdk/schemas/2020-12/handbook.invocation-response/1.0.0.schema.json"
    ))
    .unwrap();
    assert!(jsonschema::validator_for(&schema)
        .unwrap()
        .validate(&value)
        .is_err());
}
