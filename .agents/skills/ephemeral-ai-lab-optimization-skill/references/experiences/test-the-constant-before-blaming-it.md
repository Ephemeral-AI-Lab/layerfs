# Test the constant before blaming it

Use this when a regression has a plausible-looking constant or size limit and changing
that constant is easier than instrumenting the real path.

**In short:**

- A plausible constant is a hypothesis, not a mechanism.
- Vary the constant as a negative control. If the failure does not move, stop blaming
  it.
- A throwaway prototype can support a mechanism, but it is not a landed fix.
- A later change whose counters were already unchanged cannot be credited with the
  repair.
- Report the good final state and the uncertain causal chain as separate facts.

LayerFS terms: a **Workspace** is a mounted writable view for one agent call; the **Store** is the one database holding committed history; an **object** is one immutable unit of stored content; **FUSE** is the kernel filesystem interface that serves the Workspace.

## What happened

The measurement recorded in commit [`910f686c5a`](https://github.com/Ephemeral-AI-Lab/layerfs/commit/910f686c5a)
covered a mounted sequential read of a 64 MiB file. In this test, a Store demand
means the delta in `object_batches`.
That measurement reported Store demands falling to the expected range on both
database engines, with SQL statements falling as well.

A later release base regressed. The same kind of read again produced far more Store
demands and SQL statements, with 3,478 object ids recorded. Repetitions stayed close
to the same demand count, so this was not a one-off noisy run.

The first explanation was attractive. A constant named `BATCH_BYTES` was 512 KiB,
and 64 MiB divided into small batches seemed to explain the high count. It was the
kind of explanation that feels complete before it is tested.

It was wrong. The constant belonged to garbage-collection mark and waste accounting,
not to the mounted read path. The private investigation record is layerfs-project#311
(internal tracker). Changing the constant did not remove the regression.

Instrumentation then pointed elsewhere. Two FUSE receive workers could deliver the
kernel's 128 KiB reads out of order. Stream matching required exact adjacency, so a
continuation could fail to match the stream it logically continued. The continuation
then opened a fresh 8 MiB read-ahead window and fetched uncached tail data again.

A throwaway prototype for containing that behaviour improved the counters. It did not
reach 20 demands on both engines. More importantly, it was not a durable product
fix. The public prototype change was reverted because its stream matching let a
second pass inherit the end of the first pass and receive no read-ahead. It was also
unrelated to the garbage-collection authority change it had been attached to.

A later commit, [`edca02a547`](https://github.com/Ephemeral-AI-Lab/layerfs/commit/edca02a5475398b5c0d6fc3ec15963935d0a497e),
was the different [issue #272](https://github.com/Ephemeral-AI-Lab/layerfs/issues/272)
P4a read-ahead change. On the normal mounted 64 MiB `cat` case, its counters were
already unchanged before and after. It must not be credited with the earlier
regression's improvement.

## What we tried

**Blaming the constant failed the negative control.** Raising the supposed batch size
to 1 MiB or 4 MiB left the demand count at 141. At 8 MiB the count was 140, recorded
only for SQLite. That tiny movement did not explain the regression, and the constant
was not even on the mounted read path.

**Instrumenting the stream path worked.** The diagnostic saw many reads with no
continuation match, many fresh read-ahead calls, and upstream batch counts clustered
around the regressed value. This supported the ordering mechanism rather than the
constant theory.

**The throwaway prototype was useful evidence, then failed as a fix.** It reduced
demands and statements, though not to 20 demands on both engines. Its stream matching
was wrong for a second pass, and it was reverted. Its numbers remain diagnostic
evidence, not proof of a landed repair.

**Crediting the later P4a change failed the timeline.** In `edca02a547`, the normal
mounted sequential-read counters were already the same in both arms. That change
solved a different fragmented-read problem. It cannot explain a change from the old
regressed count to the good count.

**The honest ending kept causality open.** The current landed sequential-read state
records the good demand count on both engines. The cited evidence does not prove
which final change repaired the original regression.

## What the numbers said

| Quantity | Values | Evidence |
| --- | --- | --- |
| Store demand counter | delta in `object_batches` | audit of the counter definition |
| Demand bound for the mounted 64 MiB read | 64 demands | audit of the test contract |
| Kernel read size in that contract | 128 KiB | audit of the test contract |
| Original `910f686c5a` measurement, Store demands | 541 → 20 on both engines | measured, one sample per arm |
| Original `910f686c5a` measurement, SQL statements | SQLite 1,138 → 314; PostgreSQL 848 → 69 | measured, one sample per arm |
| Regressed release base | 141 demands on both engines; 3,478 object ids | measured, one sample |
| Regressed release-base SQL statements | 498 SQLite; 284 PostgreSQL | measured, one sample |
| Repeated regressed demand counts | 141, 141, 141 and 140; one instrumented run 134 | measured, repeated diagnostic runs |
| First suspected constant | `BATCH_BYTES` = 512 KiB | audit of the code; later ruled out for this path |
| Constant negative control | 1 MiB or 4 MiB still 141 demands; 8 MiB gave 140, SQLite only | measured, one sample per setting |
| Stream instrumentation | 127 `read_through` calls with no continuation; 127 read-ahead calls of 21–37 objects | measured, one instrumented diagnostic run |
| Upstream batch counts in that diagnostic | 137–143 | measured, one instrumented diagnostic run |
| Throwaway prototype, Store demands | SQLite 141 → 20; PostgreSQL 141 → 27 | measured, one sample per arm |
| Throwaway prototype, SQL statements | SQLite 498 → 314; PostgreSQL 284 → 82 | measured, one sample per arm |
| `edca02a547` normal mounted `cat` counters | demands 20 → 20; SQLite statements 314 → 314; PostgreSQL statements 69 → 69 | measured counters on every arm |
| Current landed sequential-read state | 20 demands on both engines | audit of the cited landed record |

Caveats: the counter deltas are exact, but the cited evidence does not prove which
landed change fixed the original regression. Treat the ordering mechanism as the
supported diagnosis and final causality as open.

## What we learned

The general rule: test the convenient explanation before using it. A negative control
is cheap compared with optimizing the wrong constant. And when a prototype is
reverted, its measurements remain evidence about the mechanism, never evidence that
the product kept the fix.

The LayerFS case: the batch constant looked guilty because its arithmetic fit. It
was not on the path, and changing it did not move the failure. The stronger diagnosis
was concurrent delivery of ordered reads plus exact-adjacency stream matching. The
current counters are good, but the record does not justify naming one final landed
change as the certain repair.

## Which reference this illustrates

- [Carried assumptions](../diagnose/carried-assumptions.md): a plausible cost model
  still has to be re-priced and tested on the path actually running.
- [Concurrency and contention](../improve/concurrency-and-contention.md): concurrent
  delivery can violate ordering assumptions even when each individual operation is
  correct.

## Sources

- [Commit 910f686c5a](https://github.com/Ephemeral-AI-Lab/layerfs/commit/910f686c5a),
  the original sequential-read measurement.
- [PR #770](https://github.com/Ephemeral-AI-Lab/layerfs/pull/770),
  [comment 7122332035](https://github.com/Ephemeral-AI-Lab/layerfs/pull/770#issuecomment-7122332035),
  [comment 7123963448](https://github.com/Ephemeral-AI-Lab/layerfs/pull/770#issuecomment-7123963448).
- [Commit ec99bf29c](https://github.com/Ephemeral-AI-Lab/layerfs/commit/ec99bf29c23f67b7f5ab0fcf4cf1f45937634dd6),
  the public prototype change.
- [Commit 941f66d43d](https://github.com/Ephemeral-AI-Lab/layerfs/commit/941f66d43d536b0cc3999306e9455af4915e1b8e),
  its public revert.
- [Commit edca02a547](https://github.com/Ephemeral-AI-Lab/layerfs/commit/edca02a5475398b5c0d6fc3ec15963935d0a497e),
  the separate P4a read-ahead change.
- [Issue #272](https://github.com/Ephemeral-AI-Lab/layerfs/issues/272), the P4a context.
- [Current mounted sequential-read test](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/engine/crates/layerfs-daemon/tests/mounted/sequential_read.rs).
- layerfs-project#311 (internal tracker).
