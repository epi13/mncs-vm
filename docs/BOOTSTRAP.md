# Gen-10 Native MNCS VM Bootstrap and Execution

`mncs-vm` is implemented in pure MNCS (`src/vm/*.mncs`) with zero maintained host-language source files.

## Module Architecture

- `src/vm/policy.mncs` — artifact/contract/SSA schema classification, bound dimension validation, envelope tightening, callable resolution, outcome classification, and batch summary reduction.
- `src/vm/types.mncs` — `VmType`, `VmValue`, flat `ValuePool` arena, structured `VmOutcome`, `ResourceEnvelope`, and deterministic `ResourceUsage` metering.
- `src/vm/scalar.mncs` — complete scalar semantics: signed/unsigned integers (widths 1..64, all 10 ops, all 4 intents), comparisons, booleans, bytes, unsigned lexicographic byte-sequence comparison, IEEE-754 finite `f64` arithmetic/intrinsics (`sin`, `cos`, `neg`), and scalar conversions.
- `src/vm/bytecode.mncs` — dense-slot `VmProgram` representation and fail-closed structural verifier.
- `src/vm/authority.mncs` — fail-closed `CapabilityEnv`, `EffectObservation` log, and deterministic `ProviderTable` mediation.
- `src/vm/engine.mncs` — single canonical deterministic execution engine (`step_once` and `execute`) covering all VM opcodes, terminators, call frames, and bounded iteration with nested resets.
- `src/vm/debug.mncs` — live-debug state machine over `engine.step_once` (breakpoints, stepping, slot inspection, transition digesting, explicit termination).
- `src/vm/dag.mncs` — shared-node DAG validator (`docs/SSA-ENCODING.md`) and SHA-256 content-identity verification via `mncs.std.sha256.v1`.
- `src/vm/loader.mncs` — compact self-verifying `MNCSVM01` direct bytecode decoder for constrained execution targets (`mncs-alpine`, Raspberry Pi Zero 2 W).
- `src/vm/session.mncs` — admission, callable resolution, execution, canonical SHA-256 return/effects digesting, and batch execution.
- `src/vm/cli.mncs` — CLI command dispatch and standalone `run_bytecode` entry point.

## Reproducible Bootstrap Path

A VM written in MNCS requires an initial native executable on the target architecture. Generated machine code is a build output, not maintained host source:

1. Compile `src/vm/*.mncs` (with `mncs-stdlib/library/std/{encoding,sha256}.mncs`) using the Gen-10 native compiler (`mncs-compiler/.build/gen10/stage3.elf`) targeting `mncs:0.2:function:mncs.vm.cli.v1::run_bytecode` to produce the sealed `mncs.vm.artifact/1`.
2. Lower the sealed VM artifact through the compiler's transitional ISO C11 target (`mncs-compiler/tools/mncs_c11_backend.py`) and compile with a standard C11 compiler (`gcc -std=c11 -O2 ... -lm`, or musl/cross-target toolchain for Alpine x86-64, Alpine AArch64 / RPi Zero 2 W, FreeBSD, or Windows).
3. The resulting standalone native executable (~696 KiB, ~3.5 MiB peak RSS, <1 ms per call) executes raw `MNCSVM01` MNCS bytecode directly without requiring a C compiler, Rust, or Python on the target system.

## Native Verification

From the VM checkout, use the source-first Test launcher with the VM library.
The launcher supplies the Test and standard libraries.

```bash
set -e
for suite in policy scalar engine; do
  ../mncs-test/bin/mncs-test "tests/native/${suite}_tests.mncs" --library src --format text
done
```

For independent Linux native compiler and VM verification, install the
qualified integer successor from the compiler's docs/GENERATION-10.md.
The following command checks nine binary64 literals and all three scalar
tests through selected native emission, VM admission and execution.

```bash
python3 ../mncs-compiler/tools/check_decimal.py --projects .. \
  --compiler ../mncs-compiler/.build/gen10/integer.elf \
  --vm target/release/mncs-vm
```
