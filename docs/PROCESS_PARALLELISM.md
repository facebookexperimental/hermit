# Experimental process parallelism

The admission model in `detcore-model/src/parallelism/admission.rs` is a
precondition checker, not evidence that guest processes execute in parallel.
It currently retains unsatisfied execution obligations and authorizes no live
overlap. A conflict-free memory map does not prove non-interference.

## Admission

Before a compute wave, collect every live task's complete memory map while
holding all compute and native-effect custody. Bind each observation to its
task and `MmId` exec generation. Missing, partial, malformed, contradictory or
duplicate observations refuse admission. Census order cannot choose domains;
the model sorts by deterministic task identity, while the proposed wave keeps
its policy-selected order.

Tasks sharing an `MmId` occupy one domain. A writable shared mapping also
joins every task mapping overlapping bytes of the same device/inode backing,
including read-only and private file mappings at different virtual addresses.
Domains are transitively closed over all live tasks, including tasks omitted
from the wave. Unknown shared-anonymous identities are conservatively joined.
Private copy-on-write mappings alone do not join address spaces. At most one
selected task may occupy each domain.

For this increment every shared mapping refuses overlap, including read-only
mappings: the map cannot exclude writable aliases outside the census. Ordinary
shared pipe and file descriptors need not serialize private computation for
their entire lifetime, but all their effects must occur under the exclusive
global effect lease, with no compute lease active.

The following obligations remain explicit and cannot be cleared by a caller's
boolean or by a benchmark avoiding the relevant operation:

| Obligation | Evidence still required before overlap |
| --- | --- |
| Interception | Stop before every syscall effect, clock/instruction result, signal delivery and lifecycle effect; no passthrough escape |
| Native CPU identity | Mediate raw RDPID and LSL; masking CPUID advertisement does not prevent either instruction |
| Bootstrap state | Complete provenance for inherited mappings, descriptors and native registrations |
| AIO/io_uring | Exclude or order retained completions into private buffers, including inherited registrations |
| Device/DMA | Exclude or order device writes and opaque ioctl registrations |
| userfaultfd | Exclude external fault resolvers and order all page changes |
| External backing | Stable readable file backing and no writer outside the controlled run |
| Background operations | Retain custody through native completion and deterministic readmission, even after host return |
| Terminal cleanup | Finish robust-futex and clear-child-tid writes under effect custody before another compute grant |
| rseq | Verify actual native registrations and exclude or mediate kernel writes |
| Instrumentation | Retained ownership for patching, trampolines and provider buffers visible to the guest |

Readable `[vvar]` and `[vvar_vclock]` pages are separately refused as
kernel-written mappings. Other special mappings, including the vDSO, require
classification and instrumentation ownership; a name or read-only protection
does not prove immutability. Ptrace currently patches normal vDSO entrypoints
but has no general interception for raw vvar loads, RDPID or LSL. These remain
open admission obligations, not a proved property of ordinary compiler code.

Strict mode already refuses several new AIO, io_uring, rseq and System V calls.
That does not establish initial-state provenance or cover userfaultfd, which
can reach the kernel. `MemoryMetadata`'s shared-futex records are useful
bookkeeping, but are not a complete bootstrap or kernel-writer census.

Admission must be reconsidered after clone, exec, mapping/protection changes,
descriptor imports or creation of a native reference. Uncertainty is resolved
before the next grant. A supported deterministic serial path may remain serial;
an unmodelled asynchronous effect needs a named run refusal. Neither a later
fallback nor agreement of repeated outputs repairs an earlier unsafe overlap.
