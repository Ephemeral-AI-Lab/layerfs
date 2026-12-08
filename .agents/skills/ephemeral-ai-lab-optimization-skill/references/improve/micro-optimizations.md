# Micro-optimizations: find and prove local wins inside the architecture you have

Use this when a call is slow and the fix should be local (a loop, a cursor, a query
shape, a check) rather than a new architecture, or when you review such a fix.

**In short**

- Slowness is an amplification: one unit of work above becomes many below. Find the layer
  that multiplies, count it, and remove the multiplication. Do not tune speed directly.
- Write the cause sentence, with numbers, before you change any code.
- Double one dimension above every cache and threshold; reject ≈ 4× growth per doubling.
- A win is free only if speed, RAM, disk, cache, CPU and thread count all stay flat or get
  better. A cache, memo, thread, cap or format change is a trade-off, so report it as one.
- Make one change per commit, each with its counter. Keep it only if the count drops, the
  proofs pass, and speed, RSS and storage are reported together.
- A removed count is real work removed. Claim time only where time moved.

LayerFS terms used below: a **Workspace** is a mounted writable view for one agent call;
its **overlay** is that Workspace's private SQLite file of changes; the **Store** is the one
database holding committed history (SQLite or PostgreSQL); a **Commit** publishes a
Workspace's changes to the Store. A **round trip** is one request that waits for a reply.

## The method

**1. Split by phase.** Time each phase of the call separately (in LayerFS: mount,
command, Commit, unmount, cleanup) and work on the one that dominates. Rank cases by their
gap to a passthrough or native arm.

**2. Count the arrows.** Each layer boundary is a place where one unit can become many.
Form the ratios: requests per syscall, jobs per request, statements per job, round trips
per item, bytes read per byte changed. A ratio far above a passthrough's points at the
layer. Use existing counters; report a missing count as unavailable, never as 0.

**3. Write the cause sentence.** If you cannot fill it in with numbers, keep counting.

```text
<phase> of <case> spends <count> <unit> because <mechanism>;
expected <count> from <model>. Evidence: <counter>, <run>.
```

**4. Name every growing dimension** (stored population N, operations M, returned keys K,
bytes B, history H, depth D, concurrent users W, ...). State worst-case, amortized and
cumulative cost: O(N) per call invoked N times is O(N²). A bounded batch bounds one batch,
not the total work.

**5. Double one dimension and hold the rest.** Run 1×, 2×, 4× and read each counter's
growth factor. Use counts: time on a shared machine is too noisy to show an exponent.

| Growth per doubling | Shape | Verdict |
| --- | --- | --- |
| ≈ 1 | constant | good |
| ≈ 2 | linear | good if the dimension is the output |
| slightly above 2 | n log n | fine for indexed work |
| ≈ 4 | quadratic | reject |

Pick sizes above every cache and size threshold on the path, flat and nested, since a
per-item loop can hide below one. *Example:* LayerFS project initialization took 286 round
trips for 1k files in 10 directories, 10,953 for 10k files in 100 directories and 31,041
for 10k files in one directory: 10× the files, 38× the trips. Two per-file loops had hidden
below a 4,096-entry cache and a 512-child threshold (measured, one sample).

For realistic ladders (1k, 10k, 100k), exponents and which dimensions to vary, see
[detecting-slowness.md](../diagnose/detecting-slowness.md).

Also check **dimensions that should not matter** (a fixed change costs the same on a
bigger base) and **cost across time** (cycle 10 costs what cycle 2 did; growth with past
operations is quadratic in total). Use adversarial shapes: one huge directory, a deep
tree, a fragmented file, many small commits.

**6. List candidates, then change one mechanism per commit.** First write each
candidate's mechanism, the counter it must move (from what to what), the risk and the
proofs to keep. Then recount, rerun the proofs, keep or revert. A commit that shows no
gain is dropped, even if it "should" help.

**7. Pin the shape** with a test that asserts bounded counts at two sizes, not time.

Direction order when several apply: fewer round trips and sequential waits, fewer kernel
requests, less queueing, fewer copies, lower fixed cost per call. Let the counts decide.

## What counts as free, and what never does

A micro-optimization is **free** (Phase 1) only if wall time, peak and retained RAM, stored
and written bytes, cache size, CPU time and thread count all stay flat or better.

These are **never free**. Each is a trade-off (Phase 2) or a constraint the owner decides:

- a new or larger cache, buffer, batch or memo held in memory;
- more threads, workers, receive loops or background depth;
- extra stored data (hints, indexes, denormalized columns);
- a change to a format, protocol, negotiated kernel setting or public contract;
- a weaker guarantee (durability, coherence, identity, permissions, failure reporting);
- a size or count cap that refuses work past some total.

A bound with an exact fallback is not a cap: past it the code does the old work and refuses
nothing, but it still spends the memory under the bound. Never a fix at all: a longer
timeout, a retry, a path that recognizes the benchmark, or rerunning until it passes.

## Shapes (each tagged Phase 1, free, or Phase 2, a small trade-off on the named axis)

### Offset paging → keyset resume (Phase 1)

- **Signal:** a numeric cursor (`offset`, `skip`, `pagePos`) over a sorted walk or a file,
  or a loop that runs `continue` until `found >= pos`. Per-page time grows with position.
- **Do:** return the last key (or a byte offset inside a blob) and seek to it.
- **Why it works:** page k used to re-walk k × page items, so a full listing cost O(P·N).
  A seek costs O(depth + page) per page and O(N) for the whole listing.
- **Costs and limits:** an offset inside a blob needs an integrity proof tying it to the
  snapshot and filters. Without one, a forged offset reads the wrong data.
- **Example:** glob paging at 100k files cost 52.1 ms per page before and 8.7 ms after; main
  did not finish the listing in 60 s, the fix took 8.0–8.6 s, and peak RSS fell (#1003,
  measured). Grep over 100 MB in 20 pages went 8.45 → 1.58 s on SQLite (#1044). The last
  page of a 100k-entry directory went 542 → 35 ms (#1046, measured, one cold sample).

### Pairwise checks → one multi-source walk (Phase 1)

- **Signal:** `for a in candidates { for b in candidates { contains(a, b) } }`, especially
  when each check does I/O.
- **Do:** run one walk from all sources at once, and mark which source reaches what.
  **Why it works:** k² checks, each re-exploring shared history, become one visit per
  segment: O(k²) → O(k).
- **Example:** merge-base selection over 8/16/32 candidates went from 333/1,165/4,365 SQL
  statements to 123/235/459 (#1018, measured counts). A test now requires linear growth.

### Per-item awaits → per-level bounded windows (Phase 1, bounds matter)

- **Signal:** an `await` or point read inside a loop over changed items. Round trips grow
  with item count at a fixed tree depth. Several phases read the same pages again.
- **Do:** collect the IDs the operation already knows. Ask for them one tree level at a
  time in windows bounded by bytes. Read each page once, and hand it to later phases.
- **Why it works:** trips go from (dirs + files) × reads per item × phases to
  levels × windows. They then follow depth, not change size.
- **Costs and limits:** bound windows by bytes, not by the whole operation. In LayerFS,
  batch-sized buffers stayed on each connection (about 15 MiB retained, measured): a
  hidden RAM trade-off, removed by splitting large statements (#822). One step changed stored
  bytes slightly and was reported as a small trade-off.
- **Example:** a Commit adding 10k files in 3,942 directories went from 26,740 PostgreSQL
  round trips to 203; an `npm install` Commit went 5,309 → 270 (#810, #816, measured, cold).

### Independent statements → one pipelined flight (Phase 2, small RAM)

- **Signal:** statements whose inputs do not depend on each other's replies, sent one after
  another to a remote database.
- **Do:** send them together in one flight, with the same fencing and failure rules. A lost
  reply is reported, not resent.
- **Why it works:** k sequential waits become one wait. Server work is unchanged.
- **Costs and limits:** the flight's replies sit in memory together, so bound the flight by
  bytes. It does nothing for statements that depend on each other.
- **Example:** listing branches over a 10 ms link went from 18 to 11 PostgreSQL calls and
  333 → 301 ms cold (#1045, measured). Peak client RSS rose 9,556 → 9,792 KiB, missing the
  no-increase rule, so it is labelled a trade-off. A planned query rewrite was dropped: the
  query plans showed nothing to fix.

### Re-descent per window → resumable cursor (Phase 1)

- **Signal:** a windowed helper that takes "start after X" and descends from the root on
  every call. Or a prefetch that records where it meant to stop, not where it did.
- **Do:** keep one cursor or stack (bounded by depth × fanout) between windows. Look ahead
  lazily, only when someone needs the next batch.
- **Example:** a fragmented 64 MiB file read went from 805 to 69 Store demands, and from
  10,371 to 1,228 ms at +10 ms latency (layerfs-project#272, measured, one cold sample).

### Recompute → remember by immutable key (Phase 2, small RAM)

- **Signal:** the same value (a decoded row, a check result) is recomputed per request,
  and it depends only on content that never changes under its key.
- **Do:** memoize by immutable identity (a content hash, or an immutable table root plus a
  serial), so it never goes stale. Bound it, and count it outside existing budgets.
- **Costs and limits:** RAM spent for speed: a small Phase 2 trade-off, never free. Report
  slots, bytes and peak RSS. Never key it by path or anything that can change meaning.
- **Example:** an inode memo (#1057, at most 4,096 slots, about 0.5 MiB) cut inode-table
  walk time from 1.86 to 0.107 s in a profile. But the 100k-file run went only 22.69 →
  21.76 s, within one-sample noise, and peak RSS rose 484 KiB. Merge-conflict marker
  verdicts keyed by content root let a retried Commit skip untouched files
  (layerfs-project#272). The owner accepted it as a trade-off.

### Work on untouched data → exact flag or prune before descent (Phase 1)

- **Signal:** queries run against a layer that is provably empty. A filter is applied after
  a walk. A check rescans content whose hash has not changed.
- **Do:** prove emptiness with one exact flag, set at the single write hook and restored on
  rollback. Push exclusions below the walk.
- **Why it works:** cost follows the size of the change, not the size of the tree.
- **Example:** every overlay starts as an empty copy, so a read-only Workspace never needs
  overlay SQL. One flag removed 312,022 statements from `stat` of 100k files and 10,022
  from `find .`. Overlay SQL time for `git status` on 100k files fell 929 → 25 ms (#1042,
  measured counters). In the same PR, deferring orphan bookkeeping in memory up to 4,096
  entries, with the exact old SQL path past that, was **Phase 2**: about 360 KiB per
  Workspace at the bound.

### Rebuild on insert → index or ordered set (Phase 1)

- **Signal:** code that re-encodes, re-sorts or rescans a whole collection to append to it
  or look up by key.
- **Do:** keep an ordered set or a map by key, with a compact form for the single-item case.
- **Example:** recording 4,096 file-name aliases rewrote about 152 MiB for a final table of
  about 76 KiB (audit). An ordered set made each edit O(log N) (#973). Caveat: before/after
  timing and RSS were NOT_RUN. The bound is proven by source review only.

### Restart per start position → one-pass state machine (Phase 1)

- **Signal:** a matcher or parser that allocates per rule, or reruns from each start
  position: O(depth²) per path.
- **Do:** seed all starts in one pass, NFA-style. Reuse two state rows, and stop at the
  first token that reaches nothing.
- **Example:** a deep glob went 46.41 → 6.66 ms on SQLite. A merge rule check of 20 paths
  against 122,880 rules went 1,813 → 130 ms, and a large-include case dropped peak RSS from
  about 22 to 8 MiB (measured; the glob in #1053, the merge rules in
  [PR #1030](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1030), layerfs-project#273).
  The new matcher was checked against an independent one on 1,500 generated patterns ×
  90 paths (PR #1030).

### Per-page aggregate costing O(items) → derive it from an index (Phase 1)

- **Signal:** a count or total shown beside each page is recomputed from every member.
- **Do:** derive it from an index or a structure the page already holds.
- **Example:** a directory listing's hidden-entry count read every hidden child's inode.
  Looking up names in windows of 64 cut it from 1,574 to 455 page loads and from 113 to 26
  statements (#1046, measured). The rest needs a format change: not a micro fix.

### Locate then read → join them only if a wait disappears (usually no gain)

- **Signal:** two statements per item that look like one. **Do:** join them only if the
  join removes a sequential wait. Count waits, not statements.
- **Example:** joining locate and read in the Commit path went 568 → 569 round trips: no
  gain, so it was dropped (#815). Wall time follows the chain of waits.

### Speculative prefetch → only after an observed pattern, ramped and isolated (Phase 2)

- **Signal:** many small sequential sibling reads, each paying its own demand.
- **Do:** speculate only after sequential misses, and ramp up (8 → 32 → 128). Reset on
  random access. Keep guesses in a probation segment so they cannot evict demanded
  metadata. Gate on over-fetch.
- **Costs and limits:** it spends cache and bandwidth on guesses: Phase 2, never free.
- **Example:** 100k small files went from 99,973 payload batches to 1,003, and from 23.71 to
  17.93 s (#1043, measured). Over-fetch was 1.110× under a ≤ 2.0× gate; an earlier variant
  failed it at 38.987×. 16-Workspace peak RSS stayed flat (501.5 → 507.2 MiB).

## Counter wins versus wall time

A removed count is real work removed: keep the change if every other axis is flat. But
claim time only where time moved, because the dominant cost may sit elsewhere.

- The overlay flag above removed 10,022 statements from a cold `find .` of 100k files.
  That run took 13.751 s on main and 14.034 s with the flag, because Store reads dominated
  it (#1042, measured, one sample each).
- Cutting a history lookup's name comparisons from cubic to linear in depth moved the deep
  case 690 → 694 ms (#1053 / layerfs-project#247, measured). The real cost was elsewhere.
- Latency changes what time shows. An `npm install` Commit took 1,731 ms at 729 trips and
  1,725 ms at 270 on local loopback, but 8,426 and 3,924 ms with 10.6 ms added. Run a
  latency arm before calling a trip cut useless; added time should be ≈ trips × delay.

## When Phase 1 is done

Stop when the remaining cost is a floor (tree depth, bytes that must move, work the answer
needs), or when every remaining candidate makes another axis worse. Report what was
removed, the counters before and after, and all six axes. Then trade-offs, with the owner.

## When micro is not enough

Stop patching locally and read [macro-design.md](macro-design.md) when you see:

- **the same fix needed at many call sites**: one forgotten site brings the cost back;
- **cost tied to tree, file or history size**, which a different structure could make
  constant or depth-bound;
- **a cap or special case needed to keep it fast**: fast only below a size or for one shape;
- **correctness fighting speed**: the fix needs a weaker guarantee, a retry or a recheck;
- **counter wins that never move the wall**: the dominant cost belongs to another design.

## Checklist

- [ ] Dominant phase named; ratios formed; the multiplying layer named.
- [ ] Cause sentence written with numbers before any code change.
- [ ] Growing dimensions named, with worst-case, amortized and cumulative cost.
- [ ] Doubling run above every cache and threshold; irrelevant dimensions and time checked.
- [ ] Candidate list written; one mechanism per commit, each with its counter.
- [ ] Each change tagged Phase 1, or Phase 2 with the axis it spends.
- [ ] All six axes reported; time claimed only where it moved; no-gain commits dropped.
- [ ] A count test pins the shape at two sizes; macro signals checked.

## Sources

- Rules: [optimization handbook](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/general/optimization-handbook.md) §1, §4, §6–§11;
  [optimization guide](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/general/optimization-guide.md) §2–§3.
- Lessons: [costly patterns](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/store-access/costly-patterns.md),
  [round trips follow depth](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/store-access/round-trips-follow-depth.md),
  [count above every threshold](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/measurement/count-round-trips-above-every-threshold.md).
- 100k-file campaign:
  layerfs-project#287,
  [#1042](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1042),
  [#1043](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1043),
  [#1044](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1044),
  [#1045](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1045),
  [#1046](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1046),
  [#1057](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1057).
- Commit round trips: [#810](https://github.com/Ephemeral-AI-Lab/layerfs/issues/810),
  [#815](https://github.com/Ephemeral-AI-Lab/layerfs/issues/815),
  [#816](https://github.com/Ephemeral-AI-Lab/layerfs/issues/816),
  [#822](https://github.com/Ephemeral-AI-Lab/layerfs/pull/822).
- Other cuts: [#1003](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1003),
  [#1018](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1018),
  [#1053](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1053),
  [#1030](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1030),
  [#973](https://github.com/Ephemeral-AI-Lab/layerfs/pull/973),
  layerfs-project#247,
  layerfs-project#272,
  layerfs-project#273.
