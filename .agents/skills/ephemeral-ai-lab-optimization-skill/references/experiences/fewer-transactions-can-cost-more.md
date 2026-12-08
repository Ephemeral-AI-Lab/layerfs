# Fewer transactions can cost more

Use this when a batching proposal cuts the number of transactions, waves or
commits and that lower count is being treated as proof of a win.

**In short:**

- Batching is an exchange: fewer transaction boundaries are bought with larger
  units of work, resources held for longer and more memory in flight.
- A mechanistic target can be met while the caller gets slower.
- Judge the whole exchange: caller time, transaction size, hold time, memory and
  stored bytes.
- A lower counter is evidence about that counter only. It is not evidence that
  the removed work was free.
- One pair of runs can show that costs moved together. It cannot prove which
  part inside the batch caused the change.

Terms used here: a **Workspace** is a mounted mutable filesystem view over committed state; the **Store** is the database that holds committed history; a **Commit** publishes Workspace changes into the Store; the **overlay** is the Workspace's private SQLite file for uncommitted changes; the **publication lane** is the short serial part of a Commit that writes to the Store.

## What happened

An experiment in the removed issue 237 records tested bounded waves on the
public namespace-10000 workload.

The input held 10,000 files and 300,000,000 logical bytes.
There was one control run and one candidate run.

The candidate did exactly what it was meant to do mechanically.
Exact file-Save `SaveOutcome.commits` fell from 80 to 7.
That met the target of eight or fewer.
Preparation waves fell from 75 to 5.

The caller did not get faster.
Caller-visible time rose by 75.086959 ms, and throughput fell.
The candidate was rejected.

## What we tried

The control used the existing bounded-wave shape.
The candidate grouped more work into fewer and larger waves.

This was not a vague failure to batch.
The batching happened.
The transaction count and wave count both fell sharply.

The failure was in the price of the exchange.
The largest transaction became much larger.
The longest arbitration hold in the wave path became much longer.
Sampled service memory rose sharply.
The apparent size of the Store file rose slightly.

The timing result also warned against a simple causal story.
The candidate's longer finalization and COMMIT work coincided with the larger
transactions.
One control/candidate pair could not prove which part of that work caused the
75.086959 ms slowdown.

## What the numbers said

| Quantity | Control | Candidate | Change | Evidence label |
| --- | ---: | ---: | ---: | --- |
| Workload files | 10,000 | 10,000 | none | audit of fixed workload; one control/candidate pair |
| Workload logical bytes | 300,000,000 B | 300,000,000 B | none | audit of fixed workload; one control/candidate pair |
| Caller-visible time | 1.364419666 s | 1.439506625 s | +75.086959 ms | measured; one sample per arm |
| Caller-visible throughput | 219.874 MB/s | 208.405 MB/s | −11.469 MB/s | measured; one sample per arm |
| Exact file-Save `SaveOutcome.commits` | 80 | 7 | −73, or −91.25% | measured; one sample per arm |
| Preparation waves | 75 | 5 | −70 | measured; one sample per arm |
| file-Save COMMIT total | 228.067586 ms | 276.718708 ms | +48.651122 ms | measured; one sample per arm |
| Largest accounted transaction rows | 634 rows | 8,354 rows | +7,720 rows | measured instrumentation maximum; one sample per arm |
| Largest accounted transaction bytes | 8,507,482 B | 134,192,375 B | +125,684,893 B | measured instrumentation maximum; one sample per arm |
| Longest `with_wave` arbitration hold | 22.279167 ms | 267.891833 ms | +245.612666 ms | measured; one sample per arm; candidate includes finalization while control covers preparation waves |
| Sampled maximum service RSS | 59,965,440 B | 247,103,488 B | about 4.12× | measured sampled maximum; 14–15 samples, not a complete phase peak |
| Apparent Store file bytes | 333,647,872 B | 334,716,928 B | +1,069,056 B | measured; one sample per arm |

The roots and the readback matched.
Correctness of the visible result was not the reason for rejection.

## What we learned

Batching is never free merely because it removes boundaries.
It changes the shape of the work.
The saved boundary cost must be compared with the extra bytes, rows, memory and
time spent inside each larger unit.

In this LayerFS case, the candidate met its narrow commit-count target and still
lost on the caller-visible result.
The right conclusion was narrow: fewer transactions coincided with more
finalization work, longer holds and more sampled memory in this pair.
The wrong conclusion would have been either "batching always loses" or "the
counter fell, so the experiment should have passed".

## Which reference this illustrates

- [Hidden trade-offs](../trade-off/hidden-trade-offs.md): the lowered transaction
  count hid costs in transaction size, arbitration holds, memory and apparent
  stored bytes.
- [Concurrency and contention](../improve/concurrency-and-contention.md): a
  larger serial unit can hold shared resources for longer, so the batch itself
  can become the contention cost.

## Sources

- [Bounded-wave experiment record](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/237/bounded-wave-experiment.md),
  removed with `core/docs`; this is the receipt for the workload, measurements,
  caveats and rejection.

Caveats: both arms were exploratory and `admission_eligible=false`; the metadata
cache was unqualified and purge was unavailable. The control receipt was marked
INCOMPLETE because one telemetry event was lost. Allocated `st_blocks` bytes were
unchanged at 335,609,856 B; the +1,069,056 B Store difference was apparent size,
not allocated blocks. The raw receipt directory was absent.
