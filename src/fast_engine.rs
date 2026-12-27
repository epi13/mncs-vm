//! Compiled dense-slot execution path for unobserved VM runs.
//!
//! Preserves 100% identical semantics, step accounting, logical memory-cell
//! accounting, iteration bounds, effect observations, and error outcomes with
//! [`crate::engine::Engine::drive`], while compiling each admitted SSA
//! function lazily (once per [`crate::admit::Admitted`]) into dense `u32`
//! slot indices, bitset liveness masks, pre-interned record/finite shapes,
//! and pre-resolved control-flow targets.
//!
//! Observed / debugged runs continue through [`crate::engine::Engine::drive`]
//! unchanged.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use mncs_model::{
    ArithmeticIntent, BodyType, IntegerOperation, IntegerType, SequenceBound, SsaFunction,
    SsaInstruction, SsaInstructionKind, SsaModule, SsaTerminator,
};

use crate::admit::Admitted;
use crate::capability::{CapabilityEnv, EffectRequest};
use crate::engine::{CallTarget, EngineResult};
use crate::evidence::EffectObservation;
use crate::outcome::Outcome;
use crate::resource::{ResourceEnvelope, ResourceUsage};
use crate::value::{
    analyze_live_frames, from_wire, intern_finite_shape, intern_record_shape, intern_str, to_wire,
    value_matches_ssa_type, FiniteShape, FiniteStorage, RecordShape, RecordStorage, Value,
    ValueCellAccounting,
};

#[derive(Debug, Clone, Copy)]
enum IntOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    And,
    Or,
    Xor,
    Shl,
    Shr,
}

#[derive(Debug, Clone, Copy)]
enum CmpPred {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Debug, Clone, Copy)]
enum FloatOp {
    Add,
    Sub,
    Mul,
    Div,
}

#[derive(Debug, Clone, Copy)]
enum FloatIntrinsicOp {
    Sin,
    Cos,
    Neg,
}

#[derive(Debug, Clone, Copy)]
enum BoolOp {
    And,
    Or,
}

#[derive(Debug, Clone, Copy)]
enum ByteBitOp {
    And,
    Or,
    Xor,
}

#[derive(Debug, Clone, Copy)]
enum ByteShiftOp {
    Shl,
    Shr,
}

#[derive(Debug, Clone)]
enum CompiledInst {
    Constant {
        out: Option<u32>,
        value: Option<Value>,
    },
    FloatConstant {
        out: Option<u32>,
        bits: u64,
        supported: bool,
        finite: bool,
    },
    Integer {
        out: Option<u32>,
        op: Option<IntOp>,
        raw_op: String,
        operand_type: IntegerType,
        out_type: IntegerType,
        intent: ArithmeticIntent,
        supported: bool,
        min_op: Option<i128>,
        max_op: Option<i128>,
        lhs: Option<u32>,
        rhs: Option<u32>,
    },
    IntegerCompare {
        out: Option<u32>,
        pred: Option<CmpPred>,
        raw_pred: String,
        min_op: Option<i128>,
        max_op: Option<i128>,
        lhs: Option<u32>,
        rhs: Option<u32>,
    },
    Float {
        out: Option<u32>,
        op: Option<FloatOp>,
        raw_op: String,
        lhs: Option<u32>,
        rhs: Option<u32>,
    },
    FloatCompare {
        out: Option<u32>,
        pred: Option<CmpPred>,
        raw_pred: String,
        lhs: Option<u32>,
        rhs: Option<u32>,
    },
    FloatIntrinsic {
        out: Option<u32>,
        func: Option<FloatIntrinsicOp>,
        raw_func: String,
        input: Option<u32>,
    },
    BooleanOp {
        out: Option<u32>,
        op: Option<BoolOp>,
        raw_op: String,
        lhs: Option<u32>,
        rhs: Option<u32>,
    },
    BooleanCompare {
        out: Option<u32>,
        pred: Option<CmpPred>,
        raw_pred: String,
        lhs: Option<u32>,
        rhs: Option<u32>,
    },
    BooleanNot {
        out: Option<u32>,
        input: Option<u32>,
    },
    ByteBitwise {
        out: Option<u32>,
        op: Option<ByteBitOp>,
        raw_op: String,
        lhs: Option<u32>,
        rhs: Option<u32>,
    },
    ByteShift {
        out: Option<u32>,
        op: Option<ByteShiftOp>,
        raw_op: String,
        lhs: Option<u32>,
        rhs: Option<u32>,
    },
    ByteSequenceCompare {
        out: Option<u32>,
        predicate: String,
        lhs: Option<u32>,
        rhs: Option<u32>,
    },
    ByteCompare {
        out: Option<u32>,
        pred: Option<CmpPred>,
        raw_pred: String,
        lhs: Option<u32>,
        rhs: Option<u32>,
    },
    Select {
        out: Option<u32>,
        cond: Option<u32>,
        when_true: Option<u32>,
        when_false: Option<u32>,
    },
    RecordConstruct {
        out: Option<u32>,
        shape: Option<Arc<RecordShape>>,
        /// Input slot indices already permuted to match `shape.field_names` (sorted).
        sorted_slots: Box<[u32]>,
        arity_ok: bool,
    },
    RecordProject {
        out: Option<u32>,
        input: Option<u32>,
        field: Arc<str>,
        hint_idx: Option<usize>,
    },
    FiniteConstruct {
        out: Option<u32>,
        shape: Option<Arc<FiniteShape>>,
        payload_slots: Box<[u32]>,
        unit_value: Option<Value>,
        arity_ok: bool,
    },
    FinitePayloadProject {
        out: Option<u32>,
        input: Option<u32>,
        type_id: Arc<str>,
        variant_id: Arc<str>,
        discriminant: u32,
        field: Arc<str>,
        hint_idx: Option<usize>,
    },
    FiniteIsVariant {
        out: Option<u32>,
        input: Option<u32>,
        type_id: Arc<str>,
        variant_id: Arc<str>,
        discriminant: u32,
    },
    SequenceConstruct {
        out: Option<u32>,
        slots: Box<[u32]>,
        arity_ok: bool,
    },
    SequenceProject {
        out: Option<u32>,
        seq: Option<u32>,
        idx: Option<u32>,
    },
    SequenceLength {
        out: Option<u32>,
        seq: Option<u32>,
    },
    ViewConstruct {
        out: Option<u32>,
        capacity: Option<u64>,
        seq: Option<u32>,
        start: Option<u32>,
        end: Option<u32>,
    },
    ViewNarrow {
        out: Option<u32>,
        new_cap: u64,
        seq: Option<u32>,
    },
    SequenceReplace {
        out: Option<u32>,
        capacity: usize,
        seq: Option<u32>,
        idx: Option<u32>,
        elem: Option<u32>,
    },
    SequenceCopy {
        out: Option<u32>,
        dst_exact: Option<usize>,
        src_bound: SequenceBound,
        slots: Option<[u32; 5]>,
    },
    BoundCheck {
        out: Option<u32>,
        capacity: usize,
        idx: Option<u32>,
    },
    Convert {
        out: Option<u32>,
        from: BodyType,
        to: BodyType,
        input: Option<u32>,
    },
    Call {
        out: Option<u32>,
        callee_index: Option<usize>,
        fn_name: String,
        required_capabilities: Box<[String]>,
        arg_slots: Box<[u32]>,
        live_after_call_bits: Box<[u64]>,
    },
    Effect {
        capabilities: Box<[String]>,
        first_capability: String,
        effects: Box<[String]>,
    },
    HostCall {
        capability: String,
        operation: String,
        expected_arity: Option<usize>,
        arg_slots: Box<[u32]>,
        out_slots: Box<[u32]>,
        input_types: Box<[BodyType]>,
        output_types: Box<[BodyType]>,
    },
    Unsupported {
        feature: String,
    },
}

#[derive(Debug, Clone)]
enum CompiledTerm {
    Return {
        slots: Box<[u32]>,
    },
    Branch {
        target: Result<usize, String>,
        args: Box<[u32]>,
    },
    ConditionalBranch {
        cond: u32,
        then_target: Result<usize, String>,
        then_args: Box<[u32]>,
        else_target: Result<usize, String>,
        else_args: Box<[u32]>,
    },
    Failure {
        mode: String,
    },
}

#[derive(Debug, Clone)]
struct CompiledBlock {
    identity: String,
    param_slots: Box<[u32]>,
    param_types: Box<[BodyType]>,
    enter_regions: Box<[usize]>,
    live_in_bits: Box<[u64]>,
    instructions: Box<[CompiledInst]>,
    terminator: CompiledTerm,
}

#[derive(Debug, Clone)]
pub(crate) struct CompiledFunction {
    num_slots: usize,
    word_count: usize,
    slot_names: Box<[String]>,
    input_slots: Box<[u32]>,
    input_types: Box<[BodyType]>,
    output_count: usize,
    region_bounds: Box<[u64]>,
    region_nested: Box<[Box<[usize]>]>,
    blocks: Box<[CompiledBlock]>,
}

#[inline]
fn set_bit(bits: &mut [u64], slot: u32) {
    let idx = (slot as usize) >> 6;
    let mask = 1u64 << ((slot as usize) & 63);
    bits[idx] |= mask;
}

#[inline]
fn clear_bit(bits: &mut [u64], slot: u32) {
    let idx = (slot as usize) >> 6;
    let mask = 1u64 << ((slot as usize) & 63);
    bits[idx] &= !mask;
}

fn limits(bits: u16, signed: bool) -> Option<(i128, i128)> {
    if !(1..=126).contains(&bits) {
        return None;
    }
    if signed {
        let maximum = (1_i128 << (bits - 1)) - 1;
        Some((-maximum - 1, maximum))
    } else {
        Some((0, (1_i128 << bits) - 1))
    }
}

#[inline]
fn in_range_bounds(value: i128, min_op: Option<i128>, max_op: Option<i128>) -> bool {
    match (min_op, max_op) {
        (Some(lo), Some(hi)) => value >= lo && value <= hi,
        _ => false,
    }
}

fn constant_value(value: i128, ty: &BodyType) -> Option<Value> {
    match ty {
        BodyType::Integer(integer) if integer.bits == 1 && !integer.signed => match value {
            0 => Some(Value::Boolean(false)),
            1 => Some(Value::Boolean(true)),
            _ => None,
        },
        BodyType::Integer(integer) => {
            let (lo, hi) = limits(integer.bits, integer.signed)?;
            if value >= lo && value <= hi {
                Some(Value::Integer {
                    value,
                    bits: u32::from(integer.bits),
                    signed: integer.signed,
                })
            } else {
                None
            }
        }
        BodyType::Bool => match value {
            0 => Some(Value::Boolean(false)),
            1 => Some(Value::Boolean(true)),
            _ => None,
        },
        BodyType::Named(name) if name == "bool" => match value {
            0 => Some(Value::Boolean(false)),
            1 => Some(Value::Boolean(true)),
            _ => None,
        },
        BodyType::Byte if (0..=255).contains(&value) => Some(Value::Byte(value as u8)),
        _ => None,
    }
}

fn integer_operator_supported(operator: &str, intent: ArithmeticIntent) -> bool {
    matches!(operator, "add" | "sub" | "mul" | "div" | "mod")
        || (matches!(operator, "and" | "or" | "xor" | "shl" | "shr")
            && matches!(intent, ArithmeticIntent::Wrapping))
}

#[inline]
fn value_matches_input(ty: &BodyType, value: &Value) -> bool {
    match (ty, value) {
        (BodyType::Bool, Value::Boolean(_)) => true,
        (BodyType::Integer(_), Value::Integer { .. }) => true,
        (BodyType::Float(_), Value::FloatBits(_)) => true,
        (BodyType::Byte, Value::Byte(_)) => true,
        (BodyType::Sequence { .. }, Value::Sequence { .. }) => true,
        (BodyType::Vector { .. }, Value::Vector { .. }) => true,
        (BodyType::Mask { .. }, Value::Mask { .. }) => true,
        (BodyType::Finite { identity, .. }, Value::Finite(storage)) => {
            identity.0 == storage.type_id()
        }
        (BodyType::Record { identity, .. }, Value::Record(storage)) => {
            identity.0 == storage.type_id()
        }
        _ => false,
    }
}

#[inline]
fn unsigned_domain(value: i128, bits: u16) -> u128 {
    let mask = if bits >= 128 {
        u128::MAX
    } else {
        u128::MAX
            .checked_shr(128 - u32::from(bits))
            .unwrap_or(u128::MAX)
    };
    (value as u128) & mask
}

#[inline]
fn wrap_int(value: i128, bits: u16, signed: bool) -> i128 {
    let raw = unsigned_domain(value, bits);
    if !signed {
        raw as i128
    } else {
        let sign_bit = 1u128 << (u32::from(bits) - 1);
        if (raw & sign_bit) != 0 {
            let modulus = 1u128 << u32::from(bits);
            (raw as i128) - (modulus as i128)
        } else {
            raw as i128
        }
    }
}

/// Fast zero-allocation integer evaluator matching `IntegerOperation::evaluate()`.
#[inline]
fn eval_int_fast(
    op: IntOp,
    raw_op: &str,
    operand_type: IntegerType,
    intent: ArithmeticIntent,
    min_op: Option<i128>,
    max_op: Option<i128>,
    left: i128,
    right: i128,
) -> (Option<i128>, bool) {
    match intent {
        ArithmeticIntent::Wrapping => {
            let bits = operand_type.bits;
            let signed = operand_type.signed;
            if min_op.is_none() {
                return (None, false);
            }
            let raw = match op {
                IntOp::Add => Some(left.wrapping_add(right)),
                IntOp::Sub => Some(left.wrapping_sub(right)),
                IntOp::Mul => Some(left.wrapping_mul(right)),
                IntOp::Div => {
                    if right == 0 {
                        None
                    } else {
                        Some(left.wrapping_div(right))
                    }
                }
                IntOp::Mod => {
                    if right == 0 {
                        None
                    } else {
                        Some(left.wrapping_rem(right))
                    }
                }
                IntOp::And => {
                    Some((unsigned_domain(left, bits) & unsigned_domain(right, bits)) as i128)
                }
                IntOp::Or => {
                    Some((unsigned_domain(left, bits) | unsigned_domain(right, bits)) as i128)
                }
                IntOp::Xor => {
                    Some((unsigned_domain(left, bits) ^ unsigned_domain(right, bits)) as i128)
                }
                IntOp::Shl => {
                    if right < 0 {
                        None
                    } else {
                        let count = (right as u128 % u128::from(bits)) as u32;
                        Some(
                            i128::try_from(unsigned_domain(left, bits) << count)
                                .unwrap_or(i128::MAX),
                        )
                    }
                }
                IntOp::Shr => {
                    if right < 0 {
                        None
                    } else {
                        let count = (right as u128 % u128::from(bits)) as u32;
                        if !signed {
                            Some(i128::try_from(unsigned_domain(left, bits) >> count).unwrap_or(0))
                        } else {
                            Some(left >> count)
                        }
                    }
                }
            };
            (raw.map(|v| wrap_int(v, bits, signed)), false)
        }
        ArithmeticIntent::Checked | ArithmeticIntent::Trapping => {
            let (Some(lo), Some(hi)) = (min_op, max_op) else {
                return (None, matches!(intent, ArithmeticIntent::Trapping));
            };
            let raw = match op {
                IntOp::Add => left.checked_add(right),
                IntOp::Sub => left.checked_sub(right),
                IntOp::Mul => left.checked_mul(right),
                IntOp::Div => {
                    if right == 0 {
                        None
                    } else {
                        left.checked_div(right)
                    }
                }
                IntOp::Mod => {
                    if right == 0 {
                        None
                    } else {
                        left.checked_rem(right)
                    }
                }
                _ => None,
            };
            match raw {
                Some(v) if v >= lo && v <= hi => (Some(v), false),
                _ => (None, matches!(intent, ArithmeticIntent::Trapping)),
            }
        }
        ArithmeticIntent::Saturating | ArithmeticIntent::Widening { .. } => {
            let evaluated = IntegerOperation {
                operator: raw_op.to_owned(),
                operand_type,
                left,
                right,
                intent,
            }
            .evaluate();
            (evaluated.value, evaluated.trapped)
        }
    }
}

fn instruction_input_types(function: &SsaFunction, instruction: &SsaInstruction) -> Vec<BodyType> {
    instruction
        .inputs
        .iter()
        .filter_map(|identity| {
            function
                .inputs
                .iter()
                .chain(function.outputs.iter())
                .chain(function.blocks.iter().flat_map(|block| {
                    block.parameters.iter().chain(
                        block
                            .instructions
                            .iter()
                            .flat_map(|item| item.outputs.iter()),
                    )
                }))
                .find(|value| value.identity == *identity)
                .map(|value| value.ty.clone())
        })
        .collect()
}

fn instruction_tag(kind: &SsaInstructionKind) -> &'static str {
    match kind {
        SsaInstructionKind::Constant { .. } => "constant",
        SsaInstructionKind::Integer { .. } => "integer",
        SsaInstructionKind::IntegerCompare { .. } => "integer_compare",
        SsaInstructionKind::FloatConstant { .. } => "float_constant",
        SsaInstructionKind::Float { .. } => "float",
        SsaInstructionKind::FloatCompare { .. } => "float_compare",
        SsaInstructionKind::FloatIntrinsic { .. } => "float_intrinsic",
        SsaInstructionKind::BooleanOp { .. } => "boolean_op",
        SsaInstructionKind::BooleanCompare { .. } => "boolean_compare",
        SsaInstructionKind::BooleanNot => "boolean_not",
        SsaInstructionKind::ByteBitwise { .. } => "byte_bitwise",
        SsaInstructionKind::ByteShift { .. } => "byte_shift",
        SsaInstructionKind::ByteCompare { .. } => "byte_compare",
        SsaInstructionKind::ByteSequenceCompare { .. } => "byte_sequence_compare",
        SsaInstructionKind::Select { .. } => "select",
        SsaInstructionKind::SequenceReplace { .. } => "sequence_replace",
        SsaInstructionKind::BoundCheck { .. } => "bound_check",
        SsaInstructionKind::SequenceCopy { .. } => "sequence_copy",
        SsaInstructionKind::VectorConstruct { .. } => "vector_construct",
        SsaInstructionKind::VectorSplat { .. } => "vector_splat",
        SsaInstructionKind::VectorExtract { .. } => "vector_extract",
        SsaInstructionKind::VectorReplace { .. } => "vector_replace",
        SsaInstructionKind::VectorBinary { .. } => "vector_binary",
        SsaInstructionKind::VectorCompare { .. } => "vector_compare",
        SsaInstructionKind::MaskBinary { .. } => "mask_binary",
        SsaInstructionKind::MaskNot { .. } => "mask_not",
        SsaInstructionKind::MaskReduce { .. } => "mask_reduce",
        SsaInstructionKind::VectorReduce { .. } => "vector_reduce",
        SsaInstructionKind::Convert { .. } => "convert",
        SsaInstructionKind::SequenceConstruct { .. } => "sequence_construct",
        SsaInstructionKind::SequenceProject { .. } => "sequence_project",
        SsaInstructionKind::SequenceLength { .. } => "sequence_length",
        SsaInstructionKind::ViewConstruct { .. } => "view_construct",
        SsaInstructionKind::ViewNarrow { .. } => "view_narrow",
        SsaInstructionKind::FiniteConstruct { .. } => "finite_construct",
        SsaInstructionKind::FinitePayloadProject { .. } => "finite_payload_project",
        SsaInstructionKind::FiniteIsVariant { .. } => "finite_is_variant",
        SsaInstructionKind::RecordConstruct { .. } => "record_construct",
        SsaInstructionKind::RecordProject { .. } => "record_project",
        SsaInstructionKind::Call { .. } => "call",
        SsaInstructionKind::Effect => "effect",
        SsaInstructionKind::HostCall { .. } => "host_call",
        SsaInstructionKind::RuntimeCheck { .. } => "runtime_check",
    }
}

impl CompiledFunction {
    pub(crate) fn compile(function_index: usize, admitted: &Admitted, module: &SsaModule) -> Self {
        let function = &module.functions[function_index];
        let block_map = &admitted.execution_blocks[function_index];
        let fn_map = &admitted.execution_functions;

        fn intern_slot<'a>(
            slot_of: &mut HashMap<&'a str, u32>,
            slot_names: &mut Vec<String>,
            name: &'a str,
        ) -> u32 {
            if let Some(&idx) = slot_of.get(name) {
                return idx;
            }
            let idx = slot_names.len() as u32;
            slot_names.push(name.to_owned());
            slot_of.insert(name, idx);
            idx
        }

        let mut slot_of: HashMap<&str, u32> = HashMap::new();
        let mut slot_names: Vec<String> = Vec::new();
        let mut val_types: HashMap<&str, &BodyType> = HashMap::new();

        let mut input_slots = Vec::with_capacity(function.inputs.len());
        let mut input_types = Vec::with_capacity(function.inputs.len());
        for inp in &function.inputs {
            input_slots.push(intern_slot(&mut slot_of, &mut slot_names, &inp.identity.0));
            input_types.push(inp.ty.clone());
            val_types.insert(inp.identity.0.as_str(), &inp.ty);
        }

        // First pass: assign slots to all referenced SSA identities in deterministic order.
        let mut block_param_slots: Vec<Vec<u32>> = Vec::with_capacity(function.blocks.len());
        let mut block_param_types: Vec<Vec<BodyType>> = Vec::with_capacity(function.blocks.len());
        for block in &function.blocks {
            let mut pslots = Vec::with_capacity(block.parameters.len());
            let mut ptypes = Vec::with_capacity(block.parameters.len());
            for p in &block.parameters {
                pslots.push(intern_slot(&mut slot_of, &mut slot_names, &p.identity.0));
                ptypes.push(p.ty.clone());
                val_types.insert(p.identity.0.as_str(), &p.ty);
            }
            block_param_slots.push(pslots);
            block_param_types.push(ptypes);
            for inst in &block.instructions {
                for o in &inst.outputs {
                    let _ = intern_slot(&mut slot_of, &mut slot_names, &o.identity.0);
                    val_types.insert(o.identity.0.as_str(), &o.ty);
                }
                for i in &inst.inputs {
                    let _ = intern_slot(&mut slot_of, &mut slot_names, &i.0);
                }
            }
            match &block.terminator {
                SsaTerminator::Return { values } => {
                    for v in values {
                        let _ = intern_slot(&mut slot_of, &mut slot_names, &v.0);
                    }
                }
                SsaTerminator::Branch { arguments, .. } => {
                    for a in arguments {
                        let _ = intern_slot(&mut slot_of, &mut slot_names, &a.0);
                    }
                }
                SsaTerminator::ConditionalBranch {
                    condition,
                    then_arguments,
                    else_arguments,
                    ..
                } => {
                    let _ = intern_slot(&mut slot_of, &mut slot_names, &condition.0);
                    for a in then_arguments {
                        let _ = intern_slot(&mut slot_of, &mut slot_names, &a.0);
                    }
                    for a in else_arguments {
                        let _ = intern_slot(&mut slot_of, &mut slot_names, &a.0);
                    }
                }
                SsaTerminator::Failure { .. } => {}
            }
        }

        let num_slots = slot_names.len();
        let word_count = (num_slots + 63) >> 6;

        // Precompute param masks per block.
        let mut block_param_masks: Vec<Vec<u64>> =
            vec![vec![0u64; word_count]; function.blocks.len()];
        for (bi, pslots) in block_param_slots.iter().enumerate() {
            for &s in pslots {
                set_bit(&mut block_param_masks[bi], s);
            }
        }

        // Exact backward SSA liveness over dense bitsets (equivalent to FunctionLiveness::compute).
        let mut live_in: Vec<Vec<u64>> = vec![vec![0u64; word_count]; function.blocks.len()];
        let mut live_tmp = vec![0u64; word_count];
        let mut changed = true;
        while changed {
            changed = false;
            for bi in (0..function.blocks.len()).rev() {
                let block = &function.blocks[bi];
                live_tmp.fill(0);
                match &block.terminator {
                    SsaTerminator::Branch { target, arguments } => {
                        if let Some(&succ) = block_map.get(&target.0) {
                            for w in 0..word_count {
                                live_tmp[w] |= live_in[succ][w] & !block_param_masks[succ][w];
                            }
                        }
                        for arg in arguments {
                            set_bit(&mut live_tmp, slot_of[arg.0.as_str()]);
                        }
                    }
                    SsaTerminator::ConditionalBranch {
                        condition,
                        then_target,
                        then_arguments,
                        else_target,
                        else_arguments,
                    } => {
                        for (target, arguments) in
                            [(then_target, then_arguments), (else_target, else_arguments)]
                        {
                            if let Some(&succ) = block_map.get(&target.0) {
                                for w in 0..word_count {
                                    live_tmp[w] |= live_in[succ][w] & !block_param_masks[succ][w];
                                }
                            }
                            for arg in arguments {
                                set_bit(&mut live_tmp, slot_of[arg.0.as_str()]);
                            }
                        }
                        set_bit(&mut live_tmp, slot_of[condition.0.as_str()]);
                    }
                    SsaTerminator::Return { values } => {
                        for v in values {
                            set_bit(&mut live_tmp, slot_of[v.0.as_str()]);
                        }
                    }
                    SsaTerminator::Failure { .. } => {}
                }
                for inst in block.instructions.iter().rev() {
                    for o in &inst.outputs {
                        clear_bit(&mut live_tmp, slot_of[o.identity.0.as_str()]);
                    }
                    for i in &inst.inputs {
                        set_bit(&mut live_tmp, slot_of[i.0.as_str()]);
                    }
                }
                if live_in[bi] != live_tmp {
                    live_in[bi].copy_from_slice(&live_tmp);
                    changed = true;
                }
            }
        }

        // Compile each block & its instructions + live_after_call masks.
        let mut compiled_blocks = Vec::with_capacity(function.blocks.len());
        for (bi, block) in function.blocks.iter().enumerate() {
            // Compute live_after_call for every Call instruction in this block.
            let mut call_live_map: HashMap<usize, Box<[u64]>> = HashMap::new();
            live_tmp.fill(0);
            match &block.terminator {
                SsaTerminator::Branch { target, arguments } => {
                    if let Some(&succ) = block_map.get(&target.0) {
                        for w in 0..word_count {
                            live_tmp[w] |= live_in[succ][w] & !block_param_masks[succ][w];
                        }
                    }
                    for arg in arguments {
                        set_bit(&mut live_tmp, slot_of[arg.0.as_str()]);
                    }
                }
                SsaTerminator::ConditionalBranch {
                    condition,
                    then_target,
                    then_arguments,
                    else_target,
                    else_arguments,
                } => {
                    for (target, arguments) in
                        [(then_target, then_arguments), (else_target, else_arguments)]
                    {
                        if let Some(&succ) = block_map.get(&target.0) {
                            for w in 0..word_count {
                                live_tmp[w] |= live_in[succ][w] & !block_param_masks[succ][w];
                            }
                        }
                        for arg in arguments {
                            set_bit(&mut live_tmp, slot_of[arg.0.as_str()]);
                        }
                    }
                    set_bit(&mut live_tmp, slot_of[condition.0.as_str()]);
                }
                SsaTerminator::Return { values } => {
                    for v in values {
                        set_bit(&mut live_tmp, slot_of[v.0.as_str()]);
                    }
                }
                SsaTerminator::Failure { .. } => {}
            }
            for (ip, inst) in block.instructions.iter().enumerate().rev() {
                for o in &inst.outputs {
                    clear_bit(&mut live_tmp, slot_of[o.identity.0.as_str()]);
                }
                if matches!(inst.kind, SsaInstructionKind::Call { .. }) {
                    call_live_map.insert(ip, live_tmp.clone().into_boxed_slice());
                }
                for i in &inst.inputs {
                    set_bit(&mut live_tmp, slot_of[i.0.as_str()]);
                }
            }

            let mut compiled_insts = Vec::with_capacity(block.instructions.len());
            for (ip, inst) in block.instructions.iter().enumerate() {
                let out = inst.outputs.first().map(|o| slot_of[o.identity.0.as_str()]);
                let in_slot = |idx: usize| -> Option<u32> {
                    inst.inputs.get(idx).map(|id| slot_of[id.0.as_str()])
                };
                let ci = match &inst.kind {
                    SsaInstructionKind::Constant { value, ty } => CompiledInst::Constant {
                        out,
                        value: constant_value(*value, ty),
                    },
                    SsaInstructionKind::FloatConstant { bits, ty } => CompiledInst::FloatConstant {
                        out,
                        bits: *bits,
                        supported: ty.is_supported(),
                        finite: f64::from_bits(*bits).is_finite(),
                    },
                    SsaInstructionKind::Integer {
                        operator,
                        operand_type,
                        intent,
                    } => {
                        let op = match operator.as_str() {
                            "add" => Some(IntOp::Add),
                            "sub" => Some(IntOp::Sub),
                            "mul" => Some(IntOp::Mul),
                            "div" => Some(IntOp::Div),
                            "mod" => Some(IntOp::Mod),
                            "and" => Some(IntOp::And),
                            "or" => Some(IntOp::Or),
                            "xor" => Some(IntOp::Xor),
                            "shl" => Some(IntOp::Shl),
                            "shr" => Some(IntOp::Shr),
                            _ => None,
                        };
                        let out_type = match inst.outputs.first().map(|o| &o.ty) {
                            Some(BodyType::Integer(ty)) => *ty,
                            _ => *operand_type,
                        };
                        let (min_op, max_op) = match limits(operand_type.bits, operand_type.signed)
                        {
                            Some((lo, hi)) => (Some(lo), Some(hi)),
                            None => (None, None),
                        };
                        let (lhs, rhs) = if inst.inputs.len() == 2 {
                            (in_slot(0), in_slot(1))
                        } else {
                            (None, None)
                        };
                        CompiledInst::Integer {
                            out,
                            op,
                            raw_op: operator.clone(),
                            operand_type: *operand_type,
                            out_type,
                            intent: *intent,
                            supported: integer_operator_supported(operator, *intent),
                            min_op,
                            max_op,
                            lhs,
                            rhs,
                        }
                    }
                    SsaInstructionKind::IntegerCompare {
                        predicate,
                        operand_type,
                    } => {
                        let pred = parse_cmp_pred(predicate);
                        let (min_op, max_op) = match limits(operand_type.bits, operand_type.signed)
                        {
                            Some((lo, hi)) => (Some(lo), Some(hi)),
                            None => (None, None),
                        };
                        let (lhs, rhs) = if inst.inputs.len() == 2 {
                            (in_slot(0), in_slot(1))
                        } else {
                            (None, None)
                        };
                        CompiledInst::IntegerCompare {
                            out,
                            pred,
                            raw_pred: predicate.clone(),
                            min_op,
                            max_op,
                            lhs,
                            rhs,
                        }
                    }
                    SsaInstructionKind::Float { operator } => {
                        let op = match operator.as_str() {
                            "add" => Some(FloatOp::Add),
                            "sub" => Some(FloatOp::Sub),
                            "mul" => Some(FloatOp::Mul),
                            "div" => Some(FloatOp::Div),
                            _ => None,
                        };
                        let (lhs, rhs) = if inst.inputs.len() == 2 {
                            (in_slot(0), in_slot(1))
                        } else {
                            (None, None)
                        };
                        CompiledInst::Float {
                            out,
                            op,
                            raw_op: operator.clone(),
                            lhs,
                            rhs,
                        }
                    }
                    SsaInstructionKind::FloatCompare { predicate } => {
                        let (lhs, rhs) = if inst.inputs.len() == 2 {
                            (in_slot(0), in_slot(1))
                        } else {
                            (None, None)
                        };
                        CompiledInst::FloatCompare {
                            out,
                            pred: parse_cmp_pred(predicate),
                            raw_pred: predicate.clone(),
                            lhs,
                            rhs,
                        }
                    }
                    SsaInstructionKind::FloatIntrinsic { function } => {
                        let func = match function.as_str() {
                            "sin" => Some(FloatIntrinsicOp::Sin),
                            "cos" => Some(FloatIntrinsicOp::Cos),
                            "neg" => Some(FloatIntrinsicOp::Neg),
                            _ => None,
                        };
                        CompiledInst::FloatIntrinsic {
                            out,
                            func,
                            raw_func: function.clone(),
                            input: if inst.inputs.len() == 1 {
                                in_slot(0)
                            } else {
                                None
                            },
                        }
                    }
                    SsaInstructionKind::BooleanOp { operator } => {
                        let op = match operator.as_str() {
                            "and" => Some(BoolOp::And),
                            "or" => Some(BoolOp::Or),
                            _ => None,
                        };
                        let (lhs, rhs) = if inst.inputs.len() == 2 {
                            (in_slot(0), in_slot(1))
                        } else {
                            (None, None)
                        };
                        CompiledInst::BooleanOp {
                            out,
                            op,
                            raw_op: operator.clone(),
                            lhs,
                            rhs,
                        }
                    }
                    SsaInstructionKind::BooleanCompare { predicate } => {
                        let pred = match predicate.as_str() {
                            "eq" => Some(CmpPred::Eq),
                            "ne" => Some(CmpPred::Ne),
                            _ => None,
                        };
                        let (lhs, rhs) = if inst.inputs.len() == 2 {
                            (in_slot(0), in_slot(1))
                        } else {
                            (None, None)
                        };
                        CompiledInst::BooleanCompare {
                            out,
                            pred,
                            raw_pred: predicate.clone(),
                            lhs,
                            rhs,
                        }
                    }
                    SsaInstructionKind::BooleanNot => CompiledInst::BooleanNot {
                        out,
                        input: if inst.inputs.len() == 1 {
                            in_slot(0)
                        } else {
                            None
                        },
                    },
                    SsaInstructionKind::ByteBitwise { operator } => {
                        let op = match operator.as_str() {
                            "and" => Some(ByteBitOp::And),
                            "or" => Some(ByteBitOp::Or),
                            "xor" => Some(ByteBitOp::Xor),
                            _ => None,
                        };
                        let (lhs, rhs) = if inst.inputs.len() == 2 {
                            (in_slot(0), in_slot(1))
                        } else {
                            (None, None)
                        };
                        CompiledInst::ByteBitwise {
                            out,
                            op,
                            raw_op: operator.clone(),
                            lhs,
                            rhs,
                        }
                    }
                    SsaInstructionKind::ByteShift { operator } => {
                        let op = match operator.as_str() {
                            "shl" => Some(ByteShiftOp::Shl),
                            "shr" => Some(ByteShiftOp::Shr),
                            _ => None,
                        };
                        let (lhs, rhs) = if inst.inputs.len() == 2 {
                            (in_slot(0), in_slot(1))
                        } else {
                            (None, None)
                        };
                        CompiledInst::ByteShift {
                            out,
                            op,
                            raw_op: operator.clone(),
                            lhs,
                            rhs,
                        }
                    }
                    SsaInstructionKind::ByteSequenceCompare { predicate } => {
                        let (lhs, rhs) = if inst.inputs.len() == 2 {
                            (in_slot(0), in_slot(1))
                        } else {
                            (None, None)
                        };
                        CompiledInst::ByteSequenceCompare {
                            out,
                            predicate: predicate.clone(),
                            lhs,
                            rhs,
                        }
                    }
                    SsaInstructionKind::ByteCompare { predicate } => {
                        let (lhs, rhs) = if inst.inputs.len() == 2 {
                            (in_slot(0), in_slot(1))
                        } else {
                            (None, None)
                        };
                        CompiledInst::ByteCompare {
                            out,
                            pred: parse_cmp_pred(predicate),
                            raw_pred: predicate.clone(),
                            lhs,
                            rhs,
                        }
                    }
                    SsaInstructionKind::Select { .. } => {
                        if inst.inputs.len() == 3 {
                            CompiledInst::Select {
                                out,
                                cond: in_slot(0),
                                when_true: in_slot(1),
                                when_false: in_slot(2),
                            }
                        } else {
                            CompiledInst::Select {
                                out,
                                cond: None,
                                when_true: None,
                                when_false: None,
                            }
                        }
                    }
                    SsaInstructionKind::RecordConstruct {
                        type_identity,
                        field_names,
                    } => {
                        let arity_ok = field_names.len() == inst.inputs.len();
                        if arity_ok {
                            if let Some(output) = inst.outputs.first() {
                                let mut pairs: Vec<(&str, u32)> = field_names
                                    .iter()
                                    .zip(inst.inputs.iter())
                                    .map(|(f, inp)| (f.as_str(), slot_of[inp.0.as_str()]))
                                    .collect();
                                pairs.sort_by(|a, b| a.0.cmp(b.0));
                                let sorted_names: Vec<&str> =
                                    pairs.iter().map(|(f, _)| *f).collect();
                                let sorted_slots: Box<[u32]> =
                                    pairs.iter().map(|(_, s)| *s).collect();
                                let sem_name = output.ty.semantic_name();
                                let shape =
                                    intern_record_shape(&type_identity.0, &sem_name, &sorted_names);
                                CompiledInst::RecordConstruct {
                                    out,
                                    shape: Some(shape),
                                    sorted_slots,
                                    arity_ok: true,
                                }
                            } else {
                                CompiledInst::RecordConstruct {
                                    out: None,
                                    shape: None,
                                    sorted_slots: Box::new([]),
                                    arity_ok: true,
                                }
                            }
                        } else {
                            CompiledInst::RecordConstruct {
                                out,
                                shape: None,
                                sorted_slots: Box::new([]),
                                arity_ok: false,
                            }
                        }
                    }
                    SsaInstructionKind::RecordProject { field, .. } => {
                        let hint_idx = inst
                            .inputs
                            .first()
                            .and_then(|inp| val_types.get(inp.0.as_str()).copied())
                            .and_then(|ty| match ty {
                                BodyType::Record { identity, .. } => module
                                    .record_types
                                    .iter()
                                    .find(|r| r.identity == *identity)
                                    .and_then(|r| {
                                        let mut names: Vec<&str> =
                                            r.fields.iter().map(|(n, _)| n.as_str()).collect();
                                        names.sort_unstable();
                                        names.iter().position(|&n| n == field.as_str())
                                    }),
                                _ => None,
                            });
                        CompiledInst::RecordProject {
                            out,
                            input: if inst.inputs.len() == 1 {
                                in_slot(0)
                            } else {
                                None
                            },
                            field: intern_str(field),
                            hint_idx,
                        }
                    }
                    SsaInstructionKind::FiniteConstruct {
                        type_identity,
                        variant_identity,
                        discriminant,
                        payload_fields,
                    } => {
                        let arity_ok = inst.inputs.len() == payload_fields.len();
                        if arity_ok && out.is_some() {
                            let names: Vec<&str> =
                                payload_fields.iter().map(String::as_str).collect();
                            let shape = intern_finite_shape(
                                &type_identity.0,
                                &variant_identity.0,
                                *discriminant,
                                &names,
                            );
                            let payload_slots: Box<[u32]> = inst
                                .inputs
                                .iter()
                                .map(|inp| slot_of[inp.0.as_str()])
                                .collect();
                            let unit_value = if payload_slots.is_empty() {
                                Some(Value::Finite(Arc::new(FiniteStorage {
                                    shape: Arc::clone(&shape),
                                    values: Box::new([]),
                                })))
                            } else {
                                None
                            };
                            CompiledInst::FiniteConstruct {
                                out,
                                shape: Some(shape),
                                payload_slots,
                                unit_value,
                                arity_ok: true,
                            }
                        } else {
                            CompiledInst::FiniteConstruct {
                                out,
                                shape: None,
                                payload_slots: Box::new([]),
                                unit_value: None,
                                arity_ok,
                            }
                        }
                    }
                    SsaInstructionKind::FinitePayloadProject {
                        type_identity,
                        variant_identity,
                        discriminant,
                        field,
                    } => {
                        let hint_idx = module
                            .finite_types
                            .iter()
                            .find(|f| f.identity == *type_identity)
                            .and_then(|f| {
                                f.variants.iter().find(|v| v.discriminant == *discriminant)
                            })
                            .and_then(|v| v.payload.iter().position(|(n, _)| n == field));
                        CompiledInst::FinitePayloadProject {
                            out,
                            input: if inst.inputs.len() == 1 {
                                in_slot(0)
                            } else {
                                None
                            },
                            type_id: intern_str(&type_identity.0),
                            variant_id: intern_str(&variant_identity.0),
                            discriminant: *discriminant,
                            field: intern_str(field),
                            hint_idx,
                        }
                    }
                    SsaInstructionKind::FiniteIsVariant {
                        type_identity,
                        variant_identity,
                        discriminant,
                        ..
                    } => CompiledInst::FiniteIsVariant {
                        out,
                        input: if inst.inputs.len() == 1 {
                            in_slot(0)
                        } else {
                            None
                        },
                        type_id: intern_str(&type_identity.0),
                        variant_id: intern_str(&variant_identity.0),
                        discriminant: *discriminant,
                    },
                    SsaInstructionKind::SequenceConstruct { length, .. } => {
                        let arity_ok = *length as usize == inst.inputs.len();
                        let slots: Box<[u32]> = inst
                            .inputs
                            .iter()
                            .map(|inp| slot_of[inp.0.as_str()])
                            .collect();
                        CompiledInst::SequenceConstruct {
                            out,
                            slots,
                            arity_ok,
                        }
                    }
                    SsaInstructionKind::SequenceProject { .. } => {
                        let (seq, idx) = if inst.inputs.len() == 2 {
                            (in_slot(0), in_slot(1))
                        } else {
                            (None, None)
                        };
                        CompiledInst::SequenceProject { out, seq, idx }
                    }
                    SsaInstructionKind::SequenceLength { .. } => CompiledInst::SequenceLength {
                        out,
                        seq: if inst.inputs.len() == 1 {
                            in_slot(0)
                        } else {
                            None
                        },
                    },
                    SsaInstructionKind::ViewConstruct { view_bound, .. } => {
                        let capacity = match view_bound {
                            SequenceBound::UpTo(cap) => Some(u64::from(*cap)),
                            _ => None,
                        };
                        let (seq, start, end) = if inst.inputs.len() == 3 {
                            (in_slot(0), in_slot(1), in_slot(2))
                        } else {
                            (None, None, None)
                        };
                        CompiledInst::ViewConstruct {
                            out,
                            capacity,
                            seq,
                            start,
                            end,
                        }
                    }
                    SsaInstructionKind::ViewNarrow { new_cap, .. } => CompiledInst::ViewNarrow {
                        out,
                        new_cap: u64::from(*new_cap),
                        seq: if inst.inputs.len() == 1 {
                            in_slot(0)
                        } else {
                            None
                        },
                    },
                    SsaInstructionKind::SequenceReplace { bound, .. } => {
                        let (seq, idx, elem) = if inst.inputs.len() == 3 {
                            (in_slot(0), in_slot(1), in_slot(2))
                        } else {
                            (None, None, None)
                        };
                        CompiledInst::SequenceReplace {
                            out,
                            capacity: bound.ceiling() as usize,
                            seq,
                            idx,
                            elem,
                        }
                    }
                    SsaInstructionKind::SequenceCopy {
                        dst_bound,
                        src_bound,
                        ..
                    } => {
                        let dst_exact = match dst_bound {
                            SequenceBound::Exact(n) => Some(*n as usize),
                            _ => None,
                        };
                        let slots = if inst.inputs.len() == 5 {
                            Some([
                                slot_of[inst.inputs[0].0.as_str()],
                                slot_of[inst.inputs[1].0.as_str()],
                                slot_of[inst.inputs[2].0.as_str()],
                                slot_of[inst.inputs[3].0.as_str()],
                                slot_of[inst.inputs[4].0.as_str()],
                            ])
                        } else {
                            None
                        };
                        CompiledInst::SequenceCopy {
                            out,
                            dst_exact,
                            src_bound: src_bound.clone(),
                            slots,
                        }
                    }
                    SsaInstructionKind::BoundCheck { bound } => CompiledInst::BoundCheck {
                        out,
                        capacity: bound.ceiling() as usize,
                        idx: if inst.inputs.len() == 1 {
                            in_slot(0)
                        } else {
                            None
                        },
                    },
                    SsaInstructionKind::Convert { from, to } => CompiledInst::Convert {
                        out,
                        from: from.clone(),
                        to: to.clone(),
                        input: if inst.inputs.len() == 1 {
                            in_slot(0)
                        } else {
                            None
                        },
                    },
                    SsaInstructionKind::Call {
                        function: callee_id,
                        required_capabilities,
                    } => {
                        let callee_index = fn_map.get(&callee_id.0).copied();
                        let req_caps: Box<[String]> =
                            required_capabilities.iter().map(|c| c.0.clone()).collect();
                        let arg_slots: Box<[u32]> = inst
                            .inputs
                            .iter()
                            .map(|inp| slot_of[inp.0.as_str()])
                            .collect();
                        let live_after_call_bits = call_live_map
                            .remove(&ip)
                            .unwrap_or_else(|| vec![0u64; word_count].into_boxed_slice());
                        CompiledInst::Call {
                            out,
                            callee_index,
                            fn_name: callee_id.0.clone(),
                            required_capabilities: req_caps,
                            arg_slots,
                            live_after_call_bits,
                        }
                    }
                    SsaInstructionKind::Effect => {
                        let capabilities: Box<[String]> = inst
                            .capability_uses
                            .iter()
                            .map(|u| u.capability.0.clone())
                            .collect();
                        let first_capability = capabilities.first().cloned().unwrap_or_default();
                        let effects: Box<[String]> =
                            inst.effects.iter().map(|e| e.0.clone()).collect();
                        CompiledInst::Effect {
                            capabilities,
                            first_capability,
                            effects,
                        }
                    }
                    SsaInstructionKind::HostCall {
                        capability,
                        operation,
                    } => {
                        let expected_arity = mncs_model::host_call_arity(operation);
                        let arg_slots: Box<[u32]> = inst
                            .inputs
                            .iter()
                            .map(|inp| slot_of[inp.0.as_str()])
                            .collect();
                        let out_slots: Box<[u32]> = inst
                            .outputs
                            .iter()
                            .map(|o| slot_of[o.identity.0.as_str()])
                            .collect();
                        let input_types =
                            instruction_input_types(function, inst).into_boxed_slice();
                        let output_types: Box<[BodyType]> =
                            inst.outputs.iter().map(|o| o.ty.clone()).collect();
                        CompiledInst::HostCall {
                            capability: capability.clone(),
                            operation: operation.clone(),
                            expected_arity,
                            arg_slots,
                            out_slots,
                            input_types,
                            output_types,
                        }
                    }
                    other => CompiledInst::Unsupported {
                        feature: format!("instruction {}", instruction_tag(other)),
                    },
                };
                compiled_insts.push(ci);
            }

            let terminator = match &block.terminator {
                SsaTerminator::Return { values } => CompiledTerm::Return {
                    slots: values.iter().map(|v| slot_of[v.0.as_str()]).collect(),
                },
                SsaTerminator::Branch { target, arguments } => CompiledTerm::Branch {
                    target: block_map
                        .get(&target.0)
                        .copied()
                        .ok_or_else(|| target.0.clone()),
                    args: arguments.iter().map(|a| slot_of[a.0.as_str()]).collect(),
                },
                SsaTerminator::ConditionalBranch {
                    condition,
                    then_target,
                    then_arguments,
                    else_target,
                    else_arguments,
                } => CompiledTerm::ConditionalBranch {
                    cond: slot_of[condition.0.as_str()],
                    then_target: block_map
                        .get(&then_target.0)
                        .copied()
                        .ok_or_else(|| then_target.0.clone()),
                    then_args: then_arguments
                        .iter()
                        .map(|a| slot_of[a.0.as_str()])
                        .collect(),
                    else_target: block_map
                        .get(&else_target.0)
                        .copied()
                        .ok_or_else(|| else_target.0.clone()),
                    else_args: else_arguments
                        .iter()
                        .map(|a| slot_of[a.0.as_str()])
                        .collect(),
                },
                SsaTerminator::Failure { mode } => CompiledTerm::Failure {
                    mode: format!("{mode:?}"),
                },
            };

            let enter_regions: Box<[usize]> = function
                .bounded_iterations
                .iter()
                .enumerate()
                .filter(|(_, r)| r.body_entry.0 == block.identity.0)
                .map(|(ri, _)| ri)
                .collect();

            compiled_blocks.push(CompiledBlock {
                identity: block.identity.0.clone(),
                param_slots: block_param_slots[bi].clone().into_boxed_slice(),
                param_types: block_param_types[bi].clone().into_boxed_slice(),
                enter_regions,
                live_in_bits: live_in[bi].clone().into_boxed_slice(),
                instructions: compiled_insts.into_boxed_slice(),
                terminator,
            });
        }

        let region_bounds: Box<[u64]> = function
            .bounded_iterations
            .iter()
            .map(|r| u64::from(r.bound))
            .collect();
        let region_nested: Box<[Box<[usize]>]> = admitted.execution_nested_iterations
            [function_index]
            .iter()
            .map(|v| v.clone().into_boxed_slice())
            .collect();

        CompiledFunction {
            num_slots,
            word_count,
            slot_names: slot_names.into_boxed_slice(),
            input_slots: input_slots.into_boxed_slice(),
            input_types: input_types.into_boxed_slice(),
            output_count: function.outputs.len(),
            region_bounds,
            region_nested,
            blocks: compiled_blocks.into_boxed_slice(),
        }
    }
}

fn parse_cmp_pred(s: &str) -> Option<CmpPred> {
    match s {
        "eq" => Some(CmpPred::Eq),
        "ne" => Some(CmpPred::Ne),
        "lt" => Some(CmpPred::Lt),
        "le" => Some(CmpPred::Le),
        "gt" => Some(CmpPred::Gt),
        "ge" => Some(CmpPred::Ge),
        _ => None,
    }
}

#[inline]
fn eval_cmp_i128(pred: CmpPred, left: i128, right: i128) -> bool {
    match pred {
        CmpPred::Eq => left == right,
        CmpPred::Ne => left != right,
        CmpPred::Lt => left < right,
        CmpPred::Le => left <= right,
        CmpPred::Gt => left > right,
        CmpPred::Ge => left >= right,
    }
}

#[inline]
fn eval_cmp_u8(pred: CmpPred, left: u8, right: u8) -> bool {
    match pred {
        CmpPred::Eq => left == right,
        CmpPred::Ne => left != right,
        CmpPred::Lt => left < right,
        CmpPred::Le => left <= right,
        CmpPred::Gt => left > right,
        CmpPred::Ge => left >= right,
    }
}

#[derive(Clone, Copy)]
struct FastEnvelope {
    steps: Option<u64>,
    call_depth: Option<u64>,
    memory_cells: Option<u64>,
    effects: Option<u64>,
    iterations: Option<u64>,
}

impl FastEnvelope {
    fn from_envelope(env: &ResourceEnvelope) -> Self {
        Self {
            steps: env.limit_of("steps"),
            call_depth: env.limit_of("call_depth"),
            memory_cells: env.limit_of("memory_cells"),
            effects: env.limit_of("effects"),
            iterations: env.limit_of("iterations"),
        }
    }

    #[inline]
    fn charge_step(&self, usage: &mut ResourceUsage) -> Result<(), Outcome> {
        usage.steps = usage.steps.saturating_add(1);
        if let Some(limit) = self.steps {
            if usage.steps > limit {
                return Err(Outcome::BudgetExhausted {
                    dimension: "steps".to_owned(),
                });
            }
        }
        Ok(())
    }

    #[inline]
    fn enter_call(&self, usage: &mut ResourceUsage) -> Result<(), Outcome> {
        usage.call_depth = usage.call_depth.saturating_add(1);
        if usage.call_depth > usage.max_call_depth {
            usage.max_call_depth = usage.call_depth;
        }
        if let Some(limit) = self.call_depth {
            if usage.call_depth > limit {
                return Err(Outcome::BudgetExhausted {
                    dimension: "call_depth".to_owned(),
                });
            }
        }
        Ok(())
    }

    #[inline]
    fn note_cells(&self, usage: &mut ResourceUsage, cells: u64) -> Result<(), Outcome> {
        usage.memory_cells = usage.memory_cells.saturating_add(cells);
        if usage.memory_cells > usage.max_memory_cells {
            usage.max_memory_cells = usage.memory_cells;
        }
        if let Some(limit) = self.memory_cells {
            if usage.memory_cells > limit {
                return Err(Outcome::BudgetExhausted {
                    dimension: "memory_cells".to_owned(),
                });
            }
        }
        Ok(())
    }

    #[inline]
    fn reconcile(&self, usage: &mut ResourceUsage, current: u64) -> Result<(), Outcome> {
        if current > usage.memory_cells {
            self.note_cells(usage, current - usage.memory_cells)
        } else {
            usage.memory_cells = current;
            Ok(())
        }
    }

    #[inline]
    fn charge_effect(&self, usage: &mut ResourceUsage) -> Result<(), Outcome> {
        usage.effects = usage.effects.saturating_add(1);
        if let Some(limit) = self.effects {
            if usage.effects > limit {
                return Err(Outcome::BudgetExhausted {
                    dimension: "effects".to_owned(),
                });
            }
        }
        Ok(())
    }
}

struct FastFrame {
    function: usize,
    block: usize,
    ip: usize,
    slots: Vec<Option<Value>>,
    occupied_bits: Vec<u64>,
    iters: Vec<u64>,
}

impl FastFrame {
    #[inline]
    fn prepare(&mut self, function: usize, cf: &CompiledFunction) {
        self.function = function;
        self.block = 0;
        self.ip = 0;
        // Pooled frames always return via `release_all`, so every slot is already
        // `None` and every `occupied_bits` word is already `0`.
        if self.slots.len() < cf.num_slots {
            self.slots.resize(cf.num_slots, None);
        } else {
            self.slots.truncate(cf.num_slots);
        }
        if self.occupied_bits.len() < cf.word_count {
            self.occupied_bits.resize(cf.word_count, 0);
        } else {
            self.occupied_bits.truncate(cf.word_count);
        }
        self.iters.clear();
        self.iters.resize(cf.region_bounds.len(), 0);
    }

    #[inline]
    fn insert_slot(&mut self, accounting: &mut ValueCellAccounting, slot: u32, value: Value) {
        let s = slot as usize;
        let old = &mut self.slots[s];
        accounting.replace(old.as_ref(), &value);
        *old = Some(value);
        self.occupied_bits[s >> 6] |= 1u64 << (s & 63);
    }

    #[inline]
    fn insert_scalar_slot(
        &mut self,
        accounting: &mut ValueCellAccounting,
        slot: u32,
        value: Value,
    ) {
        let s = slot as usize;
        let old = &mut self.slots[s];
        accounting.replace_scalar(old.as_ref());
        *old = Some(value);
        self.occupied_bits[s >> 6] |= 1u64 << (s & 63);
    }

    #[inline]
    fn remove_slot(&mut self, accounting: &mut ValueCellAccounting, slot: u32) {
        let s = slot as usize;
        if let Some(old) = self.slots[s].take() {
            accounting.release(&old);
        }
        self.occupied_bits[s >> 6] &= !(1u64 << (s & 63));
    }

    #[inline]
    fn release_all(&mut self, accounting: &mut ValueCellAccounting) -> u64 {
        let before = accounting.cells();
        for (w, bits) in self.occupied_bits.iter_mut().enumerate() {
            let mut m = *bits;
            *bits = 0;
            while m != 0 {
                let tz = m.trailing_zeros() as usize;
                m &= m - 1;
                let s = (w << 6) + tz;
                if let Some(old) = self.slots[s].take() {
                    accounting.release(&old);
                }
            }
        }
        before.saturating_sub(accounting.cells())
    }

    #[inline]
    fn retain_live_bits(&mut self, accounting: &mut ValueCellAccounting, live: &[u64]) {
        for (w, (occ, &lv)) in self.occupied_bits.iter_mut().zip(live.iter()).enumerate() {
            let mut dead = *occ & !lv;
            if dead == 0 {
                continue;
            }
            *occ &= lv;
            while dead != 0 {
                let tz = dead.trailing_zeros() as usize;
                dead &= dead - 1;
                let s = (w << 6) + tz;
                if let Some(old) = self.slots[s].take() {
                    accounting.release(&old);
                }
            }
        }
    }

    fn to_btree(&self, cf: &CompiledFunction) -> BTreeMap<String, Value> {
        let mut map = BTreeMap::new();
        for (idx, opt) in self.slots.iter().enumerate() {
            if let Some(v) = opt {
                map.insert(cf.slot_names[idx].clone(), v.clone());
            }
        }
        map
    }
}

struct FastCaller {
    frame: FastFrame,
    output: Option<u32>,
}

struct StepProfiler {
    path: String,
    fn_steps: Vec<u64>,
    fn_calls: Vec<u64>,
}

impl StepProfiler {
    fn maybe_new(num_functions: usize) -> Option<Self> {
        let path = std::env::var("MNCS_VM_STEP_PROFILE_REPORT").ok()?;
        if path.is_empty() {
            return None;
        }
        Some(Self {
            path,
            fn_steps: vec![0; num_functions],
            fn_calls: vec![0; num_functions],
        })
    }

    fn write(&self, module: &SsaModule, total_steps: u64) {
        if let Ok(existing) = std::fs::read_to_string(&self.path) {
            if let Ok(prev) = serde_json::from_str::<serde_json::Value>(&existing) {
                if prev
                    .get("total_steps")
                    .and_then(|v| v.as_u64())
                    .is_some_and(|prev_steps| prev_steps > total_steps)
                {
                    return;
                }
            }
        }
        let mut rows: Vec<(usize, u64, u64)> = self
            .fn_steps
            .iter()
            .enumerate()
            .filter(|&(_, &s)| s > 0)
            .map(|(i, &s)| (i, s, self.fn_calls[i]))
            .collect();
        rows.sort_by(|a, b| b.1.cmp(&a.1));
        let top: Vec<serde_json::Value> = rows
            .into_iter()
            .take(80)
            .map(|(idx, steps, calls)| {
                let pct = if total_steps > 0 {
                    (steps as f64) * 100.0 / (total_steps as f64)
                } else {
                    0.0
                };
                serde_json::json!({
                    "function_index": idx,
                    "semantic_identity": module.functions[idx].semantic_identity.0,
                    "steps": steps,
                    "calls": calls,
                    "steps_per_call": if calls > 0 { steps as f64 / calls as f64 } else { 0.0 },
                    "pct_of_total": (pct * 1000.0).round() / 1000.0,
                })
            })
            .collect();
        let doc = serde_json::json!({
            "schema_version": "mncs.vm.step-profile-report/1",
            "total_steps": total_steps,
            "top_functions": top,
        });
        if let Ok(text) = serde_json::to_string_pretty(&doc) {
            let _ = std::fs::write(&self.path, text);
        }
    }
}

#[inline]
fn get_compiled<'a>(
    admitted: &'a Admitted,
    module: &SsaModule,
    function_index: usize,
) -> &'a CompiledFunction {
    admitted.compiled_functions[function_index]
        .get_or_init(|| CompiledFunction::compile(function_index, admitted, module))
}

fn maybe_write_cell_peak_report_fast(
    admitted: &Admitted,
    module: &SsaModule,
    frame: &FastFrame,
    stack: &[FastCaller],
    usage: &ResourceUsage,
    value_cells: &ValueCellAccounting,
    outcome: &Outcome,
) {
    if !matches!(outcome, Outcome::BudgetExhausted { dimension } if dimension == "memory_cells") {
        return;
    }
    let Ok(report_path) = std::env::var("MNCS_VM_CELL_PEAK_REPORT") else {
        return;
    };
    if report_path.is_empty() {
        return;
    }
    let mut owned_maps: Vec<(usize, String, String, usize, BTreeMap<String, Value>)> =
        Vec::with_capacity(stack.len() + 1);
    for (depth, caller) in stack.iter().enumerate() {
        let cf = get_compiled(admitted, module, caller.frame.function);
        let fn_name = module.functions[caller.frame.function]
            .semantic_identity
            .0
            .clone();
        let blk = cf
            .blocks
            .get(caller.frame.block)
            .map(|b| b.identity.clone())
            .unwrap_or_default();
        owned_maps.push((
            depth,
            fn_name,
            blk,
            caller.frame.ip,
            caller.frame.to_btree(cf),
        ));
    }
    let active_cf = get_compiled(admitted, module, frame.function);
    let active_fn = module.functions[frame.function].semantic_identity.0.clone();
    let active_blk = active_cf
        .blocks
        .get(frame.block)
        .map(|b| b.identity.clone())
        .unwrap_or_default();
    let active_inst = module.functions[frame.function]
        .blocks
        .get(frame.block)
        .and_then(|b| b.instructions.get(frame.ip))
        .map(|inst| instruction_tag(&inst.kind))
        .unwrap_or("terminator");
    owned_maps.push((
        stack.len(),
        active_fn.clone(),
        active_blk.clone(),
        frame.ip,
        frame.to_btree(active_cf),
    ));
    let refs: Vec<(usize, String, String, usize, &BTreeMap<String, Value>)> = owned_maps
        .iter()
        .map(|(d, f, b, ip, m)| (*d, f.clone(), b.clone(), *ip, m))
        .collect();
    let analysis = analyze_live_frames(&refs, value_cells);
    let doc = serde_json::json!({
        "schema_version": "mncs.vm.cell-peak-report/1",
        "outcome": outcome,
        "active_location": {
            "function": active_fn,
            "block": active_blk,
            "ip": frame.ip,
            "instruction_tag": active_inst,
        },
        "usage": usage,
        "usage_matches_ledger": usage.memory_cells == value_cells.cells(),
        "analysis": analysis,
    });
    if let Ok(text) = serde_json::to_string_pretty(&doc) {
        let _ = std::fs::write(&report_path, text);
    }
}

fn halt_program(detail: impl Into<String>) -> Outcome {
    Outcome::ProgramFailure {
        mode: "runtime-failure".to_owned(),
        detail: detail.into(),
    }
}

fn enter_block_fast(
    frame: &mut FastFrame,
    cf: &CompiledFunction,
    block: &CompiledBlock,
    env: &FastEnvelope,
) -> Result<(), Outcome> {
    if !block.enter_regions.is_empty() {
        for &ri in block.enter_regions.iter() {
            for &nested in cf.region_nested[ri].iter() {
                frame.iters[nested] = 0;
            }
            let count = frame.iters[ri] + 1;
            frame.iters[ri] = count;
            if count > cf.region_bounds[ri] {
                return Err(Outcome::BudgetExhausted {
                    dimension: "iterations".to_owned(),
                });
            }
        }
    }
    if let Some(limit) = env.iterations {
        if !frame.iters.is_empty() {
            let total: u64 = frame.iters.iter().copied().sum();
            if total > limit {
                return Err(Outcome::BudgetExhausted {
                    dimension: "iterations".to_owned(),
                });
            }
        }
    }
    Ok(())
}

fn bind_entry_fast(
    cf: &CompiledFunction,
    frame: &mut FastFrame,
    arguments: &[Value],
    value_cells: &mut ValueCellAccounting,
    usage: &mut ResourceUsage,
    env: &FastEnvelope,
) -> Result<(), Outcome> {
    if arguments.len() != cf.input_slots.len() {
        return Err(Outcome::InvalidRequest {
            reason: format!(
                "arity mismatch: {} argument(s) for {} input(s)",
                arguments.len(),
                cf.input_slots.len()
            ),
        });
    }
    for ((&slot, ty), value) in cf
        .input_slots
        .iter()
        .zip(cf.input_types.iter())
        .zip(arguments.iter())
    {
        if !value_matches_input(ty, value) {
            return Err(Outcome::InvalidRequest {
                reason: format!("argument does not match input type {}", ty.semantic_name()),
            });
        }
        let previous = value_cells.cells();
        frame.insert_slot(value_cells, slot, value.clone());
        let cells = value_cells.cells().saturating_sub(previous);
        if let Err(outcome) = env.note_cells(usage, cells) {
            frame.remove_slot(value_cells, slot);
            return Err(outcome);
        }
    }
    if cf.blocks.is_empty() {
        return Err(Outcome::InvalidRequest {
            reason: "function has no blocks".to_owned(),
        });
    }
    Ok(())
}

#[inline]
fn bind_entry_fast_owned(
    cf: &CompiledFunction,
    frame: &mut FastFrame,
    arguments: &mut Vec<Value>,
    value_cells: &mut ValueCellAccounting,
    usage: &mut ResourceUsage,
    env: &FastEnvelope,
) -> Result<(), Outcome> {
    // Caller already verified arity and `value_matches_input` for every argument.
    for (&slot, value) in cf.input_slots.iter().zip(arguments.drain(..)) {
        let previous = value_cells.cells();
        frame.insert_slot(value_cells, slot, value);
        let cells = value_cells.cells().saturating_sub(previous);
        if let Err(outcome) = env.note_cells(usage, cells) {
            frame.remove_slot(value_cells, slot);
            return Err(outcome);
        }
    }
    if cf.blocks.is_empty() {
        return Err(Outcome::InvalidRequest {
            reason: "function has no blocks".to_owned(),
        });
    }
    Ok(())
}

fn bind_branch_fast(
    cf: &CompiledFunction,
    frame: &mut FastFrame,
    target_idx: usize,
    args: &[u32],
    scratch: &mut Vec<Value>,
    value_cells: &mut ValueCellAccounting,
    usage: &mut ResourceUsage,
    env: &FastEnvelope,
) -> Result<(), Outcome> {
    let target = &cf.blocks[target_idx];
    if target.param_slots.len() != args.len() {
        return Err(Outcome::InvalidRequest {
            reason: "branch arguments did not match target parameters".to_owned(),
        });
    }
    scratch.clear();
    for (ty, &arg_slot) in target.param_types.iter().zip(args.iter()) {
        let Some(value) = frame.slots[arg_slot as usize].as_ref() else {
            return Err(Outcome::InvalidRequest {
                reason: "branch argument value is unavailable".to_owned(),
            });
        };
        if !value_matches_input(ty, value) {
            return Err(Outcome::InvalidRequest {
                reason: "branch argument does not match parameter type".to_owned(),
            });
        }
        scratch.push(value.clone());
    }
    for (&param_slot, value) in target.param_slots.iter().zip(scratch.drain(..)) {
        let previous = value_cells.cells();
        frame.insert_slot(value_cells, param_slot, value);
        let current = value_cells.cells();
        if current > previous {
            env.note_cells(usage, current - previous)?;
        } else if current < previous {
            usage.release_cells(previous - current);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
pub(crate) fn run_fast(
    admitted: &Admitted,
    module: &SsaModule,
    envelope: &ResourceEnvelope,
    caps: &CapabilityEnv,
    target: CallTarget,
    arguments: Vec<Value>,
) -> EngineResult {
    let env = FastEnvelope::from_envelope(envelope);
    let mut usage = ResourceUsage::default();
    let mut value_cells = ValueCellAccounting::default();
    let mut effects: Vec<EffectObservation> = Vec::new();
    let mut effect_sequence: u64 = 0;
    let mut completed: Vec<Value> = Vec::new();

    let entry = match target {
        CallTarget::ByName { module, name } => admitted.callable_by_name(&module, &name),
        CallTarget::ByFunction { function } => admitted.callable_by_function(&function),
    };
    let Some(callable_index) = entry else {
        return EngineResult {
            outcome: Outcome::InvalidRequest {
                reason: "unknown callable".to_owned(),
            },
            returned: completed,
            usage,
            effects,
        };
    };
    let callable = &admitted.artifact.callables[callable_index];
    let Some(&entry_fn_index) = admitted.execution_functions.get(&callable.function) else {
        return EngineResult {
            outcome: Outcome::InvalidRequest {
                reason: "callable function not in code section".to_owned(),
            },
            returned: completed,
            usage,
            effects,
        };
    };

    if let Err(outcome) = crate::value::validate_entry(module, entry_fn_index, &arguments)
        .and_then(|()| env.enter_call(&mut usage))
    {
        return EngineResult {
            outcome,
            returned: completed,
            usage,
            effects,
        };
    }

    let entry_cf = get_compiled(admitted, module, entry_fn_index);
    let mut frame = FastFrame {
        function: entry_fn_index,
        block: 0,
        ip: 0,
        slots: vec![None; entry_cf.num_slots],
        occupied_bits: vec![0; entry_cf.word_count],
        iters: vec![0; entry_cf.region_bounds.len()],
    };

    if let Err(outcome) = bind_entry_fast(
        entry_cf,
        &mut frame,
        &arguments,
        &mut value_cells,
        &mut usage,
        &env,
    ) {
        let partial = frame.release_all(&mut value_cells);
        usage.release_cells(partial);
        usage.exit_call();
        return EngineResult {
            outcome,
            returned: completed,
            usage,
            effects,
        };
    }

    let mut stack: Vec<FastCaller> = Vec::with_capacity(64);
    let mut frame_pool: Vec<FastFrame> = Vec::with_capacity(64);
    let mut scratch_vals: Vec<Value> = Vec::with_capacity(32);
    let mut profiler = StepProfiler::maybe_new(module.functions.len());
    if let Some(p) = profiler.as_mut() {
        p.fn_calls[entry_fn_index] += 1;
    }

    let mut resumed_mid_block = false;
    let mut cf = entry_cf;
    let outcome = 'drive: loop {
        let fn_idx = frame.function;
        let blk_idx = frame.block;
        let block = &cf.blocks[blk_idx];

        let skip_entry = resumed_mid_block;
        resumed_mid_block = false;
        if !skip_entry {
            if let Err(outcome) = enter_block_fast(&mut frame, cf, block, &env) {
                break 'drive outcome;
            }
        }

        let mut jumped = false;
        let insts = &block.instructions;
        while frame.ip < insts.len() {
            if let Err(outcome) = env.charge_step(&mut usage) {
                break 'drive outcome;
            }
            if let Some(p) = profiler.as_mut() {
                p.fn_steps[fn_idx] += 1;
            }
            let inst = &insts[frame.ip];
            let step_err: Option<Outcome> = match inst {
                CompiledInst::Constant { out, value } => {
                    let Some(produced) = value.as_ref() else {
                        break 'drive Outcome::Unsupported {
                            feature: "constant outside the reference subset".to_owned(),
                        };
                    };
                    if let Some(o) = *out {
                        frame.insert_slot(&mut value_cells, o, produced.clone());
                    }
                    None
                }
                CompiledInst::FloatConstant {
                    out,
                    bits,
                    supported,
                    finite,
                } => {
                    if !*supported {
                        break 'drive Outcome::Unsupported {
                            feature: "float constant outside the binary64 subset".to_owned(),
                        };
                    }
                    if !*finite {
                        break 'drive halt_program("non-finite float constant");
                    }
                    if let Some(o) = *out {
                        frame.insert_scalar_slot(&mut value_cells, o, Value::FloatBits(*bits));
                    }
                    None
                }
                CompiledInst::Integer {
                    out,
                    op,
                    raw_op,
                    operand_type,
                    out_type,
                    intent,
                    supported,
                    min_op,
                    max_op,
                    lhs,
                    rhs,
                } => {
                    if !*supported {
                        break 'drive Outcome::Unsupported {
                            feature: format!("integer operator/intent {raw_op:?}/{intent:?}"),
                        };
                    }
                    let (Some(l_slot), Some(r_slot)) = (*lhs, *rhs) else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "integer operands were unavailable".to_owned(),
                        };
                    };
                    let (Some(lv), Some(rv)) = (
                        frame.slots[l_slot as usize].as_ref(),
                        frame.slots[r_slot as usize].as_ref(),
                    ) else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "integer operands were unavailable".to_owned(),
                        };
                    };
                    let (Value::Integer { value: left, .. }, Value::Integer { value: right, .. }) =
                        (lv, rv)
                    else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "integer operands were not integers".to_owned(),
                        };
                    };
                    if !in_range_bounds(*left, *min_op, *max_op)
                        || !in_range_bounds(*right, *min_op, *max_op)
                    {
                        break 'drive halt_program("integer operand outside declared range");
                    }
                    let (res_val, trapped) = match *op {
                        Some(int_op) => eval_int_fast(
                            int_op,
                            raw_op,
                            *operand_type,
                            *intent,
                            *min_op,
                            *max_op,
                            *left,
                            *right,
                        ),
                        None => (None, false),
                    };
                    let Some(val) = res_val else {
                        if trapped {
                            break 'drive Outcome::Trap {
                                detail: format!("trapping integer {raw_op}"),
                            };
                        }
                        break 'drive halt_program(format!(
                            "integer {raw_op} overflow or no value"
                        ));
                    };
                    if let Some(o) = *out {
                        frame.insert_scalar_slot(
                            &mut value_cells,
                            o,
                            Value::Integer {
                                value: val,
                                bits: u32::from(out_type.bits),
                                signed: out_type.signed,
                            },
                        );
                    }
                    None
                }
                CompiledInst::IntegerCompare {
                    out,
                    pred,
                    raw_pred,
                    min_op,
                    max_op,
                    lhs,
                    rhs,
                    ..
                } => {
                    let (Some(l_slot), Some(r_slot)) = (*lhs, *rhs) else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "integer comparison operands were unavailable".to_owned(),
                        };
                    };
                    let (Some(lv), Some(rv)) = (
                        frame.slots[l_slot as usize].as_ref(),
                        frame.slots[r_slot as usize].as_ref(),
                    ) else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "integer comparison operands were unavailable".to_owned(),
                        };
                    };
                    let (Value::Integer { value: left, .. }, Value::Integer { value: right, .. }) =
                        (lv, rv)
                    else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "integer comparison operands were not integers".to_owned(),
                        };
                    };
                    if !in_range_bounds(*left, *min_op, *max_op)
                        || !in_range_bounds(*right, *min_op, *max_op)
                    {
                        break 'drive halt_program("integer operand outside declared range");
                    }
                    let Some(p) = *pred else {
                        break 'drive Outcome::Unsupported {
                            feature: format!("integer predicate {raw_pred:?}"),
                        };
                    };
                    if let Some(o) = *out {
                        frame.insert_scalar_slot(
                            &mut value_cells,
                            o,
                            Value::Boolean(eval_cmp_i128(p, *left, *right)),
                        );
                    }
                    None
                }
                CompiledInst::Float {
                    out,
                    op,
                    raw_op,
                    lhs,
                    rhs,
                } => {
                    if op.is_none() {
                        break 'drive Outcome::Unsupported {
                            feature: format!("float operator {raw_op:?}"),
                        };
                    }
                    let (Some(l_slot), Some(r_slot)) = (*lhs, *rhs) else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "float operands were unavailable".to_owned(),
                        };
                    };
                    let (Some(lv), Some(rv)) = (
                        frame.slots[l_slot as usize].as_ref(),
                        frame.slots[r_slot as usize].as_ref(),
                    ) else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "float operands were unavailable".to_owned(),
                        };
                    };
                    let (Value::FloatBits(left), Value::FloatBits(right)) = (lv, rv) else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "float operands were not binary64 values".to_owned(),
                        };
                    };
                    let Some(value) = mncs_model::evaluate_float(
                        raw_op,
                        f64::from_bits(*left),
                        f64::from_bits(*right),
                    ) else {
                        break 'drive halt_program(format!(
                            "float {raw_op} trapped on a non-finite input or result"
                        ));
                    };
                    if let Some(o) = *out {
                        frame.insert_scalar_slot(
                            &mut value_cells,
                            o,
                            Value::FloatBits(value.to_bits()),
                        );
                    }
                    None
                }
                CompiledInst::FloatCompare {
                    out,
                    pred,
                    raw_pred,
                    lhs,
                    rhs,
                } => {
                    if pred.is_none() {
                        break 'drive Outcome::Unsupported {
                            feature: format!("float predicate {raw_pred:?}"),
                        };
                    }
                    let (Some(l_slot), Some(r_slot)) = (*lhs, *rhs) else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "float comparison operands were unavailable".to_owned(),
                        };
                    };
                    let (Some(lv), Some(rv)) = (
                        frame.slots[l_slot as usize].as_ref(),
                        frame.slots[r_slot as usize].as_ref(),
                    ) else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "float comparison operands were unavailable".to_owned(),
                        };
                    };
                    let (Value::FloatBits(left), Value::FloatBits(right)) = (lv, rv) else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "float comparison operands were not binary64 values".to_owned(),
                        };
                    };
                    let Some(value) = mncs_model::compare_floats(
                        raw_pred,
                        f64::from_bits(*left),
                        f64::from_bits(*right),
                    ) else {
                        break 'drive halt_program(
                            "float comparison trapped on a non-finite input",
                        );
                    };
                    if let Some(o) = *out {
                        frame.insert_scalar_slot(&mut value_cells, o, Value::Boolean(value));
                    }
                    None
                }
                CompiledInst::FloatIntrinsic {
                    out,
                    func,
                    raw_func,
                    input,
                } => {
                    let Some(fop) = *func else {
                        break 'drive Outcome::Unsupported {
                            feature: format!("unsupported float intrinsic {raw_func:?}"),
                        };
                    };
                    let Some(slot) = *input else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "float intrinsic operand was unavailable or not a float value"
                                .to_owned(),
                        };
                    };
                    let Some(Value::FloatBits(bits)) = frame.slots[slot as usize].as_ref() else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "float intrinsic operand was unavailable or not a float value"
                                .to_owned(),
                        };
                    };
                    let x = f64::from_bits(*bits);
                    if !x.is_finite() {
                        break 'drive halt_program(format!(
                            "float {raw_func} trapped on a non-finite input"
                        ));
                    }
                    let value = match fop {
                        FloatIntrinsicOp::Sin => x.sin(),
                        FloatIntrinsicOp::Cos => x.cos(),
                        FloatIntrinsicOp::Neg => -x,
                    };
                    if !value.is_finite() {
                        break 'drive halt_program(format!(
                            "float {raw_func} trapped on a non-finite result"
                        ));
                    }
                    if let Some(o) = *out {
                        frame.insert_scalar_slot(
                            &mut value_cells,
                            o,
                            Value::FloatBits(value.to_bits()),
                        );
                    }
                    None
                }
                CompiledInst::BooleanOp {
                    out,
                    op,
                    raw_op,
                    lhs,
                    rhs,
                } => {
                    let (Some(l_slot), Some(r_slot)) = (*lhs, *rhs) else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "boolean operands were unavailable".to_owned(),
                        };
                    };
                    let (Some(lv), Some(rv)) = (
                        frame.slots[l_slot as usize].as_ref(),
                        frame.slots[r_slot as usize].as_ref(),
                    ) else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "boolean operands were unavailable".to_owned(),
                        };
                    };
                    let (Value::Boolean(left), Value::Boolean(right)) = (lv, rv) else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "boolean operands were not booleans".to_owned(),
                        };
                    };
                    let res = match *op {
                        Some(BoolOp::And) => *left && *right,
                        Some(BoolOp::Or) => *left || *right,
                        None => {
                            break 'drive Outcome::Unsupported {
                                feature: format!("boolean operator {raw_op:?}"),
                            };
                        }
                    };
                    if let Some(o) = *out {
                        frame.insert_slot(&mut value_cells, o, Value::Boolean(res));
                    }
                    None
                }
                CompiledInst::BooleanCompare {
                    out,
                    pred,
                    raw_pred,
                    lhs,
                    rhs,
                } => {
                    let (Some(l_slot), Some(r_slot)) = (*lhs, *rhs) else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "boolean comparison operands were unavailable".to_owned(),
                        };
                    };
                    let (Some(lv), Some(rv)) = (
                        frame.slots[l_slot as usize].as_ref(),
                        frame.slots[r_slot as usize].as_ref(),
                    ) else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "boolean comparison operands were unavailable".to_owned(),
                        };
                    };
                    let (Value::Boolean(left), Value::Boolean(right)) = (lv, rv) else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "boolean comparison operands were not booleans".to_owned(),
                        };
                    };
                    let res = match *pred {
                        Some(CmpPred::Eq) => left == right,
                        Some(CmpPred::Ne) => left != right,
                        _ => {
                            break 'drive Outcome::Unsupported {
                                feature: format!("boolean predicate {raw_pred:?}"),
                            };
                        }
                    };
                    if let Some(o) = *out {
                        frame.insert_slot(&mut value_cells, o, Value::Boolean(res));
                    }
                    None
                }
                CompiledInst::BooleanNot { out, input } => {
                    let Some(slot) = *input else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "boolean negation requires one operand".to_owned(),
                        };
                    };
                    let Some(Value::Boolean(v)) = frame.slots[slot as usize].as_ref() else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "boolean negation operand was not a boolean".to_owned(),
                        };
                    };
                    let res = !*v;
                    if let Some(o) = *out {
                        frame.insert_slot(&mut value_cells, o, Value::Boolean(res));
                    }
                    None
                }
                CompiledInst::ByteBitwise {
                    out,
                    op,
                    raw_op,
                    lhs,
                    rhs,
                } => {
                    let (Some(l_slot), Some(r_slot)) = (*lhs, *rhs) else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "byte operands were unavailable".to_owned(),
                        };
                    };
                    let (Some(lv), Some(rv)) = (
                        frame.slots[l_slot as usize].as_ref(),
                        frame.slots[r_slot as usize].as_ref(),
                    ) else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "byte operands were unavailable".to_owned(),
                        };
                    };
                    let (Value::Byte(left), Value::Byte(right)) = (lv, rv) else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "byte operands were not bytes".to_owned(),
                        };
                    };
                    let res = match *op {
                        Some(ByteBitOp::And) => left & right,
                        Some(ByteBitOp::Or) => left | right,
                        Some(ByteBitOp::Xor) => left ^ right,
                        None => {
                            break 'drive Outcome::Unsupported {
                                feature: format!("byte operator {raw_op:?}"),
                            };
                        }
                    };
                    if let Some(o) = *out {
                        frame.insert_slot(&mut value_cells, o, Value::Byte(res));
                    }
                    None
                }
                CompiledInst::ByteShift {
                    out,
                    op,
                    raw_op,
                    lhs,
                    rhs,
                } => {
                    let (Some(l_slot), Some(r_slot)) = (*lhs, *rhs) else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "byte shift requires two operands".to_owned(),
                        };
                    };
                    let (Some(Value::Byte(byte)), Some(Value::Integer { value: count, .. })) = (
                        frame.slots[l_slot as usize].as_ref(),
                        frame.slots[r_slot as usize].as_ref(),
                    ) else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "byte shift operands were mistyped".to_owned(),
                        };
                    };
                    if *count < 0 {
                        break 'drive Outcome::Unsupported {
                            feature: "negative byte shift count".to_owned(),
                        };
                    }
                    let c = (*count % 8) as u32;
                    let res = match *op {
                        Some(ByteShiftOp::Shl) => byte.wrapping_shl(c),
                        Some(ByteShiftOp::Shr) => byte.wrapping_shr(c),
                        None => {
                            break 'drive Outcome::Unsupported {
                                feature: format!("byte shift {raw_op:?}"),
                            };
                        }
                    };
                    if let Some(o) = *out {
                        frame.insert_slot(&mut value_cells, o, Value::Byte(res));
                    }
                    None
                }
                CompiledInst::ByteSequenceCompare {
                    out,
                    predicate,
                    lhs,
                    rhs,
                } => {
                    let pair = lhs.zip(*rhs).and_then(|(l, r)| {
                        frame.slots[l as usize]
                            .as_ref()
                            .zip(frame.slots[r as usize].as_ref())
                    });
                    let Some((a, b)) = pair else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "byte sequence comparison operands were unavailable".to_owned(),
                        };
                    };
                    let Some(value) = crate::engine::compare_byte_sequences(predicate, a, b) else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "invalid byte sequence comparison".to_owned(),
                        };
                    };
                    if let Some(o) = *out {
                        frame.insert_slot(&mut value_cells, o, Value::Boolean(value));
                    }
                    None
                }
                CompiledInst::ByteCompare {
                    out,
                    pred,
                    raw_pred,
                    lhs,
                    rhs,
                } => {
                    let (Some(l_slot), Some(r_slot)) = (*lhs, *rhs) else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "byte comparison operands were unavailable".to_owned(),
                        };
                    };
                    let (Some(lv), Some(rv)) = (
                        frame.slots[l_slot as usize].as_ref(),
                        frame.slots[r_slot as usize].as_ref(),
                    ) else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "byte comparison operands were unavailable".to_owned(),
                        };
                    };
                    let (Value::Byte(left), Value::Byte(right)) = (lv, rv) else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "byte comparison operands were not bytes".to_owned(),
                        };
                    };
                    let Some(p) = *pred else {
                        break 'drive Outcome::Unsupported {
                            feature: format!("byte predicate {raw_pred:?}"),
                        };
                    };
                    if let Some(o) = *out {
                        frame.insert_slot(
                            &mut value_cells,
                            o,
                            Value::Boolean(eval_cmp_u8(p, *left, *right)),
                        );
                    }
                    None
                }
                CompiledInst::Select {
                    out,
                    cond,
                    when_true,
                    when_false,
                } => {
                    let (Some(cs), Some(ts), Some(fs)) = (*cond, *when_true, *when_false) else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "selection requires condition and two candidates".to_owned(),
                        };
                    };
                    let Some(Value::Boolean(taken)) = frame.slots[cs as usize].as_ref() else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "selection condition was not a boolean".to_owned(),
                        };
                    };
                    let chosen_slot = if *taken { ts } else { fs };
                    let Some(chosen) = frame.slots[chosen_slot as usize].clone() else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "selection candidate was unavailable".to_owned(),
                        };
                    };
                    if let Some(o) = *out {
                        frame.insert_slot(&mut value_cells, o, chosen);
                    }
                    None
                }
                CompiledInst::RecordConstruct {
                    out,
                    shape,
                    sorted_slots,
                    arity_ok,
                } => {
                    if !*arity_ok {
                        break 'drive Outcome::InvalidRequest {
                            reason: "record construction field count does not match operands"
                                .to_owned(),
                        };
                    }
                    if let (Some(o), Some(shape)) = (*out, shape.as_ref()) {
                        let mut vals = Vec::with_capacity(sorted_slots.len());
                        for &s in sorted_slots.iter() {
                            let Some(v) = frame.slots[s as usize].clone() else {
                                break 'drive Outcome::InvalidRequest {
                                    reason: "record construction operand was unavailable"
                                        .to_owned(),
                                };
                            };
                            vals.push(v);
                        }
                        frame.insert_slot(
                            &mut value_cells,
                            o,
                            Value::Record(Arc::new(RecordStorage {
                                shape: Arc::clone(shape),
                                values: vals.into_boxed_slice(),
                            })),
                        );
                    }
                    None
                }
                CompiledInst::RecordProject {
                    out,
                    input,
                    field,
                    hint_idx,
                } => {
                    let Some(slot) = *input else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "record projection requires one operand".to_owned(),
                        };
                    };
                    let projected = match frame.slots[slot as usize].as_ref() {
                        Some(Value::Record(storage)) => match *hint_idx {
                            Some(h) => storage.field_arc_hint(h, field).cloned(),
                            None => storage.field_arc(field).cloned(),
                        },
                        _ => {
                            break 'drive Outcome::InvalidRequest {
                                reason: "record projection operand is not a record".to_owned(),
                            };
                        }
                    };
                    let Some(val) = projected else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "record has no such field".to_owned(),
                        };
                    };
                    if let Some(o) = *out {
                        frame.insert_slot(&mut value_cells, o, val);
                    }
                    None
                }
                CompiledInst::FiniteConstruct {
                    out,
                    shape,
                    payload_slots,
                    unit_value,
                    arity_ok,
                } => {
                    if !*arity_ok {
                        break 'drive Outcome::InvalidRequest {
                            reason: "finite payload count does not match operands".to_owned(),
                        };
                    }
                    if let Some(o) = *out {
                        if let Some(uv) = unit_value.as_ref() {
                            frame.insert_slot(&mut value_cells, o, uv.clone());
                        } else if let Some(shape) = shape.as_ref() {
                            let mut vals = Vec::with_capacity(payload_slots.len());
                            for &s in payload_slots.iter() {
                                let Some(v) = frame.slots[s as usize].clone() else {
                                    break 'drive Outcome::InvalidRequest {
                                        reason: "finite payload operand was unavailable".to_owned(),
                                    };
                                };
                                vals.push(v);
                            }
                            frame.insert_slot(
                                &mut value_cells,
                                o,
                                Value::Finite(Arc::new(FiniteStorage {
                                    shape: Arc::clone(shape),
                                    values: vals.into_boxed_slice(),
                                })),
                            );
                        }
                    }
                    None
                }
                CompiledInst::FinitePayloadProject {
                    out,
                    input,
                    type_id,
                    variant_id,
                    discriminant,
                    field,
                    hint_idx,
                } => {
                    let Some(slot) = *input else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "payload projection requires one operand".to_owned(),
                        };
                    };
                    let projected = match frame.slots[slot as usize].as_ref() {
                        Some(Value::Finite(storage)) => {
                            if storage.discriminant() != *discriminant
                                || (!Arc::ptr_eq(&storage.shape.type_id, type_id)
                                    && storage.type_id() != type_id.as_ref())
                                || (!Arc::ptr_eq(&storage.shape.variant_id, variant_id)
                                    && storage.variant_id() != variant_id.as_ref())
                            {
                                break 'drive Outcome::InvalidRequest {
                                    reason: "payload projection type/variant mismatch".to_owned(),
                                };
                            }
                            match *hint_idx {
                                Some(h) => storage.field_arc_hint(h, field).cloned(),
                                None => storage.field_arc(field).cloned(),
                            }
                        }
                        _ => {
                            break 'drive Outcome::InvalidRequest {
                                reason: "payload projection operand is not finite".to_owned(),
                            };
                        }
                    };
                    let Some(val) = projected else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "payload field was not carried by the value".to_owned(),
                        };
                    };
                    if let Some(o) = *out {
                        frame.insert_slot(&mut value_cells, o, val);
                    }
                    None
                }
                CompiledInst::FiniteIsVariant {
                    out,
                    input,
                    type_id,
                    variant_id,
                    discriminant,
                } => {
                    let Some(slot) = *input else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "variant test requires one operand".to_owned(),
                        };
                    };
                    let matches = match frame.slots[slot as usize].as_ref() {
                        Some(Value::Finite(storage)) => {
                            storage.discriminant() == *discriminant
                                && (Arc::ptr_eq(&storage.shape.type_id, type_id)
                                    || storage.type_id() == type_id.as_ref())
                                && (Arc::ptr_eq(&storage.shape.variant_id, variant_id)
                                    || storage.variant_id() == variant_id.as_ref())
                        }
                        _ => {
                            break 'drive Outcome::InvalidRequest {
                                reason: "variant test operand is not finite".to_owned(),
                            };
                        }
                    };
                    if let Some(o) = *out {
                        frame.insert_scalar_slot(&mut value_cells, o, Value::Boolean(matches));
                    }
                    None
                }
                CompiledInst::SequenceConstruct {
                    out,
                    slots,
                    arity_ok,
                } => {
                    if !*arity_ok {
                        break 'drive Outcome::InvalidRequest {
                            reason: "sequence element count does not match operands".to_owned(),
                        };
                    }
                    if let Some(o) = *out {
                        let mut elements = Vec::with_capacity(slots.len());
                        for &s in slots.iter() {
                            let Some(v) = frame.slots[s as usize].clone() else {
                                break 'drive Outcome::InvalidRequest {
                                    reason: "sequence operand was unavailable".to_owned(),
                                };
                            };
                            elements.push(v);
                        }
                        frame.insert_slot(
                            &mut value_cells,
                            o,
                            Value::Sequence {
                                elements: Arc::new(elements),
                            },
                        );
                    }
                    None
                }
                CompiledInst::SequenceProject { out, seq, idx } => {
                    let (Some(ss), Some(is)) = (*seq, *idx) else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "sequence projection requires sequence and index".to_owned(),
                        };
                    };
                    let (
                        Some(Value::Sequence { elements }),
                        Some(Value::Integer { value: index, .. }),
                    ) = (
                        frame.slots[ss as usize].as_ref(),
                        frame.slots[is as usize].as_ref(),
                    )
                    else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "sequence projection operands were mistyped".to_owned(),
                        };
                    };
                    if *index < 0 {
                        break 'drive Outcome::InvalidRequest {
                            reason: "sequence projection index is negative".to_owned(),
                        };
                    }
                    let Some(val) = elements.get(*index as usize).cloned() else {
                        break 'drive halt_program("sequence projection index out of bounds");
                    };
                    if let Some(o) = *out {
                        frame.insert_slot(&mut value_cells, o, val);
                    }
                    None
                }
                CompiledInst::SequenceLength { out, seq } => {
                    let Some(ss) = *seq else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "sequence length requires one operand".to_owned(),
                        };
                    };
                    let Some(Value::Sequence { elements }) = frame.slots[ss as usize].as_ref()
                    else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "sequence length operand is not a sequence".to_owned(),
                        };
                    };
                    let len = elements.len() as i128;
                    if let Some(o) = *out {
                        frame.insert_scalar_slot(
                            &mut value_cells,
                            o,
                            Value::Integer {
                                value: len,
                                bits: 64,
                                signed: false,
                            },
                        );
                    }
                    None
                }
                CompiledInst::ViewConstruct {
                    out,
                    capacity,
                    seq,
                    start,
                    end,
                } => {
                    let Some(cap) = *capacity else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "view construction must produce an UpTo-bounded view"
                                .to_owned(),
                        };
                    };
                    let (Some(ss), Some(sts), Some(es)) = (*seq, *start, *end) else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "view construction requires source and range".to_owned(),
                        };
                    };
                    let (
                        Some(Value::Sequence { elements }),
                        Some(Value::Integer { value: st, .. }),
                        Some(Value::Integer { value: en, .. }),
                    ) = (
                        frame.slots[ss as usize].as_ref(),
                        frame.slots[sts as usize].as_ref(),
                        frame.slots[es as usize].as_ref(),
                    )
                    else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "view construction operands were mistyped".to_owned(),
                        };
                    };
                    if *st < 0 || *en < 0 || *en < *st {
                        break 'drive halt_program("view range is not a valid half-open range");
                    }
                    if *en > elements.len() as i128 {
                        break 'drive halt_program("view range end exceeds the source length");
                    }
                    if (*en - *st) > cap as i128 {
                        break 'drive halt_program("view range exceeds the declared view capacity");
                    }
                    let slice = Arc::new(elements[*st as usize..*en as usize].to_vec());
                    if let Some(o) = *out {
                        frame.insert_slot(&mut value_cells, o, Value::Sequence { elements: slice });
                    }
                    None
                }
                CompiledInst::ViewNarrow { out, new_cap, seq } => {
                    let Some(ss) = *seq else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "view narrowing requires one sequence operand".to_owned(),
                        };
                    };
                    let Some(Value::Sequence { elements }) = frame.slots[ss as usize].clone()
                    else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "view narrowing source was unavailable or not a sequence"
                                .to_owned(),
                        };
                    };
                    if elements.len() as u128 > u128::from(*new_cap) {
                        break 'drive halt_program(format!(
                            "view span {} exceeds the narrowed capacity {new_cap}",
                            elements.len()
                        ));
                    }
                    if let Some(o) = *out {
                        frame.insert_slot(&mut value_cells, o, Value::Sequence { elements });
                    }
                    None
                }
                CompiledInst::SequenceReplace {
                    out,
                    capacity,
                    seq,
                    idx,
                    elem,
                } => {
                    let (Some(ss), Some(is), Some(es)) = (*seq, *idx, *elem) else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "sequence replace requires three operands".to_owned(),
                        };
                    };
                    let (
                        Some(Value::Sequence { elements }),
                        Some(Value::Integer { value: index, .. }),
                        Some(element),
                    ) = (
                        frame.slots[ss as usize].as_ref(),
                        frame.slots[is as usize].as_ref(),
                        frame.slots[es as usize].clone(),
                    )
                    else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "sequence replace operands were mistyped".to_owned(),
                        };
                    };
                    if *index < 0 {
                        break 'drive Outcome::InvalidRequest {
                            reason: "sequence replace index is negative".to_owned(),
                        };
                    }
                    if elements.len() > *capacity || *index as usize >= *capacity {
                        break 'drive halt_program("sequence replace outside declared bound");
                    }
                    let mut next = elements.as_ref().clone();
                    if *index as usize >= next.len() {
                        break 'drive halt_program("sequence replace index out of bounds");
                    }
                    next[*index as usize] = element;
                    if let Some(o) = *out {
                        frame.insert_slot(
                            &mut value_cells,
                            o,
                            Value::Sequence {
                                elements: Arc::new(next),
                            },
                        );
                    }
                    None
                }
                CompiledInst::SequenceCopy {
                    out,
                    dst_exact,
                    src_bound,
                    slots,
                } => {
                    let Some(dst_length) = *dst_exact else {
                        break 'drive Outcome::Unsupported {
                            feature: "functional span copy requires an exact-bound destination"
                                .to_owned(),
                        };
                    };
                    let Some([s0, s1, s2, s3, s4]) = *slots else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "span copy requires five operands".to_owned(),
                        };
                    };
                    let (
                        Some(Value::Sequence {
                            elements: destination,
                        }),
                        Some(Value::Integer { value: dst_at, .. }),
                        Some(Value::Sequence { elements: source }),
                        Some(Value::Integer { value: src_at, .. }),
                        Some(Value::Integer { value: len, .. }),
                    ) = (
                        frame.slots[s0 as usize].as_ref(),
                        frame.slots[s1 as usize].as_ref(),
                        frame.slots[s2 as usize].as_ref(),
                        frame.slots[s3 as usize].as_ref(),
                        frame.slots[s4 as usize].as_ref(),
                    )
                    else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "span copy operands were mistyped".to_owned(),
                        };
                    };
                    let source_bound_valid = match src_bound {
                        SequenceBound::Exact(length) => source.len() == *length as usize,
                        _ => source.len() <= src_bound.ceiling() as usize,
                    };
                    if destination.len() != dst_length || !source_bound_valid {
                        break 'drive Outcome::InvalidRequest {
                            reason: "span copy sequence does not match its declared bound"
                                .to_owned(),
                        };
                    }
                    let windows_valid = [*dst_at, *src_at, *len].iter().all(|v| *v >= 0)
                        && (*dst_at as u128) + (*len as u128) <= dst_length as u128
                        && (*src_at as u128) + (*len as u128) <= source.len() as u128;
                    if !windows_valid {
                        break 'drive halt_program(
                            "span copy range exceeds the destination bound or source length",
                        );
                    }
                    let (Ok(dst_start), Ok(src_start), Ok(copy_len)) = (
                        usize::try_from(*dst_at),
                        usize::try_from(*src_at),
                        usize::try_from(*len),
                    ) else {
                        break 'drive halt_program(
                            "span copy range cannot be represented by this runtime",
                        );
                    };
                    let additional_cells = 1u64.saturating_add(destination.len() as u64);
                    if env.memory_cells.is_some_and(|limit| {
                        usage.memory_cells.saturating_add(additional_cells) > limit
                    }) {
                        let Err(outcome) = env.note_cells(&mut usage, additional_cells) else {
                            unreachable!("preflight exceeded the same memory envelope");
                        };
                        break 'drive outcome;
                    }
                    let mut updated = destination.as_ref().clone();
                    updated[dst_start..dst_start + copy_len]
                        .clone_from_slice(&source[src_start..src_start + copy_len]);
                    if let Some(o) = *out {
                        frame.insert_slot(
                            &mut value_cells,
                            o,
                            Value::Sequence {
                                elements: Arc::new(updated),
                            },
                        );
                    }
                    None
                }
                CompiledInst::BoundCheck { out, capacity, idx } => {
                    let Some(is) = *idx else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "bound check requires one operand".to_owned(),
                        };
                    };
                    let Some(Value::Integer { value: index, .. }) =
                        frame.slots[is as usize].as_ref()
                    else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "bound check operand is not an integer".to_owned(),
                        };
                    };
                    let idx_val = *index;
                    if idx_val < 0 || idx_val as usize >= *capacity {
                        break 'drive halt_program("bound check failed");
                    }
                    if let Some(o) = *out {
                        frame.insert_scalar_slot(
                            &mut value_cells,
                            o,
                            Value::Integer {
                                value: idx_val,
                                bits: 64,
                                signed: false,
                            },
                        );
                    }
                    None
                }
                CompiledInst::Convert {
                    out,
                    from,
                    to,
                    input,
                } => {
                    let Some(is) = *input else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "conversion requires one operand".to_owned(),
                        };
                    };
                    let Some(operand) = frame.slots[is as usize].as_ref() else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "conversion operand was unavailable".to_owned(),
                        };
                    };
                    match mncs_model::convert_scalar_value(&to_wire(operand), from, to) {
                        Ok(value) => {
                            if let Some(o) = *out {
                                frame.insert_slot(&mut value_cells, o, from_wire(&value));
                            }
                            None
                        }
                        Err(mncs_model::ExecutionStatus::RuntimeFailure) => {
                            break 'drive halt_program("conversion trapped on out-of-range input");
                        }
                        Err(_) => {
                            break 'drive Outcome::Unsupported {
                                feature: "conversion outside the Language scalar contract"
                                    .to_owned(),
                            };
                        }
                    }
                }
                CompiledInst::Call {
                    out,
                    callee_index,
                    fn_name,
                    required_capabilities,
                    arg_slots,
                    live_after_call_bits,
                } => {
                    for req in required_capabilities.iter() {
                        if !caps.admits(req) {
                            break 'drive Outcome::CapabilityDenied {
                                capability: req.clone(),
                                operation: format!("call {fn_name}"),
                            };
                        }
                    }
                    let Some(callee_idx) = *callee_index else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "call target does not exist".to_owned(),
                        };
                    };
                    let callee_cf = get_compiled(admitted, module, callee_idx);
                    if arg_slots.len() != callee_cf.input_slots.len() {
                        break 'drive Outcome::InvalidRequest {
                            reason: "call arity does not match callee inputs".to_owned(),
                        };
                    }
                    scratch_vals.clear();
                    for (ty, &slot) in callee_cf.input_types.iter().zip(arg_slots.iter()) {
                        let Some(val) = frame.slots[slot as usize].as_ref() else {
                            break 'drive Outcome::InvalidRequest {
                                reason: "call operand was unavailable".to_owned(),
                            };
                        };
                        if !value_matches_input(ty, val) {
                            break 'drive Outcome::InvalidRequest {
                                reason: "call argument does not match input type".to_owned(),
                            };
                        }
                        scratch_vals.push(val.clone());
                    }
                    if let Err(outcome) = env.enter_call(&mut usage) {
                        break 'drive outcome;
                    }
                    let mut next_frame = frame_pool.pop().unwrap_or_else(|| FastFrame {
                        function: callee_idx,
                        block: 0,
                        ip: 0,
                        slots: Vec::with_capacity(callee_cf.num_slots),
                        occupied_bits: Vec::with_capacity(callee_cf.word_count),
                        iters: Vec::with_capacity(callee_cf.region_bounds.len()),
                    });
                    next_frame.prepare(callee_idx, callee_cf);
                    let mut caller_frame = std::mem::replace(&mut frame, next_frame);
                    match bind_entry_fast_owned(
                        callee_cf,
                        &mut frame,
                        &mut scratch_vals,
                        &mut value_cells,
                        &mut usage,
                        &env,
                    ) {
                        Ok(()) => {
                            caller_frame.retain_live_bits(&mut value_cells, live_after_call_bits);
                            stack.push(FastCaller {
                                frame: caller_frame,
                                output: *out,
                            });
                            if let Err(outcome) = env.reconcile(&mut usage, value_cells.cells()) {
                                break 'drive outcome;
                            }
                            if let Err(outcome) = env.charge_step(&mut usage) {
                                break 'drive outcome;
                            }
                            if let Some(p) = profiler.as_mut() {
                                p.fn_steps[callee_idx] += 1;
                                p.fn_calls[callee_idx] += 1;
                            }
                            cf = callee_cf;
                            frame.block = 0;
                            frame.ip = 0;
                            jumped = true;
                            break;
                        }
                        Err(outcome) => {
                            let partial = frame.release_all(&mut value_cells);
                            usage.release_cells(partial);
                            usage.exit_call();
                            let failed_frame = std::mem::replace(&mut frame, caller_frame);
                            frame_pool.push(failed_frame);
                            break 'drive outcome;
                        }
                    }
                }
                CompiledInst::Effect {
                    capabilities,
                    first_capability,
                    effects: eff_list,
                } => {
                    for cap in capabilities.iter() {
                        if !caps.admits(cap) {
                            break 'drive Outcome::CapabilityDenied {
                                capability: cap.clone(),
                                operation: "effect".to_owned(),
                            };
                        }
                    }
                    for eff in eff_list.iter() {
                        effect_sequence += 1;
                        effects.push(EffectObservation {
                            sequence: effect_sequence,
                            request: EffectRequest {
                                capability: first_capability.clone(),
                                operation: format!("effect:{eff}"),
                                inputs: Vec::new(),
                            },
                            outcome_tag: "recorded".to_owned(),
                            response: None,
                        });
                    }
                    None
                }
                CompiledInst::HostCall {
                    capability,
                    operation,
                    expected_arity,
                    arg_slots,
                    out_slots,
                    input_types,
                    output_types,
                } => {
                    let Some(arity) = *expected_arity else {
                        break 'drive Outcome::Unsupported {
                            feature: format!("host operation {operation:?}"),
                        };
                    };
                    if arg_slots.len() != arity {
                        break 'drive Outcome::InvalidRequest {
                            reason: "host call arity does not match operation".to_owned(),
                        };
                    }
                    let mut inputs = Vec::with_capacity(arg_slots.len());
                    for &s in arg_slots.iter() {
                        let Some(v) = frame.slots[s as usize].clone() else {
                            break 'drive Outcome::InvalidRequest {
                                reason: "host call operand was unavailable".to_owned(),
                            };
                        };
                        inputs.push(v);
                    }
                    if let Err(outcome) = env.charge_effect(&mut usage) {
                        break 'drive outcome;
                    }
                    let request = EffectRequest {
                        capability: capability.clone(),
                        operation: operation.clone(),
                        inputs,
                    };
                    match caps.dispatch_typed(&request, input_types) {
                        Ok(response) => {
                            let provider = response.provider.clone();
                            let outputs = response.outputs.clone();
                            if operation == "structured_digest" {
                                let digest_type = BodyType::Sequence {
                                    element: Box::new(BodyType::Byte),
                                    bound: SequenceBound::Exact(32),
                                };
                                if output_types.len() != 1
                                    || output_types[0] != digest_type
                                    || !matches!(
                                        outputs.as_slice(),
                                        [Value::Sequence { elements }]
                                            if elements.len() == 32
                                                && elements.iter().all(|v| matches!(v, Value::Byte(_)))
                                    )
                                {
                                    break 'drive Outcome::ProviderFailure {
                                        provider,
                                        detail: "structured_digest provider returned an invalid typed digest".to_owned(),
                                    };
                                }
                            }
                            if outputs.len() != out_slots.len() {
                                break 'drive Outcome::ProviderFailure {
                                    provider,
                                    detail: "provider output arity mismatch".to_owned(),
                                };
                            }
                            for (output_ty, value) in output_types.iter().zip(outputs.iter()) {
                                if !value_matches_ssa_type(module, output_ty, value) {
                                    break 'drive Outcome::ProviderFailure {
                                        provider,
                                        detail: format!(
                                            "provider output does not match declared SSA type {}",
                                            output_ty.semantic_name()
                                        ),
                                    };
                                }
                            }
                            effect_sequence += 1;
                            effects.push(EffectObservation {
                                sequence: effect_sequence,
                                request,
                                outcome_tag: "completed".to_owned(),
                                response: Some(crate::capability::EffectResponse {
                                    provider,
                                    outputs: outputs.clone(),
                                    note: "provider".to_owned(),
                                }),
                            });
                            for (&o, v) in out_slots.iter().zip(outputs) {
                                frame.insert_slot(&mut value_cells, o, v);
                            }
                            None
                        }
                        Err(outcome) => {
                            effect_sequence += 1;
                            effects.push(EffectObservation {
                                sequence: effect_sequence,
                                request,
                                outcome_tag: outcome.tag().to_owned(),
                                response: None,
                            });
                            break 'drive outcome;
                        }
                    }
                }
                CompiledInst::Unsupported { feature } => {
                    break 'drive Outcome::Unsupported {
                        feature: feature.clone(),
                    };
                }
            };
            if let Some(outcome) = step_err {
                break 'drive outcome;
            }
            if let Err(outcome) = env.reconcile(&mut usage, value_cells.cells()) {
                break 'drive outcome;
            }
            frame.ip += 1;
        }

        if jumped {
            continue;
        }

        if let Err(outcome) = env.charge_step(&mut usage) {
            break 'drive outcome;
        }
        if let Some(p) = profiler.as_mut() {
            p.fn_steps[fn_idx] += 1;
        }

        match &block.terminator {
            CompiledTerm::Return { slots } => {
                if !stack.is_empty() && slots.len() == 1 && cf.output_count == 1 {
                    let s = slots[0] as usize;
                    let Some(ret_val) = frame.slots[s].clone() else {
                        break 'drive Outcome::InvalidRequest {
                            reason: "return referenced an unavailable value".to_owned(),
                        };
                    };
                    usage.exit_call();
                    if let Err(outcome) = env.reconcile(&mut usage, value_cells.cells()) {
                        break 'drive outcome;
                    }
                    let mut caller = stack.pop().expect("non-empty stack");
                    caller.frame.ip += 1;
                    if let Some(out_slot) = caller.output {
                        caller
                            .frame
                            .insert_slot(&mut value_cells, out_slot, ret_val);
                    }
                    frame.release_all(&mut value_cells);
                    let old_frame = std::mem::replace(&mut frame, caller.frame);
                    frame_pool.push(old_frame);
                    cf = get_compiled(admitted, module, frame.function);
                    if let Err(outcome) = env.reconcile(&mut usage, value_cells.cells()) {
                        break 'drive outcome;
                    }
                    resumed_mid_block = true;
                } else {
                    let mut returned = Vec::with_capacity(slots.len());
                    for &s in slots.iter() {
                        let Some(v) = frame.slots[s as usize].clone() else {
                            break 'drive Outcome::InvalidRequest {
                                reason: "return referenced an unavailable value".to_owned(),
                            };
                        };
                        returned.push(v);
                    }
                    if returned.len() != cf.output_count {
                        break 'drive Outcome::InvalidRequest {
                            reason: "return arity does not match function outputs".to_owned(),
                        };
                    }
                    completed = returned;
                    usage.exit_call();
                    if let Err(outcome) = env.reconcile(&mut usage, value_cells.cells()) {
                        break 'drive outcome;
                    }
                    if stack.is_empty() {
                        break 'drive Outcome::Completed;
                    }
                    let mut caller = stack.pop().expect("non-empty stack");
                    if caller.output.is_some() && completed.is_empty() {
                        stack.push(caller);
                        break 'drive Outcome::InvalidRequest {
                            reason: "callee returned no value".to_owned(),
                        };
                    }
                    caller.frame.ip += 1;
                    if let Some(out_slot) = caller.output {
                        if let Some(val) = completed.first().cloned() {
                            caller.frame.insert_slot(&mut value_cells, out_slot, val);
                        }
                    }
                    frame.release_all(&mut value_cells);
                    let old_frame = std::mem::replace(&mut frame, caller.frame);
                    frame_pool.push(old_frame);
                    cf = get_compiled(admitted, module, frame.function);
                    if let Err(outcome) = env.reconcile(&mut usage, value_cells.cells()) {
                        break 'drive outcome;
                    }
                    resumed_mid_block = true;
                    completed.clear();
                }
            }
            CompiledTerm::Branch { target, args } => {
                let target_idx = match target {
                    Ok(idx) => *idx,
                    Err(name) => {
                        break 'drive Outcome::Trap {
                            detail: format!("branch to unknown block {name}"),
                        };
                    }
                };
                if let Err(outcome) = bind_branch_fast(
                    cf,
                    &mut frame,
                    target_idx,
                    args,
                    &mut scratch_vals,
                    &mut value_cells,
                    &mut usage,
                    &env,
                ) {
                    break 'drive outcome;
                }
                if let Err(outcome) = env.reconcile(&mut usage, value_cells.cells()) {
                    break 'drive outcome;
                }
                if let Err(outcome) = env.charge_step(&mut usage) {
                    break 'drive outcome;
                }
                if let Some(p) = profiler.as_mut() {
                    p.fn_steps[fn_idx] += 1;
                }
                frame.retain_live_bits(&mut value_cells, &cf.blocks[target_idx].live_in_bits);
                let _ = env.reconcile(&mut usage, value_cells.cells());
                frame.block = target_idx;
                frame.ip = 0;
            }
            CompiledTerm::ConditionalBranch {
                cond,
                then_target,
                then_args,
                else_target,
                else_args,
            } => {
                let Some(Value::Boolean(taken)) = frame.slots[*cond as usize].as_ref() else {
                    break 'drive Outcome::InvalidRequest {
                        reason: "conditional branch did not receive a boolean value".to_owned(),
                    };
                };
                let (target_res, args) = if *taken {
                    (then_target, then_args)
                } else {
                    (else_target, else_args)
                };
                let target_idx = match target_res {
                    Ok(idx) => *idx,
                    Err(name) => {
                        break 'drive Outcome::Trap {
                            detail: format!("branch to unknown block {name}"),
                        };
                    }
                };
                if let Err(outcome) = bind_branch_fast(
                    cf,
                    &mut frame,
                    target_idx,
                    args,
                    &mut scratch_vals,
                    &mut value_cells,
                    &mut usage,
                    &env,
                ) {
                    break 'drive outcome;
                }
                if let Err(outcome) = env.reconcile(&mut usage, value_cells.cells()) {
                    break 'drive outcome;
                }
                if let Err(outcome) = env.charge_step(&mut usage) {
                    break 'drive outcome;
                }
                if let Some(p) = profiler.as_mut() {
                    p.fn_steps[fn_idx] += 1;
                }
                frame.retain_live_bits(&mut value_cells, &cf.blocks[target_idx].live_in_bits);
                let _ = env.reconcile(&mut usage, value_cells.cells());
                frame.block = target_idx;
                frame.ip = 0;
            }
            CompiledTerm::Failure { mode } => {
                break 'drive Outcome::ProgramFailure {
                    mode: mode.clone(),
                    detail: format!("failure terminator reached in block {}", block.identity),
                };
            }
        }
    };

    maybe_write_cell_peak_report_fast(
        admitted,
        module,
        &frame,
        &stack,
        &usage,
        &value_cells,
        &outcome,
    );
    if let Some(p) = profiler {
        p.write(module, usage.steps);
    }
    usage.exit_call();
    EngineResult {
        outcome,
        returned: completed,
        usage,
        effects,
    }
}
