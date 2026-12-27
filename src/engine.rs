//! Reference execution engine.
//!
//! A small, boring, inspectable interpreter over admitted SSA code.
//! The engine owns runtime mechanics — frames, control, metering,
//! capability dispatch, outcomes — while language-owned meaning
//! (scalar operations, conversions, type shapes) is consumed through public
//! upstream contracts, never redefined.
//!
//! Accounting is VM-defined and stated exactly: one step per
//! executed instruction and one per taken terminator edge. Step
//! counts are evidence of engine work, not host CPU claims and not
//! comparable across engines.
//!
//! Supported subset (everything else is explicit `Unsupported`):
//! Constant, Integer, IntegerCompare, FloatConstant, Float, FloatCompare,
//! BooleanOp, BooleanCompare,
//! BooleanNot, ByteBitwise, ByteShift, ByteCompare, ByteSequenceCompare, Select (scalar),
//! RecordConstruct, RecordProject, FiniteConstruct,
//! FinitePayloadProject, FiniteIsVariant, SequenceConstruct,
//! SequenceProject, SequenceLength, SequenceReplace, SequenceCopy,
//! ViewConstruct, ViewNarrow, BoundCheck, Convert (integer/boolean/byte/float scalar edges), Call, Effect
//! (recorded), HostCall (provider-dispatched), Return, Branch,
//! ConditionalBranch, Failure. RuntimeCheck remains unsupported
//! (upstream as well). FloatIntrinsic supports `sin`, `cos`, and `neg`.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use mncs_model::{
    ArithmeticIntent, BodyType, IntegerOperation, IntegerType, SemanticId, SsaInstruction,
    SsaInstructionKind, SsaModule, SsaTerminator,
};

use crate::admit::Admitted;
use crate::capability::{CapabilityEnv, EffectRequest};
use crate::debug::{DebugDriver, DriveExit, StopReason, SuspendRequest};
use crate::evidence::EffectObservation;
use crate::outcome::Outcome;
use crate::resource::{ResourceEnvelope, ResourceUsage};
use crate::value::{from_wire, to_wire, value_matches_ssa_type, Value, ValueCellAccounting};

/// How the caller names the entry callable.
#[derive(Debug, Clone)]
pub enum CallTarget {
    ByName { module: String, name: String },
    ByFunction { function: String },
}

/// Engine product for one call.
#[derive(Debug, Clone)]
pub struct EngineResult {
    pub outcome: Outcome,
    pub returned: Vec<Value>,
    pub usage: ResourceUsage,
    pub effects: Vec<EffectObservation>,
}

/// One live frame.
pub(crate) struct Frame {
    pub function: usize,
    pub values: BTreeMap<String, Value>,
    pub block: String,
    pub iters: BTreeMap<String, u64>,
    pub ip: usize,
    /// Frame sequence within the execution (entry frame is 0).
    /// Stable for the frame's lifetime; used for value identity.
    pub seq: u64,
}

impl Frame {
    fn insert_value(
        &mut self,
        accounting: &mut ValueCellAccounting,
        identity: String,
        value: Value,
    ) {
        accounting.acquire(&value);
        if let Some(old) = self.values.insert(identity, value) {
            accounting.release(&old);
        }
    }

    fn remove_value(
        &mut self,
        accounting: &mut ValueCellAccounting,
        identity: &str,
    ) -> Option<Value> {
        let old = self.values.remove(identity)?;
        accounting.release(&old);
        Some(old)
    }

    fn release_values(&self, accounting: &mut ValueCellAccounting) {
        for value in self.values.values() {
            accounting.release(value);
        }
    }

    fn retain_live(&mut self, accounting: &mut ValueCellAccounting, live: &HashSet<String>) {
        if self.values.keys().all(|key| live.contains(key.as_str())) {
            return;
        }
        let dead: Vec<String> = self
            .values
            .keys()
            .filter(|key| !live.contains(key.as_str()))
            .cloned()
            .collect();
        for key in dead {
            self.remove_value(accounting, &key);
        }
    }
}

/// Exact backward SSA liveness for one function, used during unobserved
/// execution to release dead bindings at block transitions and call sites.
struct FunctionLiveness {
    live_in: HashMap<String, HashSet<String>>,
    live_after_call: HashMap<(String, usize), HashSet<String>>,
}

impl FunctionLiveness {
    fn compute(function: &mncs_model::SsaFunction) -> Self {
        let mut live_in: HashMap<String, HashSet<String>> = function
            .blocks
            .iter()
            .map(|block| (block.identity.0.clone(), HashSet::new()))
            .collect();
        let block_params: HashMap<&str, HashSet<&str>> = function
            .blocks
            .iter()
            .map(|block| {
                (
                    block.identity.0.as_str(),
                    block
                        .parameters
                        .iter()
                        .map(|param| param.identity.0.as_str())
                        .collect(),
                )
            })
            .collect();

        let mut changed = true;
        while changed {
            changed = false;
            for block in function.blocks.iter().rev() {
                let mut live = HashSet::new();
                match &block.terminator {
                    SsaTerminator::Branch { target, arguments } => {
                        if let Some(succ_live) = live_in.get(&target.0) {
                            let params = block_params.get(target.0.as_str());
                            for id in succ_live {
                                if !params.is_some_and(|set| set.contains(id.as_str())) {
                                    live.insert(id.clone());
                                }
                            }
                        }
                        for arg in arguments {
                            live.insert(arg.0.clone());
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
                            if let Some(succ_live) = live_in.get(&target.0) {
                                let params = block_params.get(target.0.as_str());
                                for id in succ_live {
                                    if !params.is_some_and(|set| set.contains(id.as_str())) {
                                        live.insert(id.clone());
                                    }
                                }
                            }
                            for arg in arguments {
                                live.insert(arg.0.clone());
                            }
                        }
                        live.insert(condition.0.clone());
                    }
                    SsaTerminator::Return { values } => {
                        for val in values {
                            live.insert(val.0.clone());
                        }
                    }
                    SsaTerminator::Failure { .. } => {}
                }
                for instruction in block.instructions.iter().rev() {
                    for output in &instruction.outputs {
                        live.remove(&output.identity.0);
                    }
                    for input in &instruction.inputs {
                        live.insert(input.0.clone());
                    }
                }
                let entry = live_in
                    .get_mut(&block.identity.0)
                    .expect("block entry exists");
                if *entry != live {
                    *entry = live;
                    changed = true;
                }
            }
        }

        let mut live_after_call = HashMap::new();
        for block in &function.blocks {
            let mut live = HashSet::new();
            match &block.terminator {
                SsaTerminator::Branch { target, arguments } => {
                    if let Some(succ_live) = live_in.get(&target.0) {
                        let params = block_params.get(target.0.as_str());
                        for id in succ_live {
                            if !params.is_some_and(|set| set.contains(id.as_str())) {
                                live.insert(id.clone());
                            }
                        }
                    }
                    for arg in arguments {
                        live.insert(arg.0.clone());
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
                        if let Some(succ_live) = live_in.get(&target.0) {
                            let params = block_params.get(target.0.as_str());
                            for id in succ_live {
                                if !params.is_some_and(|set| set.contains(id.as_str())) {
                                    live.insert(id.clone());
                                }
                            }
                        }
                        for arg in arguments {
                            live.insert(arg.0.clone());
                        }
                    }
                    live.insert(condition.0.clone());
                }
                SsaTerminator::Return { values } => {
                    for val in values {
                        live.insert(val.0.clone());
                    }
                }
                SsaTerminator::Failure { .. } => {}
            }
            for (ip, instruction) in block.instructions.iter().enumerate().rev() {
                for output in &instruction.outputs {
                    live.remove(&output.identity.0);
                }
                if matches!(instruction.kind, SsaInstructionKind::Call { .. }) {
                    live_after_call.insert((block.identity.0.clone(), ip), live.clone());
                }
                for input in &instruction.inputs {
                    live.insert(input.0.clone());
                }
            }
        }

        Self {
            live_in,
            live_after_call,
        }
    }
}

/// A pushed caller awaiting a callee return.
pub(crate) struct Caller {
    pub frame: Frame,
    pub output: Option<String>,
}

/// Mutable per-run state, split from [`Engine`] so SSA borrows and
/// state borrows never conflict.
pub(crate) struct State {
    pub usage: ResourceUsage,
    pub value_cells: ValueCellAccounting,
    pub effects: Vec<EffectObservation>,
    pub effect_sequence: u64,
    pub completed: Vec<Value>,
    next_frame_seq: u64,
}

impl State {
    fn new() -> Self {
        Self {
            usage: ResourceUsage::default(),
            value_cells: ValueCellAccounting::default(),
            effects: Vec::new(),
            effect_sequence: 0,
            completed: Vec::new(),
            next_frame_seq: 1,
        }
    }

    fn alloc_frame_seq(&mut self) -> u64 {
        let seq = self.next_frame_seq;
        self.next_frame_seq = self.next_frame_seq.saturating_add(1);
        seq
    }
}

/// Everything the drive loop mutates. Plain data, so a debugged run
/// can suspend (return it to the holder) and resume (drive it again)
/// without re-execution or interpreter duplication.
pub(crate) struct LiveParts {
    pub state: State,
    pub frame: Frame,
    pub stack: Vec<Caller>,
}

pub struct Engine<'a> {
    admitted: &'a Admitted,
    module: &'a SsaModule,
    functions: &'a BTreeMap<String, usize>,
    blocks: &'a [BTreeMap<String, usize>],
    liveness: RefCell<HashMap<usize, FunctionLiveness>>,
    envelope: ResourceEnvelope,
    caps: &'a CapabilityEnv,
}

impl<'a> Engine<'a> {
    pub fn new(
        admitted: &'a Admitted,
        envelope: ResourceEnvelope,
        caps: &'a CapabilityEnv,
    ) -> Option<Self> {
        let module = admitted.ssa_module()?;
        Some(Self {
            admitted,
            module,
            functions: &admitted.execution_functions,
            blocks: &admitted.execution_blocks,
            liveness: RefCell::new(HashMap::new()),
            envelope,
            caps,
        })
    }

    fn ensure_liveness(&self, function_index: usize) {
        let mut cache = self.liveness.borrow_mut();
        cache
            .entry(function_index)
            .or_insert_with(|| FunctionLiveness::compute(&self.module.functions[function_index]));
    }

    fn release_dead_at_block_entry(&self, state: &mut State, frame: &mut Frame, target: &str) {
        self.ensure_liveness(frame.function);
        let cache = self.liveness.borrow();
        if let Some(live) = cache
            .get(&frame.function)
            .and_then(|info| info.live_in.get(target))
        {
            frame.retain_live(&mut state.value_cells, live);
        }
    }

    fn release_dead_after_call(&self, state: &mut State, caller_frame: &mut Frame) {
        self.ensure_liveness(caller_frame.function);
        let cache = self.liveness.borrow();
        if let Some(live) = cache.get(&caller_frame.function).and_then(|info| {
            info.live_after_call
                .get(&(caller_frame.block.clone(), caller_frame.ip))
        }) {
            caller_frame.retain_live(&mut state.value_cells, live);
        }
    }

    /// Function index for a callable identity (function or semantic).
    pub(crate) fn function_index(&self, function: &str) -> Option<usize> {
        self.functions.get(function).copied()
    }

    pub fn run(self, target: CallTarget, arguments: Vec<Value>) -> EngineResult {
        if std::env::var_os("MNCS_VM_REFERENCE_ENGINE").is_none() {
            return crate::fast_engine::run_fast(
                self.admitted,
                self.module,
                &self.envelope,
                self.caps,
                target,
                arguments,
            );
        }
        self.run_reference(target, arguments)
    }

    pub fn run_reference(self, target: CallTarget, arguments: Vec<Value>) -> EngineResult {
        let finish = |state: &State, outcome: Outcome| EngineResult {
            outcome,
            returned: state.completed.clone(),
            usage: state.usage.clone(),
            effects: state.effects.clone(),
        };
        let entry = match target {
            CallTarget::ByName { module, name } => self.admitted.callable_by_name(&module, &name),
            CallTarget::ByFunction { function } => self.admitted.callable_by_function(&function),
        };
        let empty = State::new();
        let Some(callable_index) = entry else {
            return finish(
                &empty,
                Outcome::InvalidRequest {
                    reason: "unknown callable".to_owned(),
                },
            );
        };
        let callable = &self.admitted.artifact.callables[callable_index];
        let Some(&function_index) = self.functions.get(&callable.function) else {
            return finish(
                &empty,
                Outcome::InvalidRequest {
                    reason: "callable function not in code section".to_owned(),
                },
            );
        };
        let (mut parts, begun) = self.begin(function_index, arguments);
        if let Err(outcome) = begun {
            return finish(&parts.state, outcome);
        }
        let outcome = match self.drive(&mut parts, None) {
            DriveExit::Finished(outcome) => outcome,
            DriveExit::Suspended(_) => Outcome::Trap {
                detail: "suspend without debugger".to_owned(),
            },
        };
        parts.state.usage.exit_call();
        finish(&parts.state, outcome)
    }

    /// Begin one call: entry frame plus bound arguments. Shared by
    /// one-shot and debug entry so both bind identically. Always
    /// returns the parts (partial on error) so usage accounting for
    /// failed entry matches one-shot behavior exactly.
    pub(crate) fn begin(
        &self,
        function_index: usize,
        arguments: Vec<Value>,
    ) -> (LiveParts, Result<(), Outcome>) {
        let mut parts = LiveParts {
            state: State::new(),
            frame: Frame {
                function: function_index,
                values: BTreeMap::new(),
                block: String::new(),
                iters: BTreeMap::new(),
                ip: 0,
                seq: 0,
            },
            stack: Vec::new(),
        };
        if let Err(outcome) = crate::value::validate_entry(self.module, function_index, &arguments)
        {
            return (parts, Err(outcome));
        }
        if let Err(outcome) = parts.state.usage.enter_call(&self.envelope) {
            return (parts, Err(outcome));
        }
        match self.bind_entry(
            &mut parts.state,
            function_index,
            &mut parts.frame,
            arguments,
            true,
        ) {
            Ok(entry_block) => {
                parts.frame.block = entry_block;
                (parts, Ok(()))
            }
            Err(outcome) => {
                let partial = Self::release_frame_values(&mut parts.state, &parts.frame);
                parts.state.usage.release_cells(partial);
                parts.state.usage.exit_call();
                (parts, Err(outcome))
            }
        }
    }

    fn release_frame_values(state: &mut State, frame: &Frame) -> u64 {
        let before = state.value_cells.cells();
        frame.release_values(&mut state.value_cells);
        before.saturating_sub(state.value_cells.cells())
    }

    /// Reconcile aggregate storage after an instruction changes its
    /// frame bindings. Shared Arc payloads are charged once across all
    /// live frames and bindings.
    fn reconcile_value_cells(
        &self,
        state: &mut State,
        _previous_values: u64,
        _previous_usage: u64,
    ) -> Result<(), Outcome> {
        let current = state.value_cells.cells();
        if current > state.usage.memory_cells {
            state
                .usage
                .note_cells(current - state.usage.memory_cells, &self.envelope)?;
        } else if current < state.usage.memory_cells {
            state
                .usage
                .release_cells(state.usage.memory_cells - current);
        }
        Ok(())
    }

    /// Bind entry arguments to function inputs by position with arity
    /// and coarse type checks. Returns the entry block identity.
    fn bind_entry(
        &self,
        state: &mut State,
        function_index: usize,
        frame: &mut Frame,
        arguments: Vec<Value>,
        meter_each_argument: bool,
    ) -> Result<String, Outcome> {
        let function = &self.module.functions[function_index];
        if arguments.len() != function.inputs.len() {
            return Err(Outcome::InvalidRequest {
                reason: format!(
                    "arity mismatch: {} argument(s) for {} input(s)",
                    arguments.len(),
                    function.inputs.len()
                ),
            });
        }
        for (input, value) in function.inputs.iter().zip(arguments) {
            if !value_matches_input(&input.ty, &value) {
                return Err(Outcome::InvalidRequest {
                    reason: format!(
                        "argument does not match input type {}",
                        input.ty.semantic_name()
                    ),
                });
            }
            let previous = state.value_cells.cells();
            frame.insert_value(&mut state.value_cells, input.identity.0.clone(), value);
            if meter_each_argument {
                let cells = state.value_cells.cells().saturating_sub(previous);
                if let Err(outcome) = state.usage.note_cells(cells, &self.envelope) {
                    frame.remove_value(&mut state.value_cells, &input.identity.0);
                    return Err(outcome);
                }
            }
        }
        function
            .blocks
            .first()
            .map(|block| block.identity.0.clone())
            .ok_or_else(|| Outcome::InvalidRequest {
                reason: "function has no blocks".to_owned(),
            })
    }

    /// Bind branch arguments to a target block's parameters.
    fn bind_branch(
        &self,
        state: &mut State,
        frame: &mut Frame,
        target: &str,
        arguments: &[String],
    ) -> Result<(), Outcome> {
        let function = &self.module.functions[frame.function];
        let Some(&block_index) = self.blocks[frame.function].get(target) else {
            return Err(Outcome::Trap {
                detail: format!("branch to unknown block {target}"),
            });
        };
        let params = &function.blocks[block_index].parameters;
        if params.len() != arguments.len() {
            return Err(Outcome::InvalidRequest {
                reason: "branch arguments did not match target parameters".to_owned(),
            });
        }
        let mut bound = Vec::with_capacity(params.len());
        for (param, name) in params.iter().zip(arguments.iter()) {
            let Some(value) = frame.values.get(name).cloned() else {
                return Err(Outcome::InvalidRequest {
                    reason: "branch argument value is unavailable".to_owned(),
                });
            };
            if !value_matches_input(&param.ty, &value) {
                return Err(Outcome::InvalidRequest {
                    reason: "branch argument does not match parameter type".to_owned(),
                });
            }
            bound.push((param.identity.0.clone(), value));
        }
        for (identity, value) in bound {
            let previous = state.value_cells.cells();
            frame.insert_value(&mut state.value_cells, identity, value);
            let current = state.value_cells.cells();
            if current > previous {
                state.usage.note_cells(current - previous, &self.envelope)?;
            } else if current < previous {
                state.usage.release_cells(previous - current);
            }
        }
        Ok(())
    }

    /// Main loop over an explicit frame stack. Calls push, returns pop.
    /// With a debugger attached, matched safe points return
    /// [`DriveExit::Suspended`] instead of continuing; the holder
    /// resumes with the same parts, so suspension never re-executes.
    /// Without a debugger the hooks compile to no-ops and behavior is
    /// exactly the one-shot path.
    #[allow(clippy::ptr_arg, clippy::too_many_lines)]
    pub(crate) fn drive(
        &self,
        parts: &mut LiveParts,
        mut dbg: Option<&mut DebugDriver>,
    ) -> DriveExit {
        // Set when a callee return resumes the caller mid-block: the
        // block was already entered, so the next loop pass must not
        // run entry accounting (or eventing) for it again.
        let mut resumed_mid_block = false;
        loop {
            let function_index = parts.frame.function;
            let depth = parts.stack.len();
            let Some(&block_index) = self.blocks[function_index].get(&parts.frame.block) else {
                return self.terminal(
                    parts,
                    dbg,
                    Outcome::Trap {
                        detail: format!("unknown block {}", parts.frame.block),
                    },
                );
            };
            let block_id = &self.module.functions[function_index].blocks[block_index]
                .identity
                .0;
            // A function-entry suspension already ran block entry for
            // the callee entry block; the resumed loop skips it once
            // so iteration accounting and events run exactly once.
            // A callee return likewise resumes mid-block: entry
            // accounting must not run again for the resumed block.
            let prefetched = dbg
                .as_deref_mut()
                .is_some_and(|driver| driver.take_block_prefetched());
            let skip_entry = prefetched || resumed_mid_block;
            resumed_mid_block = false;
            if !skip_entry {
                if let Err(outcome) = self.enter_block(&mut parts.frame, function_index, &block_id)
                {
                    return self.terminal(parts, dbg, outcome);
                }
                if let Some(driver) = dbg.as_deref_mut() {
                    driver.note_block_enter(depth, &block_id);
                }
            }
            let block = &self.module.functions[function_index].blocks[block_index];
            let mut jumped = false;
            while parts.frame.ip < block.instructions.len() {
                let instruction = &block.instructions[parts.frame.ip];
                if let Some(driver) = dbg.as_deref_mut() {
                    let reasons = driver.before_operation(
                        parts.frame.seq,
                        depth,
                        parts.frame.ip,
                        function_index,
                        &block_id,
                        instruction,
                        &parts.frame.values,
                    );
                    if !reasons.is_empty() {
                        let kinds = DebugDriver::suspend_kinds("operation", &reasons);
                        let safe_point = driver.operation_safe_point(
                            parts.frame.seq,
                            depth,
                            parts.state.usage.steps,
                        );
                        return DriveExit::Suspended(Box::new(SuspendRequest {
                            reasons,
                            safe_point,
                            position: (parts.frame.seq, parts.frame.block.clone(), parts.frame.ip),
                            kinds,
                            pending_terminal: None,
                        }));
                    }
                }
                if let Err(outcome) = parts.state.usage.charge_step(&self.envelope) {
                    return self.terminal(parts, dbg, outcome);
                }
                let value_cells_before = parts.state.value_cells.cells();
                let memory_cells_before = parts.state.usage.memory_cells;
                let instruction_step = self.step_instruction(
                    &mut parts.state,
                    &mut parts.frame,
                    &mut parts.stack,
                    instruction,
                    dbg.as_deref_mut(),
                );
                if let Err(outcome) = self.reconcile_value_cells(
                    &mut parts.state,
                    value_cells_before,
                    memory_cells_before,
                ) {
                    return self.terminal(parts, dbg, outcome);
                }
                match instruction_step {
                    Step::Continue => {
                        if let Some(driver) = dbg.as_deref_mut() {
                            driver.after_operation(
                                parts.frame.seq,
                                depth,
                                &block_id,
                                instruction,
                                &parts.frame.values,
                            );
                        }
                        parts.frame.ip += 1;
                    }
                    Step::Jump(target) => {
                        // Instruction-level jumps come only from Call:
                        // the frame already switched to the callee.
                        if matches!(
                            instruction.kind,
                            mncs_model::SsaInstructionKind::Call { .. }
                        ) {
                            if let Some(driver) = dbg.as_deref_mut() {
                                let callee_seq = parts.frame.seq;
                                let callee_function = parts.frame.function;
                                let new_depth = parts.stack.len();
                                let arguments: Vec<(String, Value)> = parts
                                    .frame
                                    .values
                                    .iter()
                                    .map(|(binding, value)| (binding.clone(), value.clone()))
                                    .collect();
                                driver.note_call_enter(
                                    &instruction.identity.0,
                                    callee_function,
                                    callee_seq,
                                    new_depth,
                                    &arguments,
                                );
                                let mut entry_reasons =
                                    driver.evaluate_function_entry(callee_function);
                                // Merge the callee's first-operation
                                // reasons so entry suspends once.
                                let first = self.module.functions[callee_function]
                                    .blocks
                                    .first()
                                    .and_then(|entry| entry.instructions.first());
                                if let Some(first) = first {
                                    if driver.stop_arrived(callee_seq, &target, 0, "operation") {
                                        entry_reasons.extend(
                                            driver.evaluate_stops_for_instruction(new_depth, first),
                                        );
                                        if matches!(
                                            first.kind,
                                            mncs_model::SsaInstructionKind::HostCall { .. }
                                        ) {
                                            entry_reasons.extend(driver.effect_before_reasons());
                                        }
                                    }
                                }
                                if !entry_reasons.is_empty() {
                                    if let Err(outcome) =
                                        parts.state.usage.charge_step(&self.envelope)
                                    {
                                        return self.terminal(parts, dbg, outcome);
                                    }
                                    parts.frame.block = target.clone();
                                    parts.frame.ip = 0;
                                    if let Err(outcome) =
                                        self.enter_block(&mut parts.frame, callee_function, &target)
                                    {
                                        return self.terminal(parts, dbg, outcome);
                                    }
                                    driver.note_block_enter(new_depth, &target);
                                    // Suspend with the jump applied and
                                    // the block entered: resume skips
                                    // entry once and executes the
                                    // first operation.
                                    driver.note_function_entry_position(
                                        callee_function,
                                        &target,
                                        first.map(|instruction| {
                                            (
                                                instruction.identity.0.clone(),
                                                instruction
                                                    .semantic_identity
                                                    .as_ref()
                                                    .map(|id| id.0.clone()),
                                            )
                                        }),
                                    );
                                    driver.set_block_prefetched();
                                    let kinds =
                                        DebugDriver::suspend_kinds("operation", &entry_reasons);
                                    let safe_point = driver.operation_safe_point(
                                        callee_seq,
                                        new_depth,
                                        parts.state.usage.steps,
                                    );
                                    return DriveExit::Suspended(Box::new(SuspendRequest {
                                        reasons: entry_reasons,
                                        safe_point,
                                        position: (callee_seq, target, 0),
                                        kinds,
                                        pending_terminal: None,
                                    }));
                                }
                            }
                        }
                        if let Err(outcome) = parts.state.usage.charge_step(&self.envelope) {
                            return self.terminal(parts, dbg, outcome);
                        }
                        parts.frame.block = target;
                        parts.frame.ip = 0;
                        jumped = true;
                        break;
                    }
                    Step::Suspend(kind) => {
                        return self.suspend_effect(parts, dbg, instruction, kind);
                    }
                    Step::Halt(outcome) => return self.terminal(parts, dbg, outcome),
                }
            }
            if jumped {
                continue;
            }
            if let Err(outcome) = parts.state.usage.charge_step(&self.envelope) {
                return self.terminal(parts, dbg, outcome);
            }
            let terminator = &block.terminator;
            let value_cells_before = parts.state.value_cells.cells();
            let memory_cells_before = parts.state.usage.memory_cells;
            let terminator_step = self.step_terminator(
                &mut parts.state,
                &mut parts.frame,
                &mut parts.stack,
                function_index,
                &block_id,
                terminator,
            );
            if let Err(outcome) = self.reconcile_value_cells(
                &mut parts.state,
                value_cells_before,
                memory_cells_before,
            ) {
                return self.terminal(parts, dbg, outcome);
            }
            match terminator_step {
                Step::Continue => {
                    // Return unwound one frame: resume the caller frame.
                    let Some(caller) = parts.stack.pop() else {
                        return self.terminal(
                            parts,
                            dbg,
                            Outcome::Trap {
                                detail: "return stack underflow".to_owned(),
                            },
                        );
                    };
                    if let Some(driver) = dbg.as_deref_mut() {
                        // Capture returned values from the callee frame
                        // before it is dropped.
                        let returned: Vec<(String, Value)> = match terminator {
                            SsaTerminator::Return { values } => values
                                .iter()
                                .filter_map(|name| {
                                    parts
                                        .frame
                                        .values
                                        .get(&name.0)
                                        .map(|value| (name.0.clone(), value.clone()))
                                })
                                .collect(),
                            _ => Vec::new(),
                        };
                        driver.note_return(parts.frame.seq, &returned, "returned");
                    }
                    if caller.output.is_some() && parts.state.completed.is_empty() {
                        parts.stack.push(caller);
                        return self.terminal(
                            parts,
                            dbg,
                            Outcome::InvalidRequest {
                                reason: "callee returned no value".to_owned(),
                            },
                        );
                    }
                    // Transfer a returned value into the caller while
                    // the callee still roots its aggregate payload. The
                    // shared storage ledger then keeps the payload
                    // charged as ownership crosses the frame boundary.
                    let value_cells_before_transfer = parts.state.value_cells.cells();
                    let memory_cells_before_transfer = parts.state.usage.memory_cells;
                    let mut caller = caller;
                    let caller_block = caller.frame.block.clone();
                    let caller_ip = caller.frame.ip;
                    caller.frame.ip += 1;
                    if let Some(output) = caller.output {
                        if let Some(value) = parts.state.completed.first().cloned() {
                            caller
                                .frame
                                .insert_value(&mut parts.state.value_cells, output, value);
                        }
                    }
                    Self::release_frame_values(&mut parts.state, &parts.frame);
                    parts.frame = caller.frame;
                    if let Err(outcome) = self.reconcile_value_cells(
                        &mut parts.state,
                        value_cells_before_transfer,
                        memory_cells_before_transfer,
                    ) {
                        return self.terminal(parts, dbg, outcome);
                    }
                    // Resuming the caller mid-block: skip entry
                    // accounting once at the loop top.
                    resumed_mid_block = true;
                    if let Some(driver) = dbg.as_deref_mut() {
                        // The call's result lands now: emit its
                        // operation_result so every operation_enter
                        // pairs with exactly one result.
                        let call_instruction = self.module.functions[parts.frame.function]
                            .blocks
                            .iter()
                            .find(|block| block.identity.0 == caller_block)
                            .and_then(|block| block.instructions.get(caller_ip));
                        if let Some(call_instruction) = call_instruction {
                            let call_depth = parts.stack.len();
                            driver.after_operation(
                                parts.frame.seq,
                                call_depth,
                                &caller_block,
                                call_instruction,
                                &parts.frame.values,
                            );
                        }
                    }
                    parts.state.completed.clear();
                }
                Step::Jump(target) => {
                    if let Err(outcome) = parts.state.usage.charge_step(&self.envelope) {
                        return self.terminal(parts, dbg, outcome);
                    }
                    if dbg.is_none() {
                        let value_cells_before = parts.state.value_cells.cells();
                        let memory_cells_before = parts.state.usage.memory_cells;
                        self.release_dead_at_block_entry(
                            &mut parts.state,
                            &mut parts.frame,
                            &target,
                        );
                        let _ = self.reconcile_value_cells(
                            &mut parts.state,
                            value_cells_before,
                            memory_cells_before,
                        );
                    }
                    parts.frame.block = target;
                    parts.frame.ip = 0;
                }
                Step::Suspend(_) => {
                    // Terminators never suspend; the arm exists so the
                    // shared Step type stays total.
                    return self.terminal(
                        parts,
                        dbg,
                        Outcome::Trap {
                            detail: "terminator suspended".to_owned(),
                        },
                    );
                }
                Step::Halt(outcome) => return self.terminal(parts, dbg, outcome),
            }
        }
    }

    /// Suspend at an effect boundary. `effect_after` advances past the
    /// completed instruction first so resume cannot dispatch twice,
    /// and emits the pending `operation_result` for the completed op.
    fn suspend_effect(
        &self,
        parts: &mut LiveParts,
        dbg: Option<&mut DebugDriver>,
        instruction: &SsaInstruction,
        kind: SuspendKind,
    ) -> DriveExit {
        let Some(driver) = dbg else {
            return DriveExit::Finished(Outcome::Trap {
                detail: "suspend without debugger".to_owned(),
            });
        };
        let depth = parts.stack.len();
        match kind {
            SuspendKind::EffectBefore(reasons) => {
                let kinds = DebugDriver::suspend_kinds("effect_before", &reasons);
                let safe_point = driver.effect_safe_point(
                    parts.frame.seq,
                    depth,
                    parts.state.usage.steps,
                    "before",
                );
                DriveExit::Suspended(Box::new(SuspendRequest {
                    reasons,
                    safe_point,
                    position: (parts.frame.seq, parts.frame.block.clone(), parts.frame.ip),
                    kinds,
                    pending_terminal: None,
                }))
            }
            SuspendKind::EffectAfter(reasons) => {
                driver.after_operation(
                    parts.frame.seq,
                    depth,
                    &parts.frame.block.clone(),
                    instruction,
                    &parts.frame.values,
                );
                // Record the arrival at the completed instruction,
                // then advance past it: resume continues at the next
                // operation and can never dispatch twice.
                let position = (parts.frame.seq, parts.frame.block.clone(), parts.frame.ip);
                parts.frame.ip += 1;
                let kinds = DebugDriver::suspend_kinds("effect_after", &reasons);
                let safe_point = driver.effect_safe_point(
                    parts.frame.seq,
                    depth,
                    parts.state.usage.steps,
                    "after",
                );
                DriveExit::Suspended(Box::new(SuspendRequest {
                    reasons,
                    safe_point,
                    position,
                    kinds,
                    pending_terminal: None,
                }))
            }
        }
    }

    /// Single choke point for terminal outcomes. Observed runs emit
    /// terminal events here and suspend before finalizing abnormal
    /// outcomes when armed; unobserved runs finish identically.
    fn maybe_write_cell_peak_report(&self, parts: &LiveParts, outcome: &Outcome) {
        if !matches!(outcome, Outcome::BudgetExhausted { dimension } if dimension == "memory_cells")
        {
            return;
        }
        let Ok(report_path) = std::env::var("MNCS_VM_CELL_PEAK_REPORT") else {
            return;
        };
        if report_path.is_empty() {
            return;
        }
        let mut frames: Vec<(usize, String, String, usize, &BTreeMap<String, Value>)> =
            Vec::with_capacity(parts.stack.len() + 1);
        for (depth, caller) in parts.stack.iter().enumerate() {
            let fn_name = self.module.functions[caller.frame.function]
                .semantic_identity
                .0
                .clone();
            frames.push((
                depth,
                fn_name,
                caller.frame.block.clone(),
                caller.frame.ip,
                &caller.frame.values,
            ));
        }
        let active_fn = self.module.functions[parts.frame.function]
            .semantic_identity
            .0
            .clone();
        let active_inst = self.blocks[parts.frame.function]
            .get(&parts.frame.block)
            .and_then(|&b_idx| {
                self.module.functions[parts.frame.function].blocks[b_idx]
                    .instructions
                    .get(parts.frame.ip)
            })
            .map(|inst| instruction_tag(&inst.kind))
            .unwrap_or("terminator");
        frames.push((
            parts.stack.len(),
            active_fn.clone(),
            parts.frame.block.clone(),
            parts.frame.ip,
            &parts.frame.values,
        ));
        let analysis = crate::value::analyze_live_frames(&frames, &parts.state.value_cells);
        let doc = serde_json::json!({
            "schema_version": "mncs.vm.cell-peak-report/1",
            "outcome": outcome,
            "active_location": {
                "function": active_fn,
                "block": parts.frame.block,
                "ip": parts.frame.ip,
                "instruction_tag": active_inst,
            },
            "usage": parts.state.usage,
            "usage_matches_ledger": parts.state.usage.memory_cells == parts.state.value_cells.cells(),
            "analysis": analysis,
        });
        if let Ok(text) = serde_json::to_string_pretty(&doc) {
            let _ = std::fs::write(&report_path, text);
        }
    }

    fn terminal(
        &self,
        parts: &mut LiveParts,
        dbg: Option<&mut DebugDriver>,
        outcome: Outcome,
    ) -> DriveExit {
        let Some(driver) = dbg else {
            self.maybe_write_cell_peak_report(parts, &outcome);
            return DriveExit::Finished(outcome);
        };
        let mut terminal_outcome = outcome;
        let completed = match terminal_outcome.is_completed() {
            Ok(completed) => completed,
            Err(error) => {
                terminal_outcome = Outcome::HostFailure {
                    detail: format!("native outcome classification failed: {error}"),
                };
                false
            }
        };
        let suspend_armed = driver.note_terminal(&terminal_outcome, completed);
        let mut reasons = driver.failure_stop_reasons();
        if !completed && suspend_armed && reasons.is_empty() {
            reasons.push(crate::debug::StopReason::FailureOrTrap);
        }
        if completed || (!suspend_armed && reasons.is_empty()) {
            return DriveExit::Finished(terminal_outcome);
        }
        let depth = parts.stack.len();
        let safe_point =
            driver.terminal_safe_point(parts.frame.seq, depth, parts.state.usage.steps);
        DriveExit::Suspended(Box::new(SuspendRequest {
            reasons,
            safe_point,
            position: (parts.frame.seq, parts.frame.block.clone(), parts.frame.ip),
            kinds: vec!["terminal".to_owned()],
            pending_terminal: Some(terminal_outcome),
        }))
    }

    /// Region iteration accounting on block entry. Entering a
    /// region's body entry starts one executed pass; past the
    /// declared bound the run ends with BudgetExhausted. A new pass
    /// restarts every strictly nested loop, so each loop activation
    /// gets its own bound. This is how compiler-visible iteration
    /// bounds survive into execution, even though valid compiler
    /// output never exceeds them (the check is defense in depth,
    /// plus enforcement for hand-built artifacts).
    fn enter_block(
        &self,
        frame: &mut Frame,
        function_index: usize,
        block_id: &str,
    ) -> Result<(), Outcome> {
        let function = &self.module.functions[function_index];
        for (region_index, region) in function.bounded_iterations.iter().enumerate() {
            if region.body_entry.0 != block_id {
                continue;
            }
            // Reset strictly nested activations using immutable admitted
            // indexes; no region scans or temporary identity copies per pass.
            for nested in &self.admitted.execution_nested_iterations[function_index][region_index] {
                frame
                    .iters
                    .remove(&function.bounded_iterations[*nested].identity.0);
            }
            if !frame.iters.contains_key(&region.identity.0) {
                frame.iters.insert(region.identity.0.clone(), 0);
            }
            let count = frame
                .iters
                .get_mut(&region.identity.0)
                .expect("inserted iteration counter");
            *count += 1;
            if *count > u64::from(region.bound) {
                return Err(Outcome::BudgetExhausted {
                    dimension: "iterations".to_owned(),
                });
            }
        }
        if let Some(limit) = self.envelope.limit_of("iterations") {
            let total: u64 = frame.iters.values().sum();
            if total > limit {
                return Err(Outcome::BudgetExhausted {
                    dimension: "iterations".to_owned(),
                });
            }
        }
        Ok(())
    }

    #[allow(clippy::ptr_arg)]
    fn step_terminator(
        &self,
        state: &mut State,
        frame: &mut Frame,
        stack: &mut Vec<Caller>,
        function_index: usize,
        block_id: &str,
        terminator: &SsaTerminator,
    ) -> Step {
        match terminator {
            SsaTerminator::Return { values } => {
                let mut returned = Vec::with_capacity(values.len());
                for name in values {
                    let Some(value) = frame.values.get(&name.0).cloned() else {
                        if std::env::var("VM_TRACE").is_ok() {
                            eprintln!(
                                "TRACE return-missing fn={} block={} want={} have={:?}",
                                self.module.functions[function_index].semantic_identity.0,
                                block_id,
                                name.0,
                                frame.values.keys().collect::<Vec<_>>()
                            );
                        }
                        return Step::Halt(Outcome::InvalidRequest {
                            reason: "return referenced an unavailable value".to_owned(),
                        });
                    };
                    returned.push(value);
                }
                let function = &self.module.functions[function_index];
                if returned.len() != function.outputs.len() {
                    // The oracle reads the declared outputs; extra or
                    // missing values are a malformed return.
                    return Step::Halt(Outcome::InvalidRequest {
                        reason: "return arity does not match function outputs".to_owned(),
                    });
                }
                state.completed = returned;
                state.usage.exit_call();
                if stack.is_empty() {
                    Step::Halt(Outcome::Completed)
                } else {
                    Step::Continue
                }
            }
            SsaTerminator::Branch { target, arguments } => {
                match self.bind_branch(state, frame, &target.0, &names(arguments)) {
                    Ok(()) => Step::Jump(target.0.clone()),
                    Err(outcome) => Step::Halt(outcome),
                }
            }
            SsaTerminator::ConditionalBranch {
                condition,
                then_target,
                then_arguments,
                else_target,
                else_arguments,
            } => {
                let Some(Value::Boolean(taken)) = frame.values.get(&condition.0) else {
                    return Step::Halt(Outcome::InvalidRequest {
                        reason: "conditional branch did not receive a boolean value".to_owned(),
                    });
                };
                let (target, arguments) = if *taken {
                    (then_target, then_arguments)
                } else {
                    (else_target, else_arguments)
                };
                match self.bind_branch(state, frame, &target.0, &names(arguments)) {
                    Ok(()) => Step::Jump(target.0.clone()),
                    Err(outcome) => Step::Halt(outcome),
                }
            }
            SsaTerminator::Failure { mode } => Step::Halt(Outcome::ProgramFailure {
                mode: format!("{mode:?}"),
                detail: format!("failure terminator reached in block {block_id}"),
            }),
        }
    }

    #[allow(clippy::too_many_lines, clippy::ptr_arg)]
    fn step_instruction(
        &self,
        state: &mut State,
        frame: &mut Frame,
        stack: &mut Vec<Caller>,
        instruction: &SsaInstruction,
        mut dbg: Option<&mut DebugDriver>,
    ) -> Step {
        let unsupported = |feature: String| Step::Halt(Outcome::Unsupported { feature });
        let invalid = |reason: String| Step::Halt(Outcome::InvalidRequest { reason });
        let inputs: Vec<Value> = instruction
            .inputs
            .iter()
            .map(|id| frame.values.get(&id.0).cloned())
            .collect::<Option<Vec<_>>>()
            .unwrap_or_default();
        // Most instructions need all inputs present; arms with special
        // arity rules read `frame` directly instead.
        let need = |count: usize| -> Option<Vec<Value>> {
            if inputs.len() == count && instruction.inputs.len() == count {
                Some(inputs.clone())
            } else {
                None
            }
        };
        let emit = |accounting: &mut ValueCellAccounting, frame: &mut Frame, value: Value| {
            if let Some(output) = instruction.outputs.first() {
                frame.insert_value(accounting, output.identity.0.clone(), value);
            }
        };
        match &instruction.kind {
            SsaInstructionKind::Constant { value, ty } => {
                let Some(produced) = constant_value(*value, ty) else {
                    return unsupported("constant outside the reference subset".to_owned());
                };
                emit(&mut state.value_cells, frame, produced);
                Step::Continue
            }
            SsaInstructionKind::FloatConstant { bits, ty } => {
                if !ty.is_supported() {
                    return unsupported("float constant outside the binary64 subset".to_owned());
                }
                if !f64::from_bits(*bits).is_finite() {
                    return halt_program("non-finite float constant");
                }
                emit(&mut state.value_cells, frame, Value::FloatBits(*bits));
                Step::Continue
            }
            SsaInstructionKind::Integer {
                operator,
                operand_type,
                intent,
            } => {
                if !integer_operator_supported(operator, *intent) {
                    return unsupported(format!("integer operator/intent {operator:?}/{intent:?}"));
                }
                let Some(pair) = need(2) else {
                    return invalid("integer operands were unavailable".to_owned());
                };
                let (Value::Integer { value: left, .. }, Value::Integer { value: right, .. }) =
                    (&pair[0], &pair[1])
                else {
                    return invalid("integer operands were not integers".to_owned());
                };
                if !in_range(*left, *operand_type) || !in_range(*right, *operand_type) {
                    return halt_program("integer operand outside declared range");
                }
                let evaluated = IntegerOperation {
                    operator: operator.clone(),
                    operand_type: *operand_type,
                    left: *left,
                    right: *right,
                    intent: *intent,
                }
                .evaluate();
                let Some(value) = evaluated.value else {
                    if evaluated.trapped {
                        return Step::Halt(Outcome::Trap {
                            detail: format!("trapping integer {operator}"),
                        });
                    }
                    return halt_program(format!("integer {operator} overflow or no value"));
                };
                let ty = match instruction.outputs.first().map(|o| &o.ty) {
                    Some(BodyType::Integer(ty)) => *ty,
                    _ => *operand_type,
                };
                emit(
                    &mut state.value_cells,
                    frame,
                    Value::Integer {
                        value,
                        bits: u32::from(ty.bits),
                        signed: ty.signed,
                    },
                );
                Step::Continue
            }
            SsaInstructionKind::IntegerCompare {
                predicate,
                operand_type,
            } => {
                let Some(pair) = need(2) else {
                    return invalid("integer comparison operands were unavailable".to_owned());
                };
                let (Value::Integer { value: left, .. }, Value::Integer { value: right, .. }) =
                    (&pair[0], &pair[1])
                else {
                    return invalid("integer comparison operands were not integers".to_owned());
                };
                if !in_range(*left, *operand_type) || !in_range(*right, *operand_type) {
                    return halt_program("integer operand outside declared range");
                }
                let Some(value) = compare_integers(predicate, *left, *right) else {
                    return unsupported(format!("integer predicate {predicate:?}"));
                };
                emit(&mut state.value_cells, frame, Value::Boolean(value));
                Step::Continue
            }
            SsaInstructionKind::Float { operator } => {
                if !matches!(operator.as_str(), "add" | "sub" | "mul" | "div") {
                    return unsupported(format!("float operator {operator:?}"));
                }
                let Some(pair) = need(2) else {
                    return invalid("float operands were unavailable".to_owned());
                };
                let (Value::FloatBits(left), Value::FloatBits(right)) = (&pair[0], &pair[1]) else {
                    return invalid("float operands were not binary64 values".to_owned());
                };
                let left = f64::from_bits(*left);
                let right = f64::from_bits(*right);
                let Some(value) = mncs_model::evaluate_float(operator, left, right) else {
                    return halt_program(format!(
                        "float {operator} trapped on a non-finite input or result"
                    ));
                };
                emit(
                    &mut state.value_cells,
                    frame,
                    Value::FloatBits(value.to_bits()),
                );
                Step::Continue
            }
            SsaInstructionKind::FloatCompare { predicate } => {
                if !matches!(predicate.as_str(), "eq" | "ne" | "lt" | "le" | "gt" | "ge") {
                    return unsupported(format!("float predicate {predicate:?}"));
                }
                let Some(pair) = need(2) else {
                    return invalid("float comparison operands were unavailable".to_owned());
                };
                let (Value::FloatBits(left), Value::FloatBits(right)) = (&pair[0], &pair[1]) else {
                    return invalid(
                        "float comparison operands were not binary64 values".to_owned(),
                    );
                };
                let left = f64::from_bits(*left);
                let right = f64::from_bits(*right);
                let Some(value) = mncs_model::compare_floats(predicate, left, right) else {
                    return halt_program("float comparison trapped on a non-finite input");
                };
                emit(&mut state.value_cells, frame, Value::Boolean(value));
                Step::Continue
            }
            SsaInstructionKind::FloatIntrinsic { function } => {
                if !matches!(function.as_str(), "sin" | "cos" | "neg") {
                    return unsupported(format!("unsupported float intrinsic {function:?}"));
                }
                let Some(args) = need(1) else {
                    return invalid(
                        "float intrinsic operand was unavailable or not a float value".to_owned(),
                    );
                };
                let Value::FloatBits(bits) = &args[0] else {
                    return invalid(
                        "float intrinsic operand was unavailable or not a float value".to_owned(),
                    );
                };
                let input = f64::from_bits(*bits);
                if !input.is_finite() {
                    return halt_program(format!("float {function} trapped on a non-finite input"));
                }
                let value = match function.as_str() {
                    "sin" => input.sin(),
                    "cos" => input.cos(),
                    "neg" => -input,
                    _ => unreachable!(),
                };
                if !value.is_finite() {
                    return halt_program(format!(
                        "float {function} trapped on a non-finite result"
                    ));
                }
                emit(
                    &mut state.value_cells,
                    frame,
                    Value::FloatBits(value.to_bits()),
                );
                Step::Continue
            }
            SsaInstructionKind::BooleanOp { operator } => {
                let Some(pair) = need(2) else {
                    return invalid("boolean operands were unavailable".to_owned());
                };
                let (Value::Boolean(left), Value::Boolean(right)) = (&pair[0], &pair[1]) else {
                    return invalid("boolean operands were not booleans".to_owned());
                };
                match operator.as_str() {
                    "and" => emit(
                        &mut state.value_cells,
                        frame,
                        Value::Boolean(*left && *right),
                    ),
                    "or" => emit(
                        &mut state.value_cells,
                        frame,
                        Value::Boolean(*left || *right),
                    ),
                    _ => return unsupported(format!("boolean operator {operator:?}")),
                }
                Step::Continue
            }
            SsaInstructionKind::BooleanCompare { predicate } => {
                let Some(pair) = need(2) else {
                    return invalid("boolean comparison operands were unavailable".to_owned());
                };
                let (Value::Boolean(left), Value::Boolean(right)) = (&pair[0], &pair[1]) else {
                    return invalid("boolean comparison operands were not booleans".to_owned());
                };
                match predicate.as_str() {
                    "eq" => emit(&mut state.value_cells, frame, Value::Boolean(left == right)),
                    "ne" => emit(&mut state.value_cells, frame, Value::Boolean(left != right)),
                    _ => return unsupported(format!("boolean predicate {predicate:?}")),
                }
                Step::Continue
            }
            SsaInstructionKind::BooleanNot => {
                if instruction.inputs.len() != 1 {
                    return invalid("boolean negation requires one operand".to_owned());
                }
                let Some(Value::Boolean(value)) = frame.values.get(&instruction.inputs[0].0) else {
                    return invalid("boolean negation operand was not a boolean".to_owned());
                };
                let value = *value;
                emit(&mut state.value_cells, frame, Value::Boolean(!value));
                Step::Continue
            }
            SsaInstructionKind::ByteBitwise { operator } => {
                let Some(pair) = need(2) else {
                    return invalid("byte operands were unavailable".to_owned());
                };
                let (Value::Byte(left), Value::Byte(right)) = (&pair[0], &pair[1]) else {
                    return invalid("byte operands were not bytes".to_owned());
                };
                match operator.as_str() {
                    "and" => emit(&mut state.value_cells, frame, Value::Byte(left & right)),
                    "or" => emit(&mut state.value_cells, frame, Value::Byte(left | right)),
                    "xor" => emit(&mut state.value_cells, frame, Value::Byte(left ^ right)),
                    _ => return unsupported(format!("byte operator {operator:?}")),
                }
                Step::Continue
            }
            SsaInstructionKind::ByteShift { operator } => {
                if instruction.inputs.len() != 2 {
                    return invalid("byte shift requires two operands".to_owned());
                }
                let byte = frame.values.get(&instruction.inputs[0].0).cloned();
                let count = frame.values.get(&instruction.inputs[1].0).cloned();
                let (Some(Value::Byte(byte)), Some(Value::Integer { value: count, .. })) =
                    (byte, count)
                else {
                    return invalid("byte shift operands were mistyped".to_owned());
                };
                if count < 0 {
                    return unsupported("negative byte shift count".to_owned());
                }
                let count = (count % 8) as u32;
                match operator.as_str() {
                    "shl" => emit(
                        &mut state.value_cells,
                        frame,
                        Value::Byte(byte.wrapping_shl(count)),
                    ),
                    "shr" => emit(
                        &mut state.value_cells,
                        frame,
                        Value::Byte(byte.wrapping_shr(count)),
                    ),
                    _ => return unsupported(format!("byte shift {operator:?}")),
                }
                Step::Continue
            }
            SsaInstructionKind::ByteSequenceCompare { predicate } => {
                let Some(pair) = need(2) else {
                    return invalid(
                        "byte sequence comparison operands were unavailable".to_owned(),
                    );
                };
                let Some(value) = compare_byte_sequences(predicate, &pair[0], &pair[1]) else {
                    return invalid("invalid byte sequence comparison".to_owned());
                };
                emit(&mut state.value_cells, frame, Value::Boolean(value));
                Step::Continue
            }
            SsaInstructionKind::ByteCompare { predicate } => {
                let Some(pair) = need(2) else {
                    return invalid("byte comparison operands were unavailable".to_owned());
                };
                let (Value::Byte(left), Value::Byte(right)) = (&pair[0], &pair[1]) else {
                    return invalid("byte comparison operands were not bytes".to_owned());
                };
                match predicate.as_str() {
                    "eq" => emit(&mut state.value_cells, frame, Value::Boolean(left == right)),
                    "ne" => emit(&mut state.value_cells, frame, Value::Boolean(left != right)),
                    "lt" => emit(&mut state.value_cells, frame, Value::Boolean(left < right)),
                    "le" => emit(&mut state.value_cells, frame, Value::Boolean(left <= right)),
                    "gt" => emit(&mut state.value_cells, frame, Value::Boolean(left > right)),
                    "ge" => emit(&mut state.value_cells, frame, Value::Boolean(left >= right)),
                    _ => return unsupported(format!("byte predicate {predicate:?}")),
                }
                Step::Continue
            }
            SsaInstructionKind::Select { .. } => {
                if instruction.inputs.len() != 3 {
                    return invalid("selection requires condition and two candidates".to_owned());
                }
                let Some(Value::Boolean(taken)) =
                    frame.values.get(&instruction.inputs[0].0).cloned()
                else {
                    return invalid("selection condition was not a boolean".to_owned());
                };
                let slot = if taken { 1 } else { 2 };
                let Some(chosen) = frame.values.get(&instruction.inputs[slot].0).cloned() else {
                    return invalid("selection candidate was unavailable".to_owned());
                };
                emit(&mut state.value_cells, frame, chosen);
                Step::Continue
            }
            SsaInstructionKind::RecordConstruct {
                type_identity,
                field_names,
            } => {
                if field_names.len() != instruction.inputs.len() {
                    return invalid(
                        "record construction field count does not match operands".to_owned(),
                    );
                }
                let Some(output) = instruction.outputs.first() else {
                    return Step::Continue;
                };
                let mut fields = Vec::with_capacity(field_names.len());
                for (name, input) in field_names.iter().zip(instruction.inputs.iter()) {
                    let Some(value) = frame.values.get(&input.0).cloned() else {
                        return invalid("record construction operand was unavailable".to_owned());
                    };
                    fields.push((name.as_str(), value));
                }
                fields.sort_by(|left, right| left.0.cmp(right.0));
                let name = output.ty.semantic_name();
                emit(
                    &mut state.value_cells,
                    frame,
                    Value::record(&type_identity.0, &name, fields),
                );
                Step::Continue
            }
            SsaInstructionKind::RecordProject { field, .. } => {
                if instruction.inputs.len() != 1 {
                    return invalid("record projection requires one operand".to_owned());
                }
                let projected = match frame.values.get(&instruction.inputs[0].0) {
                    Some(Value::Record(storage)) => storage.field(field).cloned(),
                    _ => return invalid("record projection operand is not a record".to_owned()),
                };
                match projected {
                    Some(value) => {
                        emit(&mut state.value_cells, frame, value);
                        Step::Continue
                    }
                    None => invalid("record has no such field".to_owned()),
                }
            }
            SsaInstructionKind::FiniteConstruct {
                type_identity,
                variant_identity,
                discriminant,
                payload_fields,
            } => {
                if instruction.inputs.len() != payload_fields.len() {
                    return invalid("finite payload count does not match operands".to_owned());
                }
                let Some(output) = instruction.outputs.first() else {
                    return Step::Continue;
                };
                let output_id = output.identity.0.clone();
                let mut payload = Vec::with_capacity(payload_fields.len());
                for (field, input) in payload_fields.iter().zip(instruction.inputs.iter()) {
                    let Some(value) = frame.values.get(&input.0).cloned() else {
                        return invalid("finite payload operand was unavailable".to_owned());
                    };
                    payload.push((field.as_str(), value));
                }
                frame.insert_value(
                    &mut state.value_cells,
                    output_id,
                    Value::finite(
                        &type_identity.0,
                        &variant_identity.0,
                        *discriminant,
                        payload,
                    ),
                );
                Step::Continue
            }
            SsaInstructionKind::FinitePayloadProject {
                type_identity,
                variant_identity,
                discriminant,
                field,
            } => {
                if instruction.inputs.len() != 1 {
                    return invalid("payload projection requires one operand".to_owned());
                }
                let projected = match frame.values.get(&instruction.inputs[0].0) {
                    Some(Value::Finite(storage)) => {
                        if storage.type_id() != type_identity.0
                            || storage.variant_id() != variant_identity.0
                            || storage.discriminant() != *discriminant
                        {
                            return invalid("payload projection type/variant mismatch".to_owned());
                        }
                        storage.field(field).cloned()
                    }
                    _ => return invalid("payload projection operand is not finite".to_owned()),
                };
                match projected {
                    Some(value) => {
                        emit(&mut state.value_cells, frame, value);
                        Step::Continue
                    }
                    None => invalid("payload field was not carried by the value".to_owned()),
                }
            }
            SsaInstructionKind::FiniteIsVariant {
                type_identity,
                variant_identity,
                discriminant,
                ..
            } => {
                if instruction.inputs.len() != 1 {
                    return invalid("variant test requires one operand".to_owned());
                }
                let matches = match frame.values.get(&instruction.inputs[0].0) {
                    Some(Value::Finite(storage)) => {
                        storage.type_id() == type_identity.0
                            && storage.variant_id() == variant_identity.0
                            && storage.discriminant() == *discriminant
                    }
                    _ => return invalid("variant test operand is not finite".to_owned()),
                };
                emit(&mut state.value_cells, frame, Value::Boolean(matches));
                Step::Continue
            }
            SsaInstructionKind::SequenceConstruct { length, .. } => {
                if *length as usize != instruction.inputs.len() {
                    return invalid("sequence element count does not match operands".to_owned());
                }
                let Some(output) = instruction.outputs.first() else {
                    return Step::Continue;
                };
                let output_id = output.identity.0.clone();
                let mut elements = Vec::with_capacity(instruction.inputs.len());
                for input in instruction.inputs.iter() {
                    let Some(value) = frame.values.get(&input.0).cloned() else {
                        return invalid("sequence operand was unavailable".to_owned());
                    };
                    elements.push(value);
                }
                frame.insert_value(
                    &mut state.value_cells,
                    output_id,
                    Value::Sequence {
                        elements: Arc::new(elements),
                    },
                );
                Step::Continue
            }
            SsaInstructionKind::SequenceProject { .. } => {
                if instruction.inputs.len() != 2 {
                    return invalid("sequence projection requires sequence and index".to_owned());
                }
                let sequence = frame.values.get(&instruction.inputs[0].0).cloned();
                let index = frame.values.get(&instruction.inputs[1].0).cloned();
                let (Some(Value::Sequence { elements }), Some(Value::Integer { value: index, .. })) =
                    (sequence, index)
                else {
                    return invalid("sequence projection operands were mistyped".to_owned());
                };
                if index < 0 {
                    return invalid("sequence projection index is negative".to_owned());
                }
                match elements.get(index as usize) {
                    Some(value) => {
                        emit(&mut state.value_cells, frame, value.clone());
                        Step::Continue
                    }
                    None => halt_program("sequence projection index out of bounds"),
                }
            }
            SsaInstructionKind::SequenceLength { .. } => {
                if instruction.inputs.len() != 1 {
                    return invalid("sequence length requires one operand".to_owned());
                }
                let Some(Value::Sequence { elements }) =
                    frame.values.get(&instruction.inputs[0].0).cloned()
                else {
                    return invalid("sequence length operand is not a sequence".to_owned());
                };
                emit(
                    &mut state.value_cells,
                    frame,
                    Value::Integer {
                        value: elements.len() as i128,
                        bits: 64,
                        signed: false,
                    },
                );
                Step::Continue
            }
            SsaInstructionKind::ViewConstruct { view_bound, .. } => {
                let mncs_model::SequenceBound::UpTo(capacity) = view_bound else {
                    return invalid(
                        "view construction must produce an UpTo-bounded view".to_owned(),
                    );
                };
                if instruction.inputs.len() != 3 {
                    return invalid("view construction requires source and range".to_owned());
                }
                let source = frame.values.get(&instruction.inputs[0].0).cloned();
                let start = frame.values.get(&instruction.inputs[1].0).cloned();
                let end = frame.values.get(&instruction.inputs[2].0).cloned();
                let (
                    Some(Value::Sequence { elements }),
                    Some(Value::Integer { value: start, .. }),
                    Some(Value::Integer { value: end, .. }),
                ) = (source, start, end)
                else {
                    return invalid("view construction operands were mistyped".to_owned());
                };
                if start < 0 || end < 0 || end < start {
                    return halt_program("view range is not a valid half-open range");
                }
                if end > elements.len() as i128 {
                    return halt_program("view range end exceeds the source length");
                }
                if (end - start) > *capacity as i128 {
                    return halt_program("view range exceeds the declared view capacity");
                }
                emit(
                    &mut state.value_cells,
                    frame,
                    Value::Sequence {
                        elements: Arc::new(elements[start as usize..end as usize].to_vec()),
                    },
                );
                Step::Continue
            }
            SsaInstructionKind::ViewNarrow { new_cap, .. } => {
                if instruction.inputs.len() != 1 {
                    return invalid("view narrowing requires one sequence operand".to_owned());
                }
                let Some(Value::Sequence { elements }) =
                    frame.values.get(&instruction.inputs[0].0).cloned()
                else {
                    return invalid(
                        "view narrowing source was unavailable or not a sequence".to_owned(),
                    );
                };
                if elements.len() as u128 > u128::from(*new_cap) {
                    return halt_program(&format!(
                        "view span {} exceeds the narrowed capacity {new_cap}",
                        elements.len()
                    ));
                }
                emit(&mut state.value_cells, frame, Value::Sequence { elements });
                Step::Continue
            }
            SsaInstructionKind::SequenceReplace { bound, .. } => {
                if instruction.inputs.len() != 3 {
                    return invalid("sequence replace requires three operands".to_owned());
                }
                let sequence = frame.values.get(&instruction.inputs[0].0).cloned();
                let index = frame.values.get(&instruction.inputs[1].0).cloned();
                let element = frame.values.get(&instruction.inputs[2].0).cloned();
                let (
                    Some(Value::Sequence { elements }),
                    Some(Value::Integer { value: index, .. }),
                    Some(element),
                ) = (sequence, index, element)
                else {
                    return invalid("sequence replace operands were mistyped".to_owned());
                };
                if index < 0 {
                    return invalid("sequence replace index is negative".to_owned());
                }
                let capacity = sequence_capacity(bound);
                if elements.len() > capacity || index as usize >= capacity {
                    return halt_program("sequence replace outside declared bound");
                }
                let mut next = elements.as_ref().clone();
                if index as usize >= next.len() {
                    return halt_program("sequence replace index out of bounds");
                }
                next[index as usize] = element;
                emit(
                    &mut state.value_cells,
                    frame,
                    Value::Sequence {
                        elements: Arc::new(next),
                    },
                );
                Step::Continue
            }
            SsaInstructionKind::SequenceCopy {
                dst_bound,
                src_bound,
                ..
            } => {
                let mncs_model::SequenceBound::Exact(dst_length) = dst_bound else {
                    return unsupported(
                        "functional span copy requires an exact-bound destination".to_owned(),
                    );
                };
                if instruction.inputs.len() != 5 {
                    return invalid("span copy requires five operands".to_owned());
                }
                let (
                    Some(Value::Sequence {
                        elements: destination,
                    }),
                    Some(Value::Integer { value: dst_at, .. }),
                    Some(Value::Sequence { elements: source }),
                    Some(Value::Integer { value: src_at, .. }),
                    Some(Value::Integer { value: len, .. }),
                ) = (
                    instruction
                        .inputs
                        .first()
                        .and_then(|identity| frame.values.get(&identity.0)),
                    instruction
                        .inputs
                        .get(1)
                        .and_then(|identity| frame.values.get(&identity.0)),
                    instruction
                        .inputs
                        .get(2)
                        .and_then(|identity| frame.values.get(&identity.0)),
                    instruction
                        .inputs
                        .get(3)
                        .and_then(|identity| frame.values.get(&identity.0)),
                    instruction
                        .inputs
                        .get(4)
                        .and_then(|identity| frame.values.get(&identity.0)),
                )
                else {
                    return invalid("span copy operands were mistyped".to_owned());
                };

                let dst_length = *dst_length as usize;
                let source_bound_valid = match src_bound {
                    mncs_model::SequenceBound::Exact(length) => source.len() == *length as usize,
                    _ => source.len() <= sequence_capacity(src_bound),
                };
                if destination.len() != dst_length || !source_bound_valid {
                    return invalid(
                        "span copy sequence does not match its declared bound".to_owned(),
                    );
                }
                let windows_valid = [dst_at, src_at, len].iter().all(|value| **value >= 0)
                    && (*dst_at as u128) + (*len as u128) <= dst_length as u128
                    && (*src_at as u128) + (*len as u128) <= source.len() as u128;
                if !windows_valid {
                    return halt_program(
                        "span copy range exceeds the destination bound or source length",
                    );
                }

                let (Ok(dst_start), Ok(src_start), Ok(copy_len)) = (
                    usize::try_from(*dst_at),
                    usize::try_from(*src_at),
                    usize::try_from(*len),
                ) else {
                    return halt_program("span copy range cannot be represented by this runtime");
                };
                let dst_end = dst_start + copy_len;
                let src_end = src_start + copy_len;
                // Both operands already keep their nested aggregates
                // live. The copied sequence creates one new root and
                // one root cell per copied element; shared child payloads
                // remain charged once by the value-storage ledger.
                let additional_cells = 1u64.saturating_add(destination.len() as u64);
                if self.envelope.limit_of("memory_cells").is_some_and(|limit| {
                    state.usage.memory_cells.saturating_add(additional_cells) > limit
                }) {
                    let Err(outcome) = state.usage.note_cells(additional_cells, &self.envelope)
                    else {
                        unreachable!("preflight exceeded the same memory envelope");
                    };
                    return Step::Halt(outcome);
                }
                let mut updated = destination.as_ref().clone();
                updated[dst_start..dst_end].clone_from_slice(&source[src_start..src_end]);
                emit(
                    &mut state.value_cells,
                    frame,
                    Value::Sequence {
                        elements: Arc::new(updated),
                    },
                );
                Step::Continue
            }
            SsaInstructionKind::BoundCheck { bound } => {
                if instruction.inputs.len() != 1 {
                    return invalid("bound check requires one operand".to_owned());
                }
                let Some(Value::Integer { value: index, .. }) =
                    frame.values.get(&instruction.inputs[0].0).cloned()
                else {
                    return invalid("bound check operand is not an integer".to_owned());
                };
                if index < 0 || index as usize >= sequence_capacity(bound) {
                    return halt_program("bound check failed");
                }
                emit(
                    &mut state.value_cells,
                    frame,
                    Value::Integer {
                        value: index,
                        bits: 64,
                        signed: false,
                    },
                );
                Step::Continue
            }
            SsaInstructionKind::Convert { from, to } => {
                if instruction.inputs.len() != 1 {
                    return invalid("conversion requires one operand".to_owned());
                }
                let Some(operand) = frame.values.get(&instruction.inputs[0].0).cloned() else {
                    return invalid("conversion operand was unavailable".to_owned());
                };
                match convert_scalar(&operand, from, to) {
                    ConvertOut::Value(value) => {
                        emit(&mut state.value_cells, frame, value);
                        Step::Continue
                    }
                    ConvertOut::Trapped => halt_program("conversion trapped on out-of-range input"),
                    ConvertOut::Unsupported => {
                        unsupported("conversion outside the Language scalar contract".to_owned())
                    }
                }
            }
            SsaInstructionKind::Call {
                function,
                required_capabilities,
            } => {
                for required in required_capabilities {
                    if !self.caps.admits(&required.0) {
                        return Step::Halt(Outcome::CapabilityDenied {
                            capability: required.0.clone(),
                            operation: format!("call {}", function.0),
                        });
                    }
                }
                let Some(&callee_index) = self.functions.get(&function.0) else {
                    return invalid("call target does not exist".to_owned());
                };
                let callee = &self.module.functions[callee_index];
                if instruction.inputs.len() != callee.inputs.len() {
                    return invalid("call arity does not match callee inputs".to_owned());
                }
                let mut arguments = Vec::with_capacity(instruction.inputs.len());
                for (input, name) in callee.inputs.iter().zip(instruction.inputs.iter()) {
                    let Some(value) = frame.values.get(&name.0).cloned() else {
                        return invalid("call operand was unavailable".to_owned());
                    };
                    if !value_matches_input(&input.ty, &value) {
                        return invalid("call argument does not match input type".to_owned());
                    }
                    arguments.push(value);
                }
                if let Err(outcome) = state.usage.enter_call(&self.envelope) {
                    return Step::Halt(outcome);
                }
                let output = instruction.outputs.first().map(|o| o.identity.0.clone());
                let callee_seq = state.alloc_frame_seq();
                let mut caller = Caller {
                    frame: std::mem::replace(
                        frame,
                        Frame {
                            function: callee_index,
                            values: BTreeMap::new(),
                            block: String::new(),
                            iters: BTreeMap::new(),
                            ip: 0,
                            seq: callee_seq,
                        },
                    ),
                    output,
                };
                match self.bind_entry(state, callee_index, frame, arguments, true) {
                    Ok(entry_block) => {
                        if dbg.is_none() {
                            self.release_dead_after_call(state, &mut caller.frame);
                        }
                        frame.block = entry_block.clone();
                        stack.push(caller);
                        // Frame switched to the callee: restart the
                        // loop at the callee entry, not the next
                        // caller instruction.
                        Step::Jump(entry_block)
                    }
                    Err(outcome) => {
                        let partial = Self::release_frame_values(state, frame);
                        state.usage.release_cells(partial);
                        state.usage.exit_call();
                        *frame = caller.frame;
                        Step::Halt(outcome)
                    }
                }
            }
            SsaInstructionKind::Effect => {
                // Record-only effects, mirroring the oracle's Record
                // policy: nothing external is performed. Authority is
                // still checked where the instruction names it.
                for use_ in &instruction.capability_uses {
                    if !self.caps.admits(&use_.capability.0) {
                        return Step::Halt(Outcome::CapabilityDenied {
                            capability: use_.capability.0.clone(),
                            operation: "effect".to_owned(),
                        });
                    }
                }
                for effect in &instruction.effects {
                    self.observe_effect(
                        state,
                        EffectRequest {
                            capability: instruction
                                .capability_uses
                                .first()
                                .map(|use_| use_.capability.0.clone())
                                .unwrap_or_default(),
                            operation: format!("effect:{}", effect.0),
                            inputs: Vec::new(),
                        },
                        "recorded",
                        None,
                    );
                    // Record-only: observable, never suspending (no
                    // external boundary is crossed).
                    if let Some(driver) = dbg.as_deref_mut() {
                        driver.note_recorded_effect(
                            stack.len(),
                            &frame.block,
                            instruction,
                            &format!("effect:{}", effect.0),
                        );
                    }
                }
                Step::Continue
            }
            SsaInstructionKind::HostCall {
                capability,
                operation,
            } => {
                if mncs_model::host_call_arity(operation).is_none() {
                    return unsupported(format!("host operation {operation:?}"));
                }
                if instruction.inputs.len() != mncs_model::host_call_arity(operation).unwrap_or(0) {
                    return invalid("host call arity does not match operation".to_owned());
                }
                let mut inputs = Vec::with_capacity(instruction.inputs.len());
                for name in instruction.inputs.iter() {
                    let Some(value) = frame.values.get(&name.0).cloned() else {
                        return invalid("host call operand was unavailable".to_owned());
                    };
                    inputs.push(value);
                }
                if let Err(outcome) = state.usage.charge_effect(&self.envelope) {
                    return Step::Halt(outcome);
                }
                let request = EffectRequest {
                    capability: capability.clone(),
                    operation: operation.clone(),
                    inputs,
                };
                let input_types =
                    instruction_input_types(&self.module.functions[frame.function], instruction);
                if let Some(driver) = dbg.as_deref_mut() {
                    let reasons = driver.before_effect(
                        frame.seq,
                        stack.len(),
                        frame.ip,
                        &frame.block,
                        instruction,
                        &request,
                    );
                    if !reasons.is_empty() {
                        return Step::Suspend(SuspendKind::EffectBefore(reasons));
                    }
                }
                match self.caps.dispatch_typed(&request, &input_types) {
                    Ok(response) => {
                        let provider = response.provider.clone();
                        let outputs = response.outputs.clone();
                        if operation == "structured_digest" {
                            let digest_type = BodyType::Sequence {
                                element: Box::new(BodyType::Byte),
                                bound: mncs_model::SequenceBound::Exact(32),
                            };
                            if instruction.outputs.len() != 1
                                || instruction.outputs[0].ty != digest_type
                                || !matches!(
                                    outputs.as_slice(),
                                    [Value::Sequence { elements }]
                                        if elements.len() == 32
                                            && elements.iter().all(|value| matches!(value, Value::Byte(_)))
                                )
                            {
                                return Step::Halt(Outcome::ProviderFailure {
                                    provider,
                                    detail: "structured_digest provider returned an invalid typed digest".to_owned(),
                                });
                            }
                        }
                        if outputs.len() != instruction.outputs.len() {
                            return Step::Halt(Outcome::ProviderFailure {
                                provider,
                                detail: "provider output arity mismatch".to_owned(),
                            });
                        }
                        for (output, value) in instruction.outputs.iter().zip(outputs.iter()) {
                            if !value_matches_ssa_type(&self.module, &output.ty, value) {
                                return Step::Halt(Outcome::ProviderFailure {
                                    provider,
                                    detail: format!(
                                        "provider output does not match declared SSA type {}",
                                        output.ty.semantic_name()
                                    ),
                                });
                            }
                        }
                        self.observe_effect(
                            state,
                            request,
                            "completed",
                            Some((provider, outputs.clone())),
                        );
                        for (output, value) in instruction.outputs.iter().zip(outputs) {
                            frame.insert_value(
                                &mut state.value_cells,
                                output.identity.0.clone(),
                                value,
                            );
                        }
                        if let Some(driver) = dbg.as_deref_mut() {
                            let reasons = driver.after_effect(
                                stack.len(),
                                &frame.block,
                                instruction,
                                "completed",
                            );
                            if !reasons.is_empty() {
                                return Step::Suspend(SuspendKind::EffectAfter(reasons));
                            }
                        }
                        Step::Continue
                    }
                    Err(outcome) => {
                        self.observe_effect(state, request, outcome.tag(), None);
                        // Failed dispatch still closes the observation
                        // honestly; stop reasons are discarded because
                        // the terminal boundary owns this stop.
                        if let Some(driver) = dbg {
                            driver.after_effect(
                                stack.len(),
                                &frame.block,
                                instruction,
                                outcome.tag(),
                            );
                        }
                        Step::Halt(outcome)
                    }
                }
            }
            _ => unsupported(format!(
                "instruction {}",
                instruction_tag(&instruction.kind)
            )),
        }
    }

    fn observe_effect(
        &self,
        state: &mut State,
        request: EffectRequest,
        outcome_tag: &str,
        completed: Option<(String, Vec<Value>)>,
    ) {
        state.effect_sequence += 1;
        state.effects.push(EffectObservation {
            sequence: state.effect_sequence,
            request,
            outcome_tag: outcome_tag.to_owned(),
            response: completed.map(|(provider, outputs)| crate::capability::EffectResponse {
                provider,
                outputs,
                note: "provider".to_owned(),
            }),
        });
    }
}

enum Step {
    Continue,
    Jump(String),
    Halt(Outcome),
    Suspend(SuspendKind),
}

/// Suspension requested from inside one instruction's execution.
/// Only effect boundaries suspend mid-instruction; everything else
/// suspends between transitions.
pub(crate) enum SuspendKind {
    EffectBefore(Vec<StopReason>),
    EffectAfter(Vec<StopReason>),
}

fn names(ids: &[SemanticId]) -> Vec<String> {
    ids.iter().map(|id| id.0.clone()).collect()
}

fn halt_program(detail: impl Into<String>) -> Step {
    Step::Halt(Outcome::ProgramFailure {
        mode: "runtime-failure".to_owned(),
        detail: detail.into(),
    })
}

/// Coarse input-type check: kind and, for nominal aggregates, the
/// declared identity. `Named` and `GenericParam` spellings never
/// match: admission only resolves what the compiler resolved.
fn instruction_input_types(
    function: &mncs_model::SsaFunction,
    instruction: &SsaInstruction,
) -> Vec<BodyType> {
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

fn constant_value(value: i128, ty: &BodyType) -> Option<Value> {
    match ty.clone() {
        BodyType::Integer(integer) if integer.bits == 1 && !integer.signed => match value {
            0 => Some(Value::Boolean(false)),
            1 => Some(Value::Boolean(true)),
            _ => None,
        },
        BodyType::Integer(integer) if in_range(value, integer) => Some(Value::Integer {
            value,
            bits: u32::from(integer.bits),
            signed: integer.signed,
        }),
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

fn in_range(value: i128, ty: IntegerType) -> bool {
    limits(ty.bits, ty.signed)
        .is_some_and(|(minimum, maximum)| (minimum..=maximum).contains(&value))
}

fn integer_operator_supported(operator: &str, intent: ArithmeticIntent) -> bool {
    matches!(operator, "add" | "sub" | "mul" | "div" | "mod")
        || (matches!(operator, "and" | "or" | "xor" | "shl" | "shr")
            && matches!(intent, ArithmeticIntent::Wrapping))
}

fn compare_integers(predicate: &str, left: i128, right: i128) -> Option<bool> {
    match predicate {
        "eq" => Some(left == right),
        "ne" => Some(left != right),
        "lt" => Some(left < right),
        "le" => Some(left <= right),
        "gt" => Some(left > right),
        "ge" => Some(left >= right),
        _ => None,
    }
}

fn sequence_capacity(bound: &mncs_model::SequenceBound) -> usize {
    bound.ceiling() as usize
}

enum ConvertOut {
    Value(Value),
    Trapped,
    Unsupported,
}

/// Apply the Language-owned scalar conversion contract to one VM value.
fn convert_scalar(operand: &Value, from: &BodyType, to: &BodyType) -> ConvertOut {
    match mncs_model::convert_scalar_value(&to_wire(operand), from, to) {
        Ok(value) => ConvertOut::Value(from_wire(&value)),
        Err(mncs_model::ExecutionStatus::RuntimeFailure) => ConvertOut::Trapped,
        Err(_) => ConvertOut::Unsupported,
    }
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

/// Both execution paths compare the logical view, including its length.
/// Reject malformed values even when an earlier byte already differs.
pub(crate) fn compare_byte_sequences(predicate: &str, left: &Value, right: &Value) -> Option<bool> {
    let (Value::Sequence { elements: a }, Value::Sequence { elements: b }) = (left, right) else {
        return None;
    };
    let byte = |v: &Value| match v {
        Value::Byte(n) => Some(*n),
        _ => None,
    };
    if !a.iter().chain(b.iter()).all(|v| byte(v).is_some()) {
        return None;
    }
    let order = a.iter().map(byte).cmp(b.iter().map(byte));
    Some(match predicate {
        "eq" => order.is_eq(),
        "ne" => order.is_ne(),
        "lt" => order.is_lt(),
        "le" => order.is_le(),
        "gt" => order.is_gt(),
        "ge" => order.is_ge(),
        _ => return None,
    })
}
