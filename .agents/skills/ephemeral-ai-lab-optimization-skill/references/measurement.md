# Honest measurement

Use this when planning, running, or judging any benchmark, before/after comparison, memory check, target, or cap.

## 1. Freeze the question before running the candidate

Write all eight fields before any candidate sample (a baseline-relative target may be frozen after the untouched baseline runs, never after seeing candidate numbers):

| Field | Specify |
| --- | --- |
| **Operation** | Public entrypoint users call (`commit`, `stat`), never an internal helper |
| **Workload** | Sizes, shapes, seeds; ≥ 2 sizes above every cache and threshold |
| **Cache state** | Cold, warm, or unchecked; how enforced AND how verified |
| **Timer** | Exact start/stop events; what sits inside vs outside |
| **Metrics** | Time (p50/p95), counters (calls, round trips, bytes), peak & retained RSS, stored bytes |
| **Target** | Number PLUS the exact conditions it was counted under |
| **Arms** | Baseline source/binary vs candidate source/binary |
| **Samples** | Count, order (e.g., ABBA), aggregate, invalidation rules |

A changed question is a **new scenario with a new ID**; the old result stays unedited. Product code never branches on a benchmark name, fixture, or input size.

## 2. Measure the authentic operation

- Call the public entrypoint — no shell reconstruction, test hook, direct DB write, or env shortcut.
- Arms differ **only** in the change: identical harness, workload, fixtures, oracle, report code, and environment. A harness change is an unpaired diagnostic and supports no speedup claim.
- Include all required product work inside the timer (saves, flushes, publications). An overlayfs-on-LayerFS run showed a 0.45 s JS build only because the upper layer was never saved inside the timer; timing every save gave 2.96 s, slower than plain LayerFS overall.

## 3. Cache state: prove coldness positively

Ask: *if the machine had just booted, would this work still happen inside the timer?* If yes, every arm pays for it.

- **Forbidden:** setup/prior-sample/prior-phase data serving a timed phase; "just checking" reads of timed paths; one arm warm and one cold; pooling warm and cold rows; lifetime counters (`memory.peak`, `ru_maxrss`) quoted as phase numbers without verified reset; crediting a cache that outlives one call (report call 2 separately, never credit call 1).
- **Allowed:** untimed recorded preconditioning not touching timed paths; fixture prep outside measured process; a cold contract that evicts caches and **positively checks** residency (`mincore`, buffer eviction, cache-clear hooks), marking resident rows `INELIGIBLE`.
- **Coldness has a cache domain:** evicting initial inputs does not prove data created *inside* the timed command (e.g., an Exec write read by Commit) is cold; `"no cache reason logged"` is not positive proof (`r044` turned 9/9 numeric PASS into `INELIGIBLE` while keeping functional PASS; see [experiences.md](experiences.md)).
- **Caches change counts too:** warm Workspace counted 52 trips vs 90 cold (`#816`). Unknown or unequal cache state = `INCOMPLETE` or `INELIGIBLE`, never `PASS`.
- **Page-cache trap:** reading back a 500 MiB payload left in page cache by workload writes ran at 0.026 s (19 GB/s); cold from storage took 0.23 s (2.1 GiB/s).

## 4. Reuse setup, never measurement

- **Reuse outside the timer:** cloned fixtures (independent writable copies — never reuse a mutated sample), cached builds, verification already done on the identical binary. Name every reuse in the report.
- **Never reuse inside the timer:** warm starts, replayed old results, or cold product work moved into setup.

## 5. Fixed sample plan — never resample to rescue

- Fix sample count before running and keep every valid sample.
- LayerFS takes **1 sample per case per arm** (on shared machines the same binary read 16.7 s, 17.6 s, and 26.0 s across windows; repeating invites cherry-picking). Multi-sample projects fix `N`, order (ABBA), and aggregate up front, and rerun a whole invalid pair, never one arm.
- **Never** rerun until green, take best-of-n, drop slow valid runs, or rerun due to host load (record 1-min load instead).
- **Diagnose odd timings with counts, not resamples:** statements, round trips, bytes, µs/call.

## 6. Never turn a miss into a pass

Give every performance command a tight ceiling near real runtime (LayerFS: ≤ 15 s, declared exceptions ≤ 25 s; tests ≤ 120 s). A case that cannot fit is `NOT_RUN` with wall time and reason; a test hitting its ceiling is a hang to diagnose from source/bounded logs, not a rerun. **Never** move work outside the timer, enlarge a timeout, shrink fixtures, add workers, or loosen cache/buffer limits to fit.

## 7. Count the mechanism beside the clock

Report calls, round trips by role and phase, bytes read/written, objects written/reused, and any fallback/forbidden-route counter (a taken fallback invalidates even a fast sample; missing counter = "missing", never 0).

- **Loopback hides waits:** 729 vs 270 trips read 1,731 vs 1,725 ms locally, but 8,426 vs 3,924 ms at +10.6 ms. Verify `time(+d) - time(0) ≈ trips × d`.
- **Two sizes above every threshold reveal slopes:** Project Init 1k→10k files jumped 286 → 10,953 (nested) and 2,246 → 31,041 (1 dir) — 10× files, 38× trips — because two per-file loops activated past 512 children and a 4,096-entry cache (`#818`).
- **Count what you think you count:** DB statement stats ≠ round trips; check attribution under concurrency.

## 8. Judge like against like

A cap is a number **plus** the conditions it was counted under. Before calling a miss a regression, run the unchanged baseline under the same state and harness. If baseline misses too, the cap was counted another way: report it and ask the owner to restate/waive (LayerFS waived ≤ 40 warm-counted trip caps after cold baseline read 82–90, and waived a 0.5 s deletion estimate after local SQLite took > 900 ms).

```text
Cap:          <metric> <= <value>
Cache state:  <warm|cold|unchecked>; enforced by <how>, checked by <how>
Harness:      <name, hash>; source <commit>; binary <hash>
Counted:      roles <writer, readers>; phases <all|which>
Backend:      <db/device>, <local | +N ms latency>
Control arm:  <source> = <value> under identical state & harness
Samples:      <plan>; host load <1-min load> (recorded, not rerun trigger)
```

## 9. Time floor (`~5 ms/call`) and reporting axes together

- Ignore time deltas under **5 ms per call** (at p50, and at p95 for p95 checks) — both ways: chase no sub-floor regression, claim no sub-floor win.
- **Time only:** counters, storage, correctness, and budgets have no floor.
- Always report speed, peak & retained RSS, and storage together whenever any can move.

## 10. Memory traps (measure, never assume)

| Trap | What goes wrong | Do instead |
| --- | --- | --- |
| **Peak only** | Connection/driver buffers stay at peak size for life (e.g., `tokio-postgres` retained 73.0 MiB until statements split to ≤ 256 KiB → 57.6 MiB, `PR #822`) | Report peak **and** retained RSS after the call |
| **File cache as RAM** | Container peak includes workload page cache (522.2 MiB peak held 500.3 MiB file cache) | Split anonymous RAM from file cache (`smaps_rollup`, cgroup `memory.stat`) |
| **Lifetime peak / harness residue** | `memory.peak`/`ru_maxrss` includes pre-timer fixture & oracle (96% of a 1.05 GB peak was pre-timer harness, `#226`) | Subtract pre-timer baseline with verified reset, attribute residue, or record "not measurable" |
| **One process** | Cost shifts to worker, client, or server (`PR #1045` added +236 KiB to both client and worker) | Measure every process touched; note kernel/peer memory outside RSS |
| **One instance** | Per-instance RAM multiplies × Workspaces/connections | Measure at 1 and at max supported instances |
| **Freed = returned** | Allocator retains freed chunks; RSS stays high | Measure retained RSS; time any allocator tuning under concurrent load |
| **Estimated bound** | Estimate stands in for measurement (360 KiB est. preceded an uninvestigated +7–8 MiB daemon RSS rise) | Treat estimates as promises to measure |

## 11. Append-only receipt

Every row records: source commit, binary hash, harness identity, fixture/manifest hash, cache contract + check, setup reuse, timer scope, raw numbers with units + formulas, and every non-passing row (`FAIL`, `INCOMPLETE`, `INELIGIBLE`, `NOT_RUN` — never overwritten or relabelled).
