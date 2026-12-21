use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
#[cfg(unix)]
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::path::Path;
use std::process::{Command, Output, Stdio};
#[cfg(unix)]
const AUTHOR_PROJECT_CONTEXT_NOW_UTC_ENV_VAR: &str = "HANDBOOK_AUTHOR_PROJECT_CONTEXT_NOW_UTC";

const CANONICAL_CHARTER_YAML: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/specs/handbook-contract-membrane/slices/HCM-2.2/contracts/canonical-charter-boundary-v1.1.yaml"
));

const CHARTER_COVERAGE_IDS: [&str; 16] = [
    "project_shape.definition",
    "delivery.constraints",
    "delivery.default_implications",
    "operational_reality.production_state",
    "risk.domains",
    "engineering_posture.baseline",
    "policy.authority_and_revision",
    "governance.decision_authority",
    "governance.required_approvals",
    "governance.exception_policy",
    "engineering_posture.dimensions",
    "engineering_posture.red_lines",
    "governance.review_triggers",
    "governance.reassessment_triggers",
    "debt.register",
    "decisions.records",
];

fn binary() -> Command {
    Command::new(env!("CARGO_BIN_EXE_handbook"))
}

fn binary_in(dir: &Path) -> Command {
    let mut cmd = binary();
    cmd.current_dir(dir);
    cmd
}

fn run_in(dir: &Path, args: &[&str]) -> Output {
    binary_in(dir)
        .args(args)
        .output()
        .unwrap_or_else(|err| panic!("run `{}`: {err}", args.join(" ")))
}

fn run_in_with_input(dir: &Path, args: &[&str], input: &str) -> Output {
    let mut cmd = binary_in(dir);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .unwrap_or_else(|err| panic!("spawn `{}`: {err}", args.join(" ")));

    {
        let stdin = child.stdin.as_mut().expect("stdin");
        stdin
            .write_all(input.as_bytes())
            .unwrap_or_else(|err| panic!("write stdin for `{}`: {err}", args.join(" ")));
    }

    child
        .wait_with_output()
        .unwrap_or_else(|err| panic!("wait `{}`: {err}", args.join(" ")))
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("stdout utf-8")
}

fn write_file(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("mkdirs");
    }
    fs::write(path, contents).expect("write");
}

fn snapshot_files(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn visit(root: &Path, current: &Path, files: &mut BTreeMap<String, Vec<u8>>) {
        if !current.exists() {
            return;
        }
        let mut entries = fs::read_dir(current)
            .expect("read directory")
            .map(|entry| entry.expect("directory entry").path())
            .collect::<Vec<_>>();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                visit(root, &path, files);
            } else if path.is_file() {
                files.insert(
                    path.strip_prefix(root)
                        .expect("repo-relative path")
                        .to_string_lossy()
                        .replace('\\', "/"),
                    fs::read(path).expect("file bytes"),
                );
            }
        }
    }

    let mut files = BTreeMap::new();
    visit(root, root, &mut files);
    files
}

#[cfg(unix)]
fn with_project_context_now_utc<T>(value: &str, action: impl FnOnce() -> T) -> T {
    let previous = std::env::var_os(AUTHOR_PROJECT_CONTEXT_NOW_UTC_ENV_VAR);
    std::env::set_var(AUTHOR_PROJECT_CONTEXT_NOW_UTC_ENV_VAR, value);

    let result = catch_unwind(AssertUnwindSafe(action));

    match previous {
        Some(value) => std::env::set_var(AUTHOR_PROJECT_CONTEXT_NOW_UTC_ENV_VAR, value),
        None => std::env::remove_var(AUTHOR_PROJECT_CONTEXT_NOW_UTC_ENV_VAR),
    }

    match result {
        Ok(value) => value,
        Err(payload) => resume_unwind(payload),
    }
}

fn legacy_authoring_fixture_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    populate_legacy_authoring_fixture(dir)
}

fn populate_legacy_authoring_fixture(dir: tempfile::TempDir) -> tempfile::TempDir {
    fs::create_dir(dir.path().join(".git")).expect("fixture git root");
    for descriptor in handbook_engine::canonical_artifact_descriptors()
        .iter()
        .filter(|descriptor| descriptor.setup_scaffolded)
    {
        let path = dir.path().join(descriptor.relative_path);
        fs::create_dir_all(path.parent().expect("legacy artifact parent")).expect("mkdirs");
        fs::write(
            path,
            handbook_engine::setup_starter_template_bytes(descriptor.kind),
        )
        .expect("write legacy authoring fixture");
    }
    dir
}

fn valid_project_context_inputs_yaml() -> &'static str {
    r#"schema_id: "handbook.artifact.project-context"
schema_version: "1.0"
record_id: "handbook.project-context"
summary: "CLI and compiler for canonical planning artifacts and workflow proofs."
system_boundaries:
  - "Compiler and CLI crates in this repository"
ownership:
  - "compiler-team"
authoritative_references:
  - "handbook.charter@1.0.0"
known_unknowns:
  - "Future external integration requirements"
"#
}

#[cfg(unix)]
fn write_valid_selected_project_context(repo_root: &Path) {
    write_file(
        &repo_root.join(".handbook/project/context.yaml"),
        valid_project_context_inputs_yaml(),
    );
}

#[cfg(unix)]
fn expected_project_context_markdown_from_yaml() -> String {
    let decisions = handbook_engine::resolve_shipped_profile_decisions(".")
        .expect("selected Project Context decisions");
    let input = handbook_engine::parse_canonical_project_context(
        &decisions,
        valid_project_context_inputs_yaml().as_bytes(),
    )
    .expect("parse project-context yaml");
    String::from_utf8(
        handbook_engine::serialize_canonical_project_context(&decisions, &input)
            .expect("serialize canonical Project Context"),
    )
    .expect("canonical Project Context UTF-8")
}

fn valid_structured_inputs_yaml() -> String {
    let mut document = String::from("mode: guided_adaptive\ncontent:\n");
    for line in CANONICAL_CHARTER_YAML.lines() {
        document.push_str("  ");
        document.push_str(line);
        document.push('\n');
    }
    document.push_str("coverage:\n");
    for coverage_id in CHARTER_COVERAGE_IDS {
        document.push_str(&format!(
            "  - coverage_id: {coverage_id:?}\n    source_kind: user_declaration\n    value_ref: \"input://{coverage_id}\"\n    evidence_refs: []\n    confidence: high\n    freshness: null\n    sensitivity: public\n    contradiction_refs: []\n    waiver_ref: null\n"
        ));
    }
    document.push_str(
        "consumer:\n  kind: agent\n  id: handbook-charter-intake\n  version: \"1.0\"\nprompt_event_refs: []\nfinalized_at_utc: \"2026-07-20T00:00:00Z\"\nexpected_current_fingerprint: null\n",
    );
    document
}

#[test]
fn authoring_fixture_stays_inside_nearest_git_root() {
    fn ancestor_snapshot(root: &Path, fixture: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
        fn visit(
            root: &Path,
            path: &Path,
            fixture: &Path,
            entries: &mut BTreeMap<String, Option<Vec<u8>>>,
        ) {
            for entry in fs::read_dir(path).expect("read ancestor directory") {
                let path = entry.expect("ancestor entry").path();
                if path == fixture {
                    continue;
                }
                let metadata = fs::symlink_metadata(&path).expect("ancestor metadata");
                let name = path
                    .strip_prefix(root)
                    .expect("ancestor relative path")
                    .to_string_lossy()
                    .replace('\\', "/");
                if metadata.is_dir() {
                    entries.insert(name, None);
                    visit(root, &path, fixture, entries);
                } else {
                    assert!(metadata.is_file(), "unexpected ancestor entry {path:?}");
                    entries.insert(name, Some(fs::read(path).expect("ancestor file")));
                }
            }
        }

        let mut entries = BTreeMap::new();
        visit(root, root, fixture, &mut entries);
        entries
    }

    let ancestor = tempfile::tempdir().expect("owned ancestor");
    fs::create_dir(ancestor.path().join(".git")).expect("ancestor git root");
    write_file(
        &ancestor.path().join(".git/sentinel"),
        "ancestor git marker\n",
    );
    write_file(&ancestor.path().join("sentinel.txt"), "ancestor data\n");
    let fixture = populate_legacy_authoring_fixture(
        tempfile::Builder::new()
            .prefix("fixture-")
            .tempdir_in(ancestor.path())
            .expect("nested fixture"),
    );
    let inputs = fixture.path().join("charter-inputs.yaml");
    write_file(&inputs, &valid_structured_inputs_yaml());
    let before = ancestor_snapshot(ancestor.path(), fixture.path());

    let output = run_in(
        fixture.path(),
        &[
            "author",
            "charter",
            "--mode",
            "guided-adaptive",
            "--from-inputs",
            inputs.to_str().expect("UTF-8 input path"),
            "--legacy-json",
        ],
    );
    assert!(output.status.success(), "{}", stdout(&output));
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).expect("author JSON");
    assert_eq!(result["status"], "succeeded");
    let candidate = result["candidate_ref"].as_str().expect("candidate ref");
    assert!(Path::new(candidate)
        .components()
        .all(|part| matches!(part, std::path::Component::Normal(_))));
    assert!(fixture
        .path()
        .join(".handbook/evidence/charter")
        .join(candidate)
        .is_file());
    assert_eq!(ancestor_snapshot(ancestor.path(), fixture.path()), before);
}

#[test]
fn bare_charter_author_requires_structured_inputs() {
    let dir = legacy_authoring_fixture_repo();

    let output = run_in(dir.path(), &["author", "charter"]);

    assert!(!output.status.success(), "non-tty author should refuse");
    let out = stdout(&output);
    assert!(out.contains("OUTCOME: REFUSED"));
    assert!(out.contains("OPERATION: author"));
    assert!(out.contains("CODE: invalid_request"));
    assert!(out.contains("arguments do not select exactly one frozen Charter operation"));
}

#[test]
fn file_inputs_refuse_when_yaml_is_malformed() {
    let dir = legacy_authoring_fixture_repo();
    let inputs_path = dir.path().join("charter-inputs.yaml");
    write_file(&inputs_path, "project: [not valid");

    let output = run_in(
        dir.path(),
        &[
            "author",
            "charter",
            "--mode",
            "guided-adaptive",
            "--from-inputs",
            inputs_path.to_str().expect("utf-8 path"),
        ],
    );

    assert!(
        !output.status.success(),
        "malformed yaml should refuse: {}",
        stdout(&output)
    );
    let out = stdout(&output);
    assert!(out.contains("OUTCOME: REFUSED"));
    assert!(out.contains("OPERATION: author"));
    assert!(out.contains("CODE: invalid_intake_envelope"));
}

#[test]
fn stdin_inputs_refuse_when_yaml_is_malformed() {
    let dir = legacy_authoring_fixture_repo();

    let output = run_in_with_input(
        dir.path(),
        &[
            "author",
            "charter",
            "--mode",
            "guided-adaptive",
            "--from-inputs",
            "-",
        ],
        "schema_version: [broken\n",
    );

    assert!(
        !output.status.success(),
        "malformed stdin yaml should refuse: {}",
        stdout(&output)
    );
    let out = stdout(&output);
    assert!(out.contains("OUTCOME: REFUSED"));
    assert!(out.contains("OPERATION: author"));
    assert!(out.contains("CODE: invalid_intake_envelope"));
}

#[test]
fn file_inputs_preserve_malformed_yaml_refusal_even_when_truth_exists() {
    let dir = legacy_authoring_fixture_repo();
    write_file(
        &dir.path().join(".handbook/project/charter.yaml"),
        CANONICAL_CHARTER_YAML,
    );
    let inputs_path = dir.path().join("charter-inputs.yaml");
    write_file(&inputs_path, "project: [not valid");

    let output = run_in(
        dir.path(),
        &[
            "author",
            "charter",
            "--mode",
            "guided-adaptive",
            "--from-inputs",
            inputs_path.to_str().expect("utf-8 path"),
        ],
    );

    assert!(
        !output.status.success(),
        "malformed yaml should still refuse: {}",
        stdout(&output)
    );
    let out = stdout(&output);
    assert!(out.contains("OUTCOME: REFUSED"));
    assert!(out.contains("OPERATION: author"));
    assert!(out.contains("CODE: invalid_intake_envelope"));
}

#[test]
fn file_inputs_author_charter_successfully_with_deterministic_rendering() {
    let dir = legacy_authoring_fixture_repo();
    let inputs_path = dir.path().join("charter-inputs.yaml");
    write_file(&inputs_path, &valid_structured_inputs_yaml());
    let output = run_in(
        dir.path(),
        &[
            "author",
            "charter",
            "--mode",
            "guided-adaptive",
            "--from-inputs",
            inputs_path.to_str().expect("utf-8 path"),
            "--legacy-json",
        ],
    );

    assert!(
        output.status.success(),
        "file inputs should succeed: {}",
        stdout(&output)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("author JSON");
    assert_eq!(value["operation"], "author");
    assert_eq!(value["status"], "succeeded");
    assert!(value["candidate_ref"].as_str().is_some());
    assert!(value["changed_paths"]
        .as_array()
        .is_some_and(|paths| !paths.is_empty()));
    assert!(!dir.path().join(".handbook/project/charter.yaml").exists());
    assert!(!dir.path().join("artifacts/charter/CHARTER.md").exists());
    assert!(!dir.path().join("CHARTER.md").exists());
}

#[test]
fn file_inputs_author_charter_repairs_semantically_invalid_canonical_truth() {
    let dir = legacy_authoring_fixture_repo();
    let selected = dir.path().join(".handbook/project/charter.yaml");
    write_file(&selected, "schema_id: invalid-charter\n");
    let before = fs::read(&selected).expect("invalid selected Charter");
    let inputs_path = dir.path().join("charter-inputs.yaml");
    write_file(&inputs_path, &valid_structured_inputs_yaml());
    let output = run_in(
        dir.path(),
        &[
            "author",
            "charter",
            "--mode",
            "guided-adaptive",
            "--from-inputs",
            inputs_path.to_str().expect("utf-8 path"),
            "--legacy-json",
        ],
    );

    assert!(
        !output.status.success(),
        "authoring must refuse while selected truth is invalid: {}",
        stdout(&output)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("author JSON");
    assert_eq!(value["operation"], "author");
    assert_eq!(value["status"], "refused");
    assert_eq!(value["refusal"]["code"], "canonical_charter_invalid");
    assert_eq!(value["changed_paths"], serde_json::json!([]));
    assert_eq!(
        fs::read(&selected).expect("selected Charter after author"),
        before
    );
}

#[test]
fn stdin_inputs_author_charter_successfully_with_deterministic_rendering() {
    let dir = legacy_authoring_fixture_repo();
    let intake = valid_structured_inputs_yaml();
    let output = run_in_with_input(
        dir.path(),
        &[
            "author",
            "charter",
            "--mode",
            "guided-adaptive",
            "--from-inputs",
            "-",
            "--legacy-json",
        ],
        &intake,
    );

    assert!(
        output.status.success(),
        "stdin inputs should succeed: {}",
        stdout(&output)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("author JSON");
    assert_eq!(value["operation"], "author");
    assert_eq!(value["status"], "succeeded");
    assert!(value["candidate_ref"].as_str().is_some());
    assert!(!dir.path().join(".handbook/project/charter.yaml").exists());
    assert!(!dir.path().join("artifacts/charter/CHARTER.md").exists());
    assert!(!dir.path().join("CHARTER.md").exists());
}

#[test]
fn validate_from_inputs_succeeds_without_mutation() {
    let dir = legacy_authoring_fixture_repo();
    let selected = dir.path().join(".handbook/project/charter.yaml");
    write_file(&selected, CANONICAL_CHARTER_YAML);
    let before = fs::read(&selected).expect("selected Charter");
    let output = run_in(
        dir.path(),
        &["author", "charter", "--validate", "--legacy-json"],
    );

    assert!(
        output.status.success(),
        "validate should succeed: {}",
        stdout(&output)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("validate JSON");
    assert_eq!(value["operation"], "validate");
    assert_eq!(value["status"], "succeeded");
    assert_eq!(value["changed_paths"], serde_json::json!([]));
    assert_eq!(fs::read(&selected).expect("Charter after validate"), before);
}

#[test]
fn validate_refuses_without_from_inputs() {
    let dir = legacy_authoring_fixture_repo();

    let output = run_in(dir.path(), &["author", "charter", "--validate"]);

    assert!(
        !output.status.success(),
        "validate without selected truth should refuse"
    );
    let out = stdout(&output);
    assert!(out.contains("OUTCOME: REFUSED"));
    assert!(out.contains("OPERATION: validate"));
    assert!(out.contains("CODE: canonical_charter_missing"));
}

#[test]
fn bare_project_context_author_requires_structured_inputs() {
    let dir = legacy_authoring_fixture_repo();

    let output = run_in(dir.path(), &["author", "project-context"]);

    assert!(
        !output.status.success(),
        "bare project-context author should refuse"
    );
    let out = stdout(&output);
    assert!(out.contains("OUTCOME: REFUSED"));
    assert!(out.contains("CATEGORY: InvalidRequest"));
    assert!(out.contains("requires `--from-inputs <path|->`"));
    assert!(out.contains("handbook author project-context --from-inputs <path|->"));
}

#[test]
fn project_context_validate_file_and_stdin_are_non_mutating() {
    for source in ["file", "stdin"] {
        let dir = legacy_authoring_fixture_repo();
        let legacy = dir
            .path()
            .join(".handbook/project_context/PROJECT_CONTEXT.md");
        let selected = dir.path().join(".handbook/project/context.yaml");
        let before = fs::read(&legacy).expect("legacy starter project context");
        assert!(!selected.exists());

        let output = if source == "file" {
            let inputs_path = dir.path().join("project-context-inputs.yaml");
            write_file(&inputs_path, valid_project_context_inputs_yaml());
            run_in(
                dir.path(),
                &[
                    "author",
                    "project-context",
                    "--validate",
                    "--from-inputs",
                    inputs_path.to_str().expect("utf8 inputs path"),
                ],
            )
        } else {
            run_in_with_input(
                dir.path(),
                &[
                    "author",
                    "project-context",
                    "--validate",
                    "--from-inputs",
                    "-",
                ],
                valid_project_context_inputs_yaml(),
            )
        };

        assert!(output.status.success(), "{}", stdout(&output));
        let out = stdout(&output);
        assert!(out.contains("OUTCOME: VALIDATED"), "{out}");
        assert_eq!(
            fs::read(&legacy).expect("legacy project context after validation"),
            before
        );
        assert!(!selected.exists());
    }
}

#[cfg(not(unix))]
#[test]
fn project_context_author_refuses_before_mutation_without_strict_platform_support() {
    let dir = legacy_authoring_fixture_repo();
    let inputs_path = dir.path().join("project-context-inputs.yaml");
    write_file(&inputs_path, valid_project_context_inputs_yaml());
    let legacy_path = dir
        .path()
        .join(".handbook/project_context/PROJECT_CONTEXT.md");
    let legacy_before = fs::read(&legacy_path).expect("legacy starter bytes");
    let selected_path = dir.path().join(".handbook/project/context.yaml");
    assert!(!selected_path.exists());

    let output = run_in(
        dir.path(),
        &[
            "author",
            "project-context",
            "--from-inputs",
            inputs_path.to_str().expect("UTF-8 inputs path"),
        ],
    );

    assert!(!output.status.success());
    let out = stdout(&output);
    assert!(out.contains("OUTCOME: REFUSED"), "{out}");
    assert!(
        out.contains("CATEGORY: UnsupportedPlatformStrictMutation"),
        "{out}"
    );
    assert!(out.contains(".handbook/project/context.yaml"), "{out}");
    assert_eq!(
        fs::read(&legacy_path).expect("legacy bytes after refusal"),
        legacy_before
    );
    assert!(!selected_path.exists());
}

#[test]
fn project_context_file_inputs_refuse_when_yaml_is_malformed() {
    let dir = legacy_authoring_fixture_repo();
    let inputs_path = dir.path().join("project-context-inputs.yaml");
    write_file(&inputs_path, "project_summary: [not valid");

    let output = run_in(
        dir.path(),
        &[
            "author",
            "project-context",
            "--from-inputs",
            inputs_path.to_str().expect("utf-8 path"),
        ],
    );

    assert!(
        !output.status.success(),
        "malformed project-context yaml should refuse: {}",
        stdout(&output)
    );
    let out = stdout(&output);
    assert!(out.contains("OUTCOME: REFUSED"));
    assert!(out.contains("CATEGORY: MalformedStructuredInput"));
}

#[test]
fn project_context_stdin_inputs_refuse_when_yaml_is_malformed() {
    let dir = legacy_authoring_fixture_repo();

    let output = run_in_with_input(
        dir.path(),
        &["author", "project-context", "--from-inputs", "-"],
        "schema_version: [broken\n",
    );

    assert!(
        !output.status.success(),
        "malformed stdin project-context yaml should refuse: {}",
        stdout(&output)
    );
    let out = stdout(&output);
    assert!(out.contains("OUTCOME: REFUSED"));
    assert!(out.contains("CATEGORY: MalformedStructuredInput"));
    assert!(out.contains("OBJECT: author project-context"));
}

#[cfg(unix)]
#[test]
fn project_context_file_inputs_succeed() {
    let dir = legacy_authoring_fixture_repo();
    let setup = run_in(dir.path(), &["setup"]);
    assert!(
        dir.path().join(".handbook").is_dir(),
        "setup must create the system root: {}",
        stdout(&setup)
    );
    let inputs_path = dir.path().join("project-context-inputs.yaml");
    write_file(&inputs_path, valid_project_context_inputs_yaml());

    let output = with_project_context_now_utc("2026-04-21T12:34:56Z", || {
        run_in(
            dir.path(),
            &[
                "author",
                "project-context",
                "--from-inputs",
                inputs_path.to_str().expect("utf-8 path"),
            ],
        )
    });

    assert!(
        output.status.success(),
        "project-context file inputs should succeed: {}",
        stdout(&output)
    );
    let out = stdout(&output);
    assert!(out.contains("OUTCOME: AUTHORED"), "{out}");
    assert!(out.contains("MODE: structured_inputs_file"), "{out}");
    assert!(out.contains("SOURCE: "), "{out}");
    let expected_yaml = expected_project_context_markdown_from_yaml();
    let decisions = handbook_engine::resolve_shipped_profile_decisions(".").unwrap();
    let record = handbook_engine::parse_canonical_project_context(
        &decisions,
        valid_project_context_inputs_yaml().as_bytes(),
    )
    .unwrap();
    let rendered = handbook_engine::render_project_context_markdown(&record).unwrap();
    assert!(
        out.contains(&format!("BYTES WRITTEN: {}", expected_yaml.len())),
        "{out}"
    );
    assert!(
        out.contains(&format!(
            "SOURCE FINGERPRINT: {}",
            handbook_engine::project_context_source_fingerprint(expected_yaml.as_bytes()).as_str()
        )),
        "{out}"
    );
    assert!(
        out.contains(&format!(
            "RENDERED OUTPUT FINGERPRINT: {}",
            handbook_engine::project_context_rendered_fingerprint(&rendered).as_str()
        )),
        "{out}"
    );
    assert!(out.contains("RENDERED MEDIA TYPE: text/markdown"), "{out}");
    assert_eq!(
        fs::read_to_string(dir.path().join(".handbook/project/context.yaml"))
            .expect("project context"),
        expected_yaml
    );
}

#[cfg(unix)]
#[test]
fn project_context_author_refuses_to_overwrite_valid_selected_truth() {
    let dir = legacy_authoring_fixture_repo();
    write_valid_selected_project_context(dir.path());
    let selected = dir.path().join(".handbook/project/context.yaml");
    let before = fs::read(&selected).expect("selected Project Context");
    let inputs = dir.path().join("project-context-inputs.yaml");
    write_file(&inputs, valid_project_context_inputs_yaml());

    let output = run_in(
        dir.path(),
        &[
            "author",
            "project-context",
            "--from-inputs",
            inputs.to_str().expect("UTF-8 path"),
        ],
    );

    assert!(!output.status.success(), "{}", stdout(&output));
    assert!(stdout(&output).contains("CATEGORY: ExistingCanonicalTruth"));
    assert_eq!(
        fs::read(&selected).expect("Project Context after author"),
        before
    );
}

#[cfg(unix)]
#[test]
fn project_context_stdin_inputs_succeed() {
    let dir = legacy_authoring_fixture_repo();

    let output = with_project_context_now_utc("2026-04-21T12:34:56Z", || {
        run_in_with_input(
            dir.path(),
            &["author", "project-context", "--from-inputs", "-"],
            valid_project_context_inputs_yaml(),
        )
    });

    assert!(
        output.status.success(),
        "project-context stdin inputs should succeed: {}",
        stdout(&output)
    );
    let out = stdout(&output);
    assert!(out.contains("OUTCOME: AUTHORED"), "{out}");
    assert!(out.contains("MODE: structured_inputs_stdin"), "{out}");
    assert!(out.contains("SOURCE: -"), "{out}");
    assert_eq!(
        fs::read_to_string(dir.path().join(".handbook/project/context.yaml"))
            .expect("project context"),
        expected_project_context_markdown_from_yaml()
    );
}

#[cfg(unix)]
#[test]
fn project_context_file_inputs_repair_semantically_invalid_canonical_truth() {
    let dir = legacy_authoring_fixture_repo();
    write_file(
        &dir.path().join(".handbook/project/context.yaml"),
        "custom project context truth\n",
    );
    let inputs_path = dir.path().join("project-context-inputs.yaml");
    write_file(&inputs_path, valid_project_context_inputs_yaml());

    let output = with_project_context_now_utc("2026-04-21T12:34:56Z", || {
        run_in(
            dir.path(),
            &[
                "author",
                "project-context",
                "--from-inputs",
                inputs_path.to_str().expect("utf-8 path"),
            ],
        )
    });

    assert!(
        output.status.success(),
        "repair should succeed: {}",
        stdout(&output)
    );
    assert_eq!(
        fs::read_to_string(dir.path().join(".handbook/project/context.yaml"))
            .expect("project context"),
        expected_project_context_markdown_from_yaml()
    );
}

#[test]
fn charter_input_templates_and_fixtures_use_canonical_exception_record_location() {
    let shipped_template = include_str!("../../../core/library/charter/CHARTER_INPUTS.yaml.tmpl");
    let brownfield_fixture =
        include_str!("../../../tools/fixtures/charter_inputs/brownfield_external_web.yaml");
    let greenfield_fixture =
        include_str!("../../../tools/fixtures/charter_inputs/greenfield_internal_api.yaml");
    let runtime_fixture =
        include_str!("../../../tools/fixtures/charter_inputs/runtime_smoke_valid.yaml");

    for contents in [
        shipped_template,
        brownfield_fixture,
        greenfield_fixture,
        runtime_fixture,
    ] {
        assert!(
            contents.contains(".handbook/project/charter.yaml#/governance/exception_process"),
            "selected Charter exception location missing"
        );
        assert!(!contents.contains(".handbook/charter/CHARTER.md#exceptions"));
    }
}

#[test]
fn charter_boundary_refusals_preserve_exact_stdout_stderr_exit_and_filesystem() {
    let dir = legacy_authoring_fixture_repo();
    let legacy_input = dir.path().join("legacy-inputs.yaml");
    write_file(&legacy_input, "this must not be parsed\n");
    let legacy_before = snapshot_files(dir.path());

    let legacy = run_in(
        dir.path(),
        &[
            "author",
            "charter",
            "--from-inputs",
            legacy_input.to_str().expect("UTF-8 path"),
            "--legacy-json",
        ],
    );
    assert_eq!(legacy.status.code(), Some(1));
    assert_eq!(legacy.stderr, b"");
    assert_eq!(
        stdout(&legacy),
        concat!(
            "{\n",
            "  \"approval_fingerprint\": null,\n",
            "  \"approval_ref\": null,\n",
            "  \"candidate_fingerprint\": null,\n",
            "  \"candidate_ref\": null,\n",
            "  \"canonical_path\": null,\n",
            "  \"changed_paths\": [],\n",
            "  \"intake_fingerprint\": null,\n",
            "  \"intake_ref\": null,\n",
            "  \"next_actions\": [\n",
            "    \"retry with --mode guided-adaptive, express, or agent-assisted\"\n",
            "  ],\n",
            "  \"operation\": \"author\",\n",
            "  \"promotion_fingerprint\": null,\n",
            "  \"promotion_ref\": null,\n",
            "  \"refusal\": {\n",
            "    \"code\": \"legacy_input_refused\",\n",
            "    \"message\": \"--from-inputs without an explicit --mode is not a selected Charter operation\",\n",
            "    \"retryable\": false\n",
            "  },\n",
            "  \"rendered_output_fingerprint\": null,\n",
            "  \"schema_id\": \"handbook.charter-operation-result\",\n",
            "  \"schema_version\": \"1.0\",\n",
            "  \"source_fingerprint\": null,\n",
            "  \"status\": \"refused\"\n",
            "}\n"
        )
    );
    assert_eq!(snapshot_files(dir.path()), legacy_before);

    let malformed_input = dir.path().join("malformed-inputs.yaml");
    write_file(&malformed_input, "project: [not valid");
    let malformed_before = snapshot_files(dir.path());
    let malformed = run_in(
        dir.path(),
        &[
            "author",
            "charter",
            "--mode",
            "guided-adaptive",
            "--from-inputs",
            malformed_input.to_str().expect("UTF-8 path"),
        ],
    );
    assert_eq!(malformed.status.code(), Some(1));
    assert_eq!(malformed.stderr, b"");
    assert_eq!(
        stdout(&malformed),
        concat!(
            "OUTCOME: REFUSED\n",
            "OPERATION: author\n",
            "CODE: invalid_intake_envelope\n",
            "MESSAGE: Charter intake input does not match the closed engine envelope\n",
            "RETRYABLE: false\n",
            "NEXT SAFE ACTION: repair the typed Charter intake envelope and retry with an explicit --mode\n"
        )
    );
    assert_eq!(snapshot_files(dir.path()), malformed_before);
}

#[test]
fn charter_author_success_preserves_exact_json_and_filesystem_delta() {
    let dir = legacy_authoring_fixture_repo();
    let intake = valid_structured_inputs_yaml();
    let input = dir.path().join("charter-inputs.yaml");
    write_file(&input, &intake);
    let before = snapshot_files(dir.path());

    let output = run_in(
        dir.path(),
        &[
            "author",
            "charter",
            "--mode",
            "guided-adaptive",
            "--from-inputs",
            input.to_str().expect("UTF-8 path"),
            "--legacy-json",
        ],
    );
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(output.stderr, b"");
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("author JSON");
    let candidate_ref = value["candidate_ref"].as_str().expect("candidate ref");
    let intake_ref = value["intake_ref"].as_str().expect("intake ref");
    let validation_ref = serde_json::from_slice::<serde_json::Value>(
        &fs::read(
            dir.path()
                .join(".handbook/evidence/charter")
                .join(candidate_ref),
        )
        .expect("candidate bytes"),
    )
    .expect("candidate JSON")["validation_result_binding"]["validation_result_ref"]
        .as_str()
        .expect("validation ref")
        .to_owned();
    let expected = serde_json::json!({
        "schema_id": "handbook.charter-operation-result",
        "schema_version": "1.0",
        "operation": "author",
        "status": "succeeded",
        "canonical_path": null,
        "source_fingerprint": null,
        "rendered_output_fingerprint": null,
        "intake_ref": intake_ref,
        "intake_fingerprint": value["intake_fingerprint"],
        "candidate_ref": candidate_ref,
        "candidate_fingerprint": value["candidate_fingerprint"],
        "approval_ref": null,
        "approval_fingerprint": null,
        "promotion_ref": null,
        "promotion_fingerprint": null,
        "changed_paths": [
            value["changed_paths"][0],
            format!(".handbook/state/{intake_ref}"),
            format!(".handbook/state/{validation_ref}"),
            format!(".handbook/evidence/charter/{candidate_ref}"),
        ],
        "refusal": null,
        "next_actions": [
            "review the immutable candidate and record every required human approval"
        ]
    });
    let expected_stdout = format!(
        "{}\n",
        serde_json::to_string_pretty(&expected).expect("expected JSON")
    );
    assert_eq!(stdout(&output), expected_stdout);

    let after = snapshot_files(dir.path());
    let changed = after
        .keys()
        .filter(|path| !before.contains_key(*path))
        .cloned()
        .collect::<Vec<_>>();
    let mut expected_changed = vec![
        format!(".handbook/evidence/charter/{candidate_ref}"),
        value["changed_paths"][0]
            .as_str()
            .expect("normalized content")
            .to_owned(),
        format!(".handbook/state/{intake_ref}"),
        format!(".handbook/state/{validation_ref}"),
        ".handbook/state/locks/author-project_authority.lock".to_owned(),
        ".handbook/state/locks/lifecycle.lock".to_owned(),
        ".handbook/state/locks/promotion.lock".to_owned(),
        ".handbook/state/locks/registry.lock".to_owned(),
    ];
    expected_changed.sort();
    assert_eq!(changed, expected_changed);
}

#[test]
fn charter_approval_preflight_preserves_the_exact_legacy_json_shape() {
    let dir = legacy_authoring_fixture_repo();
    let before = snapshot_files(dir.path());
    let output = run_in(
        dir.path(),
        &[
            "author",
            "charter",
            "--approve-candidate",
            "candidates/candidate_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.json",
            "--approval-class",
            "Project owner approval",
            "--authority-ref",
            "Project owner",
            "--legacy-json",
        ],
    );
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(output.stderr, b"");
    assert_eq!(
        stdout(&output),
        concat!(
            "{\n",
            "  \"changed_paths\": [],\n",
            "  \"next_actions\": [\n",
            "    \"run or repair handbook setup, then retry the complete operation\"\n",
            "  ],\n",
            "  \"operation\": \"charter_approval\",\n",
            "  \"operation_id\": null,\n",
            "  \"refusal\": {\n",
            "    \"code\": \"repository_identity_unavailable\",\n",
            "    \"message\": \"repository invocation identity is unavailable\",\n",
            "    \"retryable\": false\n",
            "  },\n",
            "  \"repository_identity_fingerprint\": null,\n",
            "  \"schema_id\": \"handbook.repository-invocation-preflight-result\",\n",
            "  \"schema_version\": \"1.0\",\n",
            "  \"stage\": \"repository_identity\",\n",
            "  \"status\": \"refused\"\n",
            "}\n"
        )
    );
    let after = snapshot_files(dir.path());
    let changed = after
        .keys()
        .filter(|path| !before.contains_key(*path))
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        changed,
        vec![
            ".handbook/state/locks/promotion.lock".to_owned(),
            ".handbook/state/locks/registry.lock".to_owned(),
        ]
    );
}
