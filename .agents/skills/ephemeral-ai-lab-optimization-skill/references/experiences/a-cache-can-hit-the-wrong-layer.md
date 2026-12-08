# A cache can hit the wrong layer

Use this when a cache prototype is attractive because bytes are easy to reuse, but
the expensive work is locating, decoding or deciding rather than reading those bytes.

**In short:**

- Cache the expensive lookup layer, not only the layer whose bytes are easiest to store.
- A hit in the wrong layer can remove storage reads while leaving per-item lookup
  work untouched.
- Test a new cache alone and on top of the cache already shipped. Overlap can make a
  prototype look useful only in the first test.
- No time improvement plus higher memory is a memory trade-off without a measured
  benefit.

LayerFS terms: a **Workspace** is a mounted writable view for one agent call; the **Store** is the one database holding committed history; an **object** is one immutable unit of stored content; a **pack** is a larger stored unit holding object content; the **daemon** is the process that serves mounted Workspaces; **CanonicalCache** is the daemon's cache of committed immutable content.

## What happened

A prototype added a shared pack tier for a warm daemon. The measurement used a fresh
second Workspace after a first Workspace had run once and been discarded without
measurement. The daemon stayed warm. The existing CanonicalCache was kept at 8 MiB
in the isolation arm so the new tier's effect could be seen.

The large scan cases told the important story. In `ls -l` over 10,000 entries and in
`find`, about 40,000 Store reader statements were per-object locate calls. Actual
pack reads were only a small part of that count.

That mattered because the proposed tier cached a lower layer. A CanonicalCache hit
skips the reader path. A pack-tier hit still leaves the locate lookup. The cache was
aimed at bytes, while the statements were spent finding objects.

The prototype did reduce reader-statement counts in `vitest` and `tsc -b`. In the
scan cases it barely moved the count, because locate calls dominated and pack reads
were rare.

The prototype also did not keep range reads. `vitest` still read several megabytes
of ranges even when whole-pack bytes fell to zero.

## What we tried

**Isolating the shared pack tier was the right experiment.** Keeping the existing
CanonicalCache small prevented the old cache from hiding the prototype's effect.
The counters then showed exactly which statements the tier removed.

**The tier failed where the lookup cost dominated.** In `find` and `ls -l`, the
statement count stayed close to the base count. Removing pack reads could not help
much, because pack reads were not the expensive layer.

**Range reuse failed too.** Whole-pack bytes were zero in every case, but `vitest`
still read 5.4 MB of ranges. The byte savings were narrower than the cache's shape
suggested.

**Wall time did not rescue it.** No improvement appeared beyond the declared noise.
RSS point samples rose by a few megabytes in the large cases.

**Adding the tier to a larger CanonicalCache failed differently.** With the larger
existing cache, warm-Store statements were already zero or near zero. The extra tier
had no warm work left to remove. The memory cost was still visible in the larger-cache
comparison: in `vitest`, the RSS point sample rose from 57.5 MB to 71.9 MB.

The owner chose the 64 MiB CanonicalCache and dropped the shared pack-tier prototype.

## What the numbers said

| Quantity | Values | Evidence |
| --- | --- | --- |
| CanonicalCache size in the isolation arm | 8 MiB | audit of the arm configuration |
| `ls -l` over 10,000 entries and `find` | about 40,000 per-object locate statements in each; pack reads of 109 and 2,234 across the pair | measured, one sample per arm |
| `vitest` Store reader statements | 10,749 → 7,414 | measured exact counts, one sample per arm |
| `tsc -b` Store reader statements | 3,947 → 2,940 | measured exact counts, one sample per arm |
| `find` Store reader statements | 39,624 → 37,506 | measured exact counts, one sample per arm |
| `ls -l` Store reader statements | 40,551 → 40,442 | measured exact counts, one sample per arm |
| Whole-pack bytes in the shared-pack arms | 0 in every case | measured exact counts, one sample per arm |
| `vitest` range reads after the tier | 5.4 MB | measured exact bytes, one sample |
| RSS point-sample increase in large cases | about 2–16 MB | measured point samples, one sample per arm |
| `vitest` RSS point sample with the tier added to the larger cache | 57.5 → 71.9 MB | measured point samples, one sample per arm |

Caveats: all arms were one sample each. The counts were exact, but wall time was
noisy. These were warm-Store diagnostics, not cold measurements. RSS values were
point samples, not peaks.

## What we learned

The general rule: a cache must sit at or above the layer whose cost it removes.
If the cost is a lookup, caching the bytes found by that lookup does not remove the
lookup. Count the operations by layer before choosing what to cache.

The LayerFS case: the expensive layer was per-object location. The shared pack tier
removed some low-level reads, but not the locate statements that dominated scan
workloads. Once the existing CanonicalCache was large enough, the tier had no warm
work left to do and still cost memory. Dropping it was the correct trade-off decision.

## Which reference this illustrates

- [Costly access patterns](../improve/costly-access-patterns.md): fix the access
  pattern that dominates the count, not a nearby pattern that is easier to reach.
- [Hidden trade-offs](../trade-off/hidden-trade-offs.md): a cache is a memory
  trade-off, and a missing speed benefit leaves only its cost.

## Sources

- [Warm-daemon cache record](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/352/fixes/031-359-warm-daemon-cache.md).
- [Issue #359](https://github.com/Ephemeral-AI-Lab/layerfs/issues/359).
- [Commit a09854c0c](https://github.com/Ephemeral-AI-Lab/layerfs/commit/a09854c0cd5d7af0b49395bf8f5d866d7af52997),
  shared pack-tier prototype.
- [Commit 668088a39](https://github.com/Ephemeral-AI-Lab/layerfs/commit/668088a39abccccb54cc1a9de5fce268ceaa39b1),
  record notes.
- [Commit 5038c3b57](https://github.com/Ephemeral-AI-Lab/layerfs/commit/5038c3b57fa3eeaf430d91c6c199a4ea642b25d7),
  prototype removal.
- [Current install outcome code](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/engine/crates/layerfs-daemon/src/install/outcome.rs).
