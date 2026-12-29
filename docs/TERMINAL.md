# Delegated terminal boundary

The native entry mncs.vm.descriptor.v1::authorize is the policy for a
single physical terminal effect. The provider supplies an authenticated
grant, the original and current kernel device identities, the binding
generation and the currently valid generation, and time remaining.
Never take these observations from a guest request. Zero denies access.
A nonzero result authorizes only that descriptor and that one operation.
Check again for every retry, short write, poll and read.

| Operation | Mask bit | Length |
| --- | --- | --- |
| 1 attach or set mode | 1 | zero |
| 2 query size | 2 | zero |
| 3 poll or read | 4 | zero for poll, one for read |
| 4 write | 8 | 1 through 65536 |

Only explicitly delegated slots 3 through 6 are eligible. An unknown
mask bit, expired lease, generation mismatch or rebound device fails
closed. The host owns private descriptor lifetime and must prevent
concurrent replacement. Device identity alone cannot detect reopening the
same device. On denial release the private handle and restore terminal
settings without accepting new guest data.

This pure policy can be embedded through the Gen-10 C11 backend. It does
not grant authority to an arbitrary HostCall or add a bytecode opcode.
The session adapter owns provider calls and must check signed scope and
freshness before entering the policy. The canonical authority module
continues to mediate ordinary bytecode effects.

Run mncs-gen10 test tests/native/descriptor_tests.mncs with src, the
mncs-test native library and the standard library on the library path.
