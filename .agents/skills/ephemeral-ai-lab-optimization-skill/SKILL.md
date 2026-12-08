---
name: ephemeral-ai-lab-optimization-skill
description: Use when optimizing or reviewing performance work — data structures, algorithms, storage layout, caches, queries, I/O, round trips, concurrency — and whenever an agent reports a speedup. Catches the two ways agent-made speed misleads: hidden trade-offs (speed bought with RAM, disk, cache or cores nobody reported) and constraint-specialized speed (caps, narrow assumptions, benchmark-shaped special cases). Works at two scales, macro (architecture and core algorithms) and micro (local fixes), in two phases: free wins first, then trade-offs the owner decides. Distilled from building LayerFS at Ephemeral AI Lab.
---

# Ephemeral AI Lab optimization skill

A speedup counts only if **the same work, under the same conditions, got
cheaper, with every resource it spent on the table.**

Agent-made speedups mislead in two ways:

1. **Hidden trade-offs.** The time went down because RAM, disk, cache, CPU or cores
   went up, and nobody reported it.
2. **Constraint-specialized speed.** The algorithm or data structure is fast only
   because it quietly limits or narrows the problem: a total cap, a size or time
   limit, an input shape that suits the benchmark, validity only when warm or
   serial, a special route that is fast because it is told the answer.

Both are reward hacking: the metric passes, the work did not get cheaper. Behind
both sits a quieter third: the fast path no longer computes the same thing or
keeps the same guarantees. A wrong answer has no speed; prove it with
[correctness-of-a-speedup.md](references/prove/correctness-of-a-speedup.md).

## Instructions for the agent

When you optimize, or report any speedup:

1. **Report all six axes** before and after: speed, RAM (peak and retained),
   disk (stored and written bytes), cache (size and lifetime), CPU time, threads.
   Time alone is not a result.
2. **List what the result assumes**: every cap, size, timeout, input shape, cache
   state and concurrency level it was measured under. If a limit refuses,
   drops or truncates work past it, say so.
3. **Show two sizes** (or 10× the case) and the growth per doubling.
4. **Say which phase the change is in.** Phase 1 (free win, no axis worse) you
   may apply. Phase 2 (a trade-off) you **stop and ask** the owner, with the numbers.
5. **Never** shrink the workload, raise a timeout or limit, add workers, warm a
   cache, rerun until it passes, drop a failing case or loosen a test to make a
   number pass. Report `FAIL` or `NOT_RUN` plainly instead.

## Two scales: macro and micro

| | Macro | Micro |
| --- | --- | --- |
| What | Architecture and core algorithms: the data model, unit of change, unit of identity, how history and versions are kept | Local fixes inside an existing architecture: a query, a loop, a cache, a paging scheme, a batch |
| Decides | Which costs are O(change) and which are O(tree, file or history); what is traded by design | Amplification and constant factors within that cost model |
| LayerFS examples | Base + private overlay per agent call; names by stable serials; capture by generations; commit by path copying; CAS + CDC + delta encoding; identity separate from representation | The 100k-file campaign: keyset paging, skipping SQL on an empty overlay, ramped prefetch, an inode memo, pipelined statements, round trips per level |
| Read | [macro-design.md](references/improve/macro-design.md) | [micro-optimizations.md](references/improve/micro-optimizations.md) |

**Get the macro right first; it sets what micro work can achieve.** A micro fix
cannot make an O(file) copy-up per call into O(change); a data model whose unit
of change is a row can.

**A micro problem is really macro when:** the same fix is needed at many call
sites; cost grows with tree, file or history size rather than with the change;
the fix only stays fast behind a cap or special case; correctness and speed
fight in every local fix; a remote backend turns many function calls into waits.

**Derive a macro design from the workload.** State the dominant workload (for
LayerFS: one Workspace per agent call, thousands per hour), list its
requirements (instant mount, commit cost follows the change, depth that does not
grow with history, renames that cost what they name, cheap disposal), find the
root cause of each failure in the incumbent's data model, and change the model.
Then publish what the design gives up.

## Two phases: free wins, then trade-offs

Run them in order, at either scale. Never start Phase 2 while Phase 1 has work.

### Phase 1 — free wins

Remove work. One axis gets better; **all six stay flat**. These are never free:
a new or bigger cache or memo, more threads, extra stored data, a format or
protocol change, a weaker guarantee, a cap.

1. Treat slowness as an **amplification**: one unit of work above becomes many
   below (a syscall into requests, a request into jobs, a job into statements,
   a statement into round trips, an edit into a file copy). Count each arrow.
2. Write the **cause sentence** before changing code:
   `<phase> of <case> spends <count> <unit> because <mechanism>; expected <count>.`
3. Name every growing dimension and its cost. O(N) per call × N calls is O(N²).
4. **Run a size ladder** and read the growth exponent
   `k = log(cost ratio) / log(size ratio)`: 1, 10, 100 for the fixed cost;
   1k, 10k, 100k (with a 30k rung) for the order, every rung above every cache
   and threshold. Per 10×: ≈ 1 constant, ≈ 10 linear, ≈ 20 n^1.3 (a finding,
   even inside budget), ≈ 100 quadratic (reject). Judge per-item cost by
   counters. Check that dimensions that should not matter don't, and that
   cycle 10 costs what cycle 2 did. See
   [detecting-slowness.md](references/diagnose/detecting-slowness.md).
5. One mechanism per change, each with the counter it must move. Keep it only if
   counts drop, outputs stay identical, and all six axes are reported. Pin the
   shape with a count test at two sizes.

Done when the remaining cost is a floor (depth, bytes that must move) or every
remaining idea moves another axis.

### Phase 2 — trade-offs

Spend the cheapest resource to relieve the real bottleneck, where it pays, with
the owner's approval. Choose with
[choosing-a-trade-off.md](references/trade-off/choosing-a-trade-off.md); spot and cost trade-offs with
[hidden-trade-offs.md](references/trade-off/hidden-trade-offs.md).

- **Ratio rule, both directions.** Never ~50% more storage or RAM for ~5% speed.
  Never ~50% speed loss for ~5% less storage or RAM. ~5% for ~5% can be fine
  when both are measured comparably; the owner decides. A lopsided trade-off made to
  hit a target is reward hacking.
- **Zones by gain : cost** (percent of what users pay for, raw numbers beside):

  | Zone | Rate | Default |
  | --- | --- | --- |
  | Favourable | ≥ ~2:1 (5% RAM for 50% less time; 5% slower for 50% less disk) | Candidate if all eight conditions hold; recommend, owner approves |
  | Close | ~1:2 to ~2:1 (5% for 5%) | Owner's call; default no unless the saved axis is the binding limit |
  | Unfavourable / lopsided | ≤ ~1:2; ~1:10 is never taken | Refuse |

  **A good rate is necessary, not sufficient.** The gain must be felt (cold,
  end-to-end, over 5 ms per call); the cost bounded, multiplied out across
  instances and lifetime, paid where it is cheap, weighed by how often it runs,
  reversible enough, measured under concurrency, with no guarantee lost.
- **Choose by situation.** Hot per-call paths with many instances protect
  per-instance RAM; remote databases spend server bytes to cut round trips;
  rare, offline or bulk work may trade time for memory; stored bytes kept
  forever are dearest.
- **Memory only bounded and justified for concurrent load**: state the bound per
  instance and the total across instances. Nothing sized by input.
- **Price each resource where it lives.** A user's local disk costs more than a
  server's; RAM per process becomes RAM × processes; a cost that does not exist
  on one backend makes the trade-off worthless there.
- **Gate the trade-off to where it pays** and leave other paths unchanged.
- **Write a memory budget table**: every resident structure, its bound, and what
  happens past it.
- **Count hidden costs**: keeping derived data current on writes, correctness on
  every write path, format upgrades, verification, retained buffers, contention.

*Example:* LayerFS stored each delta chain's ancestor positions in its PostgreSQL
catalog: +20% locator bytes (192 → 231 MB) for round trips 1,247 → 257 and reads
661 → 317 ms. It was enabled only on PostgreSQL; the in-process SQLite path has
no round trips to save and keeps its catalog on the user's disk, so it stayed
unchanged.

## Don't trust experience from the component you replaced

Code carries the cost model of the component it was written against. A
drop-in replacement keeps the interface and changes every price: a pattern that
was free (a call per item, a lookup per level, a re-read per phase) becomes a
wait, a disk read or a lock. "It was fast before" is a measurement of the old
component. Before switching, write both price tables, count the patterns on the
old component, multiply by the new prices, and measure under the new
component's real conditions. LayerFS moved its Store from in-process SQLite to
PostgreSQL behind the same seam and never re-priced its lookups: a 10,000-file
import took 40.38 s against 1.72 s, with 92% of a `blame` call spent waiting.
Batching by tree level later cut one Commit from 26,740 round trips to 203. See
[carried-assumptions.md](references/diagnose/carried-assumptions.md).

## Bounded window, not a cap

A **bounded window** limits what is resident at once; past it, work streams,
spills, pages or takes the exact slower route. A **cap** limits the total; past
it, work is refused, dropped or killed. A benchmark under a cap measures the
cap. *A speedup that holds only under a limit users don't have is not a
speedup.* LayerFS once admitted at most 128 changed files per Workspace
generation: every per-mutation cost was tiny, the benchmark sat under the limit,
and any package install failed. See
[hidden-constraints.md](references/prove/hidden-constraints.md).

## Ground rules for every measurement

Full text in [honest-measurement.md](references/prove/honest-measurement.md).

- Freeze the question (workload, cache state, timer, metrics, target, baseline)
  before measuring the candidate. Targets never move after results.
- Measure the real operation. Arms differ only in the change; the baseline is
  current.
- A warm cache never pays for a timed phase. *If the machine had just booted,
  would this work still be inside the timer?* Then the timer pays, in every arm.
- No cache that outlives one call is credited.
- Fix the sample count in advance and keep every sample (LayerFS takes one per
  arm). Diagnose doubt by counting the cause, not by sampling again.
- Count the mechanism, not just the clock: calls, round trips, bytes, objects.
- Judge like against like: a target is a number plus the conditions it was
  counted under. If the baseline misses it too, the target was counted another
  way.
- Ignore time differences under ~5 ms per call — both as regressions and as
  wins. Counters, storage and correctness stay strict.

## What never counts as a fix

- More threads, loops or queue depth without the dependency they relieve.
- A larger limit, longer cache lifetime, longer timeout or bigger budget.
- A total cap on files, edits, handles, bytes, output or time.
- A path that recognises a benchmark, fixture or input size.
- Dropping a permission, coherence, identity, durability or validation step.
- A retry, busy handler or replay of a failed operation.
- A second route or private mirror that only the benchmark uses.
- Rerunning an unchanged case until it looks better.
- A settings change or loosened test carried in with a speedup.

## References

Grouped by the stage you are at: diagnose → improve (Phase 1) → trade-off
(Phase 2) → prove and land.

Repository links are pinned to commit `03bf420c39`. Mentions of
`layerfs-project#N` refer to the lab's private tracker; the numbers that matter
are quoted inline.

**[diagnose/](references/diagnose/)** — where is it slow, how does cost grow, what am I assuming

| Read | When |
| --- | --- |
| [detecting-slowness.md](references/diagnose/detecting-slowness.md) | Finding where time goes and how cost grows: reference arms, size ladders (1–100, 1k–100k), growth exponents, which dimensions to ladder |
| [carried-assumptions.md](references/diagnose/carried-assumptions.md) | Swapping or adding a component behind the same interface (database, storage, transport, machine): re-price the code; the SQLite → PostgreSQL story |

**[improve/](references/improve/)** — Phase 1 and design: remove work

| Read | When |
| --- | --- |
| [macro-design.md](references/improve/macro-design.md) | Designing architecture or core algorithms: overlay, names and serials, capture, commit, CAS, CDC, delta encoding, identity, trees |
| [micro-optimizations.md](references/improve/micro-optimizations.md) | Finding and proving local fixes: the method and the recurring shapes |
| [round-trips-and-databases.md](references/improve/round-trips-and-databases.md) | Code that talks to a database or remote service: pricing per backend, cutting waits, invariants, durability |
| [costly-access-patterns.md](references/improve/costly-access-patterns.md) | Reviewing a diff that reads or writes through a database or remote layer: 15 shapes that cost real waits, how to spot and fix each |
| [concurrency-and-contention.md](references/improve/concurrency-and-contention.md) | Adding threads, workers, locks, queues or serial sections; judging a change that runs with many concurrent users |

**[trade-off/](references/trade-off/)** — Phase 2: spend one axis to save another

| Read | When |
| --- | --- |
| [hidden-trade-offs.md](references/trade-off/hidden-trade-offs.md) | Spotting trade-offs across the six axes, the trade-off procedure, hidden costs, trade-offs LayerFS accepted and refused |
| [choosing-a-trade-off.md](references/trade-off/choosing-a-trade-off.md) | Deciding whether a trade-off is acceptable: exchange rate, zones, the eight conditions, a selection table by situation, a proposal template |

**[prove/](references/prove/)** — is it real, and how to ship it honestly

| Read | When |
| --- | --- |
| [honest-measurement.md](references/prove/honest-measurement.md) | Measuring, or judging a measurement |
| [auditing-a-speedup.md](references/prove/auditing-a-speedup.md) | You were handed a speedup: the five-question audit, kinds of reward hacking, real incidents, what to tell your agent |
| [hidden-constraints.md](references/prove/hidden-constraints.md) | Spotting and replacing caps and benchmark-shaped speed |
| [correctness-of-a-speedup.md](references/prove/correctness-of-a-speedup.md) | Proving the faster path still computes the same thing and keeps every guarantee: differential tests, fault sweeps, strict modes |
| [landing-an-optimization.md](references/prove/landing-an-optimization.md) | Splitting a bundle of speedups into honest commits; reviewing one |

**[experiences/](references/experiences/)** — real incidents, overturned beliefs and rejected optimizations

| Read | When |
| --- | --- |
| [README.md](references/experiences/README.md) | You want a concrete LayerFS experience: a failed idea, an overturned measurement, a trade-off ruling or a proof that had to be narrowed, indexed by stage, scale and failure mode |

**Worked example:** [end-to-end-example.md](references/end-to-end-example.md) walks one
real problem (a Commit's round trips) through every stage, with the shortcut that
would have failed at each step.

### Reading paths

| You are… | Read, in order |
| --- | --- |
| Handed an impressive speedup | [auditing-a-speedup](references/prove/auditing-a-speedup.md) → [hidden-trade-offs](references/trade-off/hidden-trade-offs.md) → [hidden-constraints](references/prove/hidden-constraints.md) → [correctness-of-a-speedup](references/prove/correctness-of-a-speedup.md) |
| Hunting a slow path | [detecting-slowness](references/diagnose/detecting-slowness.md) → [costly-access-patterns](references/improve/costly-access-patterns.md) → [micro-optimizations](references/improve/micro-optimizations.md) → [macro-design](references/improve/macro-design.md) if the macro signals fire |
| Designing or swapping a component | [carried-assumptions](references/diagnose/carried-assumptions.md) → [macro-design](references/improve/macro-design.md) → [choosing-a-trade-off](references/trade-off/choosing-a-trade-off.md) |
| Out of free wins | [hidden-trade-offs](references/trade-off/hidden-trade-offs.md) → [choosing-a-trade-off](references/trade-off/choosing-a-trade-off.md) |
| Adding threads, workers or locks | [concurrency-and-contention](references/improve/concurrency-and-contention.md) → [choosing-a-trade-off](references/trade-off/choosing-a-trade-off.md) |
| Ready to merge | [honest-measurement](references/prove/honest-measurement.md) → [correctness-of-a-speedup](references/prove/correctness-of-a-speedup.md) → [landing-an-optimization](references/prove/landing-an-optimization.md) |
| New to the skill | [end-to-end-example](references/end-to-end-example.md) |

## Checklist

- [ ] Same work, same conditions; baseline current; question frozen first
- [ ] All six axes reported, relative and absolute
- [ ] Every assumption and limit listed; nothing refused, dropped or truncated past a limit
- [ ] Two sizes or 10×; no worse-than-linear growth; untouched data costs nothing
- [ ] Outputs identical, proven (differential test, fault sweep, strict mode); no guarantee weakened; no test loosened
- [ ] Macro or micro named; Phase 1 or Phase 2 named
- [ ] Any swapped component re-priced: counts × new prices, measured under its real conditions
- [ ] Any trade-off: bottleneck counted, priced per deployment, gated, memory budget table, ratio rule holds, owner approved
