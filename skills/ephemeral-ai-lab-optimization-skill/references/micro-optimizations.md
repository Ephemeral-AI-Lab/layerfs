# Micro-optimizations: local wins inside the architecture you have

Use this when a call is slow and the fix is local (a loop, cursor, query shape, flag, or batch) rather than a new data model, or when reviewing such a fix.

## 1. The method

1. **Split by phase** and target the dominant phase; rank cases by their gap to a passthrough or native reference arm.
2. **Count amplification arrows** across each boundary (requests/syscall, jobs/request, statements/job, round trips/item, bytes read/byte changed). Missing counts are reported unavailable, never 0.
3. **Write the cause sentence** with numbers before editing code:
   `<phase> of <case> spends <count> <unit> because <mechanism>; expected <count> from <model>. Evidence: <counter>, <run>.`
4. **Name every growing dimension** (population `N`, ops `M`, returned keys `K`, bytes `B`, history `H`, depth `D`, concurrency `W`) with worst-case, amortized, and cumulative cost (`O(N)` per call × `N` calls = `O(N²)`; bounding one batch does not bound total work).
5. **Double one dimension above every cache and threshold** (`1×, 2×, 4×`, plus flat/nested and adversarial shapes: huge dir, deep tree, fragmented file, many small commits). Read growth from counts (`≈ 1` constant, `≈ 2` linear, `> 2` `n log n`, `≈ 4` quadratic → reject). Also verify irrelevant dimensions stay flat and cycle 10 costs what cycle 2 did ([diagnose.md](diagnose.md)).
6. **List candidates, then land one mechanism per commit.** Record mechanism, expected counter drop, risk, and proofs before coding. Recount, re-prove, and drop any commit with no gain (even if "cleaner").
7. **Pin the shape** with a two-size count test asserting bounded work, not wall time.

**Default priority order (let counts decide):** fewer round trips/sequential waits → fewer kernel requests → less queueing → fewer copies → lower fixed per-call cost.

## 2. Free (Phase 1) vs never free (Phase 2 / constraint)

A fix is **free (Phase 1)** only if wall time, peak and retained RAM, stored and written bytes, cache size, CPU time, and thread count all stay flat or improve.

**Never free** (treat as Phase 2 trade-off or owner-decided constraint):
- Any new or larger in-memory cache, buffer, batch, or memo.
- More threads, workers, receive loops, or background depth.
- Extra stored data (hints, indexes, denormalized columns).
- Any format, protocol, kernel-flag, or public-contract change.
- Any weaker guarantee (durability, coherence, identity, permissions, failure reporting).
- Any total cap that refuses work (a bound with an exact fallback is not a cap, but it still spends the RAM under the bound → Phase 2).

## 3. Recurring micro shapes

| Shape | Phase / cost | Signal | Fix & caveat | LayerFS evidence |
| --- | --- | --- | --- | --- |
| **Offset paging → keyset resume** | Phase 1 | Numeric cursor (`offset`, `skip`) or loop skipping until `found >= pos`; late pages slow | Return last key (or integrity-checked blob offset) and seek (`O(P·N) → O(N)`). Blob offsets need snapshot+filter proof | 100k glob: 52.1 → 8.7 ms/page (`#1003`); 100 MB grep (20 pages): 8.45 → 1.58 s (`#1044`); 100k dir last page: 542 → 35 ms (`#1046`) |
| **Pairwise checks → multi-source walk** | Phase 1 | Nested `for a { for b { contains(a,b) } }` doing I/O | One walk from all sources marking reachability (`O(k²) → O(k)`) | Merge-base 8/16/32: 333/1,165/4,365 → 123/235/459 SQL (`#1018`, pinned linear) |
| **Per-item awaits → per-level bounded windows** | Phase 1 (bound bytes!) | `await` or point read inside item loop; trips grow with items at fixed depth; phases reread same pages | Collect known IDs, fetch one tree level per byte-bounded window, pass pages forward. Unbounded batches leak retained driver RAM | 10k-file Commit: 26,740 → 203 PG trips; `npm install`: 5,309 → 270 (`#810`, `#816`); split to ≤ 256 KiB fixed ~15 MiB retained buffer (`#822`) |
| **Independent statements → pipelined flight** | Phase 2 (small RAM) | Independent remote queries sent sequentially | Send in one byte-bounded flight, keeping fencing/one-attempt failure rules; replies live in RAM together | `branch.list` (+10 ms): 18 → 11 PG calls, 333 → 301 ms cold; client RSS +236 KiB (`#1045`, labelled trade-off) |
| **Re-descent per window → resumable cursor** | Phase 1 | Windowed helper descends from root every call | Keep one depth-bounded cursor stack between windows; lazy look-ahead | Fragmented 64 MiB read: 805 → 69 Store demands; 10.37 → 1.23 s at +10 ms (`layerfs-project#272`) |
| **Recompute → memo by immutable key** | Phase 2 (RAM) | Pure decode/check recomputed per request | Memoize only by immutable identity (content hash or immutable root+serial), never by path; fixed slot/byte bound | Inode memo (≤ 4,096 slots, ~0.5 MiB): profile walk 1.86 → 0.107 s; 100k wall 22.69 → 21.76 s (noise), RSS +484 KiB (`#1057`, owner-accepted trade-off) |
| **Work on untouched data → exact flag / prune early** | Phase 1 | Queries on provably empty layer; post-walk filters; rescanning unchanged hashes | Prove emptiness via one flag set in the single write hook (restored on rollback); push exclusions below the walk | Empty-overlay flag cut 312k SQL from 100k `stat`, 10k from `find`, `git status` overlay SQL 929 → 25 ms (`#1042`). (Deferred unlink map ≤ 4,096/Workspace = Phase 2, ~360 KiB) |
| **Rebuild on insert → index / ordered set** | Phase 1 | Re-encoding, re-sorting, or scanning whole table on each insert/lookup | Ordered set or map with compact single-item form | 4,096 alias edits rewrote ~152 MiB for 76 KiB table → `O(log N)` set (`#973`; timing `NOT_RUN`, source-verified) |
| **Restart per start pos → one-pass NFA** | Phase 1 | Matcher/parser allocates per rule or restarts from each position (`O(depth²)`) | Seed all starts in one pass reusing two state rows; stop on empty state | Deep glob: 46.4 → 6.7 ms (`#1053`); 122k merge rules: 1,813 → 130 ms, RSS 22 → 8 MiB, diff-tested on 1,500×90 cases (`#1030`) |
| **Per-page `O(items)` aggregate → derive from index** | Phase 1 | Summary/count beside each page scans all members | Derive from index or page metadata | Hidden-entry count: 1,574 → 455 page loads, 113 → 26 SQL (`#1046`; rest needs format change) |
| **Locate + read → join only if a wait vanishes** | Usually no gain | Two statements that look mergeable | Count sequential waits first; drop if waits do not fall | Joining locate+read moved 568 → 569 trips (`#815`, dropped) |
| **Speculative prefetch → ramped & isolated** | Phase 2 (cache + BW) | Many sequential small-file misses | Trigger only after sequential misses, ramp (8 → 32 → 128), reset on random access, isolate in probation segment, gate on over-fetch | 100k small files: 99,973 → 1,003 batches, 23.71 → 17.93 s; over-fetch 1.11× under ≤ 2× gate (earlier variant failed at 39×, `#1043`) |

## 4. Counter wins vs wall time

A dropped count is real work removed: keep it if every other axis is flat, **but claim time only where time moved.**
- The empty-overlay flag removed 10,022 statements from cold 100k `find .`, yet wall time was 13.75 s → 14.03 s because Store reads dominated (`#1042`).
- Cutting depth comparisons from cubic to linear moved deep history lookup 690 → 694 ms (`#1053`): dominant cost lived elsewhere.
- **Check latency before discarding a trip cut:** 729 vs 270 trips read 1,731 vs 1,725 ms on loopback, but 8,426 vs 3,924 ms at +10.6 ms (`time(+d) - time(0) ≈ trips × d`).

## 5. Stopping Phase 1 and escalating to macro

Stop Phase 1 when remaining cost is a structural floor (depth, required bytes) or every next idea worsens another axis; report removed counts and all six axes before proposing Phase 2 to the owner.

**Stop patching locally and read [macro-design.md](macro-design.md) when:** the same fix repeats across many call sites; cost stays tied to tree/file/history size; speed needs a cap or special case; correctness fights speed; or counter wins never move wall time.
