# Shared counters can invent scaling

Use this when a per-call trace or counter comes from a process-wide or session-wide
total and several calls can overlap.

**In short:**

- A shared total is not one call's work. Under concurrency it can include work done
  for overlapping calls.
- Prove attribution before accepting a scaling exponent or optimizing the path it
  seems to indict.
- Separate dimensions that only happen to grow together. Tree size and directory
  width are different inputs.
- A bounded exact memory of facts can be a good trade-off when the alternative is
  deriving them in a serial section.

LayerFS terms: a **Workspace** is a mounted writable view for one agent call; the **Store** is the one database holding committed history; a **Commit** publishes a Workspace's changes; the **publication lane** is the short serial section where a Commit is made visible.

## What happened

[Public issue #367](https://github.com/Ephemeral-AI-Lab/layerfs/issues/367) reported
a worrying shape. A one-file `fs.rm` seemed to use more SQL VM steps as the tree held
more files. The fitted exponent was far above the allowed limit.

The first reading treated the traced SQL value as the remove call's own work. That
reading was wrong. The value was a delta of shared Store writer and reader session
totals. When calls overlapped, one call's delta could include work performed for
the others.

A later attribution pass used own-work windows. With those windows, the same kind
of remove was almost flat as tree-file count grew. The apparent superlinear scaling
was an artifact of shared counters.

A real, narrower cost remained. It scaled with the number of entries in the direct
parent directory, not with the whole tree. It also sat outside the publication lane.

The missing fact was the count of child directories, named `subdirs`, used for the
parent's directory link count. Deriving it meant listing the parent and reading
inode values. A cache keyed by the parent's content root missed after a Commit,
because the Commit changed that root.

## What we tried

**Trusting the original counter failed.** It produced a strong exponent, but the
counter did not belong to the call being measured. Any optimization aimed at tree
size would have been aimed at an artifact.

**Own-work windows worked.** They separated work by the call class that actually
performed it. The corrected picture did not show runaway growth in tree size.

**A root-keyed cached count failed.** The key was the parent directory's content
root. A Commit changed that root, so later lookups missed and derived the count
again.

**The accepted shape was smaller and bounded.** During Commit construction, before
the lane, the implementation now remembers exact directory-count information for
at most a fixed number of changed directories. Past that bound it derives the
information on demand. The serial section does not pay for a whole-directory walk
it does not need.

## What the numbers said

| Quantity | Values | Evidence |
| --- | --- | --- |
| Original SQL VM-step exponent for one-file `fs.rm` | 1.573 over 8 ranges | modelled from measured replay telemetry |
| Gate limit for that exponent | 0.05 | audit of the gate input |
| Own-work VM-step p50 endpoints | 7,831 at 1,686 tree files; 7,963 at 2,871 tree files | measured own-window classes in replay telemetry |
| Tree-file growth between those endpoints | 1.70× | audit, arithmetic from measured endpoints |
| Corrected own-work exponent | 0.03 | modelled from measured own-window classes |
| `files.change` time in small-directory trace rows | 1.1 ms and 1.5 ms | measured own-window trace classes |
| `files.change` time in affected notes trace rows | 6.8 ms and 5.6 ms | measured own-window trace classes |
| Writer work in the detailed rows | 86–96 statements | measured own-window trace classes |
| Direct parent width in the detailed rows | 24–211 entries | measured own-window trace classes |
| r40 clone measurement protocol | one sample per remove | audit of the measurement protocol |
| Host load for the r40 clone rows | 7.1 | measured during the detailed rows |
| Exact directory-count information retained | at most 256 changed directories per Commit | audit of the implemented bound |

Caveats: the original exponent was an attribution artifact. The corrected exponent
has not yet been replayed as the gate input. A separate cold-process growth
observation, a modelled exponent of about 0.6 over three one-sample points, remains
open.

## What we learned

The general rule: ask what a counter counts before asking what its trend means.
A shared aggregate can scale because the measuring window filled with neighbours,
not because the measured call did more work. Concurrency makes attribution part of
the measurement.

The LayerFS case: shared Store session totals invented tree-size scaling for a
one-file remove. Own-work windows reduced the exponent from alarming to nearly
flat. The remaining cost followed direct parent width and stayed outside the
publication lane. The useful fix was not a larger serial section. It was a small,
bounded memory of exact directory facts collected before the lane.

## Which reference this illustrates

- [Concurrency and contention](../improve/concurrency-and-contention.md): shared
  mutable state can distort both cost and attribution; keep the serial section small.
- [Detecting slowness](../diagnose/detecting-slowness.md): a growth exponent is
  only as good as the counter and dimensions behind it.

## Sources

- [Issue #367](https://github.com/Ephemeral-AI-Lab/layerfs/issues/367),
  [comment 6280493807](https://github.com/Ephemeral-AI-Lab/layerfs/issues/367#issuecomment-6280493807),
  [comment 6282400945](https://github.com/Ephemeral-AI-Lab/layerfs/issues/367#issuecomment-6282400945).
- [Contended SQL attribution record](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/352/fixes/057-r030-a1-contended-sql-attribution.md).
- [Directory count after Commit record](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/352/fixes/059-r039-a1-directory-count-after-commit.md).
- [Current directory-count implementation](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/engine/crates/layerfs-vfs/src/base/link_counts.rs).
