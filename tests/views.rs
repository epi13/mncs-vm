//! `ViewConstruct` differential: checked slices through the VM.
//!
//! Positive spans agree with the oracle on values; malformed spans
//! agree on failure classification (invalid request vs program
//! failure). The segment suite exercises views at scale; this file
//! pins the branch behavior directly.

use mncs_vm::capability::CapabilityEnv;
use mncs_vm::debug::{DebugConfig, DebugStart, LiveEvent, StopCondition, StopTarget};
use mncs_vm::engine::CallTarget;
use mncs_vm::harness::tests_only::compile_corpus;
use mncs_vm::outcome::Outcome;
use mncs_vm::resource::{ResourceEnvelope, ResourceLimit};
use mncs_vm::session::{CallSpec, Session};
use mncs_vm::value::to_wire;

const MODULE: &str = "mncs.vmcorpus.views.v1";

fn envelope() -> ResourceEnvelope {
    ResourceEnvelope {
        limits: vec![
            ResourceLimit {
                dimension: "steps".to_owned(),
                limit: 50_000,
            },
            ResourceLimit {
                dimension: "call_depth".to_owned(),
                limit: 128,
            },
            ResourceLimit {
                dimension: "memory_cells".to_owned(),
                limit: 500_000,
            },
            ResourceLimit {
                dimension: "effects".to_owned(),
                limit: 128,
            },
        ],
    }
}

fn u64_arg(value: u64) -> mncs_model::ExecutionValue {
    mncs_model::ExecutionValue::Integer {
        value: value as i128,
        ty: mncs_model::IntegerType {
            bits: 64,
            signed: false,
        },
    }
}

fn byte_seq(data: &[u8]) -> mncs_model::ExecutionValue {
    mncs_model::ExecutionValue::Sequence {
        values: data
            .iter()
            .map(|byte| mncs_model::ExecutionValue::Byte {
                value: i128::from(*byte),
            })
            .collect::<Vec<_>>()
            .into(),
    }
}

fn oracle_status(status: &mncs_model::ExecutionStatus) -> &'static str {
    match status {
        mncs_model::ExecutionStatus::Returned => "completed",
        mncs_model::ExecutionStatus::RuntimeFailure => "program_failure",
        mncs_model::ExecutionStatus::Unsupported => "unsupported",
        mncs_model::ExecutionStatus::BudgetExhausted => "budget_exhausted",
        mncs_model::ExecutionStatus::InvalidRequest => "invalid_request",
    }
}

fn compare(
    program: &mncs_model::Program,
    admitted: &mncs_vm::admit::Admitted,
    function: &str,
    args: Vec<mncs_model::ExecutionValue>,
) -> (Outcome, Vec<mncs_model::ExecutionValue>) {
    let request = mncs_model::ExecutionRequest {
        schema_version: "0.1".to_owned(),
        target: mncs_model::ExecutionTarget {
            module: MODULE.to_owned(),
            function: function.to_owned(),
        },
        arguments: args.clone(),
        type_arguments: Vec::new(),
        step_budget: 50_000,
        policy: mncs_model::ExecutionPolicy::default(),
        host_grants: Vec::new(),
        call_depth_budget: None,
    };
    let oracle = mncs_model::execute_ssa(program, &request);
    let caps = CapabilityEnv::empty();
    let mut session = Session::open(admitted);
    let (outcome, record) = session.call(
        &caps,
        CallSpec {
            target: CallTarget::ByName {
                module: MODULE.to_owned(),
                name: function.to_owned(),
            },
            arguments: args,
            type_arguments: Vec::new(),
            envelope: envelope(),
        },
    );
    assert_eq!(
        outcome.tag(),
        oracle_status(&oracle.status),
        "{function}: vm={outcome:?} oracle={:?}",
        oracle.status
    );
    let vm_values: Vec<mncs_model::ExecutionValue> = record.returned.iter().map(to_wire).collect();
    if outcome == Outcome::Completed {
        assert_eq!(vm_values, oracle.returned, "{function}: value divergence");
    }
    (outcome, vm_values)
}

fn program_and_admitted() -> (mncs_model::Program, mncs_vm::admit::Admitted) {
    let mut path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.push("tests");
    path.push("corpus");
    path.push("views.mncs");
    let source = std::fs::read_to_string(&path).unwrap();
    let (program, admitted) =
        mncs_vm::harness::compile_direct(&source, "views.mncs").expect("corpus compiles");
    (program, admitted)
}

#[test]
fn valid_spans_agree_with_oracle() {
    let (program, admitted) = program_and_admitted();
    let text = byte_seq(b"ABCDEFGH");
    let (outcome, values) = compare(
        &program,
        &admitted,
        "span_len",
        vec![text.clone(), u64_arg(2), u64_arg(6)],
    );
    assert_eq!(outcome, Outcome::Completed);
    assert_eq!(values, vec![u64_arg(4)]);
    let (outcome, values) = compare(
        &program,
        &admitted,
        "span_len",
        vec![text.clone(), u64_arg(0), u64_arg(8)],
    );
    assert_eq!(outcome, Outcome::Completed);
    assert_eq!(values, vec![u64_arg(8)]);
    let (outcome, values) = compare(
        &program,
        &admitted,
        "span_len",
        vec![text.clone(), u64_arg(5), u64_arg(5)],
    );
    assert_eq!(outcome, Outcome::Completed);
    assert_eq!(values, vec![u64_arg(0)]);
    for (function, expected) in [
        ("attempt_one", 1),
        ("attempt_plain", 8),
        ("attempt_sum", 8),
        ("attempt_branch", 8),
        ("nested_sum", 32),
        ("nested_inline", 32),
    ] {
        let (outcome, values) = compare(&program, &admitted, function, Vec::new());
        assert_eq!(outcome, Outcome::Completed, "{function}");
        assert_eq!(values, vec![u64_arg(expected)], "{function}");
    }
    let _ = compile_corpus("views.mncs");
}

fn run_vm_with_iterations(
    admitted: &mncs_vm::admit::Admitted,
    function: &str,
    iterations: u64,
) -> Outcome {
    let mut env = envelope();
    env.limits.push(ResourceLimit {
        dimension: "iterations".to_owned(),
        limit: iterations,
    });
    let caps = CapabilityEnv::empty();
    let mut session = Session::open(admitted);
    let (outcome, _) = session.call(
        &caps,
        CallSpec {
            target: CallTarget::ByName {
                module: MODULE.to_owned(),
                name: function.to_owned(),
            },
            arguments: Vec::new(),
            type_arguments: Vec::new(),
            envelope: env,
        },
    );
    outcome
}

/// Iteration accounting charges one unit per executed loop pass:
/// multi-block bodies (calls, branches) and nested loops must not
/// inflate the count, and every pass must still be charged. Each
/// case pins the exact live-count peak: the stated budget completes
/// while one less exhausts on the `iterations` dimension.
#[test]
fn iteration_accounting_counts_passes_not_block_visits() {
    let (_, admitted) = program_and_admitted();
    // nested_inline peaks at 4 (outer) + 8 (inner, reset per outer
    // pass) live in one frame; nested_sum meters per frame, so its
    // peak is the callee inner loop's 8.
    for (function, limit) in [
        ("attempt_plain", 8),
        ("attempt_sum", 8),
        ("attempt_branch", 8),
        ("nested_sum", 8),
        ("nested_inline", 12),
    ] {
        assert_eq!(
            run_vm_with_iterations(&admitted, function, limit),
            Outcome::Completed,
            "{function}: exact pass budget must complete",
        );
        assert!(
            matches!(
                run_vm_with_iterations(&admitted, function, limit - 1),
                Outcome::BudgetExhausted { dimension } if dimension == "iterations"
            ),
            "{function}: budget one below the pass count must exhaust",
        );
    }
}

fn run_vm_with_memory(
    admitted: &mncs_vm::admit::Admitted,
    function: &str,
    args: Vec<mncs_model::ExecutionValue>,
    memory_cells: u64,
) -> Outcome {
    let mut env = envelope();
    env.limits.retain(|limit| limit.dimension != "memory_cells");
    env.limits.push(ResourceLimit {
        dimension: "memory_cells".to_owned(),
        limit: memory_cells,
    });
    let caps = CapabilityEnv::empty();
    let mut session = Session::open(admitted);
    let (outcome, _) = session.call(
        &caps,
        CallSpec {
            target: CallTarget::ByName {
                module: MODULE.to_owned(),
                name: function.to_owned(),
            },
            arguments: args,
            type_arguments: Vec::new(),
            envelope: env,
        },
    );
    outcome
}

/// Memory accounting follows live bindings and aggregate backing
/// storage: rebinding the carried 1025-cell value does not recount its
/// shared payload on each of the 100 loop passes.
#[test]
fn memory_accounting_tracks_live_values_not_history() {
    let (program, admitted) = program_and_admitted();
    let blob = byte_seq(&vec![7u8; 1024]);
    let (outcome, values) = compare(&program, &admitted, "carry_blob", vec![blob.clone()]);
    assert_eq!(outcome, Outcome::Completed);
    assert_eq!(values, vec![u64_arg(100)]);
    assert_eq!(
        run_vm_with_memory(&admitted, "carry_blob", vec![blob], 10_000),
        Outcome::Completed,
        "live peak must fit a 10K cell budget",
    );
    // Charging still happens: the 1025-cell argument alone
    // exhausts a 100-cell budget at entry.
    assert!(
        matches!(
            run_vm_with_memory(
                &admitted,
                "carry_blob",
                vec![byte_seq(&vec![7u8; 1024])],
                100
            ),
            Outcome::BudgetExhausted { dimension } if dimension == "memory_cells"
        ),
        "tiny budget must still exhaust at entry",
    );
}

#[test]
fn shared_aggregate_payload_is_counted_once_across_call_frames() {
    let (program, admitted) = program_and_admitted();
    let blob = byte_seq(&vec![7u8; 1024]);
    let (outcome, values) = compare(&program, &admitted, "shared_blob_calls", vec![blob.clone()]);
    assert_eq!(outcome, Outcome::Completed);
    assert_eq!(values, vec![u64_arg(2)]);

    let mut env = envelope();
    env.limits.retain(|limit| limit.dimension != "memory_cells");
    env.limits.push(ResourceLimit {
        dimension: "memory_cells".to_owned(),
        limit: 1100,
    });
    let mut session = Session::open(&admitted);
    let (outcome, record) = session.call(
        &CapabilityEnv::empty(),
        CallSpec {
            target: CallTarget::ByName {
                module: MODULE.to_owned(),
                name: "shared_blob_calls".to_owned(),
            },
            arguments: vec![blob],
            type_arguments: Vec::new(),
            envelope: env,
        },
    );
    assert_eq!(outcome, Outcome::Completed);
    assert!(
        record.usage.max_memory_cells < 1100,
        "shared payload should fit with one backing-store charge: {:?}",
        record.usage
    );
}

#[test]
fn shared_aggregate_debug_shows_same_value_in_caller_and_callee_frames() {
    let (_, admitted) = program_and_admitted();
    let callee = admitted
        .ssa_module()
        .expect("admitted SSA")
        .functions
        .iter()
        .find(|function| {
            function.semantic_identity.0.contains("read_blob")
                || function.identity.0.contains("read_blob")
        })
        .expect("read_blob function")
        .semantic_identity
        .0
        .clone();

    let mut session = Session::open(&admitted);
    let caps = CapabilityEnv::empty();
    let mut config = DebugConfig {
        policy: mncs_model::ExecutionObservationPolicy::default(),
        stops: Vec::new(),
        stop_on_abnormal_terminal: true,
    };
    config.stops.push(StopCondition {
        id: "shared-blob-callee-entry".to_owned(),
        target: StopTarget::Function { function: callee },
    });
    let started = session.start_debug(
        &caps,
        CallSpec {
            target: CallTarget::ByName {
                module: MODULE.to_owned(),
                name: "shared_blob_calls".to_owned(),
            },
            arguments: vec![byte_seq(&vec![7u8; 1024])],
            type_arguments: Vec::new(),
            envelope: envelope(),
        },
        config,
    );
    let (mut live, stop) = match started {
        DebugStart::Stopped(live, stop) => (live, stop),
        DebugStart::Finished(finished) => panic!("expected callee-entry stop: {finished:?}"),
    };

    assert_eq!(stop.safe_point.depth, 1);
    let stack = live.inspect_stack(2, 64, 256 * 1024).expect("inspect frames");
    assert_eq!(stack.frames.len(), 2);
    assert!(stack.frames[0].function_semantic.contains("read_blob"));
    assert!(stack.frames[1]
        .function_semantic
        .contains("shared_blob_calls"));
    let callee_value = stack.frames[0]
        .values
        .iter()
        .find(|value| value.kind == "sequence")
        .expect("callee sequence argument");
    let caller_value = stack.frames[1]
        .values
        .iter()
        .find(|value| value.kind == "sequence")
        .expect("caller sequence argument");
    assert_eq!(callee_value.type_name, caller_value.type_name);
    assert_eq!(callee_value.capture, caller_value.capture);

    assert!(live
        .clear_stop("shared-blob-callee-entry")
        .expect("clear entry stop"));
    match live.resume(&stop.continuation_token).expect("resume") {
        LiveEvent::Finished(finished) => assert_eq!(finished.outcome, Outcome::Completed),
        LiveEvent::Stopped(next) => panic!("unexpected additional stop: {next:?}"),
    }
}

#[test]
fn malformed_spans_fail_like_oracle() {
    let (program, admitted) = program_and_admitted();
    let text = byte_seq(b"ABCDEFGH");
    // End past the source length: program failure both sides.
    let (outcome, _) = compare(
        &program,
        &admitted,
        "span_len",
        vec![text.clone(), u64_arg(0), u64_arg(9)],
    );
    assert!(
        matches!(outcome, Outcome::ProgramFailure { .. }),
        "{outcome:?}"
    );
    // Inverted range: program failure both sides.
    let (outcome, _) = compare(
        &program,
        &admitted,
        "span_len",
        vec![text, u64_arg(6), u64_arg(2)],
    );
    assert!(
        matches!(outcome, Outcome::ProgramFailure { .. }),
        "{outcome:?}"
    );
}

#[test]
fn view_narrow_agrees_with_oracle() {
    let (program, admitted) = program_and_admitted();
    let text = byte_seq(b"ABCDEFGH");
    // Exact narrowed capacity (4 <= 4) succeeds with identical bytes.
    let (outcome, values) = compare(
        &program,
        &admitted,
        "narrow_span",
        vec![text.clone(), u64_arg(2), u64_arg(6)],
    );
    assert_eq!(outcome, Outcome::Completed);
    assert_eq!(values, vec![byte_seq(b"CDEF")]);
    // Empty narrowed slice (0 <= 4) succeeds.
    let (outcome, values) = compare(
        &program,
        &admitted,
        "narrow_span",
        vec![text.clone(), u64_arg(5), u64_arg(5)],
    );
    assert_eq!(outcome, Outcome::Completed);
    assert_eq!(values, vec![byte_seq(b"")]);
    // Span wider than narrowed capacity (5 > 4) fails closed like the oracle.
    let (outcome, _) = compare(
        &program,
        &admitted,
        "narrow_span",
        vec![text, u64_arg(1), u64_arg(6)],
    );
    assert!(
        matches!(outcome, Outcome::ProgramFailure { .. }),
        "{outcome:?}"
    );
}

#[test]
fn dead_caller_bindings_are_released_before_subsequent_calls() {
    let (program, admitted) = program_and_admitted();
    let (outcome, values) = compare(&program, &admitted, "sequential_blob_phases", Vec::new());
    assert_eq!(outcome, Outcome::Completed);
    assert_eq!(values, vec![u64_arg(2)]);

    let mut env = envelope();
    env.limits.retain(|limit| limit.dimension != "memory_cells");
    env.limits.push(ResourceLimit {
        dimension: "memory_cells".to_owned(),
        limit: 1200,
    });
    let mut session = Session::open(&admitted);
    let (outcome, record) = session.call(
        &CapabilityEnv::empty(),
        CallSpec {
            target: CallTarget::ByName {
                module: MODULE.to_owned(),
                name: "sequential_blob_phases".to_owned(),
            },
            arguments: Vec::new(),
            type_arguments: Vec::new(),
            envelope: env,
        },
    );
    assert_eq!(outcome, Outcome::Completed);
    assert!(
        record.usage.max_memory_cells < 1200,
        "dead phase-1 blob must be released before phase-2 allocation: {:?}",
        record.usage
    );

    // Repeated calls must not drift `usage.memory_cells` upward when
    // `bind_entry` charges arguments and liveness releases dead caller slots.
    let mut loop_env = envelope();
    loop_env.limits.retain(|limit| limit.dimension != "memory_cells");
    loop_env.limits.push(ResourceLimit {
        dimension: "memory_cells".to_owned(),
        limit: 1100,
    });
    let (loop_outcome, loop_record) = session.call(
        &CapabilityEnv::empty(),
        CallSpec {
            target: CallTarget::ByName {
                module: MODULE.to_owned(),
                name: "repeated_call_liveness".to_owned(),
            },
            arguments: vec![byte_seq(&vec![9u8; 1024])],
            type_arguments: Vec::new(),
            envelope: loop_env,
        },
    );
    assert_eq!(loop_outcome, Outcome::Completed);
    assert!(
        loop_record.usage.max_memory_cells < 1100,
        "repeated calls must not leak usage.memory_cells: {:?}",
        loop_record.usage
    );
}

#[test]
fn byte_sequence_comparison_agrees_in_fast_and_observed_execution() {
    let source = r#"mncs 0.19;
module mncs.vmcorpus.views.v1;
fn less(a: [byte; up_to 4096], b: [byte; up_to 4096]) -> (result: bool) { return a < b; }
fn equal(a: [byte; up_to 4096], b: [byte; up_to 4096]) -> (result: bool) { return a == b; }
"#;
    let (program, admitted) = mncs_vm::harness::compile_direct(source, "byte_order.mncs").unwrap();
    let mut last = vec![128; 4096];
    last[4095] = 129;
    for (name, left, right, expected) in [
        ("less", vec![255], vec![0], false),
        ("less", vec![128; 4096], last, true),
        ("less", vec![1], vec![1, 0], true),
        ("equal", vec![], vec![], true),
        ("equal", vec![0], vec![0, 0], false),
    ] {
        let args = vec![byte_seq(&left), byte_seq(&right)];
        let (outcome, values) = compare(&program, &admitted, name, args.clone());
        assert_eq!(outcome, Outcome::Completed);
        assert_eq!(
            values,
            vec![mncs_model::ExecutionValue::Boolean { value: expected }]
        );
        let mut session = Session::open(&admitted);
        let caps = CapabilityEnv::empty();
        let result = session.start_debug(
            &caps,
            CallSpec {
                target: CallTarget::ByName {
                    module: MODULE.to_owned(),
                    name: name.to_owned(),
                },
                arguments: args,
                type_arguments: vec![],
                envelope: envelope(),
            },
            DebugConfig {
                policy: Default::default(),
                stops: vec![],
                stop_on_abnormal_terminal: false,
            },
        );
        let DebugStart::Finished(finish) = result else {
            panic!("unexpected stop")
        };
        assert_eq!(finish.outcome, Outcome::Completed);
        assert_eq!(
            finish
                .record
                .returned
                .iter()
                .map(to_wire)
                .collect::<Vec<_>>(),
            values
        );
    }
}

#[test]
fn reject_invalid_entry_arguments_before_execution() {
    use mncs_model::ExecutionValue as W;
    let source = r#"mncs 0.19;
module mncs.vmcorpus.views.v1;
fn length(data: [byte; up_to 4096]) -> (result: u64) { return data.len; }
fn fixed(data: [byte; 2]) -> (result: byte) { return data[0]; }
fn number(n: u64) -> (result: u64) { return n; }
"#;
    let (program, admitted) =
        mncs_vm::harness::compile_direct(source, "entry_bounds.mncs").unwrap();
    let caps = CapabilityEnv::empty();
    let mut session = Session::open(&admitted);
    let element = |x| W::Sequence {
        values: vec![x].into(),
    };
    for (name, arg) in [
        ("length", byte_seq(&[0; 4097])),
        ("fixed", byte_seq(&[1])),
        ("fixed", byte_seq(&[1, 2, 3])),
        ("length", element(W::Boolean { value: false })),
        ("length", element(W::Byte { value: -1 })),
        ("length", element(W::Byte { value: 256 })),
        (
            "number",
            W::Integer {
                value: 1,
                ty: mncs_model::IntegerType {
                    bits: 32,
                    signed: false,
                },
            },
        ),
        (
            "number",
            W::Integer {
                value: 1,
                ty: mncs_model::IntegerType {
                    bits: 64,
                    signed: true,
                },
            },
        ),
        (
            "number",
            W::Integer {
                value: -1,
                ty: mncs_model::IntegerType {
                    bits: 64,
                    signed: false,
                },
            },
        ),
    ] {
        let spec = || CallSpec {
            target: CallTarget::ByName {
                module: MODULE.into(),
                name: name.into(),
            },
            arguments: vec![arg.clone()],
            type_arguments: vec![],
            envelope: envelope(),
        };
        let (outcome, record) = session.call(&caps, spec());
        assert!(
            matches!(outcome, Outcome::InvalidRequest { .. }),
            "{name}: {outcome:?}"
        );
        assert_eq!(record.usage.steps, 0);
        assert_eq!(record.usage.max_call_depth, 0);
        assert!(record.returned.is_empty() && record.effects.is_empty());
        assert!(!record.callable_function.is_empty());
        let DebugStart::Finished(finish) = session.start_debug(
            &caps,
            spec(),
            DebugConfig {
                policy: Default::default(),
                stops: vec![],
                stop_on_abnormal_terminal: true,
            },
        ) else {
            panic!("invalid input must never reach a debug stop")
        };
        assert_eq!(finish.outcome, outcome);
        assert_eq!(finish.record.callable_function, record.callable_function);
        assert_eq!(finish.record.usage, record.usage);
        assert!(finish.record.returned.is_empty() && finish.record.effects.is_empty());
        compare(&program, &admitted, name, vec![arg]);
    }
    for size in [0, 4096] {
        let (outcome, returned) = session.call(
            &caps,
            CallSpec {
                target: CallTarget::ByName {
                    module: MODULE.into(),
                    name: "length".into(),
                },
                arguments: vec![byte_seq(&vec![255; size])],
                type_arguments: vec![],
                envelope: envelope(),
            },
        );
        assert_eq!(outcome, Outcome::Completed);
        assert_eq!(to_wire(&returned.returned[0]), u64_arg(size as u64));
    }
}
