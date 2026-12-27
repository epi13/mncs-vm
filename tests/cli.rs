//! `mncs-vm` binary: one-shot `run` and the JSONL `debug` driver.
//!
//! The driver tests speak the typed protocol over real process and
//! socket boundaries: scripted sessions prove stops, inspection,
//! resume, and cross-connection continuity without any log scraping.

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

fn bin() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_BIN_EXE_mncs-vm"))
}

fn corpus(name: &str) -> String {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("corpus")
        .join(name)
        .to_string_lossy()
        .into_owned()
}

fn int_arg(value: i64) -> serde_json::Value {
    serde_json::json!({"integer": {"value": value, "type": {"bits": 64, "signed": true}}})
}

fn function_identity(corpus_name: &str, name_hint: &str) -> String {
    let admitted = mncs_vm::harness::tests_only::compile_corpus(corpus_name);
    let module = admitted.ssa_module().expect("admitted SSA");
    for function in &module.functions {
        if function.semantic_identity.0.contains(name_hint)
            || function.identity.0.contains(name_hint)
        {
            return function.identity.0.clone();
        }
    }
    panic!("no function matching {name_hint}");
}

fn first_instruction(corpus_name: &str, name_hint: &str) -> String {
    let admitted = mncs_vm::harness::tests_only::compile_corpus(corpus_name);
    let module = admitted.ssa_module().expect("admitted SSA");
    for function in &module.functions {
        if function.semantic_identity.0.contains(name_hint)
            || function.identity.0.contains(name_hint)
        {
            return function.blocks[0].instructions[0].identity.0.clone();
        }
    }
    panic!("no function matching {name_hint}");
}

#[test]
fn run_executes_oneshot() {
    let args_path =
        std::env::temp_dir().join(format!("mncs-vm-cli-args-{}.json", std::process::id()));
    std::fs::write(
        &args_path,
        serde_json::to_string(&vec![int_arg(3), int_arg(4)]).unwrap(),
    )
    .unwrap();
    let output = Command::new(bin())
        .args([
            "run",
            "--compile",
            &corpus("arith.mncs"),
            "--callable",
            "mncs.vmcorpus.arith.v1::add2",
            "--args",
            args_path.to_str().unwrap(),
        ])
        .output()
        .expect("spawn mncs-vm run");
    let _ = std::fs::remove_file(&args_path);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let document: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["outcome"]["kind"], "completed");
    assert_eq!(document["record"]["returned"][0]["Integer"]["value"], 7);
    assert!(document["record"].get("observation").is_none());
}

#[test]
fn run_with_type_args_executes_generic() {
    // Seeded bytes via the in-process harness: the CLI only ever sees
    // frozen artifact JSON plus JSON argument files.
    let source = std::fs::read_to_string(corpus("generic.mncs")).unwrap();
    let seeds = vec![mncs_model::HostGenericSeedRequest {
        module: "mncs.vmcorpus.generic.v1".to_owned(),
        function: "first".to_owned(),
        type_arguments: vec![mncs_model::ExecutionTypeArgument::Nat { value: 4 }],
    }];
    let (_, admitted) = mncs_vm::harness::compile_direct_seeded(&source, "generic.mncs", &seeds)
        .expect("seeded compile");
    assert_eq!(admitted.artifact.generic_entrypoints.len(), 1);
    let stamp = std::process::id();
    let artifact_path = std::env::temp_dir().join(format!("mncs-vm-cli-generic-{stamp}.json"));
    let args_path = std::env::temp_dir().join(format!("mncs-vm-cli-generic-args-{stamp}.json"));
    let targs_path = std::env::temp_dir().join(format!("mncs-vm-cli-generic-targs-{stamp}.json"));
    std::fs::write(
        &artifact_path,
        serde_json::to_vec(&admitted.artifact).unwrap(),
    )
    .unwrap();
    std::fs::write(
        &args_path,
        serde_json::to_string(&vec![serde_json::json!({"sequence": {"values": [
            int_arg(11),
            int_arg(22),
        ]}})])
        .unwrap(),
    )
    .unwrap();
    std::fs::write(&targs_path, r#"[{"kind": "nat", "value": 4}]"#).unwrap();
    let output = Command::new(bin())
        .args([
            "run",
            "--artifact",
            artifact_path.to_str().unwrap(),
            "--callable",
            "mncs.vmcorpus.generic.v1::first",
            "--args",
            args_path.to_str().unwrap(),
            "--type-args",
            targs_path.to_str().unwrap(),
        ])
        .output()
        .expect("spawn mncs-vm run");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let document: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["outcome"]["kind"], "completed");
    assert_eq!(document["record"]["returned"][0]["Integer"]["value"], 11);
    assert!(document["record"]["callable_name"]
        .as_str()
        .unwrap()
        .starts_with("mncs.vmcorpus.generic.v1::first<"));
    // Uncompiled instantiation is a structured refusal, not a crash.
    std::fs::write(&targs_path, r#"[{"kind": "nat", "value": 5}]"#).unwrap();
    let output = Command::new(bin())
        .args([
            "run",
            "--artifact",
            artifact_path.to_str().unwrap(),
            "--callable",
            "mncs.vmcorpus.generic.v1::first",
            "--args",
            args_path.to_str().unwrap(),
            "--type-args",
            targs_path.to_str().unwrap(),
        ])
        .output()
        .expect("spawn mncs-vm run");
    let _ = std::fs::remove_file(&artifact_path);
    let _ = std::fs::remove_file(&args_path);
    let _ = std::fs::remove_file(&targs_path);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let document: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["outcome"]["kind"], "invalid_request");
    assert!(document["outcome"]["reason"]
        .as_str()
        .unwrap()
        .contains("no compiled specialization"));
}

#[test]
fn batch_executes_many_calls_with_summary() {
    let stamp = std::process::id();
    let artifact_path = std::env::temp_dir().join(format!("mncs-vm-cli-batch-{stamp}.json"));
    let compile = Command::new(bin())
        .args([
            "compile",
            &corpus("arith.mncs"),
            "--output",
            artifact_path.to_str().unwrap(),
        ])
        .output()
        .expect("spawn mncs-vm compile");
    assert!(
        compile.status.success(),
        "{}",
        String::from_utf8_lossy(&compile.stderr)
    );
    let calls_path = std::env::temp_dir().join(format!("mncs-vm-cli-batch-calls-{stamp}.json"));
    let output_path = std::env::temp_dir().join(format!("mncs-vm-cli-batch-out-{stamp}.json"));
    let mut calls = vec![
        serde_json::json!({"id": "add", "request": {"schema_version":"0.1", "target":{"module":"mncs.vmcorpus.arith.v1","function":"add2"}, "step_budget":12345, "arguments":[int_arg(3),int_arg(4)]}}),
        serde_json::json!({"id": "mul", "request": {"schema_version":"0.1", "target":{"module":"mncs.vmcorpus.arith.v1","function":"muladd"}, "step_budget":12345, "arguments":[int_arg(2),int_arg(3),int_arg(4)]}}),
    ];
    for index in 2..64 {
        calls.push(serde_json::json!({
            "id": format!("add-{index}"),
            "request": {"schema_version":"0.1", "target":{"module":"mncs.vmcorpus.arith.v1","function":"add2"}, "step_budget":12345, "arguments":[int_arg(index),int_arg(1)]}
        }));
    }
    calls.push(serde_json::json!({"id": "bogus", "request": {"schema_version":"0.1", "target":{"module":"mncs.vmcorpus.arith.v1","function":"missing"}, "step_budget":12345, "arguments":[]}}));
    std::fs::write(&calls_path, serde_json::to_string(&calls).unwrap()).unwrap();
    let output = Command::new(bin())
        .args([
            "batch",
            "--artifact",
            artifact_path.to_str().unwrap(),
            "--calls",
            calls_path.to_str().unwrap(),
            "--output",
            output_path.to_str().unwrap(),
        ])
        .output()
        .expect("spawn mncs-vm batch");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let document: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&output_path).unwrap()).unwrap();
    let _ = std::fs::remove_file(&artifact_path);
    let _ = std::fs::remove_file(&calls_path);
    let _ = std::fs::remove_file(&output_path);
    assert_eq!(document["summary"]["calls"], 65);
    assert_eq!(document["summary"]["outcomes"]["completed"], 64);
    assert_eq!(document["summary"]["outcomes"]["invalid_request"], 1);
    assert!(document["summary"]["steps_total"].as_u64().unwrap() > 0);
    let results = document["results"].as_array().unwrap();
    assert_eq!(results[0]["id"], "add");
    assert!(results[0]["record"]["resource_limits"]
        .as_array()
        .unwrap()
        .iter()
        .any(|limit| limit["dimension"] == "steps" && limit["limit"] == 12345));
    assert_eq!(results[0]["record"]["returned"][0]["Integer"]["value"], 7);
    assert_eq!(results[1]["record"]["returned"][0]["Integer"]["value"], 10);
    assert_eq!(results[64]["outcome"]["kind"], "invalid_request");
}

#[test]
fn run_with_observe_retains_stream() {
    let policy_path =
        std::env::temp_dir().join(format!("mncs-vm-cli-policy-{}.json", std::process::id()));
    std::fs::write(
        &policy_path,
        serde_json::to_string(&serde_json::json!({
            "schema_version": "mncs.execution-observation-policy/1",
            "capture": "bounded",
            "max_events": 64,
            "max_values": 32,
            "max_value_bytes": 4096,
            "include_frames": true,
            "include_effects": true,
            "selected_operations": [],
        }))
        .unwrap(),
    )
    .unwrap();
    let args_path =
        std::env::temp_dir().join(format!("mncs-vm-cli-args2-{}.json", std::process::id()));
    std::fs::write(
        &args_path,
        serde_json::to_string(&vec![int_arg(10)]).unwrap(),
    )
    .unwrap();
    let output = Command::new(bin())
        .args([
            "run",
            "--compile",
            &corpus("arith.mncs"),
            "--callable",
            "mncs.vmcorpus.arith.v1::add3",
            "--args",
            args_path.to_str().unwrap(),
            "--observe",
            policy_path.to_str().unwrap(),
        ])
        .output()
        .expect("spawn mncs-vm run");
    let _ = std::fs::remove_file(&args_path);
    let _ = std::fs::remove_file(&policy_path);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let document: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["outcome"]["kind"], "completed");
    assert_eq!(document["record"]["returned"][0]["Integer"]["value"], 13);
    let observation = &document["record"]["observation"];
    assert_eq!(
        observation["schema_version"],
        "mncs.execution-observation/1"
    );
    assert!(!observation["events"].as_array().unwrap().is_empty());
}

/// Drive a full stdio session: capabilities, start with an operation
/// stop, inspect, step, resume to finish.
#[test]
fn stdio_debug_session_stops_inspects_resumes() {
    let instruction = first_instruction("arith.mncs", "add2");
    let mut child = Command::new(bin())
        .args(["debug", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn mncs-vm debug");
    let mut stdin = child.stdin.take().expect("driver stdin");
    let stdout = child.stdout.take().expect("driver stdout");
    let mut lines = BufReader::new(stdout).lines();

    let roundtrip = |stdin: &mut std::process::ChildStdin,
                     lines: &mut std::io::Lines<BufReader<std::process::ChildStdout>>,
                     id: u64,
                     op: &str,
                     params: serde_json::Value|
     -> serde_json::Value {
        let request = serde_json::json!({"id": id, "op": op, "params": params});
        writeln!(stdin, "{}", request).expect("write request");
        stdin.flush().ok();
        let line = lines.next().expect("response line").expect("read response");
        serde_json::from_str(&line).expect("response JSON")
    };

    let response = roundtrip(
        &mut stdin,
        &mut lines,
        1,
        "capabilities",
        serde_json::json!({}),
    );
    assert_eq!(response["ok"], true);
    assert_eq!(response["result"]["contract"], "mncs.vm.debug/1");

    let response = roundtrip(
        &mut stdin,
        &mut lines,
        2,
        "start",
        serde_json::json!({
            "compile": corpus("arith.mncs"),
            "target": {"module": "mncs.vmcorpus.arith.v1", "name": "add2"},
            "arguments": [int_arg(3), int_arg(4)],
            "debug": {
                "policy": {
                    "schema_version": "mncs.execution-observation-policy/1",
                    "capture": "none",
                    "max_events": 64,
                    "max_values": 32,
                    "max_value_bytes": 4096,
                    "include_frames": true,
                    "include_effects": true,
                    "selected_operations": [],
                },
                "stops": [{"id": "s", "target": {"kind": "operation", "instruction": instruction}}],
                "stop_on_abnormal_terminal": true,
            },
        }),
    );
    assert_eq!(response["ok"], true, "{response}");
    assert_eq!(response["result"]["event"], "stopped");
    let token = response["result"]["stop"]["continuation_token"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(response["result"]["stop"]["safe_point"]["depth"], 0);

    let response = roundtrip(
        &mut stdin,
        &mut lines,
        3,
        "inspect",
        serde_json::json!({"token": token, "view": "stack", "max_frames": 4, "max_values": 8, "max_value_bytes": 1024}),
    );
    assert_eq!(response["ok"], true, "{response}");
    assert_eq!(
        response["result"]["stack"]["frames"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(
        response["result"]["stack"]["frames"][0]["values"]
            .as_array()
            .unwrap()
            .len()
            >= 2
    );

    // A stale token is refused without disturbing the live stop.
    let response = roundtrip(
        &mut stdin,
        &mut lines,
        4,
        "resume",
        serde_json::json!({"token": "dbg:deadbeefdead:9:zzz"}),
    );
    assert_eq!(response["ok"], false);
    assert_eq!(response["error"]["code"], "bad_token");

    let response = roundtrip(
        &mut stdin,
        &mut lines,
        5,
        "resume",
        serde_json::json!({"token": token}),
    );
    assert_eq!(response["ok"], true, "{response}");
    assert_eq!(response["result"]["event"], "finished");
    assert_eq!(response["result"]["outcome"]["kind"], "completed");
    assert_eq!(
        response["result"]["record"]["returned"][0]["Integer"]["value"],
        7
    );

    let _ = roundtrip(&mut stdin, &mut lines, 6, "close", serde_json::json!({}));
    let status = child.wait().expect("driver exit");
    assert!(status.success());
}

/// The socket daemon holds one execution across connections: stop on
/// one connection, then reconnect and continue the same execution.
#[cfg(unix)]
#[test]
fn socket_daemon_reconnects_to_live_execution() {
    use std::os::unix::net::UnixStream;

    let socket = std::env::temp_dir().join(format!("mncs-vm-debug-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&socket);
    let mut child = Command::new(bin())
        .args(["debug", "--serve", socket.to_str().unwrap()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn mncs-vm daemon");
    // Wait for the socket to accept.
    let mut stream = None;
    for _ in 0..100 {
        match UnixStream::connect(&socket) {
            Ok(connected) => {
                stream = Some(connected);
                break;
            }
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
        }
    }
    let stream = stream.expect("daemon socket accepts");
    let communicate =
        |stream: &UnixStream, requests: Vec<serde_json::Value>| -> Vec<serde_json::Value> {
            let mut writer = stream.try_clone().expect("clone socket");
            let reader = BufReader::new(stream.try_clone().expect("clone socket"));
            let mut responses = Vec::new();
            let mut lines = reader.lines();
            for request in requests {
                writeln!(writer, "{request}").expect("write request");
                writer.flush().ok();
                let line = lines.next().expect("response line").expect("read response");
                responses.push(serde_json::from_str(&line).expect("response JSON"));
            }
            responses
        };

    // First connection: start with a function-entry stop, then drop it.
    let add1 = function_identity("arith.mncs", "add1");
    let responses = communicate(
        &stream,
        vec![serde_json::json!({
            "id": 1,
            "op": "start",
            "params": {
                "compile": corpus("arith.mncs"),
                "target": {"module": "mncs.vmcorpus.arith.v1", "name": "add3"},
                "arguments": [int_arg(10)],
                "debug": {
                    "policy": {
                        "schema_version": "mncs.execution-observation-policy/1",
                        "capture": "none",
                        "max_events": 16,
                        "max_values": 8,
                        "max_value_bytes": 1024,
                        "include_frames": true,
                        "include_effects": true,
                        "selected_operations": [],
                    },
                    "stops": [{"id": "enter", "target": {"kind": "function", "function": add1}}],
                    "stop_on_abnormal_terminal": true,
                },
            },
        })],
    );
    assert_eq!(responses[0]["ok"], true, "{}", responses[0]);
    assert_eq!(responses[0]["result"]["event"], "stopped");
    let token = responses[0]["result"]["stop"]["continuation_token"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(responses[0]["result"]["stop"]["safe_point"]["depth"], 1);
    drop(stream);

    // Second connection, same execution: inspect, then step out and finish.
    let stream = UnixStream::connect(&socket).expect("reconnect");
    let responses = communicate(
        &stream,
        vec![
            serde_json::json!({"id": 2, "op": "inspect", "params": {"token": token, "view": "stack", "max_frames": 4, "max_values": 8, "max_value_bytes": 1024}}),
        ],
    );
    assert_eq!(responses[0]["ok"], true, "{}", responses[0]);
    assert_eq!(
        responses[0]["result"]["stack"]["frames"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let responses = communicate(
        &stream,
        vec![serde_json::json!({"id": 3, "op": "step_out", "params": {"token": token}})],
    );
    assert_eq!(responses[0]["ok"], true, "{}", responses[0]);
    assert_eq!(responses[0]["result"]["event"], "stopped");
    let token = responses[0]["result"]["stop"]["continuation_token"]
        .as_str()
        .unwrap()
        .to_owned();

    let responses = communicate(
        &stream,
        vec![serde_json::json!({"id": 4, "op": "resume", "params": {"token": token}})],
    );
    assert_eq!(responses[0]["ok"], true, "{}", responses[0]);
    // The entry stop re-fires on the next add1 call or the run
    // finishes; either is the same live execution continuing.
    if responses[0]["result"]["event"] == "stopped" {
        let token = responses[0]["result"]["stop"]["continuation_token"]
            .as_str()
            .unwrap()
            .to_owned();
        let responses = communicate(
            &stream,
            vec![
                serde_json::json!({"id": 5, "op": "clear_stop", "params": {"token": token, "id": "enter"}}),
            ],
        );
        assert_eq!(responses[0]["result"]["cleared"], true);
        let responses = communicate(
            &stream,
            vec![serde_json::json!({"id": 6, "op": "resume", "params": {"token": token}})],
        );
        assert_eq!(responses[0]["result"]["event"], "finished");
        assert_eq!(
            responses[0]["result"]["record"]["returned"][0]["Integer"]["value"],
            13
        );
    } else {
        assert_eq!(
            responses[0]["result"]["record"]["returned"][0]["Integer"]["value"],
            13
        );
    }

    let _ = communicate(
        &stream,
        vec![serde_json::json!({"id": 7, "op": "shutdown", "params": {}})],
    );
    drop(stream);
    let status = child.wait().expect("daemon exit");
    assert!(status.success());
    assert!(!socket.exists(), "daemon removes its socket");
}

#[test]
fn compile_then_run_matches_direct_compile() {
    let artifact_path =
        std::env::temp_dir().join(format!("mncs-vm-cli-artifact-{}.json", std::process::id()));
    let output = Command::new(bin())
        .args([
            "compile",
            &corpus("arith.mncs"),
            "--output",
            artifact_path.to_str().unwrap(),
        ])
        .output()
        .expect("spawn mncs-vm compile");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let compiled: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(compiled["artifact_id"]
        .as_str()
        .is_some_and(|id| id.starts_with("sha256:")));
    let args_path =
        std::env::temp_dir().join(format!("mncs-vm-cli-args3-{}.json", std::process::id()));
    std::fs::write(
        &args_path,
        serde_json::to_string(&vec![int_arg(3), int_arg(4)]).unwrap(),
    )
    .unwrap();
    let via_artifact = Command::new(bin())
        .args([
            "run",
            "--artifact",
            artifact_path.to_str().unwrap(),
            "--callable",
            "mncs.vmcorpus.arith.v1::add2",
            "--args",
            args_path.to_str().unwrap(),
        ])
        .output()
        .expect("spawn mncs-vm run --artifact");
    let via_compile = Command::new(bin())
        .args([
            "run",
            "--compile",
            &corpus("arith.mncs"),
            "--callable",
            "mncs.vmcorpus.arith.v1::add2",
            "--args",
            args_path.to_str().unwrap(),
        ])
        .output()
        .expect("spawn mncs-vm run --compile");
    let _ = std::fs::remove_file(&args_path);
    let _ = std::fs::remove_file(&artifact_path);
    assert!(
        via_artifact.status.success(),
        "{}",
        String::from_utf8_lossy(&via_artifact.stderr)
    );
    assert!(
        via_compile.status.success(),
        "{}",
        String::from_utf8_lossy(&via_compile.stderr)
    );
    let from_artifact: serde_json::Value = serde_json::from_slice(&via_artifact.stdout).unwrap();
    let from_compile: serde_json::Value = serde_json::from_slice(&via_compile.stdout).unwrap();
    assert_eq!(
        from_artifact, from_compile,
        "artifact reuse is byte-identical"
    );
}

#[test]
fn retained_session_refuses_bad_frames_and_resets_each_call_budget() {
    let admitted = mncs_vm::harness::tests_only::compile_corpus("arith.mncs");
    let path = std::env::temp_dir().join(format!("mncs-vm-session-{}.json", std::process::id()));
    std::fs::write(&path, serde_json::to_vec(&admitted.artifact).unwrap()).unwrap();
    let mut child = Command::new(bin())
        .args(["serve", "--artifact", path.to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut read = || {
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        serde_json::from_str::<serde_json::Value>(&line).unwrap()
    };
    assert_eq!(read()["status"], "ready");
    let request = serde_json::json!({"schema_version":"0.1", "target":{"module":"mncs.vmcorpus.arith.v1","function":"add3"}, "arguments":[int_arg(10)],"step_budget":100});
    let mut send = |id: u64, body: serde_json::Value| {
        writeln!(input, "{}", body).unwrap();
        input.flush().unwrap();
        let response = read();
        assert_eq!(response["id"], id);
        response
    };
    let bad = send(
        0,
        serde_json::json!({"schema_version":"wrong","id":0,"request":request}),
    );
    assert_eq!(bad["ok"], false);
    let forged = send(
        1,
        serde_json::json!({"schema_version":"mncs.vm.session/1","id":1,"request":request,"callable_reference":{"artifact_identity":"forged","callable_identity":"forged","declaration_identity":"forged","test_case_identity":"forged","signature_identity":"forged"}}),
    );
    assert_eq!(forged["ok"], false);
    let frame =
        |id, req| serde_json::json!({"schema_version":"mncs.vm.session/1","id":id,"request":req});
    let mut low = request.clone();
    low["step_budget"] = serde_json::json!(1);
    let exhausted = send(2, frame(2, low.clone()));
    assert_eq!(exhausted["result"]["outcome"]["kind"], "budget_exhausted");
    let exhausted_again = send(3, frame(3, low));
    assert_eq!(
        exhausted["result"]["record"]["usage"],
        exhausted_again["result"]["record"]["usage"]
    );
    let first = send(4, frame(4, request.clone()));
    let second = send(5, frame(5, request));
    assert_eq!(first["result"]["outcome"]["kind"], "completed");
    assert_eq!(
        first["result"]["execution"]["returned"][0]["integer"]["value"],
        13
    );
    assert_eq!(
        first["result"]["record"]["usage"],
        second["result"]["record"]["usage"]
    );
    assert_eq!(
        first["result"]["record"]["resource_limits"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["dimension"] == "steps")
            .unwrap()["limit"],
        100
    );
    drop(send);
    drop(input);
    assert!(child.wait().unwrap().success());
    std::fs::remove_file(path).unwrap();
}

#[test]
fn batch_workers_match_single_worker_and_reference_engine_byte_for_byte() {
    let stamp = std::process::id();
    let artifact_path = std::env::temp_dir().join(format!("mncs-vm-cli-w-{stamp}.json"));
    let compile = Command::new(bin())
        .args([
            "compile",
            &corpus("arith.mncs"),
            "--output",
            artifact_path.to_str().unwrap(),
        ])
        .output()
        .expect("spawn mncs-vm compile");
    assert!(compile.status.success());

    let calls_path = std::env::temp_dir().join(format!("mncs-vm-cli-w-calls-{stamp}.json"));
    let out_w1 = std::env::temp_dir().join(format!("mncs-vm-cli-w1-{stamp}.json"));
    let out_w4 = std::env::temp_dir().join(format!("mncs-vm-cli-w4-{stamp}.json"));
    let out_ref = std::env::temp_dir().join(format!("mncs-vm-cli-wref-{stamp}.json"));

    let mut calls = Vec::new();
    for index in 0..32 {
        calls.push(serde_json::json!({
            "id": format!("add-{index}"),
            "request": {"schema_version":"0.1", "target":{"module":"mncs.vmcorpus.arith.v1","function":"add2"}, "step_budget":12345, "arguments":[int_arg(index),int_arg(index * 3)]}
        }));
    }
    calls.push(serde_json::json!({
        "id": "bogus",
        "request": {"schema_version":"0.1", "target":{"module":"mncs.vmcorpus.arith.v1","function":"missing"}, "step_budget":12345, "arguments":[]}
    }));
    std::fs::write(&calls_path, serde_json::to_string(&calls).unwrap()).unwrap();

    for (out_path, workers, ref_mode) in [
        (&out_w1, "1", false),
        (&out_w4, "4", false),
        (&out_ref, "1", true),
    ] {
        let mut cmd = Command::new(bin());
        cmd.args([
            "batch",
            "--artifact",
            artifact_path.to_str().unwrap(),
            "--calls",
            calls_path.to_str().unwrap(),
            "--output",
            out_path.to_str().unwrap(),
            "--workers",
            workers,
        ]);
        if ref_mode {
            cmd.env("MNCS_VM_REFERENCE_ENGINE", "1");
        }
        let status = cmd.output().expect("spawn mncs-vm batch");
        assert!(
            status.status.success(),
            "{}",
            String::from_utf8_lossy(&status.stdout)
        );
    }

    let bytes_w1 = std::fs::read(&out_w1).unwrap();
    let bytes_w4 = std::fs::read(&out_w4).unwrap();
    let bytes_ref = std::fs::read(&out_ref).unwrap();
    assert_eq!(
        bytes_w1, bytes_w4,
        "workers=4 output diverged from workers=1"
    );
    assert_eq!(
        bytes_w1, bytes_ref,
        "fast_engine output diverged from reference engine"
    );

    let _ = std::fs::remove_file(artifact_path);
    let _ = std::fs::remove_file(calls_path);
    let _ = std::fs::remove_file(out_w1);
    let _ = std::fs::remove_file(out_w4);
    let _ = std::fs::remove_file(out_ref);
}

#[test]
fn ed25519_verify_provider_works_across_run_batch_and_retained_serve() {
    use ed25519_dalek::{Signer, SigningKey};

    let stamp = std::process::id();
    let dir = std::env::temp_dir().join(format!("mncs-vm-ed25519-cli-{stamp}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let source = r#"
mncs 0.18;

module mncs.vmtest.ed25519_cli.v1;

fn verify_sig(key: [byte; up_to 64], msg: [byte; up_to 128], sig: [byte; up_to 128]) -> (valid: bool)
    capability crypto_verify
    effect ed25519_verify authorized_by crypto_verify
{
    return ed25519_verify(key, msg, sig);
}
"#;
    let src_path = dir.join("ed25519.mncs");
    let artifact_path = dir.join("ed25519.artifact.json");
    std::fs::write(&src_path, source).unwrap();

    let compile = Command::new(bin())
        .args([
            "compile",
            src_path.to_str().unwrap(),
            "--output",
            artifact_path.to_str().unwrap(),
        ])
        .output()
        .expect("spawn mncs-vm compile");
    assert!(
        compile.status.success(),
        "{}",
        String::from_utf8_lossy(&compile.stderr)
    );
    let compiled: serde_json::Value = serde_json::from_slice(&compile.stdout).unwrap();
    let artifact_id = compiled["artifact_id"].as_str().unwrap().to_owned();
    let admitted = mncs_vm::admit::admit_owned(std::fs::read(&artifact_path).unwrap()).unwrap();
    let capability_id = admitted
        .artifact
        .requirements
        .capabilities
        .iter()
        .find(|cap| cap.contains("crypto_verify"))
        .expect("crypto_verify capability requirement")
        .clone();

    let provider_path = dir.join("ed25519_provider.json");
    std::fs::write(
        &provider_path,
        serde_json::to_string_pretty(&serde_json::json!({
            "schema_version": "mncs.vm.ed25519-verify-provider/1",
            "identity": "cli-ed25519-verifier",
            "artifact_identity": artifact_id,
            "capability_identity": capability_id,
        }))
        .unwrap(),
    )
    .unwrap();
    let provider_arg = format!("crypto_verify={}", provider_path.display());

    let bad_type_provider_path = dir.join("bad_type_provider.json");
    std::fs::write(
        &bad_type_provider_path,
        serde_json::to_string_pretty(&serde_json::json!({
            "identity": "forged-int-provider",
            "outputs": [int_arg(1)],
        }))
        .unwrap(),
    )
    .unwrap();
    let bad_type_provider_arg = format!("crypto_verify={}", bad_type_provider_path.display());

    let bytes_arg = |bytes: &[u8]| {
        serde_json::json!({
            "sequence": {
                "values": bytes
                    .iter()
                    .map(|b| serde_json::json!({"byte": {"value": *b as i64}}))
                    .collect::<Vec<_>>()
            }
        })
    };

    let signing1 = SigningKey::from_bytes(&[0x33; 32]);
    let verifying1 = signing1.verifying_key();
    let signing2 = SigningKey::from_bytes(&[0x44; 32]);
    let verifying2 = signing2.verifying_key();
    let msg1 = b"first-retained-message";
    let msg2 = b"second-retained-message";
    let sig1 = signing1.sign(msg1);
    let sig2 = signing2.sign(msg2);
    let mut tampered_sig1 = sig1.to_bytes();
    tampered_sig1[63] ^= 0x80;
    let bad_curve_key = (0u8..=255)
        .map(|b| {
            let mut k = [0xffu8; 32];
            k[0] = b;
            k
        })
        .find(|k| ed25519_dalek::VerifyingKey::from_bytes(k).is_err())
        .unwrap();

    // 1. `mncs-vm run` with valid signature -> completed, true
    let args_valid_path = dir.join("args_valid.json");
    std::fs::write(
        &args_valid_path,
        serde_json::to_string(&vec![
            bytes_arg(verifying1.as_bytes()),
            bytes_arg(msg1),
            bytes_arg(&sig1.to_bytes()),
        ])
        .unwrap(),
    )
    .unwrap();
    let run_ok = Command::new(bin())
        .args([
            "run",
            "--artifact",
            artifact_path.to_str().unwrap(),
            "--callable",
            "mncs.vmtest.ed25519_cli.v1::verify_sig",
            "--args",
            args_valid_path.to_str().unwrap(),
            "--provider",
            &provider_arg,
        ])
        .output()
        .expect("spawn mncs-vm run");
    assert!(
        run_ok.status.success(),
        "{}",
        String::from_utf8_lossy(&run_ok.stderr)
    );
    let run_doc: serde_json::Value = serde_json::from_slice(&run_ok.stdout).unwrap();
    assert_eq!(run_doc["outcome"]["kind"], "completed");
    assert_eq!(run_doc["record"]["returned"][0]["Boolean"], true);

    // 2. `mncs-vm run` without provider -> capability_denied
    let run_denied = Command::new(bin())
        .args([
            "run",
            "--artifact",
            artifact_path.to_str().unwrap(),
            "--callable",
            "mncs.vmtest.ed25519_cli.v1::verify_sig",
            "--args",
            args_valid_path.to_str().unwrap(),
        ])
        .output()
        .expect("spawn mncs-vm run denied");
    assert!(run_denied.status.success());
    let denied_doc: serde_json::Value = serde_json::from_slice(&run_denied.stdout).unwrap();
    assert_eq!(denied_doc["outcome"]["kind"], "capability_denied");

    // 3. `mncs-vm run` with mistyped ConstProvider -> provider_failure (both engines)
    for ref_engine in [false, true] {
        let mut cmd = Command::new(bin());
        cmd.args([
            "run",
            "--artifact",
            artifact_path.to_str().unwrap(),
            "--callable",
            "mncs.vmtest.ed25519_cli.v1::verify_sig",
            "--args",
            args_valid_path.to_str().unwrap(),
            "--provider",
            &bad_type_provider_arg,
        ]);
        if ref_engine {
            cmd.env("MNCS_VM_REFERENCE_ENGINE", "1");
        }
        let run_bad = cmd.output().expect("spawn mncs-vm run bad type");
        assert!(run_bad.status.success());
        let bad_doc: serde_json::Value = serde_json::from_slice(&run_bad.stdout).unwrap();
        assert_eq!(bad_doc["outcome"]["kind"], "provider_failure");
    }

    // 4. `mncs-vm batch` covering valid, wrong key, modified msg, tampered sig, short key, bad curve, short sig
    let batch_calls_path = dir.join("batch_calls.json");
    let batch_out_path = dir.join("batch_out.json");
    let make_req = |k: &[u8], m: &[u8], s: &[u8]| {
        serde_json::json!({
            "schema_version": "0.1",
            "target": {"module": "mncs.vmtest.ed25519_cli.v1", "function": "verify_sig"},
            "step_budget": 10000,
            "arguments": [bytes_arg(k), bytes_arg(m), bytes_arg(s)],
        })
    };
    let batch_calls = vec![
        serde_json::json!({"id": "valid", "request": make_req(verifying1.as_bytes(), msg1, &sig1.to_bytes())}),
        serde_json::json!({"id": "wrong-key", "request": make_req(verifying2.as_bytes(), msg1, &sig1.to_bytes())}),
        serde_json::json!({"id": "bad-msg", "request": make_req(verifying1.as_bytes(), b"mutated", &sig1.to_bytes())}),
        serde_json::json!({"id": "tampered-sig", "request": make_req(verifying1.as_bytes(), msg1, &tampered_sig1)}),
        serde_json::json!({"id": "short-key", "request": make_req(&[1u8; 31], msg1, &sig1.to_bytes())}),
        serde_json::json!({"id": "bad-curve", "request": make_req(&bad_curve_key, msg1, &sig1.to_bytes())}),
        serde_json::json!({"id": "short-sig", "request": make_req(verifying1.as_bytes(), msg1, &[2u8; 63])}),
    ];
    std::fs::write(
        &batch_calls_path,
        serde_json::to_string(&batch_calls).unwrap(),
    )
    .unwrap();
    let batch_run = Command::new(bin())
        .args([
            "batch",
            "--artifact",
            artifact_path.to_str().unwrap(),
            "--calls",
            batch_calls_path.to_str().unwrap(),
            "--output",
            batch_out_path.to_str().unwrap(),
            "--provider",
            &provider_arg,
        ])
        .output()
        .expect("spawn mncs-vm batch");
    assert!(
        batch_run.status.success(),
        "{}",
        String::from_utf8_lossy(&batch_run.stderr)
    );
    let batch_doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&batch_out_path).unwrap()).unwrap();
    let results = batch_doc["results"].as_array().unwrap();
    assert_eq!(results.len(), 7);
    assert_eq!(results[0]["outcome"]["kind"], "completed");
    assert_eq!(results[0]["record"]["returned"][0]["Boolean"], true);
    assert_eq!(results[1]["outcome"]["kind"], "completed");
    assert_eq!(results[1]["record"]["returned"][0]["Boolean"], false);
    assert_eq!(results[2]["outcome"]["kind"], "completed");
    assert_eq!(results[2]["record"]["returned"][0]["Boolean"], false);
    assert_eq!(results[3]["outcome"]["kind"], "completed");
    assert_eq!(results[3]["record"]["returned"][0]["Boolean"], false);
    assert_eq!(results[4]["outcome"]["kind"], "invalid_request");
    assert_eq!(results[5]["outcome"]["kind"], "invalid_request");
    assert_eq!(results[6]["outcome"]["kind"], "invalid_request");

    // 5. Retained `mncs-vm serve` session verifying multiple signatures sequentially in one process
    let mut child = Command::new(bin())
        .args([
            "serve",
            "--artifact",
            artifact_path.to_str().unwrap(),
            "--provider",
            &provider_arg,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut read = || {
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        serde_json::from_str::<serde_json::Value>(&line).unwrap()
    };
    assert_eq!(read()["status"], "ready");
    let mut send = |id: u64, req: serde_json::Value| {
        let frame = serde_json::json!({
            "schema_version": "mncs.vm.session/1",
            "id": id,
            "request": req,
        });
        writeln!(input, "{frame}").unwrap();
        input.flush().unwrap();
        let resp = read();
        assert_eq!(resp["id"], id);
        resp
    };
    let r1 = send(1, make_req(verifying1.as_bytes(), msg1, &sig1.to_bytes()));
    assert_eq!(r1["result"]["outcome"]["kind"], "completed");
    assert_eq!(
        r1["result"]["execution"]["returned"][0]["boolean"]["value"],
        true
    );

    let r2 = send(2, make_req(verifying2.as_bytes(), msg2, &sig2.to_bytes()));
    assert_eq!(r2["result"]["outcome"]["kind"], "completed");
    assert_eq!(
        r2["result"]["execution"]["returned"][0]["boolean"]["value"],
        true
    );

    let r3 = send(3, make_req(verifying1.as_bytes(), msg2, &sig2.to_bytes()));
    assert_eq!(r3["result"]["outcome"]["kind"], "completed");
    assert_eq!(
        r3["result"]["execution"]["returned"][0]["boolean"]["value"],
        false
    );

    let r4 = send(4, make_req(&[0u8; 16], msg1, &sig1.to_bytes()));
    assert_eq!(r4["result"]["outcome"]["kind"], "invalid_request");

    drop(send);
    drop(input);
    assert!(child.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn run_bytes_only_publishes_completed_byte_sequences() {
    let source = r#"mncs 0.19;
module mncs.vmcorpus.output.v1;
fn echo(data: [byte; up_to 4]) -> (result: [byte; up_to 4]) { return data; }
fn empty() -> (result: [u64; up_to 2]) { return []; }
fn number() -> (result: u64) { return 1; }
"#;
    let (_, admitted) = mncs_vm::harness::compile_direct(source, "output.mncs").unwrap();
    let dir = std::env::temp_dir().join(format!("mncs-vm-return-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let artifact = dir.join("frozen.json");
    std::fs::write(&artifact, serde_json::to_vec(&admitted.artifact).unwrap()).unwrap();
    let args = dir.join("args.json");
    let receipt = dir.join("receipt.json");
    let call = |name: &str| {
        let mut cmd = Command::new(bin());
        cmd.arg("run-bytes")
            .arg("--artifact")
            .arg(&artifact)
            .arg("--callable")
            .arg(format!("mncs.vmcorpus.output.v1::{name}"));
        cmd
    };
    for data in [vec![], vec![0u8, 10, 128, 255], vec![1; 5]] {
        let values: Vec<_> = data
            .iter()
            .map(|b| serde_json::json!({"byte":{"value":b}}))
            .collect();
        std::fs::write(
            &args,
            serde_json::to_vec(&serde_json::json!([{"sequence":{"values":values}}])).unwrap(),
        )
        .unwrap();
        let out = call("echo")
            .arg("--args")
            .arg(&args)
            .arg("--output")
            .arg(&receipt)
            .output()
            .unwrap();
        let doc: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&receipt).unwrap()).unwrap();
        if data.len() <= 4 {
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(out.stdout, data);
            assert_eq!(doc["outcome"]["kind"], "completed");
        } else {
            assert!(!out.status.success() && out.stdout.is_empty());
            assert_eq!(doc["outcome"]["kind"], "invalid_request");
            assert_eq!(doc["record"]["usage"]["steps"], 0);
        }
    }
    for name in ["number", "empty", "absent"] {
        let out = call(name).output().unwrap();
        assert!(!out.status.success() && out.stdout.is_empty(), "{name}");
    }
    std::fs::write(&artifact, b"{}").unwrap();
    let out = call("echo").output().unwrap();
    assert!(!out.status.success() && out.stdout.is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}
