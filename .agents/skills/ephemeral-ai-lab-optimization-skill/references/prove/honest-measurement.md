# Honest measurement

Use this when you plan, run or judge a performance measurement: a benchmark, a
before/after comparison, a target or a cap.

**In short:**

- Freeze the question before the candidate runs: operation, workload, cache
  state, timer, metrics, target, arms, sample plan. Never move it after seeing
  results.
- Measure the real operation through its public entrypoint; the arms differ only
  in the change.
- If the machine had just booted, would this work still happen inside the timer?
  Then every arm pays for it. Unknown cache state is never a pass.
- Reuse setup freely; never reuse measurement.
- Fix the sample plan in advance and keep every sample. Never rerun until a
  better number appears.
- Count the mechanism (calls, round trips, bytes) beside every time, at two
  sizes above every cache and threshold.
- Judge a result only against a target counted the same way.

LayerFS terms used below: a **Workspace** is a mounted writable view for one
agent call; the **Store** is the one database holding committed history; a
**Commit** publishes a Workspace's changes; a **round trip** is one database
request that waits for a reply.

## 1. Freeze the question first

**Do:** before any candidate sample, write down:

| Field | What to write |
| --- | --- |
| Operation | the public call users make (`commit`, `stat`), not a helper |
| Workload | sizes, shapes, seeds; at least two sizes above every cache and threshold |
| Cache state | cold, warm or unchecked; how it is enforced and how it is checked |
| Timer | the start and stop events; what is inside and outside |
| Metrics | time (p50, p95), counters (calls, round trips, bytes), peak and retained RSS, stored bytes |
| Target | the number plus the conditions it was counted under |
| Arms | baseline source and binary; candidate source and binary |
| Samples | count, order, aggregate, what makes a run invalid |

**Why it works:** a question written after the results bends to fit them. A
frozen question makes the answer a finding instead of a choice.

**Costs and limits:** a target that needs an untouched baseline may be frozen
after that baseline runs, but before any candidate sample.

**Don't:** change the workload, formula or target after seeing candidate numbers.
A changed question is a new scenario with a new ID; the old result stays,
unedited. Product code never branches on a benchmark name, fixture or size.

## 2. Measure the authentic operation

- Call the public entrypoint. No shell reconstruction, test hook, internal
  helper, direct database write or environment shortcut in its place.
- Keep everything but the change identical: harness, workload, fixture bytes,
  correctness oracle, report generator, environment. A harness change is an
  unpaired diagnostic and supports no speedup claim.
- Put all work the product needs inside the timer. If the user's call saves,
  flushes or publishes, the timer includes it.
- An old baseline that lacks the operation cannot be paired as if it had it.

**Example:** a first comparison showed overlayfs stacked on LayerFS finishing a
JS build in 0.45 s, but its layer of changes was never saved inside the timer.
With every save timed the same build took 2.96 s, and the hybrid was slower than
plain LayerFS over the whole cycle except Git (measured, one sample each).

## 3. Cache state

**Signal:** a time that looks like memory speed on a path that should hit
storage, a large time drop with no drop in reads, or no cache state written
beside the number.

**Do:** ask *if the machine had just booted, would this work still happen inside
the timer?* If yes, the timer pays for it, in every arm.

- **Forbidden:** data left resident by setup, an earlier sample, another arm or
  another phase serving a timed phase; "just checking" reads of paths the timer
  will read; one arm warm and the other cold; pooling warm and cold rows;
  lifetime counters (cgroup `memory.peak`, `ru_maxrss`) quoted as a phase number
  unless reset after setup.
- **Allowed:** untimed, recorded preconditioning; preparing fixtures once outside
  the measured process; a cold contract that evicts caches and then **checks**
  residency (`mincore`, buffer-cache eviction, cache-clear hooks), marking any
  resident row ineligible.
- Unknown or unequal cache state → INCOMPLETE or INELIGIBLE, never PASS.

**Why it works:** a cache moves cost out of the timer, not out of the user's
life. A user's first call pays the cold cost.

**Caches change counts, not only time.** A warm Workspace counted 52 round trips
for a Commit that a cold one counted 90 (measured). Warm counts are useful for
diagnosis; they never qualify a timed result.

**Example:** a Commit read back a 500 MiB payload in 0.026 s (19 GB/s, measured)
because the workload's own writes had left it in the page cache. From storage it
took 0.23 s (2.1 GiB/s, measured).

**Don't:** credit a cache that outlives a call. Gains that show only on a later
call are reported separately, never credited to the first.

## 4. Reuse setup, never measurement

**Do:** reuse anything that removes work **outside** the timer: cloned fixtures,
cached builds, verification already done on the same binary. A clone must be an
independent writable copy, and a mutated sample is never reused.

**Don't:** reuse anything that removes work **inside** the timer: warm starts, an
old result replayed as a new sample, cold product work moved into setup.

Name everything reused in the report.

## 5. Samples

**Do:** fix the sample plan before running, and keep every valid sample.

- LayerFS takes **one sample per case per arm**. On its machines spread belongs to
  the machine and the time window: the same executable read 16.7 s, 17.6 s and
  26.0 s in three windows (measured). Repeating an arm buys a wider distribution,
  not a truer number, and invites picking the good one.
- Projects that take N samples fix N, the order (for example ABBA) and the
  aggregate in advance, keep every valid sample, and rerun a whole invalid pair,
  never one arm.

**Don't:** rerun until a better number appears; report best-of-n; drop the slow
valid sample; rerun only the slower arm; rerun because host load was high (record
the load instead).

**Diagnose without resampling.** Explain an odd number from results already taken,
or with a labelled diagnostic that **counts** the cause: statements, round trips,
bytes, microseconds per call. A calibration probe is an instrument check, not a
sample.

## 6. Never turn a miss into a pass

**Signal:** a timeout, budget, worker count, buffer or cache limit changed in the
same diff as the result it rescues; a fixture smaller than planned; a missing row.

**Do:** give every performance command a budget close to its real runtime. A case
that cannot fit is reported NOT RUN with its wall time and reason. A test that
reaches its ceiling is a hang to diagnose from source and bounded output, not a
reason to rerun. (LayerFS examples: a performance command finishes within 15 s,
declared exceptions up to 25 s; every test command stops at 120 s.)

**Don't:** fit the budget by moving work outside the timer, enlarging a timeout,
shrinking the workload, adding workers, or relaxing a cache or buffer limit. A
generous timeout lets a wrong-order algorithm finish and pass.

## 7. Count the mechanism

**Signal:** only time is reported, or time on a fast local link where per-request
costs vanish.

**Do:** report the counters that prove the mechanism: calls, round trips by role
and phase, bytes read and written, objects written and reused, and any fallback
or forbidden-route counter. A taken fallback invalidates the sample even when it
is fast. A missing counter is reported missing, never zero.

**Why it works:** time on loopback hides per-request cost. LayerFS measured an
npm-install Commit (10,002 files) at 1,731 ms with 729 round trips and 1,725 ms
with 270: time said nothing changed. With 10.6 ms added inside the database's
network, the same arms took 8,426 ms and 3,924 ms (measured, one sample per arm).

- **A latency arm turns trips into time:** time(+d) − time(0) ≈ trips × d. Added
  time far from that means the counter misses some waits.
- **Two sizes give a slope.** Project Init of 1,000 files took 286 round trips in
  ten directories and 2,246 in one; 10,000 files took 10,953 and 31,041. Ten
  times the files, 38 times the trips (measured), because two per-file loops
  switched on only past a 512-child directory and a 4,096-entry cache. A slope
  that changes with size means a threshold was crossed.
- **Count what you think you count.** Database statement statistics count
  statements, not round trips; a pipelined batch is many statements in one trip.

## 8. Judge like against like

**Signal:** a target written as a bare number; a control arm that lands on the
other side of the target under today's harness; a miss that sits wholly in a
part the change did not touch.

**Do:** treat a cap as a number plus the conditions it was counted under. Before
calling a miss a regression, run the unchanged baseline under the same state and
harness. If it misses too, the cap was counted another way: say so and ask the
owner to restate it.

**Example:** caps of ≤ 40 round trips per Commit came from warm counts. Under a
checked-cold harness the unchanged baseline measured 82–90 (measured). A
follow-up proposed new batching to get under 40 — work aimed at trips the change
never touched. The owner waived both caps instead.

Record each cap like this:

```text
Cap:          <metric> <= <value>
Cache state:  <warm | cold | unchecked>; enforced by <how>, checked by <how>
Harness:      <name, hash>; source <commit>; binary <hash>
Counted:      roles <e.g. writer, readers>; phases <all | which>
Backend:      <database or device>, <local | +N ms added latency>
Control arm:  <source> = <value> under the same state and harness
Samples:      <plan>; host load <1-min load> (recorded, never a reason to rerun)
```

**Don't:** take a target from an estimate, or set it below what the same work
costs with no network at all. A LayerFS ceiling of 0.5 s rested on an estimate of
0.3–0.4 s; the same deletion took over 900 ms on local SQLite with no network.

## 9. Time floor and the whole picture

- Set an absolute floor below which a time difference is not a finding. LayerFS
  uses **5 ms per call**: a comparison is slow only when its ratio exceeds the
  band **and** the extra time exceeds 5 ms per call (at p50, and at p95 for a p95
  check). The owner's words: "5ms is nothing."
- The floor works both ways: nobody chases a sub-floor regression, and nobody
  claims a sub-floor win.
- The floor applies to time only. Counters, storage, correctness and budgets stay
  strict.
- Report speed, peak RSS and storage together whenever the change can move them.
  One axis alone hides the trade-off.

## 10. Memory is measured, not assumed

Memory numbers mislead more easily than time. The usual traps:

| Trap | What goes wrong | Do instead |
| --- | --- | --- |
| Peak only | Buffers that grew for one big call stay at that size for the connection's or process's life | Report peak **and** retained memory after the call |
| File cache counted as memory | A container or cgroup figure includes page cache the workload's own writes left behind | Split anonymous memory from file cache (`smaps_rollup`, cgroup `memory.stat`) |
| Lifetime counters as a phase number | `memory.peak` and `ru_maxrss` include setup and helpers and vary between identical runs | Phase-local peak with a verified reset, or write "not measurable" |
| One process | A change moves memory to a worker, a client or a server you did not measure | Measure every process the call touches |
| One instance | Per-instance memory is multiplied by every Workspace, connection and thread | Measure at 1 and at the supported number of instances |
| Freed means returned | The allocator keeps freed memory for reuse; RSS does not fall | Measure retained RSS after the work, and time any allocator tuning under load |
| Estimated bound | An estimate stands in for a measurement | Treat an estimated bound as a promise to measure |

**Examples (measured, one sample each unless stated):**

- **Retained buffers.** Fewer, larger statements left the PostgreSQL driver's buffers at
  batch size: memory retained after a Commit went 58,708 → 72,992 KiB. Splitting
  statements to ≤ 256 KiB in the same round trip brought it to 57,556 KiB
  ([PR #822](https://github.com/Ephemeral-AI-Lab/layerfs/pull/822)).
- **File cache as memory.** A container's lifetime peak of 522.2 MiB held 500.3 MiB of
  file cache: the payload itself. Six identical runs then gave lifetime peaks from
  24.6 MB to 189.8 MB, so the memory line was recorded as not measurable on that
  harness rather than picking a run.
- **Every process.** A pipelining change raised peak memory by 236 KiB in the client and
  236 KiB in the worker (9,556 → 9,792 and 15,712 → 15,948 KiB): small, but it missed
  the change's own no-increase rule and was reported as a trade-off
  ([PR #1045](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1045)).
- **Estimated bound.** A bounded in-memory list was estimated at about 360 KiB per
  Workspace; after merging, one re-time showed daemon peak RSS 7–8 MiB higher,
  not yet explained. The estimate was a promise, not a measurement.

Memory held by the kernel on the process's behalf (dirty pages awaiting writeback,
page cache) is not in the process's RSS; account for it where the design moves work
there.

## 11. The receipt

Every result row records:

- the source commit, the binary hash and the harness identity;
- the workload identity (hash of the fixture or its manifest);
- the cache contract and how it was checked;
- how fixtures were cloned or reused;
- the timer scope;
- raw numbers with units and the formulas used;
- every non-passing line.

Results are append-only: FAIL, INCOMPLETE, INELIGIBLE and NOT RUN rows stay, and
nothing is relabelled or overwritten. Report a FAIL as plainly as a PASS.

A reviewer checks the receipt (identities, cache state, timer scope, speed, RSS,
storage, arithmetic) and settles a doubtful number with a labelled count, never a
second sample.

## Checklist

- [ ] Question frozen before the first candidate sample
- [ ] Public entrypoint; arms differ only in the change; all product work timed
- [ ] Cache state declared, enforced and checked in every arm
- [ ] Setup reused, measurement not; reuse named
- [ ] Sample plan fixed in advance; every valid sample kept
- [ ] No budget, timeout, workload, worker or limit changed to rescue a result
- [ ] Counters beside time; two sizes above every cache and threshold
- [ ] Each cap recorded with its conditions; control arm under the same state
- [ ] Time floor applied to time only; speed, RSS and storage reported together
- [ ] Memory: peak and retained, anonymous vs file cache, every process, 1 and N instances
- [ ] Receipt complete and append-only

## Sources

- [Measurement workflow](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/general/agent-measurement-policy.md),
  [benchmark rules](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/general/benchmark_rules.md),
  [performance review](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/policy/code-review.md#performance-review)
- [Count round trips above every threshold](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/measurement/count-round-trips-above-every-threshold.md),
  [#818](https://github.com/Ephemeral-AI-Lab/layerfs/issues/818)
- [State the cache behind a cap](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/measurement/state-the-cache-behind-a-cap.md),
  [#816](https://github.com/Ephemeral-AI-Lab/layerfs/issues/816),
  [#810](https://github.com/Ephemeral-AI-Lab/layerfs/issues/810),
  [#824](https://github.com/Ephemeral-AI-Lab/layerfs/issues/824)
- Page-cache transfer: [issue #151 experiment ledger, L18](https://github.com/Ephemeral-AI-Lab/layerfs/blob/792715f00a2dbfcf0cb8435ae84862cce972dc90/docs/roadmap/0.1/0.1.6/evidence/issue151-experiment-ledger.md)
- No cache credit across calls: layerfs-project#287
- Overlayfs comparison: session finding (2026-11-29), no tracked receipt
