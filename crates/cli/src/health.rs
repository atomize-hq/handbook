use crate::{doctor_rendering, exit_policy};
use clap::{Args, Subcommand, ValueEnum};
use handbook_sdk::contract_membrane::{
    ContractLimits, InvocationResponseV1, TransportFailureKind, TransportFailureV1,
    UseCaseResponseV1,
};
use handbook_sdk::work_state::WorkObjectPathHealthTerminalV1;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Args, Debug)]
pub(crate) struct HealthArgs {
    #[command(subcommand)]
    command: HealthCommand,
}
#[derive(Subcommand, Debug)]
enum HealthCommand {
    /// Inspect the bounded Work object-path directory scopes once.
    Check(CheckArgs),
}
#[derive(Args, Debug)]
struct CheckArgs {
    /// Directory scope to inspect.
    #[arg(long, value_enum)]
    scope: Scope,
    /// Absolute, lexically normalized, link-free repository root.
    #[arg(long, value_name = "absolute-path")]
    repo_root: PathBuf,
}
#[derive(Clone, Debug, ValueEnum)]
enum Scope {
    WorkObjectPaths,
}

pub(crate) fn run(args: HealthArgs, machine_json: bool) -> ExitCode {
    let HealthCommand::Check(args) = args.command;
    let Scope::WorkObjectPaths = args.scope;
    let sdk = handbook_sdk::HandbookSdkV1::open(&args.repo_root);
    let observation = sdk.check_work_object_paths();
    let limits = ContractLimits::packet0();
    let invocation = UseCaseResponseV1::work_object_path_health(&observation, &limits)
        .and_then(|result| InvocationResponseV1::use_case(result, &limits));
    let invocation = match invocation {
        Ok(value) => value,
        Err(_) if machine_json => return serialization_failure(&limits),
        Err(_) => {
            return exit_policy::emit_stdout(
                b"OUTCOME: ERROR\nCATEGORY: serialization\n",
                exit_policy::failure(),
            )
        }
    };
    let status = exit_policy::terminal(invocation.terminal_status());
    if machine_json {
        return match doctor_rendering::render_invocation(&invocation) {
            Ok(bytes) => exit_policy::emit_stdout(&bytes, status),
            Err(_) => serialization_failure(&limits),
        };
    }
    let heading = match observation.terminal {
        WorkObjectPathHealthTerminalV1::Complete => {
            "No findings in the Work object path directories inspected"
        }
        WorkObjectPathHealthTerminalV1::Absent => "Work object path scope is absent",
        WorkObjectPathHealthTerminalV1::Refused => "Work object path inspection was refused",
        WorkObjectPathHealthTerminalV1::Incomplete => "Work object path coverage is incomplete",
    };
    let planned = observation
        .discovered_shards
        .as_ref()
        .map_or_else(|| "unknown".to_owned(), |s| (s.len() / 2).to_string());
    let output = format!("{heading}\nScope: work-object-paths\nInterval: {}..{} unix milliseconds (elapsed {} ms)\nCompleted fixed directory checks: {} of 5\nShards planned: {}; completed: {}\nDiscovered shards: {}\nCompleted shards: {}\nTerminal scope: {}\nError kind: {}\nDiagnostic: {}\nThe scan observes an interval and stops at first-level shards.\n",
        observation.started_unix_ms, observation.finished_unix_ms, observation.elapsed_ms, observation.fixed_completed,
        planned, observation.completed_shards.len() / 2, observation.discovered_shards.as_deref().unwrap_or("unknown"), observation.completed_shards,
        observation.terminal_scope.as_deref().unwrap_or("none"), observation.error_kind.as_deref().unwrap_or("none"), observation.diagnostic.as_deref().unwrap_or("none"));
    exit_policy::emit_stdout(output.as_bytes(), status)
}

fn serialization_failure(limits: &ContractLimits) -> ExitCode {
    let bytes = TransportFailureV1::adapter_error(
        TransportFailureKind::Serialization,
        "transport.serialization_failed",
        limits,
    )
    .and_then(|failure| InvocationResponseV1::transport_failure(failure, limits))
    .map_err(|_| ())
    .and_then(|invocation| doctor_rendering::render_invocation(&invocation).map_err(|_| ()));
    match bytes {
        Ok(bytes) => exit_policy::emit_stdout(&bytes, exit_policy::failure()),
        Err(()) => {
            eprintln!("handbook: failed to prepare transport-failure response");
            exit_policy::failure()
        }
    }
}
