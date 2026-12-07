# Carried assumptions: re-price the code when a component changes

Use this when you replace or add a component behind the same interface (a database, a
storage tier, a transport, a machine type, a runtime), or when you reason about speed
from experience with a component you no longer run on.

**In short:**

- Code carries the cost model of the component it was written against. A pattern that
  was free there (a call per item, a lookup per level, a re-read per phase, a small
  transaction per step) is priced again by the new component.
- Same interface, different price. A drop-in replacement keeps the behaviour and
  changes what every call costs.
- Experience is a measurement of the old component. "This is fast" and "round trips
  don't matter" were true there; they are hypotheses here.
- Before switching, write a price table for both components, count the patterns the
  code already uses, and multiply. The counts exist even when the old component hid
  their cost.
- Measure the new component under its real conditions (real latency, cold, at
  realistic sizes), not on a setup that recreates the old one, such as loopback.
- Plan the optimization work as part of the switch. If the design names a mitigation,
  do not ship the switch without it or a replacement.
- Fix the new path where it pays and gate it there; the old path keeps its own cost
  model.

## The principle

Every component has prices: per call, per byte, per transaction, per connection, per
wait. Code written against one component settles into the shapes its prices make
cheap, usually without anyone deciding it, because nothing is slow enough to notice.
Those shapes are invisible debt. They are paid the moment a component with different
prices sits behind the same interface.

Two things make this easy to miss:

- **The old component made the count invisible.** If a lookup costs a microsecond,
  nobody counts lookups. The count was always there; only its price was near zero.
- **Experience generalizes from the wrong data.** "We ran this for months and it was
  fast" is evidence about the old price list. It says nothing about the new one.

## Swaps that change the price list

| Old component | New component | What becomes expensive |
| --- | --- | --- |
| In-process database | Networked database | Every statement is a wait: per-item queries, level-by-level walks, re-reads, reconnects |
| Local disk | Network or object storage | Small reads, metadata calls, listing, read-after-write checks |
| Memory | Disk or a spill file | Random access, pointer chasing, small writes |
| One thread | Many threads or processes | Shared locks, contention, per-thread memory × threads |
| One instance | Many instances | Per-instance memory and caches × instances |
| Loopback test network | Real network | Every round trip, connection setup, chatty protocols |
| Native filesystem | A VM or container bind mount | Every file operation, page faults on mapped binaries |
| Fast local SSD | Slower or shared storage | Sync calls, random I/O, small writes |

The reverse is true too: a fix bought for the new component's prices can be waste on
the old one. Gate it ([round-trips-and-databases.md](../improve/round-trips-and-databases.md)).

## Signals that you are carrying an assumption

| Signal | What it means |
| --- | --- |
| The new component is many times slower, yet its own work (server time, I/O time) is small | The time is in waiting, not working: the call pattern, not the component, is slow |
| The new/old ratio grows with item count, depth or history | A per-item or per-level pattern the old component made cheap |
| The ratio grows with added latency | Sequential waits; time ≈ waits × latency |
| The difference appears only with real latency, not on loopback | The test recreates the old price list |
| "It's local, it's fine" or "the database is fast" in a design or review | Reasoning from the old component |
| A loop awaits one call per item, or a walk asks one level at a time | A shape that was free in-process |

## Procedure: switching or adding a component

1. **Write the price table** for both components: cost per call, per byte, per
   transaction and per connection; latency; bandwidth; concurrency limits; what a sync
   costs. Use measured numbers from the target deployment.
2. **Inventory the free patterns.** List every place the code relies on a cheap call:
   loops with a call inside, walks level by level, re-reads across phases, a
   transaction per step, a fixed set of calls on every operation, reconnects.
3. **Count on the old component.** Statements, round trips, file operations per
   operation, at realistic sizes. The counts are exact even though their old price
   was near zero.
4. **Multiply and predict.** Count × new price per operation, before building. If the
   prediction misses the budget, the switch needs a design change, not tuning later.
5. **Measure under the new component's real conditions:** real or injected latency
   (in the component's own network namespace, never on the host), cold, on a size
   ladder ([detecting-slowness.md](detecting-slowness.md)). Add arms at a few latencies
   (+0, +2, +10 ms) and check that added time ≈ waits × latency.
6. **Choose the fix per pattern.** Batch by level, pipeline independent calls, send
   dependent writes in one flight, hand facts from phase to phase
   ([round-trips-and-databases.md](../improve/round-trips-and-databases.md)). A local cache or
   tier is a trade-off: price it ([choosing-a-trade-off.md](../trade-off/choosing-a-trade-off.md)).
7. **Keep the old path's cost model.** Gate new-component fixes on a capability flag;
   pin the old path's counts in a test.
8. **Keep a per-component arm in every benchmark** from then on, so a change that is
   free on one component and costly on the other is caught when it lands.
9. **Ship the mitigation with the switch.** If the design says "this needs a cache" or
   "round trips only at publish", the first release either meets that or states, with
   counts, that it does not.

## Worked example: SQLite to PostgreSQL in LayerFS

LayerFS's Store (the one database holding committed history) began as SQLite in the
same process. A lookup there is a function call, so the code that reads and saves
Commits looked up each page, each chain level and each file's base when it reached it.
Nothing was slow enough to notice.

**The plan.** The PostgreSQL proposal (2026-10-22) kept a local SQLite cache on every
host and aimed to "keep remote round trips to the lane and publish only". It also
recorded that a one-file Commit already ran about 110 SQL statements locally
([#420](https://github.com/Ephemeral-AI-Lab/layerfs/issues/420)).

**The switch.** The first integration phase (2026-10-29 to 11-05) built PostgreSQL as
a second backend behind one seam, with the same call patterns. The host cache was
deferred to "later in this area, not this phase"
([#506](https://github.com/Ephemeral-AI-Lab/layerfs/issues/506)). Nobody re-priced the
read paths: every lookup that had been a function call was now a round trip that waited
for the one before.

**The bill, about three weeks later** (measured, one sample each):

| Operation | PostgreSQL | SQLite | Where the time went |
| --- | --- | --- | --- |
| Import 10,000 small files | 40.38 s | 1.72 s | Sequential statements |
| Import 100,000 small files | over the 120 s cap | 16.79 s | Same |
| `file.blame` at 1,000 versions | 5,506 ms (p50) | 406 ms | ~13,005 statements; 428 ms of server time, ~5.08 s (92%) waiting |
| Commit of an `npm install`, 10,002 files | 5,309 round trips, 5.9 s | 2.1 s | One round trip per changed file, directory or page |
| Cold read, 24-version bench | 12.7× slower than SQLite | — | Two round trips per delta-chain level |

Sources: [#818](https://github.com/Ephemeral-AI-Lab/layerfs/issues/818),
[#810](https://github.com/Ephemeral-AI-Lab/layerfs/issues/810),
[#758](https://github.com/Ephemeral-AI-Lab/layerfs/issues/758).

The server did little work. The client waited. Even a correctness feature added in the
same period showed the split: garbage-collection admission raised a mount from 14 to
39 statements for 0.76 ms of server time, harmless in-process, a set of waits over the
network ([#768](https://github.com/Ephemeral-AI-Lab/layerfs/issues/768)).

**Why it hid.** Local tests ran PostgreSQL on loopback, close to the old price list. An
`npm install` Commit took 1,731 ms at 729 round trips and 1,725 ms at 270: loopback
showed no difference. At +10.6 ms the same two arms took 8,426 and 3,924 ms
([count above every threshold](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/measurement/count-round-trips-above-every-threshold.md)).

**The fix**, in the week of 2026-11-22, with no Store format change except one gated
trade-off:

- Reads by tree level in bounded windows: a Commit adding 10,000 files in 3,942
  directories went from 26,740 round trips to 203; the `npm install` Commit 5,309 → 270
  ([#810](https://github.com/Ephemeral-AI-Lab/layerfs/issues/810),
  [#816](https://github.com/Ephemeral-AI-Lab/layerfs/issues/816)).
- A Workspace Commit sent as one message: 54 → 3 round trips
  ([PR #803](https://github.com/Ephemeral-AI-Lab/layerfs/pull/803)).
- Ancestor lists in the PostgreSQL catalog: +20% locator bytes, cold-read round trips
  1,247 → 257, gated to PostgreSQL. SQLite was left unchanged because its walk was
  already microseconds ([PR #774](https://github.com/Ephemeral-AI-Lab/layerfs/pull/774)).
- Per-call batching for import, `blame` and `stat`
  ([#818](https://github.com/Ephemeral-AI-Lab/layerfs/issues/818)).

**The rules that came out of it:** count round trips by phase, cold, above every
threshold; judge remote work with added-latency arms; keep SQLite's statement counts
pinned; gate networked fixes to the networked backend
([round trips follow depth](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/store-access/round-trips-follow-depth.md),
[costly patterns](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/store-access/costly-patterns.md)).

**What would have caught it before shipping:** steps 3 and 4 above. One count was
already on record: about 110 statements for a one-file Commit. At a realistic 1–10 ms
per round trip, that predicts 0.1–1 s for the smallest Commit, before a line of
PostgreSQL code was written. Counting the larger shapes the same way on SQLite would
have shown which paths grew with files, directories and chain depth.

## Don't

- Don't reason from the old component: "it was fast before" is not evidence here.
- Don't benchmark the new component under conditions that recreate the old one
  (loopback, warm, tiny sizes).
- Don't judge by the component's own work alone (server time, I/O time); measure the
  caller's wall time and its waits.
- Don't defer the mitigation the design called necessary without counting what
  shipping without it costs.
- Don't port a fix for the new component back to the old one "for consistency".

## Checklist

- [ ] Price table written for old and new components, from the target deployment
- [ ] Free patterns inventoried; counts taken on the old component at realistic sizes
- [ ] Counts × new prices predicted against the budget before building
- [ ] Measured under real or injected latency, cold, on a size ladder; time ≈ waits × latency checked
- [ ] Fixes chosen per pattern; caches and tiers priced as trade-offs
- [ ] New-component fixes gated; old-path counts pinned by a test
- [ ] A per-component arm kept in every benchmark
- [ ] Any mitigation the design named shipped, or its absence stated with counts

## Sources

- Plan and switch: [#420](https://github.com/Ephemeral-AI-Lab/layerfs/issues/420),
  [#506](https://github.com/Ephemeral-AI-Lab/layerfs/issues/506).
- The bill and the fixes: [#758](https://github.com/Ephemeral-AI-Lab/layerfs/issues/758),
  [#768](https://github.com/Ephemeral-AI-Lab/layerfs/issues/768),
  [#810](https://github.com/Ephemeral-AI-Lab/layerfs/issues/810),
  [#816](https://github.com/Ephemeral-AI-Lab/layerfs/issues/816),
  [#818](https://github.com/Ephemeral-AI-Lab/layerfs/issues/818),
  [PR #774](https://github.com/Ephemeral-AI-Lab/layerfs/pull/774),
  [PR #803](https://github.com/Ephemeral-AI-Lab/layerfs/pull/803).
- Lessons: [round trips follow depth](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/store-access/round-trips-follow-depth.md),
  [costly patterns](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/store-access/costly-patterns.md),
  [count above every threshold](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/measurement/count-round-trips-above-every-threshold.md).
- Related: [round-trips-and-databases.md](../improve/round-trips-and-databases.md),
  [detecting-slowness.md](detecting-slowness.md),
  [choosing-a-trade-off.md](../trade-off/choosing-a-trade-off.md).
