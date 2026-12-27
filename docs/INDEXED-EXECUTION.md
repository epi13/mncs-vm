# Gen-10 indexed execution

The explicit MNCS entry point `mncs.vm.cli.v1::run_indexed_bytes` verifies
an MNCSVM01 image against a separately supplied SHA-256 payload digest.
The owner must select the expected digest, local capability ID, allowed
operation bitmap and outer fs_root grant independently of untrusted input.
MNCSVM01 has no capability name table. The owner binds one local ID for
the entire pinned image. The lower-level run_call interface assumes a
trusted program with an already verified identity. Ordinary run-bytecode
calls keep their empty authority.

Only opcode 31 uses this provider. All other instructions and terminators
use engine.step_once. The VM charges a step and an effect, checks both
grants and the operand shape, and preflights scalar result storage before
mutation. It resolves bounded byte sequences and views from the live pool.
The returned state retains the pool, meter and ordered observations.
The implementation supports compiler slots 0, 3, 4, 14–20, 23, 24, 30 and
31. Reads and byte inputs are bounded to 64 bytes. The host language owns
root confinement and OS errors. This API is for trusted images and does
not isolate hostile programs or guarantee rollback on provider failure.

The loader accepts up to 512 argument slots within its 4096-byte envelope.
After the callable table it reads one 8-byte little-endian descriptor per
iteration region. The four u16 fields are global header block, nonzero
activation limit, parent index and parent-present flag. A parent must
precede its child. A pre-tested loop with 64 body executions permits 65
header activations. Execution remains bounded to 4096 steps.

## Live qualification

Use a fresh empty scratch directory for each mutation. With the language
library and VM source on the module path, call the following fixtures
through mncs-gen10 call. Supply a typed u64 argument for the first two.

* tests/live/indexed.mncs, mncs.vm.live.indexed,
  function exercise, with fs_root bound to scratch. Mode 0 returns 15 and
  leaves file y containing AA. Modes 1–6 cover exhausted effects, wrong
  grant, wrong digest, denied operation, malformed arity and absent binding.
* tests/live/process.mncs, mncs.vm.live.process, function exercise, with
  process_capability bound only to /usr/bin/sleep. Mode 4 requests a
  two-second child and cancels it. Modes 3 and 5 refuse before start.
  Fedora needs a working user systemd bus. Unknown cleanup fails closed.
* tests/live/image.mncs, mncs.vm.live.image, functions read and durable,
  accept image bytes and an independently pinned 32-byte digest. The first
  reads one byte at offset 1 of entry 0. The second checks a compiled
  Platform DurableOpReceipt for a two-byte create and verified readback.

The process scope owns its token from start through reap. It reserves four
effects before launch and exposes observations without exporting the token.
It is a typed transaction, with general process HostCall decoding and
multiple concurrent children still open. The native VM and fixtures were
run by the research language toolchain. No system executable was replaced.
