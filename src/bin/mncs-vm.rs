//! `mncs-vm`: canonical VM runner and live-debug driver.
//!
//! - `mncs-vm run`: one-shot execution of an admitted artifact with
//!   an optional observation policy. Prints the outcome + record.
//! - `mncs-vm debug`: JSONL live-debug driver over stdio (`--stdio`)
//!   or a Unix socket (`--serve PATH`). One execution at a time;
//!   every request and response is a typed JSON document
//!   (`mncs.vm.debug-cli/1`). This is the process boundary the
//!   debugger drives: the execution lives in this process across
//!   requests, so stops, inspection, and resume are truthful.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

use mncs_vm::admit::{admit_owned, Admitted};
use mncs_vm::capability::{CapabilityEnv, ConstProvider, EffectRequest, EffectResponse, Provider};
use mncs_vm::debug::{DebugConfig, DebugError, DebugStart, LiveEvent, StopTarget};
use mncs_vm::engine::CallTarget;
use mncs_vm::outcome::Outcome;
use mncs_vm::resource::ResourceEnvelope;
use mncs_vm::session::{CallSpec, Session};
use mncs_vm::value::{from_wire, to_wire, Value};

const CLI_SCHEMA_VERSION: &str = "mncs.vm.debug-cli/1";
const STRUCTURED_FILE_PROVIDER_SCHEMA: &str = "mncs.vm.structured-file-provider/1";
const STRUCTURED_FILE_PROVIDER_SCHEMA_MULTI_OUTPUT: &str = "mncs.vm.structured-file-provider/2";
const STRUCTURED_DIGEST_PROVIDER_SCHEMA: &str = "mncs.vm.structured-digest-provider/1";
const FACT_MEMO_PROVIDER_SCHEMA: &str = "mncs.vm.fact-memo-provider/1";
const ED25519_VERIFY_PROVIDER_SCHEMA: &str = "mncs.vm.ed25519-verify-provider/1";
const FACT_MEMO_MAX_ENTRIES: usize = 65_536;
const MAX_STRUCTURED_FILE_INPUT_BYTES: u64 = 2 * 1024 * 1024;
const MAX_STRUCTURED_FILE_OUTPUT_BYTES: u64 = 512 * 1024;
const BATCH_SUMMARY_ARTIFACT: &[u8] =
    include_bytes!("../../native/mncs/vm/batch_summary.artifact.json");
const BATCH_SUMMARY_MODULE: &str = "mncs.vm.batch_summary.v1";
const BATCH_SUMMARY_CHUNK_SIZE: usize = 64;

fn main() {
    let argv: Vec<String> = std::env::args().collect();
    let command = argv.get(1).map(String::as_str).unwrap_or("help");
    let code = match command {
        "run" | "run-bytes" => cmd_run(&argv[2..], command == "run-bytes"),
        "batch" => cmd_batch(&argv[2..]),
        "serve" => cmd_serve(&argv[2..]),
        "describe" => {
            println!("{}", runtime_description());
            0
        }
        "admit" => cmd_admit(&argv[2..]),
        "compile" => cmd_compile(&argv[2..]),
        "debug" => cmd_debug(&argv[2..]),
        "version" => {
            println!("mncs-vm {}", env!("CARGO_PKG_VERSION"));
            0
        }
        _ => {
            print_help();
            if command == "help" {
                0
            } else {
                2
            }
        }
    };
    std::process::exit(code);
}

fn print_help() {
    println!(
        "mncs-vm: canonical MNCS VM runner and live-debug driver\n\nusage:\n  \
         mncs-vm run|run-bytes --artifact FILE|--compile FILE --callable MODULE::NAME|--function ID\n    \
         [--args FILE] [--type-args FILE] [--envelope FILE] [--observe POLICY]\n    \
         [--provider CAP=FILE]... [--output FILE]\n  mncs-vm batch --artifact FILE --calls FILE --output FILE [--workers N] [--envelope FILE] [--provider CAP=FILE]...\n  mncs-vm serve --artifact FILE [--provider CAP=FILE]...\n  mncs-vm describe\n  mncs-vm admit --artifact FILE\n  mncs-vm compile FILE --output FILE\n  mncs-vm debug --stdio\n  mncs-vm debug --serve SOCKET\n  mncs-vm version"
    );
}

const SESSION_SCHEMA: &str = "mncs.vm.session/1";
const MAX_SESSION_REQUEST_BYTES: u64 = 16 * 1024 * 1024;

fn runtime_description() -> serde_json::Value {
    let build_origin: serde_json::Value = serde_json::from_str(include_str!(concat!(
        env!("OUT_DIR"),
        "/mncs-vm-build-receipt.json"
    )))
    .expect("embedded VM build receipt");
    serde_json::json!({"schema_version":"mncs.vm.runtime-provider/1", "version":env!("CARGO_PKG_VERSION"),
        "artifact_schema":mncs_vm::artifact::ARTIFACT_SCHEMA_VERSION,
        "vm_contract":mncs_vm::artifact::VM_CONTRACT,
        "ssa_schemas":mncs_vm::artifact::ACCEPTED_SSA_SCHEMAS,
        "execution_request_schema":"0.1", "session_schema":SESSION_SCHEMA,
        "debug_schema":"mncs.vm.debug/1", "debug_cli_schema":CLI_SCHEMA_VERSION,
        "modes":["run", "batch", "serve", "debug"],
        "capability_binding":"explicit --provider bindings supported in run, batch, serve, and debug; empty by default",
        "build_origin":build_origin})
}

fn selected_artifact(argv: &[String]) -> Result<Admitted, String> {
    if argv.len() != 2 || argv[0] != "--artifact" {
        return Err("requires --artifact FILE".into());
    }
    load_admitted(Some(Path::new(&argv[1])), None)
}

fn cmd_admit(argv: &[String]) -> i32 {
    match selected_artifact(argv) {
        Ok(admitted) => {
            println!(
                "{}",
                serde_json::json!({"schema_version":"mncs.vm.admission/1", "status":"admitted", "artifact_id":admitted.artifact_id(), "runtime":runtime_description()})
            );
            0
        }
        Err(reason) => {
            println!(
                "{}",
                serde_json::json!({"schema_version":"mncs.vm.admission/1", "status":"refused", "reason":reason})
            );
            2
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionRequest {
    schema_version: String,
    id: serde_json::Value,
    request: mncs_model::ExecutionRequest,
    #[serde(default)]
    envelope: Option<ResourceEnvelope>,
    #[serde(default)]
    callable_reference: Option<TestCallableReference>,
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct TestCallableReference {
    artifact_identity: String,
    callable_identity: String,
    declaration_identity: String,
    test_case_identity: String,
    signature_identity: String,
}

fn parse_serve_args(argv: &[String]) -> Result<(PathBuf, Vec<(String, PathBuf)>), String> {
    let mut artifact_path: Option<PathBuf> = None;
    let mut providers: Vec<(String, PathBuf)> = Vec::new();
    let mut index = 0;
    while index < argv.len() {
        match argv[index].as_str() {
            "--artifact" => {
                index += 1;
                let Some(path) = argv.get(index) else {
                    return Err("serve --artifact needs a path".into());
                };
                artifact_path = Some(PathBuf::from(path));
            }
            "--provider" => {
                index += 1;
                let Some(spec) = argv.get(index) else {
                    return Err("serve --provider needs CAP=FILE".into());
                };
                let Some((capability, path)) = spec.split_once('=') else {
                    return Err("serve --provider needs CAP=FILE".into());
                };
                providers.push((capability.to_owned(), PathBuf::from(path)));
            }
            other => return Err(format!("serve: unknown option {other}")),
        }
        index += 1;
    }
    let Some(artifact_path) = artifact_path else {
        return Err("requires --artifact FILE".into());
    };
    Ok((artifact_path, providers))
}

fn cmd_serve(argv: &[String]) -> i32 {
    let (artifact_path, providers) = match parse_serve_args(argv) {
        Ok(parsed) => parsed,
        Err(reason) => return run_error(&reason),
    };
    let admitted = match load_admitted(Some(&artifact_path), None) {
        Ok(a) => a,
        Err(reason) => return run_error(&reason),
    };
    let caps = if providers.is_empty() {
        CapabilityEnv::empty()
    } else {
        match load_capabilities_for_artifact(&providers, &admitted) {
            Ok(caps) => caps,
            Err(reason) => return run_error(&reason),
        }
    };
    let mut session = Session::open(&admitted);
    println!(
        "{}",
        serde_json::json!({"schema_version":SESSION_SCHEMA,"status":"ready","artifact_id":admitted.artifact_id(),"runtime":runtime_description()})
    );
    if std::io::stdout().flush().is_err() {
        return 2;
    }
    let mut input = std::io::stdin().lock();
    loop {
        let mut line = String::new();
        // Bounded stdio only; no listener, ambient effects or unbounded input allocation.
        match std::io::Read::take(&mut input, MAX_SESSION_REQUEST_BYTES + 1).read_line(&mut line) {
            Ok(0) => return 0,
            Ok(_) if line.len() as u64 > MAX_SESSION_REQUEST_BYTES => {
                return run_error("session request exceeds byte bound")
            }
            Ok(_) => (),
            Err(error) => return run_error(&error.to_string()),
        }
        let parsed = serde_json::from_str::<SessionRequest>(&line).map_err(|e| e.to_string());
        let id = serde_json::from_str::<serde_json::Value>(&line)
            .ok()
            .and_then(|v| v.get("id").cloned());
        let result = parsed.and_then(|call| {
            if call.schema_version != SESSION_SCHEMA { return Err("unsupported session schema".into()); }
            let target = call.request.target.clone();
            if let Some(reference) = &call.callable_reference {
                let index = admitted.callable_by_name(&target.module, &target.function)
                    .ok_or_else(|| "test callable unavailable".to_owned())?;
                let binding = admitted.artifact.callables[index].test_binding.as_ref()
                    .ok_or_else(|| "callable has no compiler test binding".to_owned())?;
                if reference.artifact_identity != admitted.artifact_id()
                    || reference.callable_identity != binding.callable_identity.0
                    || reference.declaration_identity != binding.declaration_identity.0
                    || Some(reference.test_case_identity.as_str()) != binding.test_case_identity.as_ref().map(|id| id.0.as_str())
                    || reference.signature_identity != binding.signature_identity
                { return Err("test callable identity reference mismatch".into()); }
            }
            let spec = CallSpec::from_request(call.request, call.envelope.as_ref())?;
            let (outcome, record) = session.call(&caps, spec);
            let status = match outcome {
                Outcome::Completed => "returned", Outcome::BudgetExhausted { .. } => "budget_exhausted",
                Outcome::Unsupported { .. } => "unsupported", Outcome::InvalidRequest { .. } => "invalid_request",
                _ => "runtime_failure",
            };
            let execution = serde_json::json!({"schema_version":"0.1", "status":status,
                "target":target, "artifact_identity":record.artifact_id, "function_identity":record.callable_function,
                "backend":"mncs-vm-direct", "steps":record.usage.steps,
                "returned":record.returned.iter().map(mncs_vm::value::to_wire).collect::<Vec<_>>(),
                "invoked_callable":call.callable_reference,
                "failure_reason":if outcome.is_completed()? { None } else { Some(serde_json::to_value(&outcome).unwrap()) }});
            Ok(serde_json::json!({"id":call.id,"schema_version":SESSION_SCHEMA,"ok":true,"result":{"outcome":outcome,"record":record,"execution":execution}}))
        }).unwrap_or_else(|reason| serde_json::json!({"id":id,"schema_version":SESSION_SCHEMA,"ok":false,"reason":reason}));
        println!("{result}");
        if std::io::stdout().flush().is_err() {
            return 2;
        }
    }
}

// ---------------------------------------------------------------------------
// run: one-shot execution
// ---------------------------------------------------------------------------

fn cmd_run(argv: &[String], bytes: bool) -> i32 {
    // Bytes mode reserves stdout exclusively for the completed value.
    let fail = |message: &str| {
        if !bytes {
            return run_error(message);
        }
        eprintln!(
            "{}",
            serde_json::json!({"outcome": Outcome::InvalidRequest { reason: message.to_owned() }})
        );
        1
    };
    let mut artifact_path: Option<PathBuf> = None;
    let mut compile_path: Option<PathBuf> = None;
    let mut callable: Option<String> = None;
    let mut function: Option<String> = None;
    let mut args_path: Option<PathBuf> = None;
    let mut type_args_path: Option<PathBuf> = None;
    let mut envelope_path: Option<PathBuf> = None;
    let mut observe_path: Option<PathBuf> = None;
    let mut providers: Vec<(String, PathBuf)> = Vec::new();
    let mut output_path: Option<PathBuf> = None;
    let mut index = 0;
    while index < argv.len() {
        let key = argv[index].as_str();
        let value = |position: usize| -> Option<&str> {
            if position + 1 < argv.len() {
                Some(argv[position + 1].as_str())
            } else {
                None
            }
        };
        match key {
            "--artifact" => {
                let Some(path) = value(index) else {
                    return usage_error("run --artifact needs a path");
                };
                artifact_path = Some(PathBuf::from(path));
                index += 2;
            }
            "--compile" => {
                let Some(path) = value(index) else {
                    return usage_error("run --compile needs a path");
                };
                compile_path = Some(PathBuf::from(path));
                index += 2;
            }
            "--callable" => {
                let Some(name) = value(index) else {
                    return usage_error("run --callable needs MODULE::NAME");
                };
                callable = Some(name.to_owned());
                index += 2;
            }
            "--function" => {
                let Some(name) = value(index) else {
                    return usage_error("run --function needs an identity");
                };
                function = Some(name.to_owned());
                index += 2;
            }
            "--args" => {
                let Some(path) = value(index) else {
                    return usage_error("run --args needs a path");
                };
                args_path = Some(PathBuf::from(path));
                index += 2;
            }
            "--type-args" => {
                let Some(path) = value(index) else {
                    return usage_error("run --type-args needs a path");
                };
                type_args_path = Some(PathBuf::from(path));
                index += 2;
            }
            "--envelope" => {
                let Some(path) = value(index) else {
                    return usage_error("run --envelope needs a path");
                };
                envelope_path = Some(PathBuf::from(path));
                index += 2;
            }
            "--observe" => {
                let Some(path) = value(index) else {
                    return usage_error("run --observe needs a path");
                };
                observe_path = Some(PathBuf::from(path));
                index += 2;
            }
            "--provider" => {
                let Some(binding) = value(index) else {
                    return usage_error("run --provider needs CAP=FILE");
                };
                let Some((capability, path)) = binding.split_once('=') else {
                    return usage_error("run --provider needs CAP=FILE");
                };
                providers.push((capability.to_owned(), PathBuf::from(path)));
                index += 2;
            }
            "--output" => {
                let Some(path) = value(index) else {
                    return usage_error("run --output needs a path");
                };
                output_path = Some(PathBuf::from(path));
                index += 2;
            }
            other => return usage_error(&format!("run: unknown option {other}")),
        }
    }
    if artifact_path.is_some() == compile_path.is_some() {
        return usage_error("run needs exactly one of --artifact or --compile");
    }
    if callable.is_some() == function.is_some() {
        return usage_error("run needs exactly one of --callable or --function");
    }
    let admitted = match load_admitted(artifact_path.as_deref(), compile_path.as_deref()) {
        Ok(admitted) => admitted,
        Err(message) => return fail(&message),
    };
    let target = match (callable, function) {
        (Some(name), None) => {
            let Some((module, callable_name)) = name.split_once("::") else {
                return usage_error("run --callable needs MODULE::NAME");
            };
            CallTarget::ByName {
                module: module.to_owned(),
                name: callable_name.to_owned(),
            }
        }
        (None, Some(identity)) => CallTarget::ByFunction { function: identity },
        _ => unreachable!("validated above"),
    };
    let arguments = match load_json_array(args_path.as_deref()) {
        Ok(arguments) => arguments,
        Err(message) => return fail(&message),
    };
    let type_arguments = match load_json_type_args(type_args_path.as_deref()) {
        Ok(type_arguments) => type_arguments,
        Err(message) => return fail(&message),
    };
    let envelope = match load_envelope(envelope_path.as_deref()) {
        Ok(envelope) => envelope,
        Err(message) => return fail(&message),
    };
    let caps = match load_capabilities_for_artifact(&providers, &admitted) {
        Ok(caps) => caps,
        Err(message) => return fail(&message),
    };
    let mut session = Session::open(&admitted);
    let (outcome, record) = if let Some(policy_path) = observe_path {
        let policy = match load_policy(&policy_path) {
            Ok(policy) => policy,
            Err(message) => return fail(&message),
        };
        let config = DebugConfig {
            policy,
            stops: Vec::new(),
            stop_on_abnormal_terminal: false,
        };
        let spec = CallSpec {
            target,
            arguments,
            type_arguments,
            envelope,
        };
        match session.start_debug(&caps, spec, config) {
            DebugStart::Finished(finished) => (finished.outcome, finished.record),
            DebugStart::Stopped(_, stop) => {
                return fail(&format!(
                    "unexpected stop with no conditions: {}",
                    stop.stop_sequence
                ));
            }
        }
    } else {
        let spec = CallSpec {
            target,
            arguments,
            type_arguments,
            envelope,
        };
        session.call(&caps, spec)
    };
    if !bytes || output_path.is_some() {
        let document = serde_json::json!({"outcome": outcome, "record": record});
        let text = serde_json::to_string_pretty(&document).expect("execution record");
        if let Some(path) = output_path {
            if let Err(error) = std::fs::write(&path, format!("{text}\n")) {
                return fail(&format!("cannot write {}: {error}", path.display()));
            }
        } else {
            println!("{text}");
        }
    }
    if !bytes {
        return 0;
    }
    if !matches!(outcome, Outcome::Completed) {
        eprintln!("{}", serde_json::json!({"outcome": outcome}));
        return 1;
    }
    // Empty sequences need the admitted element type too. Validate the
    // entire value before emitting the first byte. No host formatting.
    let Some(module) = admitted.ssa_module() else {
        return fail("no admitted SSA module");
    };
    let outputs = module
        .functions
        .iter()
        .find(|function| function.identity.0 == record.callable_function)
        .map(|function| function.outputs.as_slice());
    let (Some([output]), [Value::Sequence { elements }]) = (outputs, record.returned.as_slice())
    else {
        return fail("run-bytes requires one byte sequence result");
    };
    if !matches!(&output.ty, mncs_model::BodyType::Sequence { element, .. }
        if matches!(element.as_ref(), mncs_model::BodyType::Byte))
        || !mncs_vm::value::value_matches_ssa_type(module, &output.ty, &record.returned[0])
    {
        return fail("run-bytes requires one byte sequence result");
    }
    let mut stdout = std::io::stdout().lock();
    let mut buffer = [0u8; 4096];
    for chunk in elements.chunks(buffer.len()) {
        for (dst, value) in buffer.iter_mut().zip(chunk) {
            let Value::Byte(byte) = value else {
                unreachable!("validated byte sequence")
            };
            *dst = *byte;
        }
        if let Err(error) = stdout.write_all(&buffer[..chunk.len()]) {
            eprintln!("mncs-vm: stdout write failed: {error}");
            return 1;
        }
    }
    if let Err(error) = stdout.flush() {
        eprintln!("mncs-vm: stdout flush failed: {error}");
        return 1;
    }
    0
}

fn usage_error(message: &str) -> i32 {
    eprintln!("mncs-vm: {message}");
    2
}

// ---------------------------------------------------------------------------
// batch: many calls, one admission, one process
// ---------------------------------------------------------------------------

#[derive(serde::Deserialize)]
struct BatchCall {
    id: String,
    request: mncs_model::ExecutionRequest,
}

#[derive(Clone, Debug, Default)]
struct NativeBatchSummaryState {
    calls: u64,
    completed: u64,
    program_failure: u64,
    trap: u64,
    capability_denied: u64,
    unsupported: u64,
    invalid_request: u64,
    budget_exhausted: u64,
    provider_failure: u64,
    host_failure: u64,
    terminated: u64,
    steps_total: u64,
    steps_max: u64,
    memory_cells_max: u64,
    effects_total: u64,
    call_depth_max: u64,
    unrecognized_outcomes: u64,
    overflowed: bool,
}

#[derive(Clone, Debug)]
struct BatchCallFacts {
    outcome_tag: Vec<u8>,
    steps: u64,
    memory_cells: u64,
    effects: u64,
    call_depth: u64,
}

fn batch_u64_value(value: u64) -> mncs_model::ExecutionValue {
    mncs_model::ExecutionValue::Integer {
        value: i128::from(value),
        ty: mncs_model::IntegerType {
            bits: 64,
            signed: false,
        },
    }
}

fn batch_sequence(values: Vec<mncs_model::ExecutionValue>) -> mncs_model::ExecutionValue {
    mncs_model::ExecutionValue::Sequence {
        values: std::sync::Arc::new(values),
    }
}

fn batch_summary_arguments(
    state: &NativeBatchSummaryState,
    facts: &[BatchCallFacts],
) -> Vec<mncs_model::ExecutionValue> {
    use mncs_model::ExecutionValue as WireValue;

    let mut arguments = vec![
        batch_u64_value(state.calls),
        batch_u64_value(state.completed),
        batch_u64_value(state.program_failure),
        batch_u64_value(state.trap),
        batch_u64_value(state.capability_denied),
        batch_u64_value(state.unsupported),
        batch_u64_value(state.invalid_request),
        batch_u64_value(state.budget_exhausted),
        batch_u64_value(state.provider_failure),
        batch_u64_value(state.host_failure),
        batch_u64_value(state.terminated),
        batch_u64_value(state.steps_total),
        batch_u64_value(state.steps_max),
        batch_u64_value(state.memory_cells_max),
        batch_u64_value(state.effects_total),
        batch_u64_value(state.call_depth_max),
        batch_u64_value(state.unrecognized_outcomes),
        WireValue::Boolean {
            value: state.overflowed,
        },
    ];
    arguments.push(batch_sequence(
        facts
            .iter()
            .map(|fact| {
                batch_sequence(
                    fact.outcome_tag
                        .iter()
                        .copied()
                        .map(|value| WireValue::Byte {
                            value: i128::from(value),
                        })
                        .collect(),
                )
            })
            .collect(),
    ));
    for values in [
        facts.iter().map(|fact| fact.steps).collect::<Vec<_>>(),
        facts
            .iter()
            .map(|fact| fact.memory_cells)
            .collect::<Vec<_>>(),
        facts.iter().map(|fact| fact.effects).collect::<Vec<_>>(),
        facts.iter().map(|fact| fact.call_depth).collect::<Vec<_>>(),
    ] {
        arguments.push(batch_sequence(
            values.into_iter().map(batch_u64_value).collect(),
        ));
    }
    arguments
}

fn batch_summary_field<'a>(
    fields: &'a [(String, mncs_model::ExecutionValue)],
    name: &str,
) -> Result<&'a mncs_model::ExecutionValue, String> {
    fields
        .iter()
        .find_map(|(field, value)| (field == name).then_some(value))
        .ok_or_else(|| format!("native batch summary omitted field {name:?}"))
}

fn batch_summary_number(
    fields: &[(String, mncs_model::ExecutionValue)],
    name: &str,
) -> Result<u64, String> {
    match batch_summary_field(fields, name)? {
        mncs_model::ExecutionValue::Integer { value, .. } => u64::try_from(*value)
            .map_err(|_| format!("native batch summary field {name:?} is outside u64")),
        value => Err(format!(
            "native batch summary field {name:?} is not an integer: {value:?}"
        )),
    }
}

fn batch_summary_bool(
    fields: &[(String, mncs_model::ExecutionValue)],
    name: &str,
) -> Result<bool, String> {
    match batch_summary_field(fields, name)? {
        mncs_model::ExecutionValue::Boolean { value } => Ok(*value),
        value => Err(format!(
            "native batch summary field {name:?} is not a boolean: {value:?}"
        )),
    }
}

fn decode_batch_summary(
    value: &mncs_model::ExecutionValue,
) -> Result<NativeBatchSummaryState, String> {
    let mncs_model::ExecutionValue::Record { name, fields, .. } = value else {
        return Err(format!("native summary returned a non-record: {value:?}"));
    };
    if name != "BatchSummary" {
        return Err(format!(
            "native summary returned unexpected record {name:?}"
        ));
    }
    let fields = fields.as_slice();
    if !batch_summary_bool(fields, "valid")? {
        return Err("native summary rejected metric sequences with unequal lengths".to_owned());
    }
    let state = NativeBatchSummaryState {
        calls: batch_summary_number(fields, "calls")?,
        completed: batch_summary_number(fields, "completed")?,
        program_failure: batch_summary_number(fields, "program_failure")?,
        trap: batch_summary_number(fields, "trap")?,
        capability_denied: batch_summary_number(fields, "capability_denied")?,
        unsupported: batch_summary_number(fields, "unsupported")?,
        invalid_request: batch_summary_number(fields, "invalid_request")?,
        budget_exhausted: batch_summary_number(fields, "budget_exhausted")?,
        provider_failure: batch_summary_number(fields, "provider_failure")?,
        host_failure: batch_summary_number(fields, "host_failure")?,
        terminated: batch_summary_number(fields, "terminated")?,
        steps_total: batch_summary_number(fields, "steps_total")?,
        steps_max: batch_summary_number(fields, "steps_max")?,
        memory_cells_max: batch_summary_number(fields, "memory_cells_max")?,
        effects_total: batch_summary_number(fields, "effects_total")?,
        call_depth_max: batch_summary_number(fields, "call_depth_max")?,
        unrecognized_outcomes: batch_summary_number(fields, "unrecognized_outcomes")?,
        overflowed: batch_summary_bool(fields, "overflowed")?,
    };
    if state.unrecognized_outcomes != 0 {
        return Err(format!(
            "native summary encountered {} unrecognized outcome tags",
            state.unrecognized_outcomes
        ));
    }
    if state.overflowed {
        return Err("native batch summary counter overflow".to_owned());
    }
    Ok(state)
}

fn summarize_batch_chunk(
    session: &mut Session,
    caps: &CapabilityEnv,
    state: &NativeBatchSummaryState,
    facts: &[BatchCallFacts],
) -> Result<NativeBatchSummaryState, String> {
    if facts.len() > BATCH_SUMMARY_CHUNK_SIZE {
        return Err("native batch summary chunk exceeds its bound".to_owned());
    }
    let (outcome, record) = session.call(
        caps,
        CallSpec {
            target: CallTarget::ByName {
                module: BATCH_SUMMARY_MODULE.to_owned(),
                name: "summarize_chunk".to_owned(),
            },
            arguments: batch_summary_arguments(state, facts),
            type_arguments: Vec::new(),
            envelope: ResourceEnvelope::default(),
        },
    );
    if !outcome.is_completed()? {
        return Err(format!("native batch summary failed: {outcome:?}"));
    }
    if record.returned.len() != 1 {
        return Err(format!(
            "native batch summary returned {} values, expected one",
            record.returned.len()
        ));
    }
    decode_batch_summary(&to_wire(&record.returned[0]))
}

impl NativeBatchSummaryState {
    fn outcome_counts(&self) -> BTreeMap<String, u64> {
        [
            ("completed", self.completed),
            ("program_failure", self.program_failure),
            ("trap", self.trap),
            ("capability_denied", self.capability_denied),
            ("unsupported", self.unsupported),
            ("invalid_request", self.invalid_request),
            ("budget_exhausted", self.budget_exhausted),
            ("provider_failure", self.provider_failure),
            ("host_failure", self.host_failure),
            ("terminated", self.terminated),
        ]
        .into_iter()
        .filter_map(|(tag, count)| (count != 0).then(|| (tag.to_owned(), count)))
        .collect()
    }
}

fn cmd_batch(argv: &[String]) -> i32 {
    let mut artifact_path: Option<PathBuf> = None;
    let mut calls_path: Option<PathBuf> = None;
    let mut output_path: Option<PathBuf> = None;
    let mut envelope_path: Option<PathBuf> = None;
    let mut providers: Vec<(String, PathBuf)> = Vec::new();
    let mut workload_profile = mncs_vm::session::WorkloadProfile::Standard;
    let mut workers: usize = 1;
    let mut index = 0;
    while index < argv.len() {
        match argv[index].as_str() {
            "--artifact" => {
                index += 1;
                artifact_path = argv.get(index).map(PathBuf::from);
                if artifact_path.is_none() {
                    return usage_error("batch --artifact needs a path");
                }
            }
            "--calls" => {
                index += 1;
                calls_path = argv.get(index).map(PathBuf::from);
                if calls_path.is_none() {
                    return usage_error("batch --calls needs a path");
                }
            }
            "--output" => {
                index += 1;
                output_path = argv.get(index).map(PathBuf::from);
                if output_path.is_none() {
                    return usage_error("batch --output needs a path");
                }
            }
            "--envelope" => {
                index += 1;
                envelope_path = argv.get(index).map(PathBuf::from);
                if envelope_path.is_none() {
                    return usage_error("batch --envelope needs a path");
                }
            }
            "--provider" => {
                index += 1;
                let Some(spec) = argv.get(index) else {
                    return usage_error("batch --provider needs CAP=FILE");
                };
                let Some((capability, path)) = spec.split_once('=') else {
                    return usage_error("batch --provider needs CAP=FILE");
                };
                providers.push((capability.to_owned(), PathBuf::from(path)));
            }
            "--workload-profile" => {
                index += 1;
                match argv.get(index).map(String::as_str) {
                    Some("standard") => {
                        workload_profile = mncs_vm::session::WorkloadProfile::Standard;
                    }
                    Some("compiler") => {
                        workload_profile = mncs_vm::session::WorkloadProfile::Compiler;
                    }
                    Some(other) => {
                        return usage_error(&format!(
                            "batch --workload-profile must be standard or compiler, got {other}"
                        ));
                    }
                    None => {
                        return usage_error("batch --workload-profile needs standard or compiler");
                    }
                }
            }
            "--workers" => {
                index += 1;
                match argv.get(index).and_then(|s| s.parse::<usize>().ok()) {
                    Some(n) if (1..=64).contains(&n) => {
                        workers = n;
                    }
                    Some(n) => {
                        return usage_error(&format!(
                            "batch --workers must be between 1 and 64, got {n}"
                        ));
                    }
                    None => {
                        return usage_error("batch --workers needs an integer between 1 and 64");
                    }
                }
            }
            flag => return usage_error(&format!("batch: unknown option {flag}")),
        }
        index += 1;
    }
    let (Some(artifact_path), Some(calls_path), Some(output_path)) =
        (artifact_path, calls_path, output_path)
    else {
        return usage_error(
            "usage: mncs-vm batch --artifact FILE --calls FILE --output FILE [--workers N] [--envelope FILE]",
        );
    };
    let admitted = match load_admitted(Some(&artifact_path), None) {
        Ok(admitted) => admitted,
        Err(message) => return run_error(&message),
    };
    let envelope = match load_envelope(envelope_path.as_deref()) {
        Ok(envelope) => envelope,
        Err(message) => return run_error(&message),
    };
    let calls_text = match std::fs::read_to_string(&calls_path) {
        Ok(text) => text,
        Err(error) => return run_error(&format!("cannot read {}: {error}", calls_path.display())),
    };
    let calls: Vec<BatchCall> = match serde_json::from_str(&calls_text) {
        Ok(calls) => calls,
        Err(error) => return run_error(&format!("bad calls {}: {error}", calls_path.display())),
    };
    let caps = if providers.is_empty() {
        CapabilityEnv::empty()
    } else {
        match load_capabilities_for_artifact(&providers, &admitted) {
            Ok(caps) => caps,
            Err(message) => return run_error(&message),
        }
    };
    let summary_admitted = match admit_owned(BATCH_SUMMARY_ARTIFACT.to_vec()) {
        Ok(admitted) => admitted,
        Err(refusal) => {
            return run_error(&format!(
                "native batch summary admission refused: {refusal}"
            ))
        }
    };
    let mut session = Session::open(&admitted);
    let mut summary_session = Session::open(&summary_admitted);
    let mut summary_state = NativeBatchSummaryState::default();
    let mut summary_chunk = Vec::with_capacity(BATCH_SUMMARY_CHUNK_SIZE);
    #[derive(serde::Serialize)]
    struct BatchRecordView<'a> {
        schema_version: &'a str,
        runtime_id: &'a str,
        artifact_id: &'a str,
        callable_function: &'a str,
        callable_name: &'a str,
        admitted_capabilities: &'a [String],
        resource_limits: &'a [mncs_vm::resource::ResourceLimit],
        outcome: &'a mncs_vm::outcome::Outcome,
        returned: &'a [Value],
        usage: &'a mncs_vm::resource::ResourceUsage,
        effects: &'a [mncs_vm::evidence::EffectObservation],
        return_digest: &'a str,
        effects_digest: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        observation: &'a Option<mncs_model::ExecutionObservationStream>,
    }

    #[derive(serde::Serialize)]
    struct BatchResultView<'a> {
        id: &'a str,
        outcome: &'a mncs_vm::outcome::Outcome,
        record: BatchRecordView<'a>,
    }

    #[derive(serde::Serialize)]
    struct BatchSummaryView {
        calls: u64,
        outcomes: BTreeMap<String, u64>,
        steps_total: u64,
        steps_max: u64,
        memory_cells_max: u64,
        effects_total: u64,
        call_depth_max: u64,
    }

    #[derive(serde::Serialize)]
    struct BatchDocumentView<'a> {
        artifact_id: &'a str,
        results: Vec<BatchResultView<'a>>,
        summary: BatchSummaryView,
    }

    let mut specs = Vec::with_capacity(calls.len());
    for call in calls.iter() {
        let spec = match CallSpec::from_request_with_workload(
            call.request.clone(),
            envelope_path.as_ref().map(|_| &envelope),
            workload_profile,
        ) {
            Ok(spec) => spec,
            Err(reason) => return run_error(&format!("call {}: {reason}", call.id)),
        };
        specs.push((call.id.clone(), spec));
    }

    let mut results = Vec::with_capacity(specs.len());
    // Provider effects retain their declared request order.
    if workers <= 1 || specs.len() <= 1 || !providers.is_empty() {
        for (id, spec) in specs {
            let (outcome, mut record) = session.call(&caps, spec);
            // Batch drops the argument echo: the caller holds the request
            // stream and joins on id, so retaining 256-element blobs per
            // result would bloat large batches ~10x for no evidence.
            record.arguments.clear();
            record.arguments.shrink_to_fit();
            results.push((id, outcome, record));
        }
    } else {
        let worker_count = workers.min(specs.len());
        let next_idx = std::sync::atomic::AtomicUsize::new(0);
        let slots: Vec<
            std::sync::Mutex<
                Option<(
                    String,
                    mncs_vm::outcome::Outcome,
                    mncs_vm::evidence::ExecutionRecord,
                )>,
            >,
        > = (0..specs.len())
            .map(|_| std::sync::Mutex::new(None))
            .collect();
        let spec_slots: Vec<std::sync::Mutex<Option<(String, CallSpec)>>> = specs
            .into_iter()
            .map(|s| std::sync::Mutex::new(Some(s)))
            .collect();
        std::thread::scope(|scope| {
            for _ in 0..worker_count {
                scope.spawn(|| {
                    let mut worker_session = Session::open(&admitted);
                    loop {
                        let i = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if i >= spec_slots.len() {
                            break;
                        }
                        let (id, spec) = spec_slots[i]
                            .lock()
                            .expect("spec lock")
                            .take()
                            .expect("unique claim");
                        let (outcome, mut record) = worker_session.call(&caps, spec);
                        record.arguments.clear();
                        record.arguments.shrink_to_fit();
                        *slots[i].lock().expect("result lock") = Some((id, outcome, record));
                    }
                });
            }
        });
        for slot in slots {
            results.push(
                slot.into_inner()
                    .expect("result lock")
                    .expect("completed call"),
            );
        }
    }

    for (_, outcome, record) in results.iter() {
        summary_chunk.push(BatchCallFacts {
            outcome_tag: outcome.tag().as_bytes().to_vec(),
            steps: record.usage.steps,
            memory_cells: record.usage.max_memory_cells,
            effects: record.usage.effects,
            call_depth: record.usage.max_call_depth,
        });
        if summary_chunk.len() == BATCH_SUMMARY_CHUNK_SIZE {
            summary_state = match summarize_batch_chunk(
                &mut summary_session,
                &caps,
                &summary_state,
                &summary_chunk,
            ) {
                Ok(state) => state,
                Err(message) => return run_error(&message),
            };
            summary_chunk.clear();
        }
    }
    if !summary_chunk.is_empty() {
        summary_state = match summarize_batch_chunk(
            &mut summary_session,
            &caps,
            &summary_state,
            &summary_chunk,
        ) {
            Ok(state) => state,
            Err(message) => return run_error(&message),
        };
    }
    let result_views = results
        .iter()
        .map(|(id, outcome, record)| BatchResultView {
            id,
            outcome,
            record: BatchRecordView {
                schema_version: &record.schema_version,
                runtime_id: &record.runtime_id,
                artifact_id: &record.artifact_id,
                callable_function: &record.callable_function,
                callable_name: &record.callable_name,
                admitted_capabilities: &record.admitted_capabilities,
                resource_limits: &record.resource_limits,
                outcome: &record.outcome,
                returned: &record.returned,
                usage: &record.usage,
                effects: &record.effects,
                return_digest: &record.return_digest,
                effects_digest: &record.effects_digest,
                observation: &record.observation,
            },
        })
        .collect();
    let document = BatchDocumentView {
        artifact_id: admitted.artifact_id(),
        results: result_views,
        summary: BatchSummaryView {
            calls: summary_state.calls,
            outcomes: summary_state.outcome_counts(),
            steps_total: summary_state.steps_total,
            steps_max: summary_state.steps_max,
            memory_cells_max: summary_state.memory_cells_max,
            effects_total: summary_state.effects_total,
            call_depth_max: summary_state.call_depth_max,
        },
    };
    let out_file = match std::fs::File::create(&output_path) {
        Ok(file) => file,
        Err(error) => {
            return run_error(&format!("cannot create {}: {error}", output_path.display()))
        }
    };
    let mut writer = std::io::BufWriter::new(out_file);
    if let Err(error) = serde_json::to_writer(&mut writer, &document)
        .map_err(std::io::Error::other)
        .and_then(|()| std::io::Write::flush(&mut writer))
    {
        return run_error(&format!("cannot write {}: {error}", output_path.display()));
    }
    0
}

// ---------------------------------------------------------------------------
// compile: admit-once artifact emission for reuse
// ---------------------------------------------------------------------------

fn cmd_compile(argv: &[String]) -> i32 {
    let mut source: Option<&str> = None;
    let mut output: Option<&str> = None;
    let mut index = 0;
    while index < argv.len() {
        match argv[index].as_str() {
            "--output" => {
                index += 1;
                output = argv.get(index).map(String::as_str);
                if output.is_none() {
                    return usage_error("compile --output needs a path");
                }
            }
            flag if flag.starts_with('-') => {
                return usage_error(&format!("compile: unknown option {flag}"));
            }
            positional => {
                if source.is_some() {
                    return usage_error("compile takes exactly one source file");
                }
                source = Some(positional);
            }
        }
        index += 1;
    }
    let (Some(source), Some(output)) = (source, output) else {
        return usage_error("usage: mncs-vm compile FILE --output FILE");
    };
    let admitted = match mncs_vm::harness::compile_file(std::path::Path::new(source)) {
        Ok(admitted) => admitted,
        Err(error) => return run_error(&format!("cannot compile {source}: {error}")),
    };
    // Sealed bytes (identity bound), not canonical bytes (identity
    // blanked): admission verifies the sealed identity on load.
    let bytes = serde_json::to_vec(&admitted.artifact).expect("artifact is serializable");
    if let Err(error) = std::fs::write(output, &bytes) {
        return run_error(&format!("cannot write {output}: {error}"));
    }
    println!(
        "{}",
        serde_json::json!({
            "artifact_id": admitted.artifact_id(),
            "bytes": bytes.len(),
            "output": output,
        })
    );
    0
}

fn run_error(message: &str) -> i32 {
    let document = serde_json::json!({
        "outcome": Outcome::InvalidRequest { reason: message.to_owned() },
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&document).unwrap_or_default()
    );
    1
}

fn load_admitted(artifact: Option<&Path>, compile: Option<&Path>) -> Result<Admitted, String> {
    if let Some(path) = artifact {
        let bytes = std::fs::read(path)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        return mncs_vm::admit::admit_owned(bytes)
            .map_err(|refusal| format!("admission refused: {refusal}"));
    }
    let path = compile.expect("one source is set");
    mncs_vm::harness::compile_file(path)
        .map_err(|error| format!("cannot compile {}: {error}", path.display()))
}

/// Default CLI envelope: generous but explicit. The record carries
/// these limits so the bound is evidence, not folklore.
fn default_envelope() -> ResourceEnvelope {
    ResourceEnvelope::default()
}

fn load_envelope(path: Option<&Path>) -> Result<ResourceEnvelope, String> {
    let Some(path) = path else {
        return Ok(default_envelope());
    };
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    serde_json::from_str(&text).map_err(|error| format!("bad envelope {}: {error}", path.display()))
}

fn load_json_array(path: Option<&Path>) -> Result<Vec<mncs_model::ExecutionValue>, String> {
    let Some(path) = path else {
        return Ok(Vec::new());
    };
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    serde_json::from_str(&text).map_err(|error| format!("bad args {}: {error}", path.display()))
}

fn load_json_type_args(
    path: Option<&Path>,
) -> Result<Vec<mncs_model::ExecutionTypeArgument>, String> {
    let Some(path) = path else {
        return Ok(Vec::new());
    };
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    serde_json::from_str(&text)
        .map_err(|error| format!("bad type-args {}: {error}", path.display()))
}

fn load_policy(path: &Path) -> Result<mncs_model::ExecutionObservationPolicy, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    serde_json::from_str(&text).map_err(|error| format!("bad policy {}: {error}", path.display()))
}

#[cfg(test)]
fn load_capabilities(providers: &[(String, PathBuf)]) -> Result<CapabilityEnv, String> {
    load_capabilities_with_artifact(providers, None)
}

fn load_capabilities_for_artifact(
    providers: &[(String, PathBuf)],
    admitted: &Admitted,
) -> Result<CapabilityEnv, String> {
    let module = admitted
        .ssa_module()
        .ok_or_else(|| "admitted artifact has no selected SSA module".to_owned())?;
    load_capabilities_with_artifact(
        providers,
        Some((
            admitted.artifact_id(),
            &admitted.artifact.requirements.capabilities,
            module,
        )),
    )
}

fn load_capabilities_with_artifact(
    providers: &[(String, PathBuf)],
    artifact_context: Option<(&str, &[String], &mncs_model::SsaModule)>,
) -> Result<CapabilityEnv, String> {
    let mut caps = CapabilityEnv::empty();
    let mut bound = BTreeSet::new();
    for (capability, path) in providers {
        if capability.trim().is_empty() || !bound.insert(capability) {
            return Err(format!(
                "duplicate or empty provider capability {capability:?}"
            ));
        }
        let metadata = fs::symlink_metadata(path)
            .map_err(|error| format!("cannot inspect provider {}: {error}", path.display()))?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(format!("provider {} is not a regular file", path.display()));
        }
        let text = std::fs::read_to_string(path)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        let document: serde_json::Value = serde_json::from_str(&text)
            .map_err(|error| format!("bad provider {}: {error}", path.display()))?;
        if let Some(schema) = document
            .get("schema_version")
            .and_then(serde_json::Value::as_str)
        {
            if schema == STRUCTURED_FILE_PROVIDER_SCHEMA
                || schema == STRUCTURED_FILE_PROVIDER_SCHEMA_MULTI_OUTPUT
            {
                let provider = StructuredFileProvider::from_document(capability, &document)?;
                caps = caps.bind(capability, provider);
                continue;
            }
            if schema == STRUCTURED_DIGEST_PROVIDER_SCHEMA {
                let Some((artifact_identity, required_capabilities, module)) = artifact_context
                else {
                    return Err(
                        "structured-digest provider requires an admitted artifact".to_owned()
                    );
                };
                let provider = StructuredDigestProvider::from_document(
                    capability,
                    &document,
                    artifact_identity,
                    required_capabilities,
                    module,
                )?;
                caps = caps.bind(capability, provider);
                continue;
            }
            if schema == FACT_MEMO_PROVIDER_SCHEMA {
                let Some((artifact_identity, required_capabilities, _module)) = artifact_context
                else {
                    return Err("fact-memo provider requires an admitted artifact".to_owned());
                };
                let provider = FactMemoProvider::from_document(
                    capability,
                    &document,
                    artifact_identity,
                    required_capabilities,
                )?;
                caps = caps.bind(capability, provider);
                continue;
            }
            if schema == ED25519_VERIFY_PROVIDER_SCHEMA {
                let Some((artifact_identity, required_capabilities, _module)) = artifact_context
                else {
                    return Err("ed25519-verify provider requires an admitted artifact".to_owned());
                };
                let provider = Ed25519VerifyProvider::from_document(
                    capability,
                    &document,
                    artifact_identity,
                    required_capabilities,
                )?;
                caps = caps.bind(capability, provider);
                continue;
            }
            return Err(format!(
                "unsupported provider schema {schema:?} in {}",
                path.display()
            ));
        }
        let identity = document
            .get("identity")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("cli-const-provider")
            .to_owned();
        let outputs: Vec<mncs_model::ExecutionValue> = document
            .get("outputs")
            .map(|value| serde_json::from_value(value.clone()))
            .transpose()
            .map_err(|error| format!("bad provider outputs {}: {error}", path.display()))?
            .unwrap_or_default();
        caps = caps.bind(
            capability,
            ConstProvider {
                identity,
                outputs: outputs.iter().map(from_wire).collect(),
            },
        );
    }
    Ok(caps)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StructuredFileEndpoint {
    path: String,
    schema: String,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StructuredFileProviderDocument {
    schema_version: String,
    identity: String,
    read: StructuredFileEndpoint,
    #[serde(default)]
    write: Option<StructuredFileEndpoint>,
    #[serde(default)]
    writes: Vec<StructuredFileEndpoint>,
    #[serde(default)]
    max_input_bytes: Option<u64>,
    #[serde(default)]
    max_output_bytes: Option<u64>,
}

struct StructuredFileProvider {
    capability: String,
    identity: String,
    input_path: PathBuf,
    input_schema: String,
    write_endpoints: Vec<(PathBuf, String)>,
    max_input_bytes: u64,
    max_output_bytes: u64,
}

impl StructuredFileProvider {
    fn from_document(capability: &str, document: &serde_json::Value) -> Result<Self, String> {
        let config: StructuredFileProviderDocument = serde_json::from_value(document.clone())
            .map_err(|error| format!("bad structured-file provider: {error}"))?;
        if !matches!(
            config.schema_version.as_str(),
            STRUCTURED_FILE_PROVIDER_SCHEMA | STRUCTURED_FILE_PROVIDER_SCHEMA_MULTI_OUTPUT
        ) || config.identity.trim().is_empty()
            || config.identity.len() > 128
            || config.read.schema.trim().is_empty()
            || config.read.schema.len() > 128
        {
            return Err("structured-file provider identity or schema is invalid".to_owned());
        }
        let raw_writes = match config.schema_version.as_str() {
            STRUCTURED_FILE_PROVIDER_SCHEMA
                if config.writes.is_empty() && config.write.is_some() =>
            {
                vec![config.write.expect("checked above")]
            }
            STRUCTURED_FILE_PROVIDER_SCHEMA_MULTI_OUTPUT
                if config.write.is_none() && !config.writes.is_empty() =>
            {
                config.writes
            }
            _ => return Err("structured-file provider write endpoints are invalid".to_owned()),
        };
        if raw_writes.len() > 4
            || raw_writes
                .iter()
                .any(|write| write.schema.trim().is_empty() || write.schema.len() > 128)
        {
            return Err(
                "structured-file provider write endpoint count or schema is invalid".to_owned(),
            );
        }
        let max_input_bytes = config
            .max_input_bytes
            .unwrap_or(MAX_STRUCTURED_FILE_INPUT_BYTES);
        let max_output_bytes = config
            .max_output_bytes
            .unwrap_or(MAX_STRUCTURED_FILE_OUTPUT_BYTES);
        if max_input_bytes == 0
            || max_input_bytes > MAX_STRUCTURED_FILE_INPUT_BYTES
            || max_output_bytes == 0
            || max_output_bytes > MAX_STRUCTURED_FILE_OUTPUT_BYTES
        {
            return Err("structured-file provider exceeds its hard byte bounds".to_owned());
        }
        let input_path = canonical_provider_path(&config.read.path, true, "input")?;
        let mut write_endpoints = Vec::with_capacity(raw_writes.len());
        let mut write_paths = BTreeSet::new();
        for write in raw_writes {
            let path = canonical_provider_path(&write.path, false, "output")?;
            if path == input_path || !write_paths.insert(path.clone()) {
                return Err("structured-file provider paths must be distinct".to_owned());
            }
            write_endpoints.push((path, write.schema));
        }
        Ok(Self {
            capability: capability.to_owned(),
            identity: config.identity,
            input_path,
            input_schema: config.read.schema,
            write_endpoints,
            max_input_bytes,
            max_output_bytes,
        })
    }

    fn failure(&self, detail: impl Into<String>) -> Outcome {
        Outcome::ProviderFailure {
            provider: self.identity.clone(),
            detail: detail.into(),
        }
    }

    fn response(&self, outputs: Vec<Value>) -> EffectResponse {
        EffectResponse {
            provider: self.identity.clone(),
            outputs,
            note: "bounded structured-file provider".to_owned(),
        }
    }

    fn invoke_read(&self, request: &EffectRequest) -> Result<EffectResponse, Outcome> {
        if request.inputs.len() != 2 {
            return Err(self.failure("structured_read arity mismatch"));
        }
        let path = value_text(&request.inputs[0]).map_err(|error| self.failure(error))?;
        let schema = value_text(&request.inputs[1]).map_err(|error| self.failure(error))?;
        if PathBuf::from(path) != self.input_path || schema != self.input_schema {
            return Err(self.failure("structured_read path or schema is not admitted"));
        }
        let metadata = fs::symlink_metadata(&self.input_path)
            .map_err(|error| self.failure(format!("inspect input: {error}")))?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(self.failure("structured_read input is not a regular file"));
        }
        if metadata.len() > self.max_input_bytes {
            return Err(self.failure("structured_read input exceeds its byte bound"));
        }
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        fs::File::open(&self.input_path)
            .and_then(|file| file.take(self.max_input_bytes + 1).read_to_end(&mut bytes))
            .map_err(|error| self.failure(format!("read input: {error}")))?;
        if bytes.len() as u64 > self.max_input_bytes {
            return Err(self.failure("structured_read input exceeds its byte bound"));
        }
        let wire: mncs_model::ExecutionValue = serde_json::from_slice(&bytes)
            .map_err(|error| self.failure(format!("decode typed input: {error}")))?;
        Ok(self.response(vec![from_wire(&wire)]))
    }

    fn invoke_write(&self, request: &EffectRequest) -> Result<EffectResponse, Outcome> {
        if request.inputs.len() != 3 {
            return Err(self.failure("structured_write arity mismatch"));
        }
        let path = value_text(&request.inputs[0]).map_err(|error| self.failure(error))?;
        let schema = value_text(&request.inputs[1]).map_err(|error| self.failure(error))?;
        let requested_path = PathBuf::from(path);
        let Some((output_path, _)) =
            self.write_endpoints
                .iter()
                .find(|(admitted_path, admitted_schema)| {
                    admitted_path == &requested_path && admitted_schema == &schema
                })
        else {
            return Err(self.failure("structured_write path or schema is not admitted"));
        };
        let bytes = serde_json::to_vec(&to_wire(&request.inputs[2]))
            .map_err(|error| self.failure(format!("encode typed output: {error}")))?;
        if bytes.len() as u64 > self.max_output_bytes {
            return Err(self.failure("structured_write output exceeds its byte bound"));
        }
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(output_path)
            .map_err(|error| self.failure(format!("create output: {error}")))?;
        file.write_all(&bytes)
            .and_then(|()| file.sync_all())
            .map_err(|error| self.failure(format!("publish output: {error}")))?;
        Ok(self.response(vec![Value::Integer {
            value: 1,
            bits: 64,
            signed: false,
        }]))
    }
}

impl Provider for StructuredFileProvider {
    fn identity(&self) -> &str {
        &self.identity
    }

    fn invoke(&self, request: &EffectRequest) -> Result<EffectResponse, Outcome> {
        if request.capability != self.capability {
            return Err(self.failure("capability identity mismatch"));
        }
        match request.operation.as_str() {
            "structured_read" => self.invoke_read(request),
            "structured_write" => self.invoke_write(request),
            operation => Err(self.failure(format!("operation {operation:?} is not supported"))),
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StructuredDigestProviderDocument {
    schema_version: String,
    identity: String,
    artifact_identity: String,
    capability_identity: String,
}

/// An explicit runtime binding for the Language-owned `structured_digest`
/// operation. The provider supplies the typed external projection through
/// mncs-model; it does not define or duplicate that projection.
struct StructuredDigestProvider {
    alias: String,
    identity: String,
    module: mncs_model::SsaModule,
}

impl StructuredDigestProvider {
    fn from_document(
        alias: &str,
        document: &serde_json::Value,
        artifact_identity: &str,
        required_capabilities: &[String],
        module: &mncs_model::SsaModule,
    ) -> Result<Self, String> {
        let config: StructuredDigestProviderDocument = serde_json::from_value(document.clone())
            .map_err(|error| format!("bad structured-digest provider: {error}"))?;
        if config.schema_version != STRUCTURED_DIGEST_PROVIDER_SCHEMA
            || config.identity.trim().is_empty()
            || config.identity.len() > 128
            || config.artifact_identity != artifact_identity
            || !required_capabilities.contains(&config.capability_identity)
            || config.capability_identity.len() > 1024
        {
            return Err(
                "structured-digest provider identity, artifact, or capability is not admitted"
                    .to_owned(),
            );
        }
        Ok(Self {
            alias: alias.to_owned(),
            identity: config.identity,
            module: module.clone(),
        })
    }

    fn failure(&self, detail: impl Into<String>) -> Outcome {
        Outcome::ProviderFailure {
            provider: self.identity.clone(),
            detail: detail.into(),
        }
    }

    fn digest(
        &self,
        request: &EffectRequest,
        input_types: &[mncs_model::BodyType],
    ) -> Result<EffectResponse, Outcome> {
        if request.capability != self.alias {
            return Err(self.failure("capability alias mismatch"));
        }
        if request.operation != "structured_digest"
            || request.inputs.len() != 1
            || input_types.len() != 1
        {
            return Err(
                self.failure("structured_digest requires one value and its verified SSA type")
            );
        }
        let wire = to_wire(&request.inputs[0]);
        let digest = mncs_model::structured_digest_ssa_value(&self.module, &input_types[0], &wire)
            .map_err(|error| self.failure(format!("Language rejected typed value: {error}")))?;
        Ok(EffectResponse {
            provider: self.identity.clone(),
            outputs: vec![Value::Sequence {
                elements: std::sync::Arc::new(digest.into_iter().map(Value::Byte).collect()),
            }],
            note: "Language-owned canonical structured digest".to_owned(),
        })
    }
}

impl Provider for StructuredDigestProvider {
    fn identity(&self) -> &str {
        &self.identity
    }

    fn invoke(&self, request: &EffectRequest) -> Result<EffectResponse, Outcome> {
        self.digest(request, &[])
    }

    fn invoke_typed(
        &self,
        request: &EffectRequest,
        input_types: &[mncs_model::BodyType],
    ) -> Result<EffectResponse, Outcome> {
        self.digest(request, input_types)
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FactMemoEntryDocument {
    operation: String,
    inputs: Vec<mncs_model::ExecutionValue>,
    outputs: Vec<mncs_model::ExecutionValue>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FactMemoProviderDocument {
    schema_version: String,
    identity: String,
    artifact_identity: String,
    capability_identity: String,
    generation: u64,
    dependency_digest: String,
    entries: Vec<FactMemoEntryDocument>,
}

/// Read-only, content- and generation-bound fact/memo provider for P-GEN9-VM-02.
/// Supplies pre-admitted deterministic lookup results inside retained `serve` /
/// `batch` / `run` sessions without ambient I/O. Missing keys fail closed.
struct FactMemoProvider {
    alias: String,
    identity: String,
    generation: u64,
    dependency_digest: String,
    entries: BTreeMap<(String, String), Vec<Value>>,
}

impl FactMemoProvider {
    fn canonical_inputs_key(values: &[mncs_model::ExecutionValue]) -> Result<String, String> {
        serde_json::to_string(values)
            .map_err(|error| format!("cannot encode fact-memo inputs: {error}"))
    }

    fn from_document(
        alias: &str,
        document: &serde_json::Value,
        artifact_identity: &str,
        required_capabilities: &[String],
    ) -> Result<Self, String> {
        let config: FactMemoProviderDocument = serde_json::from_value(document.clone())
            .map_err(|error| format!("bad fact-memo provider: {error}"))?;
        if config.schema_version != FACT_MEMO_PROVIDER_SCHEMA
            || config.identity.trim().is_empty()
            || config.identity.len() > 128
            || config.artifact_identity != artifact_identity
            || !required_capabilities.contains(&config.capability_identity)
            || config.capability_identity.len() > 1024
            || config.dependency_digest.trim().is_empty()
            || config.dependency_digest.len() > 128
        {
            return Err(
                "fact-memo provider identity, artifact, capability, or dependency digest is not admitted"
                    .to_owned(),
            );
        }
        if config.entries.len() > FACT_MEMO_MAX_ENTRIES {
            return Err(format!(
                "fact-memo provider exceeds bounded entry ceiling ({} > {})",
                config.entries.len(),
                FACT_MEMO_MAX_ENTRIES
            ));
        }
        let mut entries = BTreeMap::new();
        for entry in config.entries {
            if entry.operation.trim().is_empty() {
                return Err("fact-memo entry operation must be non-empty".to_owned());
            }
            let key = (entry.operation, Self::canonical_inputs_key(&entry.inputs)?);
            if entries.contains_key(&key) {
                return Err(format!("duplicate fact-memo entry for operation {}", key.0));
            }
            entries.insert(key, entry.outputs.iter().map(from_wire).collect());
        }
        Ok(Self {
            alias: alias.to_owned(),
            identity: config.identity,
            generation: config.generation,
            dependency_digest: config.dependency_digest,
            entries,
        })
    }

    fn failure(&self, detail: impl Into<String>) -> Outcome {
        Outcome::ProviderFailure {
            provider: self.identity.clone(),
            detail: detail.into(),
        }
    }
}

impl Provider for FactMemoProvider {
    fn identity(&self) -> &str {
        &self.identity
    }

    fn invoke(&self, request: &EffectRequest) -> Result<EffectResponse, Outcome> {
        if request.capability != self.alias {
            return Err(self.failure("capability alias mismatch"));
        }
        let wire_inputs: Vec<mncs_model::ExecutionValue> =
            request.inputs.iter().map(to_wire).collect();
        let encoded =
            Self::canonical_inputs_key(&wire_inputs).map_err(|error| self.failure(error))?;
        let key = (request.operation.clone(), encoded);
        let Some(outputs) = self.entries.get(&key) else {
            return Err(self.failure(format!(
                "fact-memo miss for operation {} at generation {}",
                request.operation, self.generation
            )));
        };
        Ok(EffectResponse {
            provider: self.identity.clone(),
            outputs: outputs.clone(),
            note: format!(
                "fact-memo generation={} dependency={}",
                self.generation, self.dependency_digest
            ),
        })
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Ed25519VerifyProviderDocument {
    schema_version: String,
    identity: String,
    artifact_identity: String,
    capability_identity: String,
}

/// Native verify-only Ed25519 provider (P-GEN9-VM-02).
/// Matches Language `mncs-model::execution::ed25519_verify_bytes` semantics:
/// forged/mismatched signatures return `Ok(Boolean(false))`, while malformed
/// shapes (key len != 32, sig len != 64, invalid curve point, or non-byte
/// sequence inputs) return `Err(Outcome::InvalidRequest { .. })`.
struct Ed25519VerifyProvider {
    alias: String,
    identity: String,
}

impl Ed25519VerifyProvider {
    fn from_document(
        alias: &str,
        document: &serde_json::Value,
        artifact_identity: &str,
        required_capabilities: &[String],
    ) -> Result<Self, String> {
        let config: Ed25519VerifyProviderDocument = serde_json::from_value(document.clone())
            .map_err(|error| format!("bad ed25519-verify provider: {error}"))?;
        if config.schema_version != ED25519_VERIFY_PROVIDER_SCHEMA
            || config.identity.trim().is_empty()
            || config.identity.len() > 128
            || config.artifact_identity != artifact_identity
            || config.capability_identity.trim().is_empty()
            || config.capability_identity.len() > 1024
            || !required_capabilities.contains(&config.capability_identity)
        {
            return Err(
                "ed25519-verify provider identity, artifact, or capability is not admitted"
                    .to_owned(),
            );
        }
        Ok(Self {
            alias: alias.to_owned(),
            identity: config.identity,
        })
    }

    fn failure(&self, detail: impl Into<String>) -> Outcome {
        Outcome::ProviderFailure {
            provider: self.identity.clone(),
            detail: detail.into(),
        }
    }

    fn extract_bytes(value: &Value) -> Option<Vec<u8>> {
        let Value::Sequence { elements } = value else {
            return None;
        };
        let mut bytes = Vec::with_capacity(elements.len());
        for element in elements.iter() {
            match element {
                Value::Byte(byte) => bytes.push(*byte),
                _ => return None,
            }
        }
        Some(bytes)
    }

    fn verify(&self, request: &EffectRequest) -> Result<EffectResponse, Outcome> {
        use ed25519_dalek::{Signature, Verifier, VerifyingKey};

        if request.capability != self.alias {
            return Err(self.failure("capability alias mismatch"));
        }
        if request.operation != "ed25519_verify" {
            return Err(self.failure(format!(
                "ed25519_verify provider does not serve operation {:?}",
                request.operation
            )));
        }
        if request.inputs.len() != 3 {
            return Err(Outcome::InvalidRequest {
                reason: "ed25519_verify requires public key, message, and signature".to_owned(),
            });
        }
        let (Some(key), Some(message), Some(signature)) = (
            Self::extract_bytes(&request.inputs[0]),
            Self::extract_bytes(&request.inputs[1]),
            Self::extract_bytes(&request.inputs[2]),
        ) else {
            return Err(Outcome::InvalidRequest {
                reason: "ed25519_verify requires byte-sequence public key, message, and signature"
                    .to_owned(),
            });
        };
        let Ok(key_bytes): Result<[u8; 32], _> = key.as_slice().try_into() else {
            return Err(Outcome::InvalidRequest {
                reason: "ed25519_verify requires a 32-byte public key".to_owned(),
            });
        };
        let Ok(sig_bytes): Result<[u8; 64], _> = signature.as_slice().try_into() else {
            return Err(Outcome::InvalidRequest {
                reason: "ed25519_verify requires a 64-byte signature".to_owned(),
            });
        };
        let Ok(verifying) = VerifyingKey::from_bytes(&key_bytes) else {
            return Err(Outcome::InvalidRequest {
                reason: "ed25519_verify public key is not a valid curve point".to_owned(),
            });
        };
        let Ok(sig) = Signature::from_slice(&sig_bytes) else {
            return Err(Outcome::InvalidRequest {
                reason: "ed25519_verify signature is malformed".to_owned(),
            });
        };
        let valid = verifying.verify(&message, &sig).is_ok();
        Ok(EffectResponse {
            provider: self.identity.clone(),
            outputs: vec![Value::Boolean(valid)],
            note: "ed25519_verify".to_owned(),
        })
    }
}

impl Provider for Ed25519VerifyProvider {
    fn identity(&self) -> &str {
        &self.identity
    }

    fn invoke(&self, request: &EffectRequest) -> Result<EffectResponse, Outcome> {
        self.verify(request)
    }

    fn invoke_typed(
        &self,
        request: &EffectRequest,
        _input_types: &[mncs_model::BodyType],
    ) -> Result<EffectResponse, Outcome> {
        self.verify(request)
    }
}

#[cfg(test)]
mod ed25519_verify_provider_tests {
    use std::sync::Arc;

    use ed25519_dalek::{Signer, SigningKey};
    use mncs_vm::capability::{CapabilityEnv, EffectRequest, Provider};
    use mncs_vm::outcome::Outcome;
    use mncs_vm::value::Value;

    use super::{Ed25519VerifyProvider, ED25519_VERIFY_PROVIDER_SCHEMA};

    const ARTIFACT: &str =
        "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
    const CAPABILITY: &str =
        "mncs:0.2:capability:mncs.vmcorpus.ed25519.v1::verify_sig::crypto_verify";

    fn bytes_val(bytes: &[u8]) -> Value {
        Value::Sequence {
            elements: Arc::new(bytes.iter().copied().map(Value::Byte).collect()),
        }
    }

    fn provider_doc() -> serde_json::Value {
        serde_json::json!({
            "schema_version": ED25519_VERIFY_PROVIDER_SCHEMA,
            "identity": "ed25519-verify-test",
            "artifact_identity": ARTIFACT,
            "capability_identity": CAPABILITY,
        })
    }

    #[test]
    fn ed25519_verify_provider_verifies_valid_and_rejects_forged_or_malformed() {
        let provider = Ed25519VerifyProvider::from_document(
            "crypto_verify",
            &provider_doc(),
            ARTIFACT,
            &[CAPABILITY.to_owned()],
        )
        .expect("admitted ed25519 provider");
        let caps = CapabilityEnv::empty().bind("crypto_verify", provider);

        let signing = SigningKey::from_bytes(&[0x11; 32]);
        let verifying = signing.verifying_key();
        let other_verifying = SigningKey::from_bytes(&[0x22; 32]).verifying_key();
        let message = b"mncs-gen9-ed25519-verify-payload";
        let sig = signing.sign(message);

        let valid_resp = caps
            .dispatch(&EffectRequest {
                capability: "crypto_verify".to_owned(),
                operation: "ed25519_verify".to_owned(),
                inputs: vec![
                    bytes_val(verifying.as_bytes()),
                    bytes_val(message),
                    bytes_val(&sig.to_bytes()),
                ],
            })
            .expect("valid signature");
        assert_eq!(valid_resp.provider, "ed25519-verify-test");
        assert_eq!(valid_resp.outputs, vec![Value::Boolean(true)]);

        let wrong_key = caps
            .dispatch(&EffectRequest {
                capability: "crypto_verify".to_owned(),
                operation: "ed25519_verify".to_owned(),
                inputs: vec![
                    bytes_val(other_verifying.as_bytes()),
                    bytes_val(message),
                    bytes_val(&sig.to_bytes()),
                ],
            })
            .expect("wrong key returns false");
        assert_eq!(wrong_key.outputs, vec![Value::Boolean(false)]);

        let bad_msg = caps
            .dispatch(&EffectRequest {
                capability: "crypto_verify".to_owned(),
                operation: "ed25519_verify".to_owned(),
                inputs: vec![
                    bytes_val(verifying.as_bytes()),
                    bytes_val(b"tampered-message"),
                    bytes_val(&sig.to_bytes()),
                ],
            })
            .expect("modified message returns false");
        assert_eq!(bad_msg.outputs, vec![Value::Boolean(false)]);

        let mut bad_sig_bytes = sig.to_bytes();
        bad_sig_bytes[0] ^= 0x01;
        let bad_sig = caps
            .dispatch(&EffectRequest {
                capability: "crypto_verify".to_owned(),
                operation: "ed25519_verify".to_owned(),
                inputs: vec![
                    bytes_val(verifying.as_bytes()),
                    bytes_val(message),
                    bytes_val(&bad_sig_bytes),
                ],
            })
            .expect("tampered signature returns false");
        assert_eq!(bad_sig.outputs, vec![Value::Boolean(false)]);

        // Malformed key length -> InvalidRequest preserved by dispatch_typed.
        let short_key = caps
            .dispatch(&EffectRequest {
                capability: "crypto_verify".to_owned(),
                operation: "ed25519_verify".to_owned(),
                inputs: vec![
                    bytes_val(&[0u8; 31]),
                    bytes_val(message),
                    bytes_val(&sig.to_bytes()),
                ],
            })
            .expect_err("short key rejected");
        assert!(
            matches!(short_key, Outcome::InvalidRequest { .. }),
            "{short_key:?}"
        );

        // Malformed signature length -> InvalidRequest.
        let short_sig = caps
            .dispatch(&EffectRequest {
                capability: "crypto_verify".to_owned(),
                operation: "ed25519_verify".to_owned(),
                inputs: vec![
                    bytes_val(verifying.as_bytes()),
                    bytes_val(message),
                    bytes_val(&[0u8; 63]),
                ],
            })
            .expect_err("short signature rejected");
        assert!(
            matches!(short_sig, Outcome::InvalidRequest { .. }),
            "{short_sig:?}"
        );

        // Invalid curve point (32 bytes, not on Ed25519 curve) -> InvalidRequest.
        let bad_key_bytes = (0u8..=255)
            .map(|b| {
                let mut k = [0xffu8; 32];
                k[0] = b;
                k
            })
            .find(|k| ed25519_dalek::VerifyingKey::from_bytes(k).is_err())
            .expect("must find non-curve 32-byte value");
        let invalid_curve = caps
            .dispatch(&EffectRequest {
                capability: "crypto_verify".to_owned(),
                operation: "ed25519_verify".to_owned(),
                inputs: vec![
                    bytes_val(&bad_key_bytes),
                    bytes_val(message),
                    bytes_val(&sig.to_bytes()),
                ],
            })
            .expect_err("invalid curve point rejected");
        assert!(
            matches!(invalid_curve, Outcome::InvalidRequest { .. }),
            "{invalid_curve:?}"
        );
    }

    #[test]
    fn ed25519_verify_provider_rejects_unadmitted_or_unknown_fields() {
        assert!(Ed25519VerifyProvider::from_document(
            "crypto_verify",
            &provider_doc(),
            "sha256:0000000000000000000000000000000000000000000000000000000000000000",
            &[CAPABILITY.to_owned()],
        )
        .is_err());
        assert!(Ed25519VerifyProvider::from_document(
            "crypto_verify",
            &provider_doc(),
            ARTIFACT,
            &[],
        )
        .is_err());
        let mut extra = provider_doc();
        extra["unexpected"] = serde_json::json!(true);
        assert!(Ed25519VerifyProvider::from_document(
            "crypto_verify",
            &extra,
            ARTIFACT,
            &[CAPABILITY.to_owned()],
        )
        .is_err());
        let provider = Ed25519VerifyProvider::from_document(
            "crypto_verify",
            &provider_doc(),
            ARTIFACT,
            &[CAPABILITY.to_owned()],
        )
        .unwrap();
        let wrong_op = provider
            .invoke(&EffectRequest {
                capability: "crypto_verify".to_owned(),
                operation: "sha256_digest".to_owned(),
                inputs: vec![],
            })
            .unwrap_err();
        assert!(
            matches!(wrong_op, Outcome::ProviderFailure { .. }),
            "{wrong_op:?}"
        );
    }
}

#[cfg(test)]
mod fact_memo_provider_tests {
    use super::{
        parse_serve_args, EffectRequest, FactMemoProvider, Provider, FACT_MEMO_PROVIDER_SCHEMA,
    };
    use mncs_vm::outcome::Outcome;
    use mncs_vm::value::Value;

    const ARTIFACT: &str =
        "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const CAPABILITY: &str = "mncs:0.2:capability:mncs.rights.partition.v01::lookup::fact_memo";

    #[test]
    fn fact_memo_provider_hits_bound_entry_and_fails_closed_on_miss() {
        let doc = serde_json::json!({
            "schema_version": FACT_MEMO_PROVIDER_SCHEMA,
            "identity": "phase4-fact-memo",
            "artifact_identity": ARTIFACT,
            "capability_identity": CAPABILITY,
            "generation": 7,
            "dependency_digest": "sha256:1234",
            "entries": [{
                "operation": "fact_lookup",
                "inputs": [{"integer": {"value": 42, "type": {"bits": 64, "signed": false}}}],
                "outputs": [{"integer": {"value": 99, "type": {"bits": 64, "signed": false}}}]
            }]
        });
        let provider =
            FactMemoProvider::from_document("fact_memo", &doc, ARTIFACT, &[CAPABILITY.to_owned()])
                .expect("admit valid fact-memo provider");

        let hit = provider
            .invoke(&EffectRequest {
                capability: "fact_memo".to_owned(),
                operation: "fact_lookup".to_owned(),
                inputs: vec![Value::Integer {
                    value: 42,
                    bits: 64,
                    signed: false,
                }],
            })
            .expect("hit bound entry");
        assert_eq!(hit.outputs.len(), 1);
        assert!(hit.note.contains("generation=7"));
        assert!(hit.note.contains("dependency=sha256:1234"));

        let miss = provider.invoke(&EffectRequest {
            capability: "fact_memo".to_owned(),
            operation: "fact_lookup".to_owned(),
            inputs: vec![Value::Integer {
                value: 43,
                bits: 64,
                signed: false,
            }],
        });
        assert!(matches!(miss, Err(Outcome::ProviderFailure { .. })));
    }

    #[test]
    fn fact_memo_provider_rejects_wrong_artifact_and_serve_parses_providers() {
        let doc = serde_json::json!({
            "schema_version": FACT_MEMO_PROVIDER_SCHEMA,
            "identity": "phase4-fact-memo",
            "artifact_identity": "sha256:wrong",
            "capability_identity": CAPABILITY,
            "generation": 1,
            "dependency_digest": "sha256:1234",
            "entries": []
        });
        assert!(FactMemoProvider::from_document(
            "fact_memo",
            &doc,
            ARTIFACT,
            &[CAPABILITY.to_owned()]
        )
        .is_err());
        let argv = vec![
            "--artifact".to_owned(),
            "a.json".to_owned(),
            "--provider".to_owned(),
            "fact_memo=memo.json".to_owned(),
        ];
        let (artifact, providers) = parse_serve_args(&argv).expect("parse serve args");
        assert_eq!(artifact.to_str(), Some("a.json"));
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].0, "fact_memo");
    }
}

#[cfg(test)]
mod structured_digest_provider_tests {
    use super::{
        EffectRequest, Provider, StructuredDigestProvider, STRUCTURED_DIGEST_PROVIDER_SCHEMA,
    };
    use mncs_model::{
        BodyType, SemanticId, SsaFiniteType, SsaFiniteVariant, SsaModule, SsaTraceMap,
    };
    use mncs_vm::outcome::Outcome;
    use mncs_vm::value::Value;
    use sha2::{Digest, Sha256};
    use std::sync::Arc;

    const ARTIFACT: &str =
        "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const CAPABILITY: &str =
        "mncs:0.2:capability:mncs.test.provider::run_selected_batch::provider_digest";
    const ALIAS: &str = "provider_digest";

    fn module_and_value() -> (SsaModule, BodyType, Value) {
        let finite_identity = SemanticId("mncs:0.2:finite-type:test::Verdict::".to_owned());
        let variant_identity =
            SemanticId("mncs:0.2:finite-variant:test::Verdict::PASS::".to_owned());
        let module = SsaModule {
            schema_version: mncs_model::SSA_SCHEMA_VERSION.to_owned(),
            identity: SemanticId("mncs:test:ssa".to_owned()),
            semantic_identity: SemanticId("mncs:test:program".to_owned()),
            hir_fingerprint: "00".repeat(32),
            binding_table: None,
            record_types: Vec::new(),
            finite_types: vec![SsaFiniteType {
                identity: finite_identity.clone(),
                name: "Verdict".to_owned(),
                variants: vec![SsaFiniteVariant {
                    identity: variant_identity.clone(),
                    name: "PASS".to_owned(),
                    discriminant: 0,
                    payload: Vec::new(),
                }],
            }],
            functions: Vec::new(),
            obligations: Vec::new(),
            trace: SsaTraceMap {
                entries: Vec::new(),
            },
            transformations: Vec::new(),
            generic_specializations: Vec::new(),
            proof_relationships: Vec::new(),
        };
        let ty = BodyType::Finite {
            identity: finite_identity.clone(),
            name: "Verdict".to_owned(),
        };
        let value = Value::finite::<&str>(&finite_identity.0, &variant_identity.0, 0, Vec::new());
        (module, ty, value)
    }

    fn config(capability_identity: &str, artifact_identity: &str) -> serde_json::Value {
        serde_json::json!({
            "schema_version": STRUCTURED_DIGEST_PROVIDER_SCHEMA,
            "identity": "mncs-forge.native-application.structured-digest/1",
            "artifact_identity": artifact_identity,
            "capability_identity": capability_identity,
        })
    }

    fn request(capability: &str, value: Value) -> EffectRequest {
        EffectRequest {
            capability: capability.to_owned(),
            operation: "structured_digest".to_owned(),
            inputs: vec![value],
        }
    }

    #[test]
    fn digest_provider_uses_ssa_type_and_language_external_projection() {
        let (module, ty, value) = module_and_value();
        let provider = StructuredDigestProvider::from_document(
            ALIAS,
            &config(CAPABILITY, ARTIFACT),
            ARTIFACT,
            &[CAPABILITY.to_owned()],
            &module,
        )
        .expect("exact artifact and capability binding is admitted");
        assert!(matches!(
            provider.invoke(&request(ALIAS, value.clone())),
            Err(Outcome::ProviderFailure { .. })
        ));
        let response = provider
            .invoke_typed(&request(ALIAS, value), &[ty])
            .expect("typed digest succeeds");
        let expected = Sha256::digest(b"\"PASS\"");
        assert_eq!(
            response.outputs,
            vec![Value::Sequence {
                elements: Arc::new(expected.iter().copied().map(Value::Byte).collect()),
            }]
        );
        assert_eq!(
            response.provider,
            "mncs-forge.native-application.structured-digest/1"
        );
    }

    #[test]
    fn digest_provider_rejects_wrong_artifact_capability_and_alias() {
        let (module, ty, value) = module_and_value();
        assert!(StructuredDigestProvider::from_document(
            ALIAS,
            &config(
                CAPABILITY,
                "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
            ),
            ARTIFACT,
            &[CAPABILITY.to_owned()],
            &module,
        )
        .is_err());
        assert!(StructuredDigestProvider::from_document(
            ALIAS,
            &config("mncs:unadmitted", ARTIFACT),
            ARTIFACT,
            &[CAPABILITY.to_owned()],
            &module,
        )
        .is_err());
        let provider = StructuredDigestProvider::from_document(
            ALIAS,
            &config(CAPABILITY, ARTIFACT),
            ARTIFACT,
            &[CAPABILITY.to_owned()],
            &module,
        )
        .unwrap();
        assert!(matches!(
            provider.invoke_typed(&request("wrong_alias", value), &[ty]),
            Err(Outcome::ProviderFailure { .. })
        ));
    }
}

fn canonical_provider_path(raw: &str, must_exist: bool, label: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(raw);
    if !path.is_absolute() {
        return Err(format!("structured-file {label} path must be absolute"));
    }
    let file_name = path
        .file_name()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| format!("structured-file {label} path has no file name"))?;
    let parent = path
        .parent()
        .ok_or_else(|| format!("structured-file {label} path has no parent"))?
        .canonicalize()
        .map_err(|error| format!("cannot resolve structured-file {label} directory: {error}"))?;
    let resolved = parent.join(file_name);
    match fs::symlink_metadata(&resolved) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(format!("structured-file {label} path is a symlink"));
            }
            if must_exist && !metadata.is_file() {
                return Err(format!(
                    "structured-file {label} path is not a regular file"
                ));
            }
            if !must_exist {
                return Err(format!("structured-file {label} path already exists"));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !must_exist => {}
        Err(error) => {
            return Err(format!(
                "cannot inspect structured-file {label} path: {error}"
            ));
        }
    }
    Ok(resolved)
}

fn value_text(value: &Value) -> Result<String, String> {
    let Value::Sequence { elements } = value else {
        return Err("structured-file path and schema values must be byte sequences".to_owned());
    };
    let bytes = elements
        .iter()
        .map(|item| match item {
            Value::Byte(byte) => Ok(*byte),
            _ => Err("structured-file path or schema contains a non-byte value".to_owned()),
        })
        .collect::<Result<Vec<_>, _>>()?;
    String::from_utf8(bytes).map_err(|error| format!("structured-file value is not UTF-8: {error}"))
}

#[cfg(test)]
mod structured_file_provider_tests {
    use super::{load_capabilities, EffectRequest};
    use mncs_vm::capability::CapabilityEnv;
    use mncs_vm::outcome::Outcome;
    use mncs_vm::value::{from_wire, to_wire, Value};
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    const CAPABILITY: &str = "mncs.test-artifact";
    const REQUEST_SCHEMA: &str = "mncs.test-digest-request/1";
    const RESULT_SCHEMA: &str = "mncs.test-digest/1";

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system clock is after UNIX epoch")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "mncs-vm-structured-provider-{}-{stamp}",
                std::process::id()
            ));
            std::fs::create_dir(&path).expect("create isolated provider test directory");
            Self(path)
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn bytes(text: &str) -> Value {
        Value::Sequence {
            elements: Arc::new(text.bytes().map(Value::Byte).collect()),
        }
    }

    fn fixture(
        max_input_bytes: u64,
        max_output_bytes: u64,
    ) -> (TestDirectory, PathBuf, PathBuf, PathBuf) {
        let root = TestDirectory::new();
        let input_path = root.0.join("request.json");
        let output_path = root.0.join("result.json");
        let input = Value::Integer {
            value: 41,
            bits: 64,
            signed: false,
        };
        std::fs::write(
            &input_path,
            serde_json::to_vec(&to_wire(&input)).expect("encode typed request"),
        )
        .expect("write typed request");
        let provider_path = root.0.join("provider.json");
        let document = serde_json::json!({
            "schema_version": "mncs.vm.structured-file-provider/1",
            "identity": "mncs-test-artifact-structured-file-provider/1",
            "read": {"path": input_path, "schema": REQUEST_SCHEMA},
            "write": {"path": output_path, "schema": RESULT_SCHEMA},
            "max_input_bytes": max_input_bytes,
            "max_output_bytes": max_output_bytes,
        });
        std::fs::write(
            &provider_path,
            serde_json::to_vec(&document).expect("encode provider configuration"),
        )
        .expect("write provider configuration");
        (root, provider_path, input_path, output_path)
    }

    fn request(capability: &str, operation: &str, inputs: Vec<Value>) -> EffectRequest {
        EffectRequest {
            capability: capability.to_owned(),
            operation: operation.to_owned(),
            inputs,
        }
    }

    fn bind(provider_path: &PathBuf) -> CapabilityEnv {
        load_capabilities(&[(CAPABILITY.to_owned(), provider_path.clone())])
            .expect("admit the explicitly configured provider")
    }

    #[test]
    fn bounded_structured_file_provider_reads_and_publishes_typed_values() {
        let (_root, provider_path, input_path, output_path) = fixture(1024, 1024);
        let caps = bind(&provider_path);
        let input = caps
            .dispatch(&request(
                CAPABILITY,
                "structured_read",
                vec![bytes(&input_path.to_string_lossy()), bytes(REQUEST_SCHEMA)],
            ))
            .expect("admitted read succeeds");
        assert_eq!(
            input.provider,
            "mncs-test-artifact-structured-file-provider/1"
        );
        assert_eq!(
            input.outputs,
            vec![Value::Integer {
                value: 41,
                bits: 64,
                signed: false,
            }]
        );

        let output = caps
            .dispatch(&request(
                CAPABILITY,
                "structured_write",
                vec![
                    bytes(&output_path.to_string_lossy()),
                    bytes(RESULT_SCHEMA),
                    Value::Integer {
                        value: 42,
                        bits: 64,
                        signed: false,
                    },
                ],
            ))
            .expect("admitted write succeeds");
        assert_eq!(
            output.outputs,
            vec![Value::Integer {
                value: 1,
                bits: 64,
                signed: false,
            }]
        );
        let wire: mncs_model::ExecutionValue =
            serde_json::from_slice(&std::fs::read(output_path).expect("read typed result"))
                .expect("decode typed result");
        assert_eq!(
            from_wire(&wire),
            Value::Integer {
                value: 42,
                bits: 64,
                signed: false,
            }
        );
    }

    #[test]
    fn multi_output_structured_file_provider_binds_each_write_schema_and_path() {
        let root = TestDirectory::new();
        let input_path = root.0.join("request.json");
        let result_path = root.0.join("result.json");
        let check_path = root.0.join("check.json");
        let input = Value::Integer {
            value: 41,
            bits: 64,
            signed: false,
        };
        std::fs::write(
            &input_path,
            serde_json::to_vec(&to_wire(&input)).expect("encode typed request"),
        )
        .expect("write typed request");
        let provider_path = root.0.join("provider.json");
        let document = serde_json::json!({
            "schema_version": "mncs.vm.structured-file-provider/2",
            "identity": "mncs-test-multi-output-provider/1",
            "read": {"path": input_path, "schema": REQUEST_SCHEMA},
            "writes": [
                {"path": result_path, "schema": RESULT_SCHEMA},
                {"path": check_path, "schema": "mncs.test-check/1"},
            ],
        });
        std::fs::write(
            &provider_path,
            serde_json::to_vec(&document).expect("encode provider configuration"),
        )
        .expect("write provider configuration");
        let caps = bind(&provider_path);
        let first = caps
            .dispatch(&request(
                CAPABILITY,
                "structured_write",
                vec![
                    bytes(&result_path.to_string_lossy()),
                    bytes(RESULT_SCHEMA),
                    input.clone(),
                ],
            ))
            .expect("first admitted write succeeds");
        let second = caps
            .dispatch(&request(
                CAPABILITY,
                "structured_write",
                vec![
                    bytes(&check_path.to_string_lossy()),
                    bytes("mncs.test-check/1"),
                    input.clone(),
                ],
            ))
            .expect("second admitted write succeeds");
        assert_eq!(first.outputs, second.outputs);
        for path in [&result_path, &check_path] {
            let wire: mncs_model::ExecutionValue =
                serde_json::from_slice(&std::fs::read(path).expect("read typed output"))
                    .expect("decode typed output");
            assert_eq!(from_wire(&wire), input);
        }
        let rejected = caps
            .dispatch(&request(
                CAPABILITY,
                "structured_write",
                vec![
                    bytes(&check_path.to_string_lossy()),
                    bytes(RESULT_SCHEMA),
                    input,
                ],
            ))
            .unwrap_err();
        assert!(matches!(rejected, Outcome::ProviderFailure { .. }));
    }

    #[test]
    fn structured_file_provider_rejects_unadmitted_paths_and_schemas() {
        let (_root, provider_path, _input_path, output_path) = fixture(1024, 1024);
        let caps = bind(&provider_path);
        let wrong_path = caps
            .dispatch(&request(
                CAPABILITY,
                "structured_read",
                vec![bytes("/tmp/unadmitted-request.json"), bytes(REQUEST_SCHEMA)],
            ))
            .unwrap_err();
        assert!(matches!(wrong_path, Outcome::ProviderFailure { .. }));
        let wrong_schema = caps
            .dispatch(&request(
                CAPABILITY,
                "structured_write",
                vec![
                    bytes(&output_path.to_string_lossy()),
                    bytes("mncs.test-other-result/1"),
                    Value::Boolean(true),
                ],
            ))
            .unwrap_err();
        assert!(matches!(wrong_schema, Outcome::ProviderFailure { .. }));
        assert!(
            !output_path.exists(),
            "rejected output must not be published"
        );
        let absent = caps
            .dispatch(&request(
                "unadmitted-capability",
                "structured_read",
                Vec::new(),
            ))
            .unwrap_err();
        assert!(matches!(absent, Outcome::CapabilityDenied { .. }));
    }

    #[test]
    fn structured_file_provider_enforces_byte_bounds_and_single_binding() {
        let (_root, provider_path, input_path, _output_path) = fixture(1, 1);
        let caps = bind(&provider_path);
        let oversized = caps
            .dispatch(&request(
                CAPABILITY,
                "structured_read",
                vec![bytes(&input_path.to_string_lossy()), bytes(REQUEST_SCHEMA)],
            ))
            .unwrap_err();
        assert!(matches!(oversized, Outcome::ProviderFailure { .. }));
        assert!(load_capabilities(&[
            (CAPABILITY.to_owned(), provider_path.clone()),
            (CAPABILITY.to_owned(), provider_path),
        ])
        .is_err());

        let (_root, provider_path, _input_path, output_path) = fixture(1024, 1);
        let caps = bind(&provider_path);
        let oversized = caps
            .dispatch(&request(
                CAPABILITY,
                "structured_write",
                vec![
                    bytes(&output_path.to_string_lossy()),
                    bytes(RESULT_SCHEMA),
                    Value::Integer {
                        value: 42,
                        bits: 64,
                        signed: false,
                    },
                ],
            ))
            .unwrap_err();
        assert!(matches!(oversized, Outcome::ProviderFailure { .. }));
        assert!(
            !output_path.exists(),
            "oversized result must not be published"
        );
    }

    #[test]
    fn structured_file_provider_hard_byte_limits_cannot_be_raised_by_configuration() {
        let (_root, provider_path, _input_path, _output_path) = fixture(u64::MAX, 1024);
        assert!(load_capabilities(&[(CAPABILITY.to_owned(), provider_path)]).is_err());
    }

    #[test]
    fn structured_file_provider_configuration_rejects_symlinks_and_existing_outputs() {
        let (_root, provider_path, _input_path, output_path) = fixture(1024, 1024);
        let target_path = output_path.with_file_name("existing-target.json");
        std::fs::write(&target_path, b"{}").expect("write output symlink target");
        let alias_path = output_path.with_file_name("result-alias.json");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target_path, &alias_path).expect("create output symlink");
        #[cfg(not(unix))]
        return;
        let mut document: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&provider_path).unwrap()).unwrap();
        document["write"]["path"] = serde_json::json!(alias_path);
        std::fs::write(&provider_path, serde_json::to_vec(&document).unwrap()).unwrap();
        assert!(load_capabilities(&[(CAPABILITY.to_owned(), provider_path.clone())]).is_err());
        document["write"]["path"] = serde_json::json!(target_path);
        std::fs::write(&provider_path, serde_json::to_vec(&document).unwrap()).unwrap();
        assert!(load_capabilities(&[(CAPABILITY.to_owned(), provider_path)]).is_err());
    }

    #[test]
    fn legacy_constant_provider_files_remain_supported() {
        let root = TestDirectory::new();
        let provider_path = root.0.join("constant-provider.json");
        let document = serde_json::json!({
            "identity": "legacy-cli-const-provider",
            "outputs": [{
                "integer": {"type": {"bits": 64, "signed": false}, "value": 17}
            }],
        });
        std::fs::write(&provider_path, serde_json::to_vec(&document).unwrap()).unwrap();
        let caps = load_capabilities(&[("sensor".to_owned(), provider_path)]).unwrap();
        let response = caps
            .dispatch(&request("sensor", "probe", Vec::new()))
            .expect("legacy constant provider remains supported");
        assert_eq!(response.provider, "legacy-cli-const-provider");
        assert_eq!(
            response.outputs,
            vec![Value::Integer {
                value: 17,
                bits: 64,
                signed: false,
            }]
        );
    }
}

// ---------------------------------------------------------------------------
// debug: JSONL live-debug driver
// ---------------------------------------------------------------------------

fn cmd_debug(argv: &[String]) -> i32 {
    let mut stdio = false;
    let mut serve: Option<PathBuf> = None;
    let mut index = 0;
    while index < argv.len() {
        match argv[index].as_str() {
            "--stdio" => {
                stdio = true;
                index += 1;
            }
            "--serve" => {
                if index + 1 >= argv.len() {
                    return usage_error("debug --serve needs a socket path");
                }
                serve = Some(PathBuf::from(&argv[index + 1]));
                index += 2;
            }
            other => return usage_error(&format!("debug: unknown option {other}")),
        }
    }
    match (stdio, serve) {
        (true, None) => serve_stdio(),
        (false, Some(path)) => serve_socket(&path),
        _ => usage_error("debug needs exactly one of --stdio or --serve PATH"),
    }
}

fn serve_stdio() -> i32 {
    let mut handler = DebugHandler::new();
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = match line {
            Ok(line) => line,
            Err(_) => break,
        };
        if line.trim().is_empty() {
            continue;
        }
        let (response, quit) = handler.handle_line(&line);
        writeln!(stdout, "{response}").ok();
        stdout.flush().ok();
        if quit {
            break;
        }
    }
    0
}

#[cfg(unix)]
fn serve_socket(path: &Path) -> i32 {
    use std::os::unix::net::{UnixListener, UnixStream};
    // Refuse to steal a live daemon's socket; retire a stale file.
    match UnixStream::connect(path) {
        Ok(_) => {
            eprintln!("mncs-vm: socket {} is already served", path.display());
            return 1;
        }
        Err(_) => {
            let _ = std::fs::remove_file(path);
        }
    }
    let listener = match UnixListener::bind(path) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("mncs-vm: cannot serve {}: {error}", path.display());
            return 1;
        }
    };
    eprintln!("mncs-vm: serving debug socket {}", path.display());
    let mut handler = DebugHandler::new();
    for connection in listener.incoming() {
        let stream = match connection {
            Ok(stream) => stream,
            Err(_) => continue,
        };
        // One connection at a time: the debug handle is single-owner,
        // and short debugger connections never hold the socket long.
        // Clients must use one request-response round trip per
        // connection and close promptly; a client that holds a
        // connection open across operations starves every other
        // client until it reaches EOF.
        let reader =
            BufReader::new(stream.try_clone().unwrap_or_else(|_| {
                panic!("socket clone failed while serving {}", path.display())
            }));
        let mut writer = stream;
        let mut quit = false;
        for line in reader.lines() {
            let line = match line {
                Ok(line) => line,
                Err(_) => break,
            };
            if line.trim().is_empty() {
                continue;
            }
            let (response, done) = handler.handle_line(&line);
            if writeln!(writer, "{response}").is_err() {
                break;
            }
            writer.flush().ok();
            if done {
                quit = true;
                break;
            }
        }
        if quit {
            break;
        }
    }
    let _ = std::fs::remove_file(path);
    0
}

#[cfg(not(unix))]
fn serve_socket(path: &Path) -> i32 {
    eprintln!(
        "mncs-vm: --serve needs a Unix socket host (not {})",
        path.display()
    );
    1
}

/// One debug handle: at most one live execution. The admitted
/// artifact and capability environment are process-lifetime leaks by
/// construction (a daemon owns few executions and exits with them).
struct DebugHandler {
    live: Option<Box<mncs_vm::debug::LiveExecution<'static>>>,
}

impl DebugHandler {
    fn new() -> Self {
        Self { live: None }
    }

    fn handle_line(&mut self, line: &str) -> (String, bool) {
        let request: serde_json::Value = match serde_json::from_str(line) {
            Ok(request) => request,
            Err(error) => {
                return (
                    error_response(
                        &serde_json::Value::Null,
                        "bad_request",
                        &format!("request is not JSON: {error}"),
                    ),
                    false,
                );
            }
        };
        let id = request
            .get("id")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let op = request
            .get("op")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let params = request
            .get("params")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        match op {
            "start" => (self.op_start(&id, &params), false),
            "resume" | "continue" => (self.op_drive(&id, &params, op), false),
            "step_in" | "step_over" | "step_out" => (self.op_drive(&id, &params, op), false),
            "inspect" => (self.op_inspect(&id, &params), false),
            "bind_stop" => (self.op_bind_stop(&id, &params), false),
            "clear_stop" => (self.op_clear_stop(&id, &params), false),
            "terminate" => (self.op_terminate(&id, &params), false),
            "capabilities" => (self.op_capabilities(&id), false),
            "close" | "shutdown" => (ok_response(&id, serde_json::json!({})), true),
            _ => (
                error_response(&id, "unknown_op", &format!("unknown op {op:?}")),
                false,
            ),
        }
    }

    fn op_start(&mut self, id: &serde_json::Value, params: &serde_json::Value) -> String {
        if self.live.as_ref().is_some_and(|live| !live.is_finished()) {
            return error_response(
                id,
                "execution_active",
                "one live execution per debug handle",
            );
        }
        let admitted = match start_admitted(params) {
            Ok(admitted) => admitted,
            Err(message) => return error_response(id, "admission_refused", &message),
        };
        let target = match start_target(params) {
            Ok(target) => target,
            Err(message) => return error_response(id, "invalid_request", &message),
        };
        let arguments: Vec<mncs_model::ExecutionValue> = match params
            .get("arguments")
            .map(|value| serde_json::from_value(value.clone()))
            .transpose()
        {
            Ok(arguments) => arguments.unwrap_or_default(),
            Err(error) => {
                return error_response(id, "invalid_request", &format!("bad arguments: {error}"))
            }
        };
        let envelope: ResourceEnvelope = match params
            .get("envelope")
            .map(|value| serde_json::from_value(value.clone()))
            .transpose()
        {
            Ok(envelope) => envelope.unwrap_or_else(default_envelope),
            Err(error) => {
                return error_response(id, "invalid_request", &format!("bad envelope: {error}"))
            }
        };
        let caps = match start_capabilities(params, &admitted) {
            Ok(caps) => caps,
            Err(message) => return error_response(id, "invalid_request", &message),
        };
        let config: DebugConfig = match params
            .get("debug")
            .map(|value| serde_json::from_value(value.clone()))
            .transpose()
        {
            Ok(config) => config.unwrap_or_default(),
            Err(error) => {
                return error_response(id, "invalid_request", &format!("bad debug config: {error}"))
            }
        };
        // Process-lifetime by construction: the daemon owns few
        // executions and all state dies with it.
        let admitted: &'static Admitted = Box::leak(Box::new(admitted));
        let caps: &'static CapabilityEnv = Box::leak(Box::new(caps));
        let session: &'static mut Session = Box::leak(Box::new(Session::open(admitted)));
        let include_stream = params
            .get("include_stream")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true);
        match session.start_debug(
            caps,
            CallSpec {
                target,
                arguments,
                type_arguments: Vec::new(),
                envelope,
            },
            config,
        ) {
            DebugStart::Stopped(live, stop) => {
                self.live = Some(live);
                ok_response(id, serde_json::json!({"event": "stopped", "stop": stop}))
            }
            DebugStart::Finished(finished) => {
                ok_response(id, finish_json(&finished, include_stream))
            }
        }
    }

    fn live_mut(
        &mut self,
        id: &serde_json::Value,
    ) -> Result<&mut Box<mncs_vm::debug::LiveExecution<'static>>, String> {
        match self.live.as_mut() {
            Some(live) => Ok(live),
            None => Err(error_response(
                id,
                "no_execution",
                "no live execution; send start first",
            )),
        }
    }

    fn op_drive(&mut self, id: &serde_json::Value, params: &serde_json::Value, op: &str) -> String {
        let token = params
            .get("token")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let include_stream = params
            .get("include_stream")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true);
        let live = match self.live_mut(id) {
            Ok(live) => live,
            Err(response) => return response,
        };
        let event = match op {
            "resume" | "continue" => live.resume(token),
            "step_in" => live.step_in(token),
            "step_over" => live.step_over(token),
            "step_out" => live.step_out(token),
            _ => unreachable!("dispatched above"),
        };
        match event {
            Ok(LiveEvent::Stopped(stop)) => {
                ok_response(id, serde_json::json!({"event": "stopped", "stop": stop}))
            }
            Ok(LiveEvent::Finished(finished)) => {
                ok_response(id, finish_json(&finished, include_stream))
            }
            Err(error) => error_response(id, &debug_code(&error), &error.to_string()),
        }
    }

    fn op_inspect(&mut self, id: &serde_json::Value, params: &serde_json::Value) -> String {
        // Inspection is read-only, but the daemon still gates it on
        // the current token so concurrent clients cannot interleave.
        if let Some(live) = self.live.as_ref() {
            if !live.is_finished() {
                let token = params
                    .get("token")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                if !live_token_matches(live, token) {
                    return error_response(
                        id,
                        "stale_token",
                        "inspection needs the current continuation token",
                    );
                }
            }
        }
        let live = match self.live_mut(id) {
            Ok(live) => live,
            Err(response) => return response,
        };
        let view = params
            .get("view")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("stack");
        match view {
            "stack" => {
                let max_frames = params
                    .get("max_frames")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(16) as usize;
                let max_values = params
                    .get("max_values")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(64) as usize;
                let max_value_bytes = params
                    .get("max_value_bytes")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(4096) as usize;
                match live.inspect_stack(max_frames, max_values, max_value_bytes) {
                    Ok(stack) => ok_response(id, serde_json::json!({"stack": stack})),
                    Err(error) => error_response(id, &debug_code(&error), &error.to_string()),
                }
            }
            "observation" => ok_response(
                id,
                serde_json::json!({"observation": live.inspect_observation()}),
            ),
            "effects" => ok_response(id, serde_json::json!({"effects": live.inspect_effects()})),
            "stops" => ok_response(id, serde_json::json!({"stops": live.list_stops()})),
            _ => error_response(
                id,
                "invalid_request",
                &format!("unknown inspect view {view:?}"),
            ),
        }
    }

    fn op_bind_stop(&mut self, id: &serde_json::Value, params: &serde_json::Value) -> String {
        let token = params
            .get("token")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let live = match self.live_mut(id) {
            Ok(live) => live,
            Err(response) => return response,
        };
        if !live.is_finished() && !live_token_matches(live, token) {
            return error_response(
                id,
                "stale_token",
                "bind_stop needs the current continuation token",
            );
        }
        let target: StopTarget = match params
            .get("target")
            .map(|value| serde_json::from_value(value.clone()))
            .transpose()
        {
            Ok(Some(target)) => target,
            Ok(None) => return error_response(id, "invalid_request", "bind_stop needs a target"),
            Err(error) => {
                return error_response(id, "invalid_request", &format!("bad target: {error}"))
            }
        };
        let name = params
            .get("id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        match live.bind_stop(target, name) {
            Ok(condition) => ok_response(id, serde_json::json!({"condition": condition})),
            Err(error) => error_response(id, &debug_code(&error), &error.to_string()),
        }
    }

    fn op_clear_stop(&mut self, id: &serde_json::Value, params: &serde_json::Value) -> String {
        let token = params
            .get("token")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let live = match self.live_mut(id) {
            Ok(live) => live,
            Err(response) => return response,
        };
        if !live.is_finished() && !live_token_matches(live, token) {
            return error_response(
                id,
                "stale_token",
                "clear_stop needs the current continuation token",
            );
        }
        let name = params
            .get("id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        match live.clear_stop(name) {
            Ok(cleared) => ok_response(id, serde_json::json!({"cleared": cleared})),
            Err(error) => error_response(id, &debug_code(&error), &error.to_string()),
        }
    }

    fn op_terminate(&mut self, id: &serde_json::Value, params: &serde_json::Value) -> String {
        let token = params
            .get("token")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let include_stream = params
            .get("include_stream")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true);
        let live = match self.live_mut(id) {
            Ok(live) => live,
            Err(response) => return response,
        };
        match live.terminate(token) {
            Ok(finished) => ok_response(id, finish_json(&finished, include_stream)),
            Err(error) => error_response(id, &debug_code(&error), &error.to_string()),
        }
    }

    fn op_capabilities(&mut self, id: &serde_json::Value) -> String {
        ok_response(
            id,
            serde_json::json!({
                "contract": mncs_vm::debug::DEBUG_SCHEMA_VERSION,
                "cli": CLI_SCHEMA_VERSION,
                "stop_targets": mncs_vm::debug::stop_target_names(),
                "event_kinds": mncs_vm::debug::observation_event_kinds(),
                "unsupported": mncs_vm::debug::unsupported_debug_capabilities(),
            }),
        )
    }
}

/// The live handle owns its token opaquely; the daemon re-checks by
/// attempting a token-gated no-op. Binding a fresh probe stop would
/// mutate state, so instead compare against the only token the
/// daemon ever issued for the current stop sequence.
fn live_token_matches(live: &mncs_vm::debug::LiveExecution<'static>, token: &str) -> bool {
    // The live execution is the authority on tokens; the daemon asks
    // it through a read-only check.
    live.check_token_public(token)
}

fn start_admitted(params: &serde_json::Value) -> Result<Admitted, String> {
    if let Some(path) = params
        .get("artifact_path")
        .and_then(serde_json::Value::as_str)
    {
        let bytes = std::fs::read(path).map_err(|error| format!("cannot read {path}: {error}"))?;
        return mncs_vm::admit::admit_owned(bytes)
            .map_err(|refusal| format!("admission refused: {refusal}"));
    }
    if let Some(document) = params.get("artifact") {
        let bytes =
            serde_json::to_vec(document).map_err(|error| format!("bad artifact: {error}"))?;
        return mncs_vm::admit::admit_owned(bytes)
            .map_err(|refusal| format!("admission refused: {refusal}"));
    }
    if let Some(path) = params.get("compile").and_then(serde_json::Value::as_str) {
        return mncs_vm::harness::compile_file(Path::new(path))
            .map_err(|error| format!("cannot compile {path}: {error}"));
    }
    Err("start needs artifact_path, artifact, or compile".to_owned())
}

fn start_target(params: &serde_json::Value) -> Result<CallTarget, String> {
    let target = params.get("target").ok_or("start needs a target")?;
    if let Some(function) = target.get("function").and_then(serde_json::Value::as_str) {
        return Ok(CallTarget::ByFunction {
            function: function.to_owned(),
        });
    }
    let module = target
        .get("module")
        .and_then(serde_json::Value::as_str)
        .ok_or("target needs module+name or function")?;
    let name = target
        .get("name")
        .and_then(serde_json::Value::as_str)
        .ok_or("target needs module+name or function")?;
    Ok(CallTarget::ByName {
        module: module.to_owned(),
        name: name.to_owned(),
    })
}

fn start_capabilities(
    params: &serde_json::Value,
    admitted: &Admitted,
) -> Result<CapabilityEnv, String> {
    let Some(providers) = params.get("providers") else {
        return Ok(CapabilityEnv::empty());
    };
    let providers: BTreeMap<String, serde_json::Value> = serde_json::from_value(providers.clone())
        .map_err(|error| format!("bad providers: {error}"))?;
    let mut caps = CapabilityEnv::empty();
    for (capability, document) in providers {
        if let Some(schema) = document
            .get("schema_version")
            .and_then(serde_json::Value::as_str)
        {
            if schema == ED25519_VERIFY_PROVIDER_SCHEMA {
                let provider = Ed25519VerifyProvider::from_document(
                    &capability,
                    &document,
                    admitted.artifact_id(),
                    &admitted.artifact.requirements.capabilities,
                )?;
                caps = caps.bind(&capability, provider);
                continue;
            }
            if schema == FACT_MEMO_PROVIDER_SCHEMA {
                let provider = FactMemoProvider::from_document(
                    &capability,
                    &document,
                    admitted.artifact_id(),
                    &admitted.artifact.requirements.capabilities,
                )?;
                caps = caps.bind(&capability, provider);
                continue;
            }
            if schema == STRUCTURED_DIGEST_PROVIDER_SCHEMA {
                let module = admitted
                    .ssa_module()
                    .ok_or_else(|| "admitted artifact has no selected SSA module".to_owned())?;
                let provider = StructuredDigestProvider::from_document(
                    &capability,
                    &document,
                    admitted.artifact_id(),
                    &admitted.artifact.requirements.capabilities,
                    module,
                )?;
                caps = caps.bind(&capability, provider);
                continue;
            }
            return Err(format!(
                "unsupported provider schema {schema:?} for capability {capability:?}"
            ));
        }
        let identity = document
            .get("identity")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("cli-const-provider")
            .to_owned();
        let outputs: Vec<mncs_model::ExecutionValue> = document
            .get("outputs")
            .map(|value| serde_json::from_value(value.clone()))
            .transpose()
            .map_err(|error| format!("bad provider outputs for {capability}: {error}"))?
            .unwrap_or_default();
        caps = caps.bind(
            &capability,
            ConstProvider {
                identity,
                outputs: outputs.iter().map(from_wire).collect(),
            },
        );
    }
    Ok(caps)
}

fn finish_json(finished: &mncs_vm::debug::FinishRecord, include_stream: bool) -> serde_json::Value {
    if include_stream {
        serde_json::json!({
            "event": "finished",
            "outcome": finished.outcome,
            "record": finished.record,
            "stream": finished.stream,
        })
    } else {
        serde_json::json!({
            "event": "finished",
            "outcome": finished.outcome,
            "record": finished.record,
        })
    }
}

fn ok_response(id: &serde_json::Value, result: serde_json::Value) -> String {
    serde_json::json!({
        "schema_version": CLI_SCHEMA_VERSION,
        "id": id,
        "ok": true,
        "result": result,
    })
    .to_string()
}

fn error_response(id: &serde_json::Value, code: &str, message: &str) -> String {
    serde_json::json!({
        "schema_version": CLI_SCHEMA_VERSION,
        "id": id,
        "ok": false,
        "error": {"code": code, "message": message},
    })
    .to_string()
}

fn debug_code(error: &DebugError) -> String {
    match error {
        DebugError::StaleToken { .. } => "stale_token".to_owned(),
        DebugError::BadToken { .. } => "bad_token".to_owned(),
        DebugError::AlreadyFinished => "already_finished".to_owned(),
        DebugError::ResumeRefusedTerminal { .. } => "resume_refused_terminal".to_owned(),
        DebugError::UnknownStop { .. } => "unknown_stop".to_owned(),
        DebugError::InvalidStop { .. } => "invalid_stop".to_owned(),
        DebugError::InvalidRequest { .. } => "invalid_request".to_owned(),
        DebugError::InspectionBound { .. } => "inspection_bound".to_owned(),
    }
}
