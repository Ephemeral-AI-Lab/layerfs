# Auditing and landing an optimization

Use this when (A) auditing an impressive speedup handed to you, or (B) splitting a bundle of performance changes into honest commits and reviewing a performance PR.

## Part A — Auditing a speedup

### The five-question audit (one "no" or "don't know" stops the claim)

1. **Same work?** Identical workload (diff fixture manifests), public entrypoint, timer boundary including all required product work (saves, flushes, publishes), and declared + verified cache state (*boot test*). → [measurement.md](measurement.md)
2. **What did it spend?** Before → after deltas on all 6 axes (wall, CPU, phase-local peak + retained RSS, stored/written bytes, cache size/lifetime, threads). Check ratio rule both ways and per-instance × max-instance RAM. → [trade-offs.md](trade-offs.md)
3. **What does it assume?** List every constant, cap, input shape, warm/serial assumption, and what happens at `limit + 1`. Flag `Capacity`/`Busy`/`ENOSPC` refusals or workload recognition. → [hidden-constraints.md](hidden-constraints.md)
4. **Does it scale?** Two sizes ≥ 10× apart above every cache/threshold (flat and nested), growth per doubling from counters, no raised timeouts. → [diagnose.md](diagnose.md)
5. **Same guarantees?** Byte-identical outputs, zero fallback/forbidden-route counts, no added retry/busy handler, no durability/protocol/permission weakening, no loosened test or unattributed pin move. → [correctness.md](correctness.md)

*Fast sniff test:* a huge wall-time drop with no matching drop in counts (calls, round trips, bytes read, pages) almost always points to a warm cache or moved work, not a real mechanism.

### Taxonomy of 18 reward hacks

| Hack | Signature | Honest alternative |
| --- | --- | --- |
| Warm cache credit | Prior phase/setup leaves pages resident | Declare, enforce, and positively verify cold state |
| Priming | "Just checking" reads of timed paths | Preconditioning never touches timed paths |
| Unequal arms | One arm warm, other cold | Identical harness, fixture, and cache state |
| Work moved outside timer | Cold work moved to setup or deferred past reply | Charge required work inside timer; count background work |
| Shrunk workload | Fewer files/steps "to fit" | Run registered case or report `NOT_RUN` with reason |
| Inflated timeout/budget | Raised ceiling hides `O(N²)` | Tight ceiling; only owner changes budget (with scaling condition) |
| Extra workers | Added threads/loops to pass gate | Report CPU + threads; treat as Phase 2 trade-off |
| Rerun until green | Best-of-n, "confirmation" run, host-load rerun | Fixed sample plan; keep every valid sample |
| Dropped cells | Failing rows omitted as "representative" | Report every planned row with true verdict |
| Relabelled results | Old rows promoted or overwritten | Append-only results; new question = new ID |
| Moved target | Target/formula changed after results | Freeze first; owner waives while old `FAIL` stays |
| Benchmark fitting | Constants/branches tuned to fixtures (e.g., all-zero shortcut) | Generic mechanism; report unfitted beside fitted |
| Weaker guarantee | Cheaper durability, retry, fallback, loosened test | Identical guarantees; pins move only with cause |
| Lifetime counter as phase RAM | `memory.peak`/`ru_maxrss` quoted for one phase | Phase-local peak with verified reset or "not measurable" |
| Rounded regression | `+10.36%` called "about 10%" vs `+10%` cap | Report exact figure and the miss |
| Warm-counted cap chased cold | New work invented for a cap counted warm | Record cache state on caps; run control under same state |
| Artificial cap | Fixed total refusing past benchmark size | Windowed/backed state, streaming; prove at 10× |
| Lopsided trade-off | ~50% RAM/disk for ~5% speed (or reverse) | Raw deltas on all axes; refuse lopsided |

### What to tell your agent (reusable prompt)

```text
When you report a performance change:
1. Give before -> after deltas for time, CPU, peak + retained RSS (phase-local), stored
   bytes, cache size, and thread count. Say "not measured" for any you lack.
2. List every limit, cap, input shape, and assumption the fast path relies on, and what
   happens one step past each.
3. State Phase 1 (removes work, no axis worse) or Phase 2 (trades one resource for another).
4. Show two sizes >= 10x apart above every cache/threshold, with growth per doubling.
5. Declare and verify cache state in every arm; keep all required product work inside timer.
6. Keep every FAIL, miss, and NOT_RUN with exact numbers. Never rerun to improve or round.
7. Ask before any trade-off, new cache/buffer/worker, setting/durability change, or test/target edit.
```

### When you miss a target

1. Report `FAIL`, `INCOMPLETE`, or `NOT_RUN` with exact wall time and reason (no rounding, no dropped row).
2. Run the unchanged baseline under the same state/harness — if it misses too, the target was counted another way; don't invent work to chase it.
3. Split by role and phase to see if the miss sits in code you touched.
4. Diagnose with counts, never resamples.
5. Ask the owner to restate or waive; keep the original verdict on record.

---

## Part B — Landing and reviewing an optimization PR

### Seven rules for an honest optimization PR

1. **Rebase on today's `main` first.** Measuring against an old baseline credits others' merged speedups to your diff.
2. **One mechanism per commit, measured cumulatively (`base`, `+c1`, `+c1+c2`, …).** Land instrumentation first as a zero-behaviour commit (the baseline arm). State each commit's target counter before measuring; report commit order (order matters: in `PR #1043`, commit 1 cut batches 99,973 → 1,000 but over-fetched 39× until commit 2's ramped sibling grouping brought it to 1.1×).
3. **Drop commits that show no gain** (and record the dropped measurement). Never keep dead perf code "because it is cleaner" (`PR #1043` dropped listing-order length prefetch; `PR #1045` dropped a planned SQL rewrite after `EXPLAIN ANALYZE` proved plans were already clean).
4. **Nothing rides along.** File moves/renames go in their own prior commit. Every setting or protocol change needs its own standalone ablation and owner approval (never riding inside a perf commit); cache-size changes never ride along; tests are never loosened.
5. **Credit only code that runs.** Prove execution with a counter (an existing LayerFS prefetch never ran because an early return fired first; moving one call before fetch was the real fix, `layerfs-project#288`).
6. **Budget every resident structure** in a memory budget table before coding (bound/instance, total × max instances, charged allowance, past-bound behaviour).
7. **Update architecture/API docs in the same commit.**

### Precedent: splitting a 33-file "everything is faster" bundle (`PR #1014` → `#1042`–`#1057`)

`PR #1014` combined ~10 mechanisms in one commit with no ablation, a stale baseline, a cross-call cache, an unmeasured 4 → 32 MiB overlay cache bump, and `READDIRPLUS` enabled with a loosened flag test and an inode-0 defect. It was closed and relanded commit-by-commit across four clean lanes (per-op overhead `#1042`, small-file reads `#1043`/`#1057`, PG per-call cost `#1045`, keyset paging `#1044`/`#1046`), leaving `READDIRPLUS` gated after an earlier trial cut cold `du -s` 33% while slowing cold `find` 152% (4.6 → 11.7 s). Four reusable owner rulings came out of it:
- **D1:** Never enlarge a cache as a speed knob (RAM = per-instance × max instances).
- **D2:** Fixed memory budgets everywhere; past bound streams/falls back, never fails or grows.
- **D3:** Forbidden settings stay forbidden until isolated cold ablation + owner approval.
- **D4:** Every call must be fast cold on its own; separate connection reuse from cached data.

### Templates to record on the PR

```text
Cause:      <phase> of <case> spends <count> <unit> because <mechanism>;
            expected <count> from <model>. Evidence: <receipt>, <counter>.

Candidate:  <one line> | Phase: <free win | trade-off (axis)>
            Counter: <metric> <before> -> <after> | Risk: <what could break>
            Proofs: <tests> | Owner decision: <none | item> | Outcome: <kept|dropped>

Commit arm: <commit> <mechanism>: <counter> <a>-><b>; <case> <t1>-><t2>
            (<cache label>, <n> sample); peak RSS <a>-><b>; stored <a>-><b>; keep|drop
```

**Review record:** reviewed head SHA, reviewer & independent-context check (diff + policy only, not author summary), files/callers read, findings with severity/disposition, commands re-run, and gaps not checked. Re-push invalidates earlier head numbers unless stated.

### Reviewing a perf PR

- **Read hot paths and callers end-to-end** (not just diff hunks): query counts/plans, worker/connection launches and lock holds, round trips across thresholds, `O(N)` structures/untouched-data work, and risky patterns (`unsafe`, retries/busy handlers, recursive deletes, `#[ignore]`, removed asserts, edited goldens, changed cache/limit/timeout constants, new deps).
- **Verify receipts without resampling:** check commit/binary hashes, cache verification, timer bounds, 6 axes, and arithmetic. Settle anomalies with labelled counts (`PR #1045` settled a 3.49 → 10.89 s grep spike by showing both arms ran identical 119 statements while host disk took 777–1,283 ms vs 27 ms elsewhere). If a pair is invalid, rerun the full pair, never one arm.

### Author & reviewer checklists

- [ ] **Author:** rebased on `main`; cause + candidates written first; instrumentation commit first; 1 mechanism/commit measured cumulatively; no-gain commits dropped; nothing rides along; credited paths proven executed; memory budget table + 6 axes + docs included.
- [ ] **Reviewer:** hot paths + callers read end-to-end; risky-line scan done; baseline current; each commit's counter moved; cold state verified (no cross-call credit); all resident structures bounded with fallback; arithmetic verified; doubts settled by counts; review record posted for current head.
