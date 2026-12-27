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
