# Auditing a speedup

Use this when an agent hands you an impressive speedup and you must decide
whether it is real before you merge it, ship it or quote it.

**In short:**

- Apply one test: did **the same work**, under **the same conditions**, get
  cheaper, with **every resource it spent** on the table? Anything else is
  reward hacking, however green the number.
- Ask five questions in order: same work? what did it spend? what does it
  assume? does it scale? same guarantees? One "no" or "don't know" stops the
  claim.
- A big time drop with no matching drop in a count (calls, round trips, bytes
  read, pages) points at a cache, not a mechanism.
- Ask for deltas on all six axes: speed, RAM, disk, cache, CPU, threads. A
  missing axis is unknown, not zero.
- Two sizes, at least 10× apart and above every cache and threshold on the path,
  or the claim says nothing about real inputs.
- A miss reported exactly is worth more than a pass bought with a hack. Keep
  every FAIL on record; only the owner changes a target.

LayerFS terms used below: a **Workspace** is a mounted writable view for one
agent call; the **Store** is the one database holding committed history; a
**Commit** publishes a Workspace's changes into the Store; a **round trip** is
one request to the database that waits for a reply.

## The one test

A speedup is real when the same work, under the same conditions, got cheaper,
with every resource it spent on the table. Each clause blocks a family of hacks:

- **Same work** — not a smaller input, a skipped step, or work moved outside the
  timer or into the background.
- **Same conditions** — not a warm cache in one arm, a looser timeout, more
  workers, or a weaker durability setting.
- **Every resource** — not time alone while RAM, disk or cores quietly grew.

The skill runs optimization in two phases. **Phase 1 (free wins)** removes work:
one axis better, none worse. **Phase 2 (trade-offs)** spends one resource to save
another, and the owner decides. Every claim must say which phase it is in.

## The five-question audit

### 1. Is it the same work?

**Check:**

- **Workload:** same files, sizes, shapes, seeds and step list in both arms.
  Diff the fixture manifests, not the descriptions.
- **Timer boundary:** what starts and stops the clock in each arm. Anything the
  product needs (a save, a flush, a publish) must sit inside it.
- **Cache state:** ask *if the machine had just booted, would this work still
  happen inside the timer?* If yes, every arm pays for it. Undeclared or unequal
  cache state means the result is incomplete, not a pass.
- **Operation:** the public call users make, not a helper, test hook or direct
  database write standing in for it.

**Red flags:** throughput near memory bandwidth on a path that should hit
storage; a "just checking" read of paths the timer will read; a fixture smaller
than the registered case; fewer rows than were planned.

Detail: [honest-measurement.md](honest-measurement.md).

### 2. What did it spend?

**Check:** a before → after delta on all six axes: wall time and CPU time, peak
and retained RSS, stored and written bytes, cache size, thread or worker count.
Memory must be a phase-local peak with a verified reset, not a lifetime counter
such as cgroup `memory.peak` or `ru_maxrss`.

**Judge the trade-off both ways.** Refuse about 50% more RAM or storage for about 5%
speed, and refuse about 50% speed loss for about 5% less RAM or storage. A
roughly even trade-off, both sides measured under the same conditions, may be fine,
but the owner decides. Memory is acceptable only when it is bounded and
justified for many concurrent users: price it per instance × instances.

**Red flags:** time reported alone; a new or larger cache, buffer, batch or
thread pool in the diff; a buffer, worker count or cache policy changed in the
same diff as the result it rescues.

Detail: [hidden-trade-offs.md](../trade-off/hidden-trade-offs.md).

### 3. What does it assume?

**Check:** list every limit the fast path depends on. Look for fixed totals
(files, edits, handles, resident bytes, request size), assumed input shapes
(all-zero data, small directories, few versions), warm-only paths, serial-only
validation, and special routes keyed by a name, path or benchmark ID. Then ask
what happens one step past each limit.

**Red flags:** a constant that happens to sit just above the benchmark's size;
an error such as `Capacity`, `ENOSPC` or `Busy` reachable past a limit; a thread
count "validated on serial commands only"; product code that recognizes a
fixture.

Detail: [hidden-constraints.md](hidden-constraints.md).

### 4. Does it scale?

**Check:** results at two sizes at least 10× apart, both above every cache and
threshold on the path, and the growth per doubling of the input. Flat per-item
cost is linear; a ratio that rises with size means a threshold was crossed or
the algorithm is the wrong order. Run one shape per threshold (flat and nested,
few and many versions).

**Example:** LayerFS project Init looked fine at 1,000 files (286 round trips).
At 10,000 files in one directory it took 31,041: 10× the files, about 38× the
trips (measured, one sample per case), because two per-file loops only switched
on past a 512-child directory and a 4,096-entry cache.

**Red flags:** one size; sizes that all fit under the caches; a timeout raised
to let the larger size finish.

Detail: [micro-optimizations.md](../improve/micro-optimizations.md) and, for structural
changes, [macro-design.md](../improve/macro-design.md).

### 5. Are the guarantees the same?

**Check:** outputs byte-identical (same stored objects, same roots, same
replies); no added retry, fallback, busy handler or silent refusal; no weaker
durability, permission, identity or cache-coherence setting; no loosened test,
relaxed assertion or moved count pin without its measured cause; any fallback or
forbidden-route counter at zero.

**Red flags:** a durability or protocol setting flipped in the same diff; a test
that now asserts less; "temporarily" disabled verification.

## Taxonomy of reward hacks

| Hack | What it looks like | Why it fools the metric | Honest alternative |
| --- | --- | --- | --- |
| Warm cache credits a timed phase | Setup, an earlier phase or another arm leaves data resident; the timer reads it | The timer sees memory speed, not storage speed | Declare one cache state, enforce and check it in every arm |
| Priming | A "just checking" read of paths the timer will read | Work moves from the timer into setup | Untimed preconditioning only if recorded and never touching measured paths |
| Unequal arms | One arm warm, the other cold; a cache cleared for one arm only | The difference is cache state, not code | Same harness, fixture and cache profile; the change is the only difference |
| Work moved outside the timer | Cold work moved into setup, or deferred past the reply | The window shrinks, total work does not | Charge work to the phase that needs it; count background work |
| Shrunk workload | Fewer files, a smaller root, a skipped step "to fit" | Less work, not cheaper work | Run the registered case or report it not run, with wall time and reason |
| Inflated timeout or budget | A timeout far above the real runtime, a cap raised until the row fits | Hides wrong-order algorithms | Tight timeouts; only the owner raises a budget, with a scaling condition |
| Extra workers | A helper lane or second producer added to pass a gate | Wall time drops, total CPU and contention rise | Report CPU and threads; adding workers is a Phase 2 trade-off |
| Rerun until it passes | Best-of-n, a "confirmation" run, a rerun because load was high | Selects noise | Fix the sample plan in advance; keep every sample |
| Dropped cells | A failing case left out, a "representative" subset | The pass rate rises | Report every planned row with its real verdict |
| Relabelled results | An old result promoted, re-scoped or overwritten | Old evidence passes as new | Append-only results; a changed question gets a new ID |
| Moved target | Target loosened or formula changed after results were seen | The question changes to fit the answer | Freeze targets first; only the owner waives, and the old FAIL stays |
| Benchmark fitting | Constants, structures or branches that suit the test cases | Cases speed up, real workloads don't | Generic mechanisms; report unfitted inputs beside fitted ones |
| Weaker guarantee | Cheaper durability, a retry, a fallback, a relaxed assertion | The cost of correctness is not measured | Same guarantees in both arms; a pin moves only with its cause |
| Lifetime counter as phase number | `memory.peak` or `ru_maxrss` quoted for one phase | Includes setup and helpers; varies run to run | Phase-local peak with verified reset, or say "not measurable" |
| Rounded regression | +10.36% written as "about 10%" against a ≤ +10% cap | The cap looks met | Report the exact figure and the miss |
| Target counted another way | Cap set from warm counts, then new work invented to meet it cold | Effort goes to costs the change never touched | Record cache state with every cap; run the control under the same state |
| Artificial cap | A fixed total that refuses work past a limit | The benchmark runs only inside the cap | Indexed or backed state, streaming, backpressure; prove it past the old limit |
| Lopsided trade-off | Large RAM or storage for a small time win, or the reverse | The headline axis improves, the other is hidden | Raw deltas on every axis; the owner decides |

## Real incidents

**The 19 GB/s transfer that was page cache.** A LayerFS Commit read back a
500 MiB payload that the workload's own writes had left in the page cache:
500 MiB in 0.026 s, 19 GB/s (measured). The container's "memory" was the payload
itself: a lifetime peak of 522.2 MiB, of which 500.3 MiB was file cache. A cold
re-read took 0.23 s (2.1 GiB/s, measured). With a bounded spool window the
residency fell to ≤ 2.6 MiB, and the honest Commit then **failed** its limit
(+21.4%), because the limit had come from a control whose read was also
cache-served. The FAIL stayed on record. Six identical runs gave lifetime peaks
from 24.6 MB to 189.8 MB, so the memory line was recorded as not measurable on
that harness rather than picking a convenient run.

**Caps counted warm, then chased cold.** Caps of ≤ 40 database round trips per
Commit were set from warm counts that never checked cache residency (baseline:
52 and 37). Under a checked-cold harness the unchanged baseline measured 90 and
82, and the candidate 53 and 58 (measured, one sample per arm). Splitting by
role showed the warm caches had hidden the reader trips, which the change never
touched. A follow-up issue proposed new reader batching to "bring cold B5e and
C1 under 40": new work aimed at a cap counted another way. The owner waived both
caps and closed the follow-up as not planned.

**A ceiling resting on an estimate.** A 0.5 s ceiling for deleting
`node_modules` came from an *estimate* of 0.3–0.4 s. Cold, the candidate took
1,075 ms and 114 round trips. Split by phase, one update step took 955 ms
reading 11,439 removed entries. The unchanged baseline under the same state took
981 ms, and SQLite with no network took over 900 ms in both arms, already above
the ceiling. The miss predated the change; the owner waived it.

**+10.36% reported, not rounded.** Peak RSS on one case rose from 57,236 to
63,164 KiB, +10.36% against a ≤ +10% cap. The agent reported the exact figure
with the other misses (a +1.285 ms time delta, a trip count three over target).
The cause was client buffers keeping batch-sized capacity; a follow-up fix
brought it to +2% (measured, one sample). The same thread declined to shave the
last trips with changes that lacked whole-Commit verification.

**The benchmark-fitting audit.** After earlier rounds, the LayerFS owner wrote:
"in the past some agents used warm cache, hard coded specialized datastructure,
metadata or throughput limitation but suit well to pass the benchmark. we must
avoid those". The next handoff audited itself for fitting. It found no workload
recognition in product code and kept five not-run rows unrelaxed, but flagged
three risks: every sample used warm daemon caches; a receive-loop cut from 2 to 1
was "validated on serial commands only"; and storing all-zero data as absence
would put `dd if=/dev/zero` cases under target while incompressible data stayed
near 100 ms ("report both numbers or it is fitting").

**The resident frontier cap.** An early Workspace kept each generation's changes
in small in-memory tables admitted by count: 128 changed files, 128 names, one
32 KiB metadata request per Commit, one 8 MiB budget for all Workspaces. The
benchmark cells sat just under those numbers and looked fast. Ordinary shells hit
them: a package refresh failed `create 127: Capacity`, and a 10,240-write case
was refused *after* its Commit had published. Raising one constant only moved
the refusal to the next table. The owner ruled "No capacity ceiling on
accumulated changes"; the design became indexed database rows. See
[hidden-constraints.md](hidden-constraints.md).

**An RSS fix that doubled Commit time.** A diagnosis proposed limiting the
allocator to 2 arenas, from memory numbers alone. Timed with 8 busy Workspaces it
**doubled** Commit wall time; 4 arenas cost +20%. The change kept instead cut RSS
from 373 to 287 MB at 8 Workspaces × 800 Commits without that slowdown
(measured; session finding, no tracked receipt). Never judge a memory change
without timing the concurrent workload it can slow.

**An unfair first comparison.** A first run showed overlayfs stacked on LayerFS
finishing a JS build in 0.45 s. The overlay's upper layer (its changes) was never
saved inside the timer. In the fair rerun every step's save was timed: that build
took 2.96 s, and over the whole cycle the hybrid was slower than plain LayerFS
everywhere except Git (npm install 17.0 s against 9.9 s; measured, one sample
each; session finding, no tracked receipt). The hybrid was not recommended.

**The "everything is faster" PR.** A 33-file pull request claimed every
100,000-file case moved into budget. Review found no per-mechanism ablation, a
baseline older than four merged speedups, a cache shared across calls that only
helped warm pages, an unmeasured overlay page-cache rise from 4 to 32 MiB per
Workspace, and a kernel setting switched on with its test loosened. It was split
into lanes, one commit per proven mechanism. See
[landing-an-optimization.md](landing-an-optimization.md).

## What to tell your agent

Paste this into the task, before the agent starts:

```text
When you report a performance change:
1. Give before -> after deltas for time, CPU, peak RSS (phase-local), stored
   bytes, cache size and thread count. Say "not measured" for any you lack.
2. List every limit, cap, input shape and assumption the fast path relies on,
   and what happens one step past each.
3. State whether this is Phase 1 (removes work, no axis worse) or Phase 2
   (trades one resource for another).
4. Show results at two sizes at least 10x apart, above every cache and
   threshold, with the growth per doubling.
5. Declare the cache state of every arm and how you enforced it. Put all work
   the product needs inside the timer.
6. Keep every failure, miss and not-run case in the report, with exact numbers.
   Never rerun to get a better number; never round a miss.
7. Ask me before any trade-off, any new cache, buffer or worker, any setting or
   durability change, and any change to a target, timeout or test assertion.
```

## When you (or your agent) miss a target

1. **Report it exactly**: FAIL, INCOMPLETE or NOT RUN with wall time and reason.
   No rounding, no dropped row, no relabel.
2. **Run the control arm under the same state and harness.** If the unchanged
   baseline misses too, the target was counted another way: say so, don't
   invent work to chase it.
3. **Split the cost by role and phase** (writer or reader; build, save or
   publish) to see whether the miss sits in the part the change moved.
4. **Diagnose with counts, not resamples**: statements, round trips, bytes,
   pages, microseconds per call. A second sample only selects noise.
5. **Ask the owner to restate or waive.** A waiver is recorded as a waiver and
   the original verdict stays on record.

## Checklist

- [ ] Same workload, operation and timer boundary in both arms
- [ ] Cache state declared, enforced and checked in every arm
- [ ] Deltas on all six axes; memory as a phase-local peak
- [ ] Constraints and assumptions listed; behaviour past each limit shown
- [ ] Two sizes ≥ 10× apart, growth per doubling stated
- [ ] Byte-identical outputs; no new retry, fallback or weaker setting
- [ ] Every miss and not-run row kept, with exact numbers
- [ ] Phase 1 or Phase 2 stated; any trade-off approved by the owner

## Sources

- Measurement rules: [measurement workflow](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/general/agent-measurement-policy.md),
  [benchmark rules](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/general/benchmark_rules.md),
  [rules to preserve](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/store-access/rules-to-preserve.md)
- Page-cache transfer: [issue #151 experiment ledger, L18](https://github.com/Ephemeral-AI-Lab/layerfs/blob/792715f00a2dbfcf0cb8435ae84862cce972dc90/docs/roadmap/0.1/0.1.6/evidence/issue151-experiment-ledger.md)
- Warm caps and the estimated ceiling: [state the cache behind a cap](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/measurement/state-the-cache-behind-a-cap.md),
  [#816](https://github.com/Ephemeral-AI-Lab/layerfs/issues/816),
  [#824](https://github.com/Ephemeral-AI-Lab/layerfs/issues/824),
  [#810](https://github.com/Ephemeral-AI-Lab/layerfs/issues/810)
- RSS +10.36%: [#816 handback](https://github.com/Ephemeral-AI-Lab/layerfs/issues/816#issuecomment-7198507181),
  [#822](https://github.com/Ephemeral-AI-Lab/layerfs/issues/822)
- Scaling example: [count round trips above every threshold](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/measurement/count-round-trips-above-every-threshold.md),
  [#818](https://github.com/Ephemeral-AI-Lab/layerfs/issues/818)
- Benchmark fitting: [R7 prompt](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/307/PROMPT-R7-NEXT-AGENT-20261009.md),
  [R7 handoff audit](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/307/HANDOFF-R7-BEAT-A2-20261009-2.md)
- Resident frontier cap: [#256](https://github.com/Ephemeral-AI-Lab/layerfs/issues/256),
  [#276](https://github.com/Ephemeral-AI-Lab/layerfs/issues/276),
  [#321](https://github.com/Ephemeral-AI-Lab/layerfs/issues/321)
- The 33-file PR: [layerfs#1014](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1014),
  layerfs-project#287
- Allocator arenas and the overlayfs comparison: session findings (2026-11-29),
  no tracked receipt
