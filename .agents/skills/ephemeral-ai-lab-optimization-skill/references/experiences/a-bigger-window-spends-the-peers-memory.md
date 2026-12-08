# A bigger window spends the peer's memory

Use this when a protocol window, transfer size or buffer size looks like a local
tuning knob, especially when the other endpoint is a kernel client outside your
process.

**In short:**

- A window size is a resource allocation on both endpoints, not just a message
  length in your own code.
- Fewer, larger messages can reduce request counts while making small writes or
  metadata operations more expensive.
- Modelled buffer arithmetic is useful, but it is not measured resident memory.
- Attribution can be confounded by an independent client behaviour; isolate it
  before blaming the window.
- A final stack measurement is not evidence for one change inside the stack.

Terms used here: a **Workspace** is a mounted mutable filesystem view over committed state; the **Store** is the database that holds committed history; a **Commit** publishes Workspace changes into the Store; the **overlay** is the Workspace's private SQLite file for uncommitted changes; the **publication lane** is the short serial part of a Commit that writes to the Store; the **daemon** is the LayerFS filesystem process that serves mounts.

## What happened

[PR #606](https://github.com/Ephemeral-AI-Lab/layerfs/pull/606) concerned the
macOS NFS client.
XNU ties the NFS mount's I/O cache block size to the larger of `rsize` and
`wsize`, up to 1 MiB.
That conclusion came from behavioural evidence plus source analysis.

This made the write window a decision about client memory structure as well as
message size.
The NFS server did not merely send or receive larger RPCs.
The kernel client also organized its cache blocks around the negotiated size.

An initial 1 MiB experiment showed the cost.
A modelled create scenario involved 2,000 small-file writes: 1,000 data files
and 1,000 AppleDouble companions.
At 1 MiB per buffer block, that is 2,000 × 1 MiB of buffer blocks managed over
the workload, or 2 GiB in arithmetic.
That 2 GiB was modelled arithmetic, not measured resident memory.

## What we tried

The large-window experiment used a 1 MiB `wsize` shape.
It promised fewer write messages structurally, but the microbenchmark cost of a
small write rose sharply as the cache block size grew.

It also showed measured metadata regressions.
Create, remove, directory-tree creation, tree traversal and a git workload all
became worse in the diagnostic.
The exact table was not cleanly n=2, so it did not become a clean performance
claim.

Attribution was initially confounded.
An independent AppleDouble `wcc_data` regression existed at the same time.
That regression had to be separated before the window size could be blamed or
cleared.

The merged implementation did not take the 1 MiB shape.
It set the NFS `TRANSFER_WINDOW` and overlay `WRITE_WINDOW` to 256 KiB, with a
compile-time equality assertion.
One full WRITE RPC then matched one engine job, one SQLite transaction and one
publication.
`READ_WINDOW` remained 128 KiB.
The same PR raised the pager cache from 1 MiB to 4 MiB.

## What the numbers said

| Evidence item | Value or before | Value or after | Meaning | Evidence label |
| --- | ---: | ---: | --- | --- |
| XNU cache block ceiling | — | up to 1 MiB | cache block follows maximum of `rsize` and `wsize` | audit of behavioural evidence plus source analysis |
| Create workload writes | 1,000 data files | 1,000 AppleDouble companions | 2,000 small-file writes | audit of workload shape |
| Modelled buffer blocks at 1 MiB | — | 2,000 × 1 MiB | 2 GiB managed across workload arithmetic | modelled arithmetic; not measured resident memory |
| 128 KiB small-write microbenchmark | — | 12.4 µs per 4-byte write | lowest reported cost | measured microbenchmark diagnostic; 1,000 writes behind each reported cost |
| 256 KiB small-write microbenchmark | — | 18.3 µs per 4-byte write | higher than 128 KiB | measured microbenchmark diagnostic; 1,000 writes behind each reported cost |
| 512 KiB small-write microbenchmark | — | 31.0 µs per 4-byte write | higher than 256 KiB | measured microbenchmark diagnostic; 1,000 writes behind each reported cost |
| 1 MiB small-write microbenchmark | — | 56.9 µs per 4-byte write | highest reported cost | measured microbenchmark diagnostic; 1,000 writes behind each reported cost |
| Initial 1 MiB create diagnostic | control | +51.1% | regression | measured diagnostic; exact table not cleanly n=2 |
| Initial 1 MiB `rm` diagnostic | control | +24.9% | regression | measured diagnostic; exact table not cleanly n=2 |
| Initial 1 MiB mkdir-tree diagnostic | control | +12.3% | regression | measured diagnostic; exact table not cleanly n=2 |
| Initial 1 MiB find-tree diagnostic | control | +9.2% | regression | measured diagnostic; exact table not cleanly n=2 |
| Initial 1 MiB git diagnostic | control | +31.2% | regression | measured diagnostic; exact table not cleanly n=2 |
| Merged transfer equality | `TRANSFER_WINDOW` 256 KiB | `WRITE_WINDOW` 256 KiB | one full WRITE RPC matches one engine job, one SQLite transaction and one publication | audit of merged implementation |
| Merged read window | — | `READ_WINDOW` 128 KiB | unchanged | audit of merged implementation |
| Pager cache in same PR | 1 MiB | 4 MiB | increased | audit of merged implementation |
| write64 Write RPCs | 513 | 257 | about half | measured diagnostic of combined four-PR stack; mostly n=2; INELIGIBLE |
| write64 total RPCs | 527 | 270 | fewer RPCs | measured diagnostic of combined four-PR stack; mostly n=2; INELIGIBLE |
| write64 wall time | 123.3 ms | 111.7 ms | lower wall time | measured diagnostic of combined four-PR stack; mostly n=2; INELIGIBLE |
| overwrite Write RPCs | 512 | 256 | about half | measured diagnostic of combined four-PR stack; mostly n=2; INELIGIBLE |
| copy Write RPCs | 1,029 | 517 | about half | measured diagnostic of combined four-PR stack; mostly n=2; INELIGIBLE |
| pure-copy Write RPCs | 516 | 260 | about half | measured diagnostic of combined four-PR stack; mostly n=2; INELIGIBLE |
| metadata wall movement | control | create/rm +0.3%; mkdir/find −0.6%; git +0.9% | small mixed movement | measured diagnostic of combined four-PR stack; mostly n=2; INELIGIBLE |
| create GETATTR movement | control | +24% | regression in create diagnostic | measured diagnostic of combined four-PR stack; mostly n=2; INELIGIBLE |
| daemon CPU, FAST-A | 2,117.7 ms | 1,643.7 ms | −22.4% | measured diagnostic of combined four-PR stack; mostly n=2; INELIGIBLE |
| daemon CPU, FAST-B | 3,266.5 ms | 2,304.6 ms | −29.5% | measured diagnostic of combined four-PR stack; mostly n=2; INELIGIBLE |
| cold-read Read RPCs | 512 | 256 | about half | measured diagnostic; n=1; cold sequence, not full cold-state proof |
| cold-read wall time | 41.6 ms | 37.6 ms | lower wall time | measured diagnostic; n=1; cold sequence, not full cold-state proof |
| cold-read CPU time | 27.7 ms | 23.7 ms | lower CPU time | measured diagnostic; n=1; cold sequence, not full cold-state proof |

## What we learned

A protocol window is a shared resource decision.
Increasing it can reduce the number of requests, but it also tells the peer how
much memory or cache structure to organize around each transfer.
When the peer is a kernel client, that cost does not appear in your process RSS.

In the LayerFS case, the 1 MiB direction made the cost visible.
The merged 256 KiB equality was narrower: it aligned one WRITE RPC with one
engine job, one SQLite transaction and one publication while using the smaller
256 KiB client cache block rather than the 1 MiB shape.
The final diagnostic supports that structural story, but its wall and CPU rows
belong to the combined four-PR stack, not to
[PR #606](https://github.com/Ephemeral-AI-Lab/layerfs/pull/606) alone.

## Which reference this illustrates

- [Hidden trade-offs](../trade-off/hidden-trade-offs.md): fewer RPCs were bought
  with buffer and cache-block costs on the peer.
- [Costly access patterns](../improve/costly-access-patterns.md): message shape
  is part of access cost, and larger messages are not automatically better.

## Sources

- [PR #606](https://github.com/Ephemeral-AI-Lab/layerfs/pull/606), the window
  change, diagnostics and merged equality.
- [PR #604](https://github.com/Ephemeral-AI-Lab/layerfs/pull/604),
  [PR #605](https://github.com/Ephemeral-AI-Lab/layerfs/pull/605) and
  [PR #607](https://github.com/Ephemeral-AI-Lab/layerfs/pull/607), the other PRs
  in the final combined diagnostic stack.
- [Current NFS procedure source](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/engine/crates/layerfs-nfs/src/procedures/program.rs).
- [Current overlay contract types](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/engine/crates/layerfs-overlay/src/contract/types.rs).
- [layerfs-benchmark PR #19](https://github.com/Ephemeral-AI-Lab/layerfs-benchmark/pull/19),
  the public benchmark evidence referenced by the diagnostic.

Caveats: this evidence is scoped to the macOS NFS client. RPC halving is
structural, but wall-time and CPU improvements are combined-stack results, not
isolated [PR #606](https://github.com/Ephemeral-AI-Lab/layerfs/pull/606) results.
The create diagnostic also had the GETATTR regression shown in the table. There
was no release performance admission.
