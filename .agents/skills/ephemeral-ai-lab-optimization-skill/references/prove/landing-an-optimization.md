# Landing an optimization

Use this when you hold optimization changes (often an agent's "everything got faster"
bundle) and must turn them into honest, reviewable commits and PRs, or when you review one.

## In short

- **Measure against today's baseline.** A baseline that predates merged speedups credits
  other people's work to yours.
- **One mechanism per commit, each with its own gain.** Measure `base`, `base + c1`,
  `base + c1 + c2`, … in order. Name the counter each commit must move.
- **Drop a commit that shows no gain.** Keep the measurement that dropped it.
- **Nothing rides along.** Settings, protocol changes, cache sizes, moves and loosened tests
  each go in their own commit with their own reason, or not at all.
- **Code credited with a gain must run** on the measured path. Prove it with a counter.
- **Every new resident structure gets a row** in a memory budget table: bound, total across
  instances, and what happens past the bound.
- **Reviewers check receipts; they never resample.** Doubt is settled with a labelled count.

## Shape of an honest optimization PR

The usual start: one large commit, green numbers from one combined binary, a "before"
column from weeks ago. Every number may be real and prove nothing about any one change.

### Measure against a current baseline

- **Signal:** the "before" column names a commit older than the PR's merge base, or no
  commit at all.
- **Do:** rebase onto today's main, then measure main and the candidate in the same
  environment, same fixture, same cache state, one sample each.
- **Why it works:** the gap between an old baseline and main is others' merged work.
- **Don't:** quote "previous" numbers from another machine, harness or week.

### One mechanism per commit, measured in order (ablation)

- **Signal:** a commit message with "and" in it; one benchmark table for many ideas.
- **Do:** split by mechanism. Add instrumentation first as its own zero-behaviour commit;
  it becomes the baseline arm. Each later commit states the counter it must move, from
  what to what, before it is measured. Measure arms cumulatively in commit order.
- **Why it works:** a combined binary hides dead weight, regressions offset by other wins,
  and trade-offs that one mechanism makes and another masks.
- **Costs and limits:** order matters; a mechanism can look useless alone and pay only
  after another lands, or the reverse. Report the order you used.
- **Example:** in a small-file read lane, the first fix alone cut payload batches for
  100k files from 99,973 to 1,000, but over-fetched 39× on a random-read workload (gate:
  2×). The next commit, which grouped siblings per directory with a ramp, brought that to
  1.1×. Measured alone, the first commit would have failed; measured as one bundle, its
  over-fetch would never have been seen ([PR #1043][pr1043]; measured, one sample).

### Drop what shows no gain

- **Do:** a commit whose counter and time do not move is removed from the PR, and the
  removal is recorded with its numbers. Do not keep it "because it is cleaner".
- **Example:** a step that requested file lengths in listing order was measured across the
  whole suite, showed no gain, and was dropped ([PR #1043][pr1043]). A planned SQL rewrite
  was never written: query plans (`EXPLAIN ANALYZE`) showed the slow statements were doing
  real scanning (1.83 ms execution for a 4-pack range query), not running a bad plan
  ([PR #1045][pr1045]).

### Nothing rides along

- **Signal:** a changed constant (cache size, pool size, timeout), a negotiated protocol
  flag, a relaxed assertion, or a file move inside a "perf" commit.
- **Do:** a move or rename is its own commit before the behaviour change. A setting or
  protocol change needs its own ablation and the owner's approval. A test is never
  loosened to admit a speedup; if behaviour truly changed, say so and get it approved.
- **Example:** the bundle below turned on a FUSE option (READDIRPLUS: return file
  attributes with each directory listing) that the documented settings forbade, loosened
  the test that guards the negotiated flags, and updated no docs. The option also sent
  inode number 0 for some entries, which older Go and glibc directory readers skip
  (layerfs-project#291).

### Credit only code that runs

- **Signal:** a gain attributed to a path with no counter showing it executed; an early
  return that is almost always taken before the new code.
- **Do:** add a counter for the new path (batches issued, hits, bytes) and show it moving.
- **Example:** a sibling small-file prefetch already on main was credited with a speedup
  but practically never ran: it was called after the file's own fetch, by which time the
  file was cached and the function returned early. Moving one call before the fetch was
  the real fix (layerfs-project#288).

### Budget every resident structure

- **Do:** before the code, list every new or resized resident structure in a memory budget
  table (template below). State the bound per instance, the total across instances
  (processes, connections, mounts), and what happens past the bound: stream, spill, take
  the old path. Never refuse or fail; that is a cap, not a bound (see
  [hidden-constraints.md](hidden-constraints.md)).
- **Why it works:** a cache that is fine per instance may not be fine × 256 instances.
- **Example:** an overlay page cache (a Workspace's private SQLite file of changes; a
  Workspace is the writable view mounted for one agent call) is 4 MiB per mounted
  Workspace, 1 GiB at the 256-Workspace maximum. The bundle raised it to 32 MiB unmeasured:
  8 GiB at the maximum (arithmetic). The owner kept 4 MiB (layerfs-project#287).

### Docs move with the code

Update design and API docs in the commit whose behaviour they describe.

## What to write down

**Cause sentence** (before changing code):

```text
<phase> of <case> spends <count> <unit> because <mechanism>;
expected <count> from <model>. Evidence: <receipt>, <counter>.
```

**Candidate entry** (one per intended commit, written before any of them):

```text
Candidate:      <one line>
Phase:          <free win | trade-off (which axis is spent)>
Counter:        <which count must drop, from what to what>
Risk:           <what could break>
Proofs to keep: <tests that must still pass>
Owner decision: <none | which setting, contract or resource>
Outcome:        <kept | dropped | proposed>, receipt <where>
```

**Memory budget table** (one row per resident structure the change adds or resizes):

| Structure | Bound per instance | Total across instances | Charged to | Past the bound |
| --- | --- | --- | --- | --- |
| prefetch batch | ≤ 128 files, ≤ 1 MiB | × readers | read cache | next batch, next read |

**Per-commit result line** (one per arm, in order):

```text
<commit> <mechanism>: <counter> <before> -> <after>; <case> <time> -> <time>
  (<cache label>, <n> sample); peak RSS <a> -> <b>; stored bytes <a> -> <b>; keep | drop
```

**Review record** (posted on the PR): reviewed head commit; who reviewed and whether the
context was independent (given only the diff and the policy, not the author's summary);
what was read, including callers; what was checked by reading; findings with severity and
disposition; what was run again and its result; what was not checked. A later push needs
a new record for what changed, and numbers measured on an earlier head say so.

## Worked example: splitting a 33-file bundle

**What arrived.** [PR #1014][pr1014]: one 33-file commit, about ten mechanisms, claiming
every 100k-file case moved from timeout to within budget on SQLite and PostgreSQL. LayerFS
gives every agent call a Workspace over a Store (the one database of committed history).

**What review found** (layerfs-project#287). The PR was closed; its code was
reused commit by commit, credited to its author.

| Finding | Rule it broke |
| --- | --- |
| One combined binary, no ablation | one mechanism per commit, each measured |
| Baseline predated four merged speedups | current baseline |
| Cache shared across paged calls; only later, warm pages gained | no cross-call credit |
| Overlay page cache 4 → 32 MiB, unmeasured | budget every resident structure |
| READDIRPLUS on, flag test loosened, no docs, inode 0 defect | nothing rides along |
| A prefetch on main credited with gains; it almost never ran | credit only code that runs |
| An allowlist change already on main, in a looser form | rebase; keep the narrower version |

**The owner's rulings, as reusable rules:**

- **D1. A cache is not enlarged to buy speed.** Its size is a RAM decision priced per instance
  × instances, not a tuning knob.
- **D2. Memory stays bounded everywhere.** Each new structure has a fixed budget charged to an
  existing allowance; past it, work streams and never fails or grows.
- **D3. A forbidden setting stays forbidden** until its own ablation and the owner say so.
- **D4. Each call fast on its own.** Targets are one cold call. No cache may outlive a call;
  gains from data left by an earlier call are reported, never credited. Reusing a
  connection is allowed, but reports separate connection reuse from cached data.

**How the lanes landed** (one commit per mechanism; counts are exact; times are one sample
per arm, VM page cache dropped, Store files non-resident, host cache not controlled):

- **Per-operation overhead** ([#1042][pr1042]): skip overlay SQL until the first write;
  keep unlink bookkeeping in memory up to 4,096 per Workspace, old path past it; cheaper
  FUSE dispatch. About 312k overlay statements gone from a 100k-file `stat` walk; overlay
  SQL for `git status` 929 → 25 ms; write transactions for deleting 100k files
  200,000 → 100,000.
- **Small-file reads** ([#1043][pr1043], [#1057][pr1057]): make the prefetch run; group
  siblings per directory with a ramp; a probation segment so speculative payloads cannot
  evict tree pages; an inode memo (≤ 4,096 slots, about 0.5 MiB). A cold `cat` of 100k
  files closed at 20.10 s on PostgreSQL and 25.34 s on SQLite, 0.34 s over its 25 s target.
- **PostgreSQL per-call cost** ([#1045][pr1045]): counters first, then no hidden
  reconnects, then pipelined independent reads. 100k-file glob 9.40 → 8.18 s; a Branch
  listing 11.7 → 4.7 statements per page.
- **Quadratic paging** ([#1044][pr1044], [#1046][pr1046]): resume by key instead of
  rescanning. Grep through a 100 MB file in 20 pages: 8.45 → 1.58 s on SQLite; on
  PostgreSQL 5,187 → 1,205 statements, 50 on the first page and 49 on the last.
- **READDIRPLUS** (layerfs-project#291): still open. No adoption without a cold
  ablation that measures the option off first.

That last lane stays gated for a reason. An earlier trial of the option, combined with
directory caching, cut a cold `du -s` by 33% but made a cold `find` 152% slower
(4.6 → 11.7 s). A win on one workload paid for by another is a trade-off, not a free win.

**Counter versus wall.** Skipping overlay SQL removed every overlay statement (about
10,000, 17 ms of SQL time) from a 100k-file `find`, yet the verified-cold run took 14.03 s
against main's 13.75 s: Store reads dominate that case. The counter win is real work
removed; claim time only where time moved.

**Budgets.** Late on, the owner raised budgets to 30 s per case if cost per item stays
flat across 10k, 30k and 100k files (45 s to close two lanes). Worse than linear is a FAIL
inside the budget; old capped rows stay as their own series. Two closing rows grew about
n^1.3 and went to a follow-up issue instead of being waived.

Caveats: the first per-lane tables used a fresh process without verified cold storage.
Verified-cold rechecks of some single mechanisms hit the time cap in both arms, so those
gains stand on counts, not time. Numbers apply to the heads they name.

## Reviewing an optimization

### Read hot paths end to end

Read the changed path and the callers that pay for it, not just the diff:

- **Queries:** statement count per operation, index use, rows and bytes read, anything
  repeated per item or per phase.
- **Workers and connections:** launches, reconnects, work sent per worker, time queued
  or holding locks; does it multiply with files, requests or concurrent instances?
- **Round trips:** per operation, by phase, across every cache and batch threshold.
- **Data structures:** growth with input, worst-case shapes, extra scans, copies
  and allocations, work on untouched data, and every resident structure's bound.

Then scan the added lines for risky patterns: retries or busy handlers, `unsafe`, recursive
deletes, ignored tests, removed assertions, changed fixtures or golden files, renames with
large edits, dependency changes, and changed constants for caches, limits and timeouts.

### Check receipts, do not resample

For each number, check: the binary and source identities of both arms; the declared and
verified cache state; the timer's start and end; speed, peak RSS and stored bytes side by
side; and the arithmetic (ratios, per-item costs, totals across instances).

When a number looks wrong, diagnose it with a labelled count, not a second sample.
**Example:** one environment showed a paged grep over 10k files slowing 3.49 → 10.89 s.
Counts settled it: both arms ran the same 119 statements with equal results, the PR's only
code on that path was telemetry, and that environment's server spent 777–1,283 ms on 444
block reads that took about 27 ms elsewhere ([PR #1045][pr1045]). If a pair is truly
invalid, rerun the complete pair, never only the slower arm.

### Red flags

- "Before" from an older commit, another machine or another harness.
- One table for many mechanisms; no counter per commit.
- A gain that appears only on a second call, a later page or a warm process.
- A row annotated "host throttle" or "load" and then rerun alone.
- Changed cache sizes, flags, timeouts or limits inside a perf commit.
- An assertion widened, a pinned count changed without its measured cause, a test removed.
- A new map, cache or queue with no stated bound, or a bound with no past-the-bound behaviour.
- A budget raised, a workload shrunk or a failing cell dropped after results were seen.

## Checklists

**Author**

- [ ] Rebased on today's main; baseline measured in the same environment
- [ ] Cause sentence and candidate entries written before code
- [ ] Instrumentation commit first; one mechanism per later commit, each with its counter
- [ ] Arms measured in order, one result line each; no-gain commits dropped
- [ ] Nothing rides along; counters show every credited path runs
- [ ] Memory budget table complete; totals across instances stated
- [ ] Speed, peak RSS and storage reported together, cold, one sample, labelled
- [ ] Docs updated in the same commits; fix-ups after measurement say which numbers are stale

**Reviewer**

- [ ] Hot paths and their callers read end to end; risky-line scan done
- [ ] Baseline is current; arms differ only in the change
- [ ] Each commit's counter moved as predicted; dropped commits recorded
- [ ] Cache state declared and verified; no cross-call or warm credit
- [ ] Every resident structure bounded, with past-the-bound behaviour
- [ ] Arithmetic rechecked; doubts settled with counts, not a second sample
- [ ] Review record posted for the current head

## Sources

- Campaign: layerfs-project#287, lanes layerfs-project#288, layerfs-project#289, layerfs-project#290,
  layerfs-project#291, layerfs-project#336
- PRs: [#1014][pr1014] (closed bundle), [#1042][pr1042], [#1043][pr1043],
  [#1044][pr1044], [#1045][pr1045], [#1046][pr1046], [#1057][pr1057]
- LayerFS docs: [optimization handbook][hb] §7, §10, §11; [code review][cr] (performance
  review, review record); [benchmark rules][br] §8, §12
- This skill: [honest-measurement.md](honest-measurement.md), [auditing-a-speedup.md](auditing-a-speedup.md),
  [micro-optimizations.md](../improve/micro-optimizations.md), [macro-design.md](../improve/macro-design.md)

[hb]: https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/general/optimization-handbook.md
[cr]: https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/policy/code-review.md#performance-review
[br]: https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/general/benchmark_rules.md
[pr1014]: https://github.com/Ephemeral-AI-Lab/layerfs/pull/1014
[pr1042]: https://github.com/Ephemeral-AI-Lab/layerfs/pull/1042
[pr1043]: https://github.com/Ephemeral-AI-Lab/layerfs/pull/1043
[pr1044]: https://github.com/Ephemeral-AI-Lab/layerfs/pull/1044
[pr1045]: https://github.com/Ephemeral-AI-Lab/layerfs/pull/1045
[pr1046]: https://github.com/Ephemeral-AI-Lab/layerfs/pull/1046
[pr1057]: https://github.com/Ephemeral-AI-Lab/layerfs/pull/1057
