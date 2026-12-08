# Logical bytes are not allocated bytes

Use this when a compression, encoding or layout change reports fewer logical
bytes and you need to know whether the Store really became smaller on disk.

**In short:**

- Logical bytes are the bytes the format says it wrote. Allocated bytes are the
  blocks the filesystem gave the file.
- A smaller logical representation can land in the same allocation, a larger
  allocation or an allocation that jumps in large steps.
- Measure final allocated blocks and allocation geometry, not only compressed
  or encoded size.
- A diagnostic estimate is not a candidate measurement.
- A pass under a relaxed tolerance is not the same as meeting the original
  strict target.

Terms used here: a **Workspace** is a mounted mutable filesystem view over committed state; the **Store** is the database that holds committed history; a **Commit** publishes Workspace changes into the Store; a **pack** is a stored payload unit in the Store.

## What happened

In the issue 286 storage work, one codec diagnostic looked promising before it
was a candidate.
Experiment r022 estimated that level 12 would save 322,340 B of record width.
That was a diagnostic estimate only.
There was no candidate sample behind it.

The later stride1 candidate did reduce pack-body bytes.
But the strict allocated-byte gate still failed.
A read-only diagnostic then showed why byte totals alone were not enough:
allocation could jump by a large extent even when apparent file growth was
small.

The work continued through preallocation and platform-specific reservation
corrections.
The final v4 format passed only under an owner-approved tolerance, and it still
did not meet the original strict target.

## What we tried

First, the level 12 codec was treated as a possible win because its logical
record width fell.
That failed as evidence: the estimate was not a candidate measurement.

Experiment r025 then made the comparison real.
Pack bodies were 322,362 B smaller than r021, but strict allocated bytes were
84,758,528 B.
The gate was 83,947,520 B, so the candidate missed it by 811,008 B.
Time was INELIGIBLE in that experiment.

Experiment r027 was read-only.
It watched allocation geometry rather than proposing a candidate.
Allocation jumped by exactly 16,777,216 B at state 146 while apparent growth
was only 217,088 B.
It then stayed fixed.

Level 12 was abandoned and reverted because it increased the original APFS
allocation.
That was the decisive physical result, not the estimated logical saving.

Experiment r030 used a watcher around small `F_PREALLOCATE` calls.
There were 73 successful calls.
The final diagnostic allocation was 78,839,808 B, byte-identical to r021.
This was still only a diagnostic and carried no product verdict.

Product v3 r032 then reported 78,839,808 B, below the 83,947,520 B strict gate.
The margin was 5,107,712 B in one sample.
That still was not final resolution.
Linux needed a correction: plain `posix_fallocate` grows the SQLite end of file,
so the corrected path used `fallocate` with `FALLOC_FL_KEEP_SIZE`.
After that correction, v3 stride1 r036 timed out at 170.018 s.

The final v4 used a faster codec choice: payload level 3 and group level 1.
The owner approved a 110% tolerance for this path.
v4 passed with 86,179,840 B below 92,342,273 B.
That was still 2.659% over the original strict target.
Numeric time remained INELIGIBLE.

## What the numbers said

| Experiment | Observation | Result | Evidence label |
| --- | ---: | --- | --- |
| r022 level 12 record width | 322,340 B estimated saving | diagnostic only; no candidate sample | estimated diagnostic |
| r025 pack bodies vs r021 | −322,362 B | logical reduction did not pass allocation gate | measured; one explicit sample |
| r025 strict allocated bytes | 84,758,528 B vs gate 83,947,520 B | missed by +811,008 B | measured; one explicit sample |
| r027 allocation jump | 16,777,216 B at state 146 | apparent growth was only 217,088 B; allocation then stayed fixed | measured read-only diagnostic; one recorded diagnostic run |
| r030 preallocation watcher | 73 successful `F_PREALLOCATE` calls | final allocation 78,839,808 B, byte-identical to r021 | measured diagnostic; one recorded diagnostic run; no product verdict |
| r032 product v3 allocation | 78,839,808 B vs gate 83,947,520 B | passed with margin 5,107,712 B | measured; one sample |
| r036 product v3 stride1 | 170.018 s | timed out after Linux reservation correction | measured timeout; one sample |
| v4 final allocation | 86,179,840 B vs tolerance 92,342,273 B | passed owner-approved tolerance; still +2.659% over original strict target | measured allocation and audit of target; one sample |

## What we learned

The general rule is simple: measure the resource you mean to save.
If the claim is disk use, logical compressed bytes are only an intermediate
signal.
Final allocated blocks, sparse or apparent size, end-of-file position and
extent geometry decide what the filesystem is really holding.

Allocation is not continuous.
A filesystem can keep the same blocks after bytes shrink, round a file up, or
allocate a large extent at once.
A change can therefore win on logical bytes and lose on disk.

In the LayerFS case, the level 12 codec was not rescued by its estimated record
saving.
It was reverted because the original APFS allocation increased.
Later, r032 was a real one-sample strict-gate pass, but it was not the end of
the story: the corrected v3 stride1 run r036 later timed out.
The final v4 answer was a tolerated trade-off, not a clean strict-target win.

## Which reference this illustrates

- [Auditing a speedup](../prove/auditing-a-speedup.md): the measured quantity
  must match the claim, and diagnostic evidence must not be promoted into a
  candidate result.
- [Hidden trade-offs](../trade-off/hidden-trade-offs.md): fewer logical bytes
  can hide allocation geometry, platform-specific reservation behaviour and
  relaxed correctness or performance targets.

## Sources

- [Issue 286 experiment log](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/286/EXPERIMENT-LOG.md),
  removed with `core/docs`.
- [r022 full-codec diagnostic](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/286/experiments/20260930-history-full-codec-diagnostic-r022.md).
- [r025 stride1 v3 experiment](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/286/experiments/20260930-history-stride1-v3-r025.md).
- [r027 block diagnostic](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/286/experiments/20260930-history-block-diagnostic-r027.md).
- [r030 preallocation diagnostic](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/286/experiments/20260930-history-preallocation-diagnostic-r030.md).
- [r032 stride1 v3 experiment](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/286/experiments/20260930-history-stride1-v3-r032.md).
- [r034 Linux reservation correction](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/286/experiments/20260930-linux-reservation-correction-r034.md).
- [r047 stride1 regression](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/286/experiments/20260930-history-stride1-regression-r047.md).
- [History storage tolerance v4 record](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/286/HISTORY-STORAGE-TOLERANCE-V4-20260930.md).

Caveats: several experiments were diagnostics rather than product candidates.
r030 carried no product verdict, r032 must not be presented as final resolution,
and numeric time for the final v4 result was INELIGIBLE.
