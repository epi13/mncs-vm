//! Capability enforcement: authority is checked where it is
//! exercised. The environment unit tests pin allow/deny/failure;
//! the engine path pins fail-closed dispatch on real HostCall code.

use mncs_vm::capability::{CapabilityEnv, ConstProvider, EffectRequest, FailingProvider};
use mncs_vm::engine::CallTarget;
use mncs_vm::harness::tests_only::compile_corpus;
use mncs_vm::outcome::Outcome;
use mncs_vm::resource::{ResourceEnvelope, ResourceLimit};
use mncs_vm::session::{CallSpec, Session};
use mncs_vm::value::Value;

fn request(capability: &str) -> EffectRequest {
    EffectRequest {
        capability: capability.to_owned(),
        operation: "probe".to_owned(),
        inputs: Vec::new(),
    }
}

#[test]
fn bound_provider_answers() {
    let env = CapabilityEnv::empty().bind(
        "sensor",
        ConstProvider {
            identity: "sensor-stub".to_owned(),
            outputs: vec![Value::Integer {
                value: 42,
                bits: 64,
                signed: true,
            }],
        },
    );
    let response = env.dispatch(&request("sensor")).expect("admitted");
    assert_eq!(response.provider, "sensor-stub");
    assert_eq!(
        response.outputs,
        vec![Value::Integer {
            value: 42,
            bits: 64,
            signed: true
        }]
    );
}

#[test]
fn missing_authority_denies_closed() {
    let env = CapabilityEnv::empty();
    let outcome = env.dispatch(&request("sensor")).unwrap_err();
    assert!(
        matches!(outcome, Outcome::CapabilityDenied { ref capability, .. } if capability == "sensor"),
        "{outcome:?}"
    );
}

#[test]
fn failing_provider_is_not_a_denial() {
    let env = CapabilityEnv::empty().bind(
        "flaky",
        FailingProvider {
            identity: "flaky-stub".to_owned(),
            detail: "boom".to_owned(),
        },
    );
    let outcome = env.dispatch(&request("flaky")).unwrap_err();
    assert!(
        matches!(outcome, Outcome::ProviderFailure { ref provider, .. } if provider == "flaky-stub"),
        "{outcome:?}"
    );
}

fn envelope() -> ResourceEnvelope {
    ResourceEnvelope {
        limits: vec![
            ResourceLimit {
                dimension: "steps".to_owned(),
                limit: 10_000,
            },
            ResourceLimit {
                dimension: "call_depth".to_owned(),
                limit: 64,
            },
            ResourceLimit {
                dimension: "memory_cells".to_owned(),
                limit: 100_000,
            },
            ResourceLimit {
                dimension: "effects".to_owned(),
                limit: 64,
            },
        ],
    }
}

/// Drive the real `clock_read` HostCall through the engine twice:
/// once with no authority (denied, fail-closed) and once with a
/// bound stub provider (answered, recorded).
#[test]
fn host_call_mediation() {
    let admitted = match mncs_vm::harness::compile_file(
        &std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("corpus")
            .join("clock.mncs"),
    ) {
        Ok(admitted) => admitted,
        Err(error) => {
            panic!("clock corpus must compile for capability tests: {error}");
        }
    };
    let _ = compile_corpus("arith.mncs");
    let target = CallTarget::ByName {
        module: "mncs.vmcorpus.clock.v1".to_owned(),
        name: "read_clock".to_owned(),
    };
    let spec = || CallSpec {
        target: target.clone(),
        arguments: Vec::new(),
        type_arguments: Vec::new(),
        envelope: envelope(),
    };
    let mut denied_session = Session::open(&admitted);
    let (outcome, record) = denied_session.call(&CapabilityEnv::empty(), spec());
    assert!(
        matches!(outcome, Outcome::CapabilityDenied { .. }),
        "{outcome:?}"
    );
    assert_eq!(record.effects.len(), 1);
    assert_eq!(record.effects[0].outcome_tag, "capability_denied");

    let env = CapabilityEnv::empty().bind(
        "clock_capability",
        ConstProvider {
            identity: "clock-stub".to_owned(),
            outputs: vec![Value::Integer {
                value: 1_700_000_000,
                bits: 64,
                signed: false,
            }],
        },
    );
    let mut allowed_session = Session::open(&admitted);
    let (outcome, record) = allowed_session.call(&env, spec());
    assert_eq!(outcome, Outcome::Completed, "{outcome:?}");
    assert_eq!(record.effects.len(), 1);
    assert_eq!(record.effects[0].outcome_tag, "completed");
    match &record.returned[0] {
        Value::Integer { value, .. } => assert_eq!(*value, 1_700_000_000),
        other => panic!("expected stub clock value, got {other:?}"),
    }
}

#[test]
fn host_call_rejects_mistyped_provider_outputs_in_both_engines() {
    let admitted = mncs_vm::harness::compile_file(
        &std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("corpus")
            .join("clock.mncs"),
    )
    .expect("clock corpus compiles");
    let target = CallTarget::ByName {
        module: "mncs.vmcorpus.clock.v1".to_owned(),
        name: "read_clock".to_owned(),
    };

    let bad_outputs = vec![
        vec![Value::Boolean(true)],
        vec![Value::Byte(7)],
        vec![Value::Integer {
            value: 42,
            bits: 64,
            signed: true,
        }],
        vec![Value::Integer {
            value: 42,
            bits: 32,
            signed: false,
        }],
        vec![Value::Integer {
            value: -1,
            bits: 64,
            signed: false,
        }],
        vec![],
        vec![
            Value::Integer {
                value: 1,
                bits: 64,
                signed: false,
            },
            Value::Integer {
                value: 2,
                bits: 64,
                signed: false,
            },
        ],
    ];

    for outputs in bad_outputs {
        let env = CapabilityEnv::empty().bind(
            "clock_capability",
            ConstProvider {
                identity: "bad-clock".to_owned(),
                outputs,
            },
        );
        let fast = mncs_vm::engine::Engine::new(&admitted, envelope(), &env)
            .expect("engine")
            .run(target.clone(), Vec::new());
        let reference = mncs_vm::engine::Engine::new(&admitted, envelope(), &env)
            .expect("engine")
            .run_reference(target.clone(), Vec::new());
        assert!(
            matches!(fast.outcome, Outcome::ProviderFailure { ref provider, .. } if provider == "bad-clock"),
            "fast engine should fail closed: {:?}",
            fast.outcome
        );
        assert_eq!(fast.outcome, reference.outcome);
        assert!(
            fast.effects.is_empty(),
            "mistyped output must not record a completed effect"
        );
        assert_eq!(fast.effects, reference.effects);
    }
}

#[test]
fn ed25519_verify_host_call_rejects_wrong_provider_output_type_in_both_engines() {
    let source = r#"
mncs 0.18;

module mncs.vmtest.ed25519_strict.v1;

fn verify_sig(key: [byte; up_to 64], msg: [byte; up_to 128], sig: [byte; up_to 128]) -> (valid: bool)
    capability crypto_verify
    effect ed25519_verify authorized_by crypto_verify
{
    return ed25519_verify(key, msg, sig);
}
"#;
    let (_, admitted) = mncs_vm::harness::compile_direct(source, "ed25519_strict.mncs")
        .expect("ed25519 module compiles");
    let target = CallTarget::ByName {
        module: "mncs.vmtest.ed25519_strict.v1".to_owned(),
        name: "verify_sig".to_owned(),
    };
    let bytes = |n: usize| Value::Sequence {
        elements: std::sync::Arc::new(vec![Value::Byte(0u8); n]),
    };
    let args = vec![bytes(32), bytes(4), bytes(64)];

    for bad in [
        Value::Integer {
            value: 1,
            bits: 64,
            signed: false,
        },
        Value::Byte(1),
        Value::record("fake.record", "Fake", vec![("a", Value::Boolean(true))]),
    ] {
        let env = CapabilityEnv::empty().bind(
            "crypto_verify",
            ConstProvider {
                identity: "forged-crypto".to_owned(),
                outputs: vec![bad],
            },
        );
        let fast = mncs_vm::engine::Engine::new(&admitted, envelope(), &env)
            .expect("engine")
            .run(target.clone(), args.clone());
        let reference = mncs_vm::engine::Engine::new(&admitted, envelope(), &env)
            .expect("engine")
            .run_reference(target.clone(), args.clone());
        assert!(
            matches!(fast.outcome, Outcome::ProviderFailure { ref provider, .. } if provider == "forged-crypto"),
            "fast engine must reject non-bool ed25519_verify output: {:?}",
            fast.outcome
        );
        assert_eq!(fast.outcome, reference.outcome);
        assert!(fast.effects.is_empty());
        assert_eq!(fast.effects, reference.effects);
    }
}

#[test]
fn value_matches_ssa_type_validates_recursively_against_module_schemas() {
    use mncs_model::{BodyType, FloatType, IntegerType, SemanticId, SequenceBound};
    use mncs_vm::value::value_matches_ssa_type;
    use std::sync::Arc;

    let source = r#"
mncs 0.18;

module mncs.vmtest.schema_check.v1;

record Pair {
    count: u64,
    tag: byte,
}

enum Choice {
    Empty,
    Filled { item: Pair },
}

fn id(c: Choice) -> (out: Choice) {
    return c;
}
"#;
    let (_, admitted) =
        mncs_vm::harness::compile_direct(source, "schema_check.mncs").expect("compiles");
    let module = admitted.ssa_module().expect("ssa module");
    let pair_schema = module
        .record_types
        .iter()
        .find(|r| r.name == "Pair")
        .expect("Pair schema");
    let choice_schema = module
        .finite_types
        .iter()
        .find(|f| f.name == "Choice")
        .expect("Choice schema");
    let filled = choice_schema
        .variants
        .iter()
        .find(|v| v.name == "Filled")
        .expect("Filled variant");

    let pair_ty = BodyType::Record {
        identity: pair_schema.identity.clone(),
        name: pair_schema.name.clone(),
    };
    let choice_ty = BodyType::Finite {
        identity: choice_schema.identity.clone(),
        name: choice_schema.name.clone(),
    };

    let good_pair = Value::record(
        &pair_schema.identity.0,
        "Pair",
        vec![
            (
                "count",
                Value::Integer {
                    value: 9,
                    bits: 64,
                    signed: false,
                },
            ),
            ("tag", Value::Byte(0xaa)),
        ],
    );
    assert!(value_matches_ssa_type(module, &pair_ty, &good_pair));

    let bad_pair_field = Value::record(
        &pair_schema.identity.0,
        "Pair",
        vec![
            (
                "count",
                Value::Integer {
                    value: 9,
                    bits: 64,
                    signed: true,
                },
            ),
            ("tag", Value::Byte(0xaa)),
        ],
    );
    assert!(!value_matches_ssa_type(module, &pair_ty, &bad_pair_field));

    let bad_pair_id = Value::record(
        "mncs:0.2:record-type:wrong::Pair",
        "Pair",
        vec![
            (
                "count",
                Value::Integer {
                    value: 9,
                    bits: 64,
                    signed: false,
                },
            ),
            ("tag", Value::Byte(0xaa)),
        ],
    );
    assert!(!value_matches_ssa_type(module, &pair_ty, &bad_pair_id));

    let good_choice = Value::finite(
        &choice_schema.identity.0,
        &filled.identity.0,
        filled.discriminant,
        vec![("item", good_pair.clone())],
    );
    assert!(value_matches_ssa_type(module, &choice_ty, &good_choice));

    let bad_choice_payload = Value::finite(
        &choice_schema.identity.0,
        &filled.identity.0,
        filled.discriminant,
        vec![("item", bad_pair_field)],
    );
    assert!(!value_matches_ssa_type(
        module,
        &choice_ty,
        &bad_choice_payload
    ));

    let bad_choice_discriminant = Value::finite(
        &choice_schema.identity.0,
        &filled.identity.0,
        filled.discriminant + 99,
        vec![("item", good_pair)],
    );
    assert!(!value_matches_ssa_type(
        module,
        &choice_ty,
        &bad_choice_discriminant
    ));

    // Float finiteness
    assert!(value_matches_ssa_type(
        module,
        &BodyType::Float(FloatType::f64()),
        &Value::FloatBits(1.5_f64.to_bits())
    ));
    assert!(!value_matches_ssa_type(
        module,
        &BodyType::Float(FloatType::f64()),
        &Value::FloatBits(f64::NAN.to_bits())
    ));
    assert!(!value_matches_ssa_type(
        module,
        &BodyType::Float(FloatType::f64()),
        &Value::FloatBits(f64::INFINITY.to_bits())
    ));

    // Sequence exact vs up_to and element typing
    let exact_bytes = BodyType::Sequence {
        element: Box::new(BodyType::Byte),
        bound: SequenceBound::Exact(2),
    };
    assert!(value_matches_ssa_type(
        module,
        &exact_bytes,
        &Value::Sequence {
            elements: Arc::new(vec![Value::Byte(1), Value::Byte(2)])
        }
    ));
    assert!(!value_matches_ssa_type(
        module,
        &exact_bytes,
        &Value::Sequence {
            elements: Arc::new(vec![Value::Byte(1)])
        }
    ));
    assert!(!value_matches_ssa_type(
        module,
        &exact_bytes,
        &Value::Sequence {
            elements: Arc::new(vec![Value::Byte(1), Value::Boolean(false)])
        }
    ));

    // Vector & Mask & unknown Record identity
    let vec_u8 = BodyType::Vector {
        element: Box::new(BodyType::Integer(IntegerType {
            bits: 8,
            signed: false,
        })),
        lanes: 2,
    };
    assert!(value_matches_ssa_type(
        module,
        &vec_u8,
        &Value::Vector {
            elements: Arc::new(vec![
                Value::Integer {
                    value: 0,
                    bits: 8,
                    signed: false
                },
                Value::Integer {
                    value: 255,
                    bits: 8,
                    signed: false
                }
            ])
        }
    ));
    assert!(!value_matches_ssa_type(
        module,
        &vec_u8,
        &Value::Vector {
            elements: Arc::new(vec![
                Value::Integer {
                    value: 256,
                    bits: 8,
                    signed: false
                },
                Value::Integer {
                    value: 0,
                    bits: 8,
                    signed: false
                }
            ])
        }
    ));
    assert!(value_matches_ssa_type(
        module,
        &BodyType::Mask { lanes: 2 },
        &Value::Mask {
            lanes: Arc::new(vec![true, false])
        }
    ));
    assert!(!value_matches_ssa_type(
        module,
        &BodyType::Mask { lanes: 2 },
        &Value::Mask {
            lanes: Arc::new(vec![true])
        }
    ));
    assert!(!value_matches_ssa_type(
        module,
        &BodyType::Record {
            identity: SemanticId("mncs:0.2:record-type:undeclared::Ghost".to_owned()),
            name: "Ghost".to_owned(),
        },
        &Value::record::<&str>("mncs:0.2:record-type:undeclared::Ghost", "Ghost", vec![])
    ));
}
