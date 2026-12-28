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
header activations. The indexed executor checks the artifact step budget across up to 1024 chunks of 1024 steps.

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

## Complete consumer images

The native full-image compiler now passes Platform's original function
arguments through a live value pool. The trusted adapter constructs spans
with arguments.bytes before execution. Use the digest and operation list
of an independently reviewed image. The create and read fixtures in
tests/live/consumer.mncs accept a byte image, its expected 32-byte payload
digest and a filename. Create also takes content and a write-grant flag.
The tests run the real Platform function and its callees. The image has
no synthetic argument wrapper. The indexed loop now permits enough metered
steps for the complete 1024-entry search. Each step still passes through
the original resource envelope.

### Process HostCalls

The process_host.run entry takes a verified MNCSVM01 image, independent
binding, VM capability environment, program, one argument, working
directory, deadline and resource envelope. It accepts the qualified
Platform ABI with one non-generic local entry 42. The binding selects
operations 32 through 36 in order. The outer process_capability must still
authorize the actual executable. Capability 8 alone grants no OS access.

* Slot 32 decodes a request and returns all nine ProcessResult fields.
* Slot 33 starts an owned child. It requires cancellation and reap grants
  and reserves two additional effects before launching.
* Slots 34, 35 and 36 observe, cancel and reap the active generation.
  The host token stays in the owner. The VM uses a local opaque tag
  (kind 9) with a monotonically increasing generation. No handles enter
  through the external argument ABI. A reaped generation is no longer live.
* A stopped execution with an outstanding child cancels and reaps it,
  charging the cleanup operations. An unconfirmed cleanup produces a
  provider failure. Returning normally with an open handle is an error.

The process ABI uses the pinned std.process declaration layout. Request
and resource record indices are 3 and 2. The decoder validates pool ranges,
word widths, counts, byte cells, deadline and capture limits. It accepts
up to 256 argv entries, each up to 1024 bytes, within the 12288-cell pool.
The public Platform fixtures use a single argument. Inline stdin is limited
to 4096 bytes with up to 256 additional 4096-byte chunks within the shared
pool. Nonempty environment entries and producer-side capture paging remain
unsupported. The owner supports four active children, a maximum of 1024 VM
steps and no cross-session handles. This is a bounded
supervisor. The existing typed cancel_scope entry remains
available for callers that already have a standard ProcessRequest.

### Live test interpretation

The tests/live/process_image.mncs entry reports a count on success. For
VM failures it returns 10000 times the outcome kind plus 10 times its code
plus effects charged. Mode 0 checks the exit status and stdout bytes of
echo. Return 905 means those checks passed while the provider reported
success=false. This occurred on the fast Fedora echo. A delayed helper
returned the same bytes and exit code with success=true. Do not infer
success from exit code alone. Modes 1–8 exercise normal cleanup, grant and
budget refusals, step exhaustion and conditional observation. The
observation variant adds one standard observe call before cancellation.
See evidence/gen10-consumer-images.json for outcomes and exact digests.

### Compact durable images

Bit 15 at offset 44 selects compact instruction rows. Older loaders reject
this count. The digest covers the bit. The bounded profile accepts up to
128 instructions, 256 slots and 4096 bytes. Each compact row starts with
eight bytes for opcode, destination, three inputs, intent, operation and
argument count. Five little-endian u16 words hold the two auxiliaries,
argument offset, type and immediate. The VM validates table bounds before
execution. Callable, function and block checks run in separate passes.

The durable entry in tests/live/consumer.mncs takes image, pin, filename,
content, mode and previous size. Use a disposable root with no stage file.
Mode 0 replaces an existing file using stage as the temporary name. Mode 1
creates or appends. Mode 2 verifies four-byte records starting with MN.
The return contains the seven Platform fields followed by the effect count.

### Process capture and early cleanup

The owner reserves the two requested byte ranges before starting a child.
Each cumulative provider snapshot must preserve the previous prefix. Only
new bytes are stored. Earlier sequence views keep their original lengths.
Each observation still needs 36 record cells. Capture remains limited to
1024 bytes per stream. There is no paging or subscription beyond the
provider snapshot. A reaped launcher with confirmed cleanup needs only
the final reap on interruption. An active child retains cancellation and
reap credits.

Modes 9 and 10 use the Platform start_cancel_reap body adapted to observe
four times instead of cancelling. Mode 9 verifies 900 letters and LF,
cleanup and the terminal status. Return 6 denotes Exited and 909 denotes
Unknown with the same complete bytes and exit code zero. Mode 10 interrupts
after launch. A confirmed terminal child needs two effects in total.
See evidence/gen10-journal.json. The archived provider sets Unknown when
it misses the transient unit before it can establish readiness. Never
derive success from the launcher code alone or retry an effectful command.

The process_values.page reader consumes at most 256 bytes of an existing
VM sequence per call. Start at zero and reuse the returned cursor against
the same snapshot or its verified extension. A cursor at the current end
returns a valid empty page. A cursor beyond the end fails. The more flag
only describes the current snapshot. Check provider status and truncation
separately. Input decoding uses the same validated reader and preserves
chunk boundaries, order and binary zeroes. The 12288-cell VM pool also
contains launch records and descriptors, so maximum sizes are conditional.

### Overlapping children

Each owner holds four private child slots. A monotonic generation selects
the matching slot, even after an earlier slot is reused. Each child reserves
its own capture ranges plus cancel and reap credits. A confirmed terminal
or cancelled child retains one reap credit. Available pool space can limit
concurrency before the slot count does. Teardown visits every live slot.

Compile std.process and tests/live/children.mncs in that order with the
full image compiler. Select mncs.vm.live.children::pair for modes 0–3
and ::binary for mode 4. Call tests/live/supervise.mncs exercise with
the image, independent digest and mode. Grant only /usr/bin/sleep for
pair or /usr/bin/cat for binary. See evidence/gen10-supervision.json.

The pair starts two children, observes the second and reaps in reverse
order. Mode 1 denies observe, mode 2 cannot fund the second start and
mode 3 spends every remaining credit on cleanup. Failed dispatch may
charge an effect without calling the provider. Binary verifies the five
bytes 77, 78, 0, 255, 10 from inline input and two successive chunks.

### Fast exits in typed sessions

The cancel_scope receipt records the initial status at start. If the
launcher is already reaped with confirmed cleanup, the session goes
straight to the final reap. If observation establishes the same facts,
it skips cancellation. The transaction still reserves four credits
before launch because a running child may need every operation.

A confirmed exit requires Exited, cleanup, an exit code and a matching
success bit. An ordinary nonzero exit is definitive but unsuccessful.
A cancelled process can return launcher code zero without succeeding.
Provider failure detail 53 indicates unconfirmed cleanup. Detail 54
indicates cleanup with unresolved terminal status or contradictory exit
facts. The receipt retains the raw launcher code separately. The Fedora
provider may lose transient-unit readiness for fast successful commands.
This requires upstream provider evidence. Do not retry to infer success.

Run tests/live/process.mncs fast with a Boolean and an individual grant
for /usr/bin/true or /usr/bin/false. The five independent true trials in
evidence/gen10-fast-exit.json all reported Unknown. The false trial
confirmed exit code 1. Both paths used only start and reap.

The pool uses three banks of 4096 cells. Logical spans may cross either
boundary. Four simultaneous children can reserve both 1024-byte streams
each with 4096 cells left for all other values, including observations.
Reservations persist for the session because prior views can escape.
For a live full-budget pair, set both 64-byte limits in a private copy of
children.mncs to 1024 and compile pair. Mode 0 returned [0,7,7,2] with
payload baa670a9c16114e8665ce1be8477dad1291607a18dc183e41da9d3e647ce66d3.

Compile std/process.mncs and tests/live/four.mncs with entry
mncs:0.2:function:mncs.vm.live.four::four. Supervise mode 5 takes
payload 383b0a9e10185aea181654e9b3d91a28c49fdeb1e4339e9cf44d97d26d83436b
and a sleep grant. Fedora returned [0,12,12,2] with four Running
handles before any cancellation and four confirmed cleanup results on
reap. The fixture deliberately requires all four starts to succeed.
This checks reservations, not the volume produced by sleep.

### Opt-in Fedora process stream provider

Use mncs.vm.process_stream.v1.run with a ProcessRequest naming a trusted
single-target binding from mncs-compiler/tools/process_runtime. Grant that
binding and the same fresh, private directory as both fs_root and current_dir.
Only use this with a trusted supervisor, executable, environment and arguments.
The target shares the adapter's user and directory. This is not a sandbox.
Reserve room for the adapter and the target in the process envelope.

The request limits govern the adapter pipes. Reserve at least four stdout
bytes for its receipt. The target has a separate fixed 4096-byte retained
prefix per stream. The provider drains both concurrently. The MNCS caller
reads 64-byte pages after confirmed cleanup. Each invocation needs a fresh
directory. The general std.process ABI and HostCalls 32–36 are unchanged.

The owner requires a contained Running handle before creating go (byte 1).
The adapter must exit successfully with a four-byte receipt consisting of
version 1, signal flag, target exit code or signal number, and truncation
bits (stdout 1, stderr 2). Check error first, then signalled, code and
both truncation flags. A target exit of 127 differs from failure to exec.

| Error | Meaning |
|---|---|
| 0 | Valid target receipt |
| 1 | Nonempty workspace |
| 2 | No handle |
| 3 | Readiness refused |
| 4 | Adapter, status or cleanup failure |
| 5–6 | Workspace shape or stream identity mismatch |
| 7 | Invalid receipt, size or flags |
| 8 | Incomplete page read |
| 9 | Insufficient receipt budget |

Run the compiler's tools/process_runtime/check.py with this checkout
and the language library as arguments. The live fixture uses the research
bytecode host with real user-bus effects. Coverage includes binary cat,
signal termination, exec failure, target exit 127 and simultaneous overflow.

For the live variant compile with -DMNCS_LIVE and use transact(req,true).
Rebuild older live adapters. Each combined 1024-byte retained window is
verified against the preceding prefix and acknowledged before more output.
The ninth possible acknowledgement is EOF. Error 10 indicates a missing
barrier, 11 a changed prefix, and 12 an invalid marker or length. The
original non-live run(req) adapter still uses the four-byte receipt.

### Standard process_run with a live stream provider

mncs.vm.stream_host.v1.run uses the process host's normal sealed image
admission, opcode 31 authorization, frame validation, argument decoder
and result packing. It admits one launch per workspace, via slot 32 or 33.
The operator pins the binding path and private cwd. The outer process and
filesystem grants belong to the provider. The guest receives no filesystem
authority and is charged one process effect. The provider separately records
its bounded transport operations. Slots 33 through 36 share process_host ownership and cleanup reserves.

Use the binary entry in tests/live/children.mncs (payload
edde441e1d36f87750856156fd38e7fe6b8d2be6576aac0bf995308ece94efda)
with tests/live/bound.mncs and the compiler's MNCS_LIVE producer binding.
Grant the binding and a fresh 0700 workspace. The result is
[0,1,17,1,1024,1024,1,1] for successful VM execution, one effect,
target code 17, code present, two bounded lengths and both truncation flags.
Deny slot 32 and expect [3,1] without any external effects.
The 4096-byte provider prefixes remain outside the standard 1024-byte
ProcessResult views. Signal termination has no target exit code.
An incomplete adapter receipt is a provider failure.

### Live lifecycle qualification

Compile std/process.mncs followed by tests/live/window.mncs with the
direct source compiler. Use the mncs.vm.live.window entry points below.
Pass each sealed image, its independent pin, the absolute MNCS_LIVE
producer binding and a fresh private cwd to tests/live/bound.mncs
function lifecycle. The provider grant and fs_root must match them.

| Entry | Payload pin |
|---|---|
| collect | be4c508cb1c4ff615c72c22b1b219e154d11ef392d18b1560d4d37b6a26e8458 |
| stop | bd8167515bbb209cbc4589ee887dd7fe64e82746d3db08295d39aae317e20825 |

With observe allowed, collect returned [1,3,17,1,1024,1024,1,1].
The fields report status, guest effects, exit code and presence, stream
lengths, launcher reap and cleanup. Each observe accepts at most one ready
window, keeps earlier bytes if nothing is ready and never waits for a new
window. Reap resumes at the saved cursor. Cancellation preserves the last
acknowledged prefix. Denying observe returned [3,4] with confirmed cleanup.
Use process_host for several children in one session.

The progress entry (4608d06057e86f5bdc881ce0d5115c762d4f383827a297e6e38894e55a0e1026)
returns its third observation after reaping. The compiler's concurrent
check exercises it in two parallel sessions with independent exact grants.
Each session owns one workspace. The VM keeps the provider prefix outside
the guest value pool. Guest observations retain their declared bounds.

### Compiled ProcessCapture

The compiler selects the result ABI for each operation 32 instruction.
Instruction intent 0 denotes ProcessResult and 8 denotes ProcessCapture.
Both row formats authenticate this field in the sealed image. The VM
rejects unknown process intents and nonzero intents on lifecycle calls.
Never infer the result from the requested lengths. Pin the reviewed image
independently of the caller. Deploy this VM before admitting tagged images.

Use mncs.vm.stream_host.v1.run for a pinned guest making one call via
the live adapter. Older untagged capture images require the explicit
run_capture entry. Recompile mixed guests with the updated compiler.

The operator grants slot 32, a fixed live adapter and a fresh private
workspace. The guest receives no filesystem grant. Each output limit must
be in 0..4096. Admission checks the pool for both requested byte ranges,
up to two page descriptors and the nine result fields before launching.
A stream with no retained bytes has zero pages. Otherwise the guest gets
one exact-length byte page. A short page is not evidence of truncation.
Bytes lost to either the adapter bound or the request limit set the
corresponding truncation flag. Larger limits fail before process start.
This profile covers one page per stream of the standard capture type.
Lifecycle observations retain their original 1024-byte bounds.

The compiled fixture tests/live/pages.mncs indexes the last byte of
2048-byte stdout and 4096-byte stderr. Its scalar result is 32767.
Use the compiler's tools/process_runtime/check_pages.py to reproduce it.

### Direct multi-page capture

mncs.vm.process_host.v1.run accepts both result schemas in one pinned
guest. The mixed fixture calls run and capture with equal limits and reads
the final byte from each representation. Use run_capture only for legacy
images whose operation 32 calls all return ProcessCapture. Grant the target executable directly. This path needs
only process_capability and calls the standard capture provider. It checks
the request's program and current directory against the host inputs.
The provider supplies exit, timeout and truncation results unchanged.

Each call preflights nine fields plus both requested byte limits and one
descriptor per started 4096-byte page. These must fit the remaining
12288-cell VM pool, including earlier arguments and results. At most three
pages can fit on either stream. The two streams share the budget.
Oversized aggregate reservations halt before launch. Nested page
descriptors are contiguous, with separate byte spans in the pool.
An empty stream has no descriptors. Only the final page may be short.

Use stream_host.run for the live workspace adapter. The direct
entry returns completed captures. It does not expose incremental lifecycle
windows.

### Direct live observations

The direct process_host.run entry accepts a provider budget of 0 through
4194304 bytes per stream for standard run and start. It reserves only
min(limit, 1024) bytes per stream in the VM for the standard flat result
or lifecycle observation. Each observation checks the previously observed
prefix and writes only newly visible bytes. A truncation flag can mean
the prefix is shorter than the captured stream. It does not by itself
mean the provider exhausted its budget. The completed ProcessCapture
path retains its separate pool admission rules.

The progress fixture starts two writers under one program grant. A
separate invocation of that same test target waits for both writes.
The guest observes one random byte on each of two different pipes and
passes them to a release invocation. The writers compare their own byte
before filling both streams and exiting. The target owns the test files
in a private directory. The VM has no filesystem grant. Denying observe
must prevent release and unwind both handles.

The live rounds fixture exercises repeated observations on the same two
handles. Each writer adds 256 random bytes to its own pipe and waits for
the guest to relay the last byte of that segment. The guest checks both
cumulative lengths at 256, 512, 768 and 1024, then reaps in reverse order.
The compiler process_runtime harness also builds a two-round variant that
returns with both handles outstanding. The session must report provider
failure and charge both cancellations and both reaps. This fixture covers
incremental consumption within the flat window only.

### Paged live process HostCalls

The optional library root `profiles/paged` provides
`mncs.vm.paged_host.v1::run` with the same arguments as process_host.run.
It requires the Gen-10 paged observation runtime and standard process
overlay from the compiler bootstrap directory. Normal VM builds retain
their original Stdlib. Standard flat images retain intent zero.
Intent 9 selects ProcessPagedObservation only for observe (34), cancel
(35) and reap (36). The original host rejects that marker. Intent 8
still denotes completed capture on operation 32.

Use the paged entry only for guests that can reserve the full requested
capture limits. Starts check both limits against the remaining 12288
cells before launch. Each snapshot adds 36 fields and one descriptor
per nonempty 4096-byte page. The byte spans are shared within a child
generation. The provider returns cumulative snapshots. The VM validates
the retained prefix, writes only the new bytes and keeps earlier page
lengths immutable. There is no sliding window or reclamation on reap.
The owner retains its ordinary capability, cleanup and effect budget
checks. A denied observation unwinds active children.

Run the compiler's tools/process_runtime/check_paged_live.py to exercise
the sealed two-child challenge, denial, invalid start intent, exhausted
pool and explicit cancellation paths.
