# Scoped child pairs and short prompts

mncs.vm.process_session.v1 exposes supervise_pair(a, b, cancel_both) over two
standard process requests and the process_capability grant. Supply finite
deadlines. Reserve enough host effects for two starts, two cancellations
and two reaps. The owner starts both before waiting, returns observations
in request order, and cleans up the first on second admission failure.
Only the first admitted slots contain owned results. With no admission,
both slots contain the initial refusal. cleaned describes releases. complete
requires definitive exits for both children, even when one exits nonzero.
Check individual success and truncation before consuming results. An Unknown
fast exit never establishes completion. The standard provider retains at
most 1024 bytes per pipe per child. The pair does not share a live spool.

mncs.vm.process_stream.v1 now advances an explicit windows cursor on every
acknowledgement. rounds remains zero until EOF. An optional short first window
can precede full windows and a final partial tail. Both streams are prefix
checked before acknowledgement. Retention remains 4096 bytes per pipe.
The compiler process_runtime checks exercise the live Linux protocol.

## Live paired transport

Use mncs.vm.stream_pair.v1.run(first, second, cancel_after_prompt) with
two standard requests directed at one MNCS_PAIR live adapter, a fresh
private cwd equal to fs_root, bounded arguments and finite deadlines.
The caller grants process_capability and fs_root with process_run,
fs_list, fs_read and fs_write. Both targets must be trusted to respect
the shared private workspace. This is not isolation between adversaries.

The owner creates two independent sets of output, error, marker and
acknowledgement files. It starts both adapters before releasing go. No
new names appear during capture. Each producer waits for its own ack
before advancing. Each pass checks both lanes once, including when one
has already reached EOF. There are at most 512 passes, ten windows per
lane including one optional short prompt and EOF, and 4096 retained bytes
per pipe per lane. Keep sufficient execution budget for cleanup. Excess
output drains with explicit truncation flags. Order is request order.

Pair.error zero requires both definitive adapter receipts. Inspect per-child
code, signal and truncation separately. Values 1–6 indicate admission,
start, containment or workspace errors, 7 a lane protocol error, 8 an
explicit stop after both first observations, 9 an invalid completion and
10 the polling bound. A stopped pair may carry partial data. Only accept
a complete result when cleaned is also true. Recreate the workspace on
retry. The standard process provider still captures 1024 bytes per pipe.

## Bytecode guest profile

Use mncs.vm.stream_host.v1.run_profile with paired=true and the same
arguments as run. Bind a verified image to a fixed MNCS_PAIR adapter
and an empty private working directory. The binding must grant start,
cancel and reap. Observe requires its own permission. The ordinary run
entry retains single-target behavior. The paired profile supports one
batch per workspace with up to 255 guest arguments per child. Each guest supplies
its own stdin, capture limits and deadline. The provider supplies the
lane number and releases both children after the second admitted start.
A synchronous run, a third start or a reap before rendezvous is refused.
A guest may cancel and reap an unmatched first start.

Observation advances each live lane by at most one window. Reap services
both lanes until the requested lane reaches EOF, then verifies its private
receipt. The other child remains owned until its own reap or session
cleanup. Guest observations expose the request-limited prefix and target
exit code. The adapter receipt stays private. Resource reservations,
generation checks and cleanup use the same process_host owner as the
single-target profile. Give the outer interpreter sufficient step budget
for the bounded transport loop and cleanup.

For the direct stream_pair API, error 11 means an adapter exited before
acknowledged EOF. A lane with a legitimate nonzero target exit still
requires a successful adapter receipt.

The adapter must be built with MNCS_PAIR_ARGS to accept nonempty argv.
Reserve one slot for the lane. The provider encodes literal dollars as
%D and percent signs as %% before systemd-run can expand them. The
adapter removes the lane and decodes once before execv. Empty arguments
remain separate. NUL, inconsistent counts and arguments over 1024 bytes
after encoding fail admission. Use the matching adapter only with trusted
targets and arguments. Fixed MNCS_WORKER_APP profiles reject extra argv.

## Ordered groups of one to sixteen

Call mncs.vm.process_group.v1.supervise(requests, cancel_all, allowance)
with up to 16 standard ProcessRequest records for one granted program.
Supply valid provider requests and reserve at least three effects per
child. The allowance checks the caller's declared reservation. Actual
authority and runtime limits remain with the provider. Each request
needs a finite deadline. No handles escape the transaction.

On a refused start the owner cancels all previously admitted children
before reaping them in request order. Explicit cancellation follows the
same order. observations contains exactly the admitted prefix. complete
requires definitive exits for the entire batch and can include nonzero
exit codes. Always inspect individual results. A cancelled batch has
complete false even when all children were cleaned up. error 1 means
invalid batch, 2 insufficient allowance, 3 refused admission, 4 cleanup
unconfirmed and 5 unresolved exit. Standard observations retain up to
1024 bytes per pipe. The live spool protocol remains a separate pair API.

## Compiled streaming cohorts

Use mncs.vm.stream_host.v1.run_width with the same arguments as run_profile
and a final u64 width in place of the paired flag. Width 1 selects the
single-target path. For widths 2 through 4, install an MNCS_PAIR adapter
with matching MNCS_LANE_COUNT. The host chooses the width and assigns
each lane once. Reserve a fresh private workspace with four entries per
lane and one shared release file. All children must start before the
release file appears. A cancelled or reaped child cannot be replaced.

Each observe services at most one window per active lane. A blocking
reap continues servicing all unfinished peers. Per child the adapter
retains up to 4096 bytes on each stream. The standard observation exposes
only the requested prefix up to 1024 bytes per stream and its truncation
flag. The guest must supply enough pool capacity and cleanup credits.
The quartet fixture starts four children and reaps in reverse order.
