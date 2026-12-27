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
private cwd equal to fs_root, no caller arguments and finite deadlines.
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
