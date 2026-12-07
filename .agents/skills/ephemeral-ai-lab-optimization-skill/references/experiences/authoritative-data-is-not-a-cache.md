# Authoritative data is not a cache

Use this when a memory bound or eviction policy touches data it cannot recompute.

**In short:**

- Cached data may be dropped without data loss because it can be recomputed.
- Authoritative data cannot be dropped without changing the user's answer.
- If memory is bounded, use admission control, spill ownership or an explicit
  error before accepting the data.
- Silent eviction can turn a successful exit code into data loss.
- Moving bytes to disk is a trade-off: memory becomes bounded, while disk use
  and disk errors become part of correctness.

LayerFS terms used below: a **Workspace** is a mounted writable filesystem view; the **overlay** is the Workspace-private mutable state; a **Commit** publishes Workspace changes; the **Store** is the database holding committed history; a **Sandbox** is an isolated execution environment; the **NFS export** is the local server view that exposes one mounted Workspace on macOS. An **AppleDouble companion** is a `._` file a macOS client uses for metadata beside a file.

## What happened

The live macOS NFS export serves AppleDouble companion bytes for client
metadata.
Those bytes hold extended attributes and related resource data.
They are export-local and ephemeral.
They are not Store extended attributes.
They never reach the Workspace, overlay or Commit.

That ephemeral scope does not make them disposable while the export is live.
The client wrote them as metadata.
The server cannot recompute them.
Within the export's lifetime, they are authoritative.

The baseline implementation bounded memory with a fixed entry count and a
fixed total body size.
Copies up to the admitted boundary succeeded.
The next copy failed visibly.
The server refused the operation, and macOS reported that the extended
attributes could not be copied.

A later prototype treated companions more like a memory cache.
It evicted least recently used entries.
Copy commands then kept succeeding past the old boundary.
When the client-side attribute cache expired and the files were scanned
again, some extended attributes were gone.
The successful exit codes had hidden the loss.

A spill prototype showed the opposite design direction.
Bodies could move out of memory and still be retained.
That preserved the metadata, but it consumed substantial disk.
PR #636 was closed unmerged.

The merged replacement was split into a codec, disk spill, inode and
hard-link ownership, a bounded index and `nordirplus` handling.
`nordirplus` is a macOS NFS mount option.
It disables READDIRPLUS, the directory-listing form that carries attributes,
with the intent that companion lookups reach the server.

## What we tried

The baseline failed explicitly at its admission boundary.
That behavior was visible rather than silent.
It still made ordinary copies hit a fixed entry cap.

The least-recently-used eviction prototype removed that visible failure.
It did so by discarding data the server could not recompute.
That was the central failure.
A cache eviction policy had been applied to authoritative bytes.

The spill prototype kept the bytes.
It showed that memory could be bounded without losing the metadata.
It also showed the cost: spill files and payload bytes accumulated on disk.
The answer was not "more memory".
It was explicit ownership of where authoritative bytes live.

The final design keeps memory bounded and spills companion bodies to disk.
Byte-exact complete AppleDouble images can be decoded without taking a
slotted entry.
Hard links share one companion because ownership follows the inode.
The index and each companion remain bounded.
There is no fixed total spill-disk budget.
Disk use relies on host capacity and host errors.

The final `HELD` admission limit is an owner-approved scoped waiver for this
export-local shim.
It is not a Workspace or Sandbox capacity.

## What the numbers said

| Evidence | Numbers | Label and reading |
| --- | --- | --- |
| Baseline admission boundary | Copies 1–4,095 succeeded; copy 4,096 failed; `cp` could not copy extended attributes: `Operation not permitted` (macOS `EPERM`); the server refusal was `NFS3ERR_ACCES` at 4,096 entries | Measured functional reproduction; sample count not stated. |
| Baseline configuration | `FILE_BYTES` 1 MiB per companion; total-body cap 64 MiB | Audit of design constants, not a measurement. |
| Unmerged eviction prototype | Copy exit 4,300/4,300 in the 4 KiB series and 4,300/4,300 in the 1 MiB series | Measured copy outcomes; sample count not stated. Success here means the copy command exited successfully, not that metadata survived. |
| Silent loss in the same prototype | 208/4,300 4 KiB copies and 204/4,300 1 MiB copies lost extended attributes when scanned after the attribute cache expired | Measured scan after cache expiry; sample count not stated. The loss count is an audit of retained metadata. |
| Spill prototype retention | 4,300/4,300 copies in each size retained extended attributes; 30,000/30,000 continuous copies completed | Measured prototype evidence recorded in the tracker; sample count not stated. |
| Spill prototype disk cost | 29,394 spill files and 1,587,276 KiB payload after the continuous-copy run | Measured prototype evidence recorded in the tracker; sample count not stated. It shows retained bytes, not a performance result. |
| Final design constants | `HELD` 65,536 slotted entries; `FILE_BYTES` 1 MiB; `RESIDENT_BYTES` 32 MiB | Audit of current design constants, not measurements. |
| PR #714 fresh-mount proof | 600 files with about 100 KiB of attributes each were copied in each of 3 fresh Sandboxes and mounts; 600/600 data and attributes were byte-identical each time | Measured proof, one run in each of 3 fresh instances. The attribute size is an estimated workload size. |
| PR #714 spill evidence | 326 bodies spilled; 29,784 KiB on disk | Measured proof evidence from the same three fresh-instance runs. It records where retained bytes went. |
| PR #722 macOS copy proof | 5,000/5,000 copied files identical in 29.4 s | Measured single run. This is proof evidence, not a speedup claim. |
| PR #722 hard-link and release checks | Hard-link checks 25/25 and 20/20; unmount `unreachable=0` | Measured audit checks in the same macOS proof. |
| `nordirplus` hard-link reproduction check | 0/5 reproduced with default options and 0/5 with `nordirplus` | Audit of reproduction attempts. It does not prove a fix. |

## What we learned

General rule first: eviction is safe only for data that can be recomputed or
refetched from an authoritative owner.
If the data is itself authoritative, eviction is deletion.
The design must either refuse admission before accepting it, give it an owned
spill location, or place it under an explicit bound whose error is visible.

A successful system call or copy exit is not proof of retention.
The check has to happen after client-side caches expire and against the data
the user can still read back.

Resource bounds also need honest accounting.
Moving authoritative bytes from memory to disk does not make their cost
vanish.
It changes which resource owns the cost and which errors can occur.

In the LayerFS case, the companion bytes are temporary and never become
committed state.
That limits their lifetime.
It does not permit silent eviction during that lifetime.
The merged design bounds memory, spills bodies, follows inode ownership and
keeps admission failure explicit at the scoped `HELD` waiver.

## Which reference this illustrates

- [Correctness of a speedup](../prove/correctness-of-a-speedup.md): a faster
  or smoother operation is wrong when it loses the user's data.
- [Hidden constraints](../prove/hidden-constraints.md): a fixed cap can hide
  behind success until the boundary is crossed.

## Sources

- layerfs-project#331 (internal tracker)
- [PR #636](https://github.com/Ephemeral-AI-Lab/layerfs/pull/636),
  closed unmerged
- [PR #713](https://github.com/Ephemeral-AI-Lab/layerfs/pull/713),
  [PR #714](https://github.com/Ephemeral-AI-Lab/layerfs/pull/714) and
  [PR #722](https://github.com/Ephemeral-AI-Lab/layerfs/pull/722)
- Current implementation:
  [companions.rs](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/engine/crates/layerfs-nfs/src/apple_double/companions.rs)
- Current architecture:
  [nfs.md](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/engine/kernel-routes/nfs.md)

Caveats: the prototype figures are evidence about retention and resource use, not qualified performance measurements. The `nordirplus` change is not claimed as a proven fix because the target issue did not reproduce in either configuration.
