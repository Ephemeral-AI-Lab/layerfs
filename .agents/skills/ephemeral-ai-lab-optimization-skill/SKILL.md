---
name: ephemeral-ai-lab-optimization-skill
description: Use when optimizing, profiling, benchmarking, designing hot paths, or reviewing performance claims — data structures, algorithms, storage layouts, caches, queries, I/O, round trips, or concurrency. Catches hidden trade-offs (unreported RAM, disk, cache, CPU, or threads), constraint-specialized speed (caps, warm/serial-only paths, benchmark fitting), and dropped correctness. Runs macro-before-micro and Phase 1 (free wins) before Phase 2 (owner-approved trade-offs). Distilled from LayerFS at Ephemeral AI Lab.
---

# Ephemeral AI Lab optimization skill

A speedup counts only if **the same work, under the same conditions, got cheaper, with every resource spent on the table.**

Agent-made speedups mislead in three ways:
1. **Hidden trade-offs** — time fell because unreported RAM, disk, cache, CPU, or threads rose.
2. **Constraint-specialized speed** — fast only because it shrinks the problem (total cap, size/time limit, benchmark-shaped input, warm/serial-only path, or a shortcut told the answer).
3. **Dropped correctness** — the fast path changes outputs or weakens guarantees. A wrong answer has no speed ([correctness.md](references/correctness.md)).

## Mandatory rules for every optimization or speedup report

1. **Report all six axes**, before and after, raw and relative: **speed** (wall time), **RAM** (peak and retained), **disk** (stored and written bytes), **cache** (size and lifetime), **CPU time**, and **threads**. Missing = unknown, not zero.
2. **List every assumption and limit** (caps, sizes, timeouts, input shapes, cache state, concurrency) and what happens one step past each; state any refusal, drop, or truncation.
3. **Show two sizes ≥ 10× apart** above every cache and threshold, plus growth per doubling.
4. **Name scale (macro/micro) and phase.** Apply **Phase 1** (free win, no axis worse) directly. For **Phase 2** (any trade-off), **stop and ask** the owner with numbers.
5. **Never fake a pass:** never shrink workloads, raise timeouts/limits, add workers, warm caches, resample until green, drop failing rows, round misses, or loosen tests. Report `FAIL` or `NOT_RUN` plainly.

## Two scales: macro first, then micro

| Scale | Owns | Decides | Reference |
| --- | --- | --- | --- |
| **Macro** | Data model, unit of change, unit of identity, version/history layout | `O(change)` vs `O(tree, file, history)`; deliberate design trade-offs | [macro-design.md](references/macro-design.md) |
| **Micro** | Loops, queries, paging, batching, local caches inside an existing model | Amplification and constant factors within that cost model | [micro-optimizations.md](references/micro-optimizations.md) |

Get macro right first; micro fixes cannot turn `O(file)` copy-up into `O(change)`. **Escalate to macro when:** the same fix repeats across call sites; cost scales with tree, file, or history instead of the change; speed needs a cap or special case; correctness fights speed locally; a remote backend turns calls into waits; or counter wins don't move wall time. Derive macro designs from the dominant workload ("cost follows X, not Y"), fix data-model root causes, and publish a give-up table.

## Two phases: free wins, then trade-offs

Run in order at either scale. Never start Phase 2 while Phase 1 has work left.

### Phase 1 — free wins (remove work)

One axis improves; **all six stay flat or better**. Never free: any new/larger cache, memo, or buffer; extra threads; extra stored data; format/protocol/setting changes; weaker guarantees; or caps.

1. **Count amplifications** across every boundary (syscalls → requests → jobs → statements → round trips → bytes).
2. **Write the cause sentence before editing code:**
   `<phase> of <case> spends <count> <unit> because <mechanism>; expected <count>.`
3. **Name every growing dimension** and cumulative cost (`O(N)` per call × `N` calls = `O(N²)`).
4. **Run a size ladder** (`k = log(cost ratio) / log(size ratio)`): `1, 10, 100` for fixed cost; `1k, 10k, 30k, 100k` above every cache and threshold for scaling. Per 10×: `≈ 1` constant, `≈ 10` linear, `≈ 20` (`n^1.3`, finding even inside budget), `≈ 100` quadratic (reject). Judge per-item cost by counters; verify irrelevant dimensions stay flat and cycle 10 matches cycle 2 ([diagnose.md](references/diagnose.md)).
   - **Climb cheapest first; stop at the first rung that fails.** A rung fails when its counts exceed the cause sentence's expected count, or `k ≥ ~20` per 10×. Record the higher rungs `NOT_RUN`, fix the cause at the smallest failing rung, then climb again. Never stop on a passing rung: below a threshold, small sizes look healthy. Conditions work the same way: a count already too high at the lowest RTT needs no higher-RTT run (time = count × RTT).
   - **Budget: no single benchmark case over 5 minutes** without asking the owner first, with its estimated time and why no smaller size shows the cost. Estimate each rung from the one below (its time × size ratio^`k`) before starting it. A case that long almost always has a smaller size that already fails: shrink to it, fix there, iterate; the fix then makes the larger sizes cheap. The full ladder (rule 3) proves a fix; it is not needed to find the problem. Shrinking to *find* a failure is not shrinking to fake a pass (rule 5): the small case must fail for the same cause as the large one.
5. **One mechanism per commit**, naming the counter it must move. Keep only if counts drop, outputs match, and all six axes are reported. Pin the shape with a two-size count test.

Done when only a floor remains (depth, required bytes) or every remaining idea worsens another axis.

### Phase 2 — trade-offs (owner decides)

Spend the cheapest resource on the counted bottleneck where it pays ([trade-offs.md](references/trade-offs.md)):
- **Ratio rule (both directions):** refuse `~50%` more RAM/disk for `~5%` speed and `~50%` speed loss for `~5%` less RAM/disk; `~5%` for `~5%` (measured comparably) is the owner's call. Lopsided trade-offs made to hit a target are reward hacking.
- **Zones (`gain : cost`, % of user-facing totals with raw numbers):** **Favourable** `≥ ~2:1` (candidate if all 8 conditions hold) · **Close** `~1:2–2:1` (owner's call; default no unless the saved axis is the binding limit) · **Unfavourable** `≤ ~1:2` / `~1:10` never (refuse).
- **Required before asking the owner:** verify all 8 conditions in [trade-offs.md](references/trade-offs.md) (gain felt cold > 5 ms, cost bounded — never sized by input, multiplied × instances/lifetime, right party pays, frequency weighed, reversible enough, concurrent-safe, guarantees intact); price per deployment; gate to where it pays (pin other paths unchanged); write a **memory budget table** (bound/instance, total, past-bound behaviour); count hidden costs (write upkeep, single hook, format upgrade, verification, retained buffers, contention).

## Cross-cutting rules

- **Re-price swapped components:** a drop-in replacement keeps the interface and rewrites every price ("it was fast before" only measures the old component). Write both price tables, count patterns on the old component, multiply by new prices, and measure under the new component's real conditions ([diagnose.md](references/diagnose.md)).
- **Bounded window, not a cap:** windows limit resident state (past it: stream, spill, page, or exact slower route); caps limit totals (past it: refuse, drop, or kill). Speed valid only under a cap users don't have is not a speedup ([hidden-constraints.md](references/hidden-constraints.md)).
- **Measurement ground rules** ([measurement.md](references/measurement.md)): freeze workload, cache state, timer, metrics, target, baseline, and sample plan first (targets never move); measure the public entrypoint against current baseline; **cold boot test** (if a fresh boot would do the work inside the timer, every arm pays; credit no warm or cross-call cache); fix sample count up front and keep every valid sample (LayerFS: 1/arm; diagnose doubt with counts, never resample); count the mechanism beside wall time; judge caps like-for-like against unchanged baseline; ignore time deltas `< ~5 ms/call` both ways (counters, storage, correctness stay strict).
- **Never counts as a fix:** extra threads/loops/queues without relieving a dependency; larger caches/limits/timeouts/budgets; total caps; benchmark/fixture recognition; weaker permissions/coherence/identity/durability/validation; retries, busy handlers, or replays; benchmark-only fast routes; resampling; or riding settings/loosened tests in a perf commit.

## Reference routing (read on demand)

| Task | Read |
| --- | --- |
| Locate slowness, run scaling ladders, or swap a component/backend | [diagnose.md](references/diagnose.md) |
| Design or redesign data models, storage layouts, or I/O architecture | [macro-design.md](references/macro-design.md) |
| Fix local hot paths (loops, paging, scans, allocations, prefetch) | [micro-optimizations.md](references/micro-optimizations.md) |
| Optimize/review DB or remote-service code (plans, round trips, 15 costly shapes) | [databases-and-round-trips.md](references/databases-and-round-trips.md) |
| Add or review threads, workers, locks, queues, or serial sections | [concurrency.md](references/concurrency.md) |
| Spot, price, or propose a Phase 2 trade-off (8 conditions, budget table, template) | [trade-offs.md](references/trade-offs.md) |
| Plan or audit a benchmark, cold proof, cap, or memory measurement | [measurement.md](references/measurement.md) |
| Audit for caps, truncation, kill timers, or benchmark-shaped speed | [hidden-constraints.md](references/hidden-constraints.md) |
| Prove byte-identical outputs, fault safety, and intact guarantees | [correctness.md](references/correctness.md) |
| Audit an agent speedup, split a bundle into commits, or review a perf PR | [audit-and-land.md](references/audit-and-land.md) |
| Walk one real Commit round-trip fix end-to-end | [end-to-end-example.md](references/end-to-end-example.md) |
| Check 13 real LayerFS traps (overturned claims, rejected fixes, subtle bugs) | [experiences.md](references/experiences.md) |
| Study a whole case run with the skill (brief, parallel agents, counts, designs) | [cases/merge-records-on-postgresql.md](cases/merge-records-on-postgresql.md) |

*Conventions:* Examples cite `Ephemeral-AI-Lab/layerfs` (repository links pinned to commit `03bf420c39`; `layerfs-project#N` = internal tracker). Terms: **Workspace** (per-call mounted writable view), **overlay** (Workspace-private SQLite changes), **Store** (committed-history DB: SQLite/PostgreSQL), **Commit** (publishes Workspace to Store), **publication lane** (short serial publish section).

## Pre-report gate

- [ ] Question frozen; baseline current; same work & verified cache state; all 6 axes (raw + relative)
- [ ] Every assumption and limit listed; nothing refused, dropped, or truncated past a limit; 2 sizes ≥ 10× above thresholds, ≤ linear, untouched data free
- [ ] Outputs byte-identical & proven (control match, diff test, fault sweep, strict mode); no guarantee/test weakened
- [ ] Scale & phase named; 1 mechanism/commit; swapped components re-priced; trade-offs gated, budgeted & owner-approved
