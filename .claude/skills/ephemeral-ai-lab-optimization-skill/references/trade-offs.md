# Trade-offs (Phase 2): spotting, pricing, and proposing exchanges

Use this when a speedup may have been bought with unreported RAM, disk, cache, CPU, or cores — or once Phase 1 free wins are exhausted and every remaining idea improves one axis by worsening another. **Never start Phase 2 while Phase 1 has work left; the owner decides every trade-off.**

## 1. Spot a hidden trade-off

| Signal in report or diff | What it hides | Ask for |
| --- | --- | --- |
| Wall time without RSS, disk, or CPU | Cost shifted to unreported axis | All 6 axes, both arms, raw + relative (missing = unknown, not 0) |
| New/larger cache, memo, index, derived column, buffer, or thread pool | Phase 2 trade-off labelled Phase 1 | Fixed bound, lifetime, cold result |
| Cache sized by input or outliving one call | `O(N)` RAM or warm-cache credit | First call on fresh process, measured alone |
| Gain appears only on call 2 or later page | Prior call warmed state | Call 1 and call 2 apart; credit call 1 only |
| Memory quoted for 1 instance | Real cost = `× processes × Workspaces × connections` | Per-instance AND total at max supported instances |
| Counter drops far more than wall time (or vice versa) | Bottleneck is elsewhere (Amdahl) or cache hid work | Where remaining time goes |
| Worker count, buffer size, or cache policy changed with the result | Gate bought by spending, not removing work | Same change without the spend |
| Larger statements, batches, or protocol windows | Driver or peer/kernel buffers retained at peak size | Retained RSS after call + peer/kernel buffer cost |

*Example (`PR #1007`):* Warm-worker `commit.get` dropped 58.0 → 6.7 ms with only +1.6 MiB peak RSS in the test, but raised per-session cache 64 KiB → 16 MiB (worst case 128 MiB/worker across held sessions). The 128 MiB worst case went to the owner.

## 2. The six axes (+ external costs)

| Axis | Spent as | Hidden cost | Measure |
| --- | --- | --- | --- |
| **Speed** | Goal | Off-bottleneck gain; deltas < 5 ms/call | Wall time per phase, p50 & p95, cold |
| **RAM** | Buffers, batches, memos, indexes | Multiplies × instances/threads; retained after call | Peak + retained RSS per process; growth with input; 1 & N instances |
| **Disk** | Hints, indexes, wider rows, derived data | Paid forever × copies/backups; write amp; format upgrade | Stored bytes (raw + %, allocated blocks) + bytes written/op |
| **Cache** | RAM/disk kept for reuse | Hides cold cost; invalidation; overflow; lifetime | Cold & warm apart (judged cold); tested above capacity |
| **CPU** | Compression, encoding, precomputation | Shared across host | CPU time beside wall time |
| **Threads** | Cores + per-thread RAM for wall time | No less work; contention; ordering; × concurrent requests | Wall + total CPU + peak RSS vs 1 worker |

Also price **network egress/over-fetch** (LayerFS gates sibling prefetch at ≤ 2× over-fetch on random reads; a 39× variant was reworked to 1.1×, `PR #1043`), **peer/kernel memory** (a larger protocol window allocates buffers on the client kernel outside your RSS, `PR #606`), and **cloud/invoice dollars** where the deployment bills per byte/request.

## 3. Measure the exchange rate & place it in a zone

Measure both axes **cold, same conditions, two sizes**, raw AND relative, naming the **denominator** users actually pay for (end-to-end call time, whole-process RSS at max instances, whole Store size — e.g., "+20% locator catalog" ≠ "+20% Store"). Write speed as time saved and factor (`−52% time (2.1×)`). Apply the `~5 ms/call` floor to time only (counters, storage, correctness have no floor).

Compute **gain : cost** (both in % of their user-facing totals):

| Zone | Rate (`gain : cost`) | Examples | Default |
| --- | --- | --- | --- |
| **Free** | Nothing worse | Fewer round trips, same bytes & RAM | Phase 1: take it |
| **Favourable** | `≥ ~2:1` | 5% RAM for 50% less time; 5% slower for 50% less disk | Candidate if all 8 conditions hold; recommend, owner approves |
| **Close** | `~1:2` to `~2:1` | 5% RAM for 5% speed | Owner's call; default **no** unless saved axis is the binding limit |
| **Unfavourable** | `≤ ~1:2` | 20% more disk for 5% speed | Refuse unless owner names saved axis a hard limit |
| **Lopsided** | `~1:10` | 50% more RAM/disk for 5% speed, or 50% slower for 5% less RAM/disk | **Never.** Made to hit a target = reward hacking |

*Policy note:* LayerFS policy anchors both extremes (refuse ~50% speed loss for ~5% storage; 5% for 5% owner's call under comparable measurement; RAM bounded and justified for multi-Workspace concurrency). The `2:1`/`1:2` edges are guidance for where burden of proof shifts. Always report exact misses (e.g., `+10.36%` against a `+10%` cap, never "about 10%", `#816`; +0.09 MiB over a +0.9 MiB bound went to the owner, `PR #995`).

## 4. The eight mandatory conditions (a good rate is not enough)

Every candidate trade-off must pass all eight; write the verdict for each:

| # | Condition | Fails when | LayerFS case |
| --- | --- | --- | --- |
| 1 | **Gain is felt** | Shows only in counters, only warm/after prior call, or < 5 ms/call | Removing 10k overlay SQL left cold 100k `find` at 13.75 → 14.03 s: no speed to trade for |
| 2 | **Cost is bounded** | Grows with input/history/time; "5%" was 1 size of `O(N)` | Deferred unlinks: ≤ 4,096/Workspace (~360 KiB est.), exact SQL past bound → accepted |
| 3 | **Multiplied out** | Quoted per instance instead of `× instances × lifetime` or `× copies` | Overlay cache 4 → 32 MiB = 1 → 8 GiB at 256 Workspaces, unmeasured → refused |
| 4 | **Right party pays** | Cost lands where dear (user laptop disk) or where gain doesn't exist | Ancestor lists gated to PostgreSQL server; SQLite unchanged (local disk, 0 waits) |
| 5 | **Frequency weighed** | Hot per-call path slowed for rare path, or rare path holds permanent RAM | GC mark RAM 1.73 GB → 187 MB for slower rare rebuild → accepted |
| 6 | **Reversible enough** | Permanent format/hash change bought for a runtime-sized margin | Pack format change (`#209`) cut commit time 52.8% but broke format/hash compat → reverted |
| 7 | **Holds under concurrency** | Validated serially; collapses under concurrent load | `arena_max=2` cut RSS serially, doubled Commit time at 8 Workspaces → refused |
| 8 | **No guarantee lost** | "Trade-off" is actually a cap, weaker durability/coherence, retry, or wrong fallback | Caps are smaller problems, not trade-offs ([hidden-constraints.md](hidden-constraints.md)) |

## 5. Choose by situation

| Situation | Usually fine to spend | Protect | LayerFS precedent |
| --- | --- | --- | --- |
| Hot per-call, many concurrent instances | Small fixed bytes/instance; server disk | Per-instance RAM (multiplies), wall time, threads | 4 MiB overlay cache; bounded deferred unlinks |
| Latency-bound remote DB | Server disk/catalog bytes; bounded batch RAM | Sequential round trips | PG ancestor lists: +20% locator bytes (192→231 MB) for 1,247→257 trips, 661→317 ms (`PR #774`, gated) |
| In-process DB / local files | Almost nothing (lookup = fn call) | User's local disk; statement counts | No ancestor lists on SQLite; counts pinned |
| Rare, offline, or bulk work (GC, Init) | Wall time, temp disk, cores | Peak RAM | GC mark 1.73 GB → 187 MB via temp sort files; parallel Init |
| Many concurrent writers | Single-op wall time | Cores, RAM, contention, ordering simplicity | 1 producer/Commit (1.50–1.65× slower construction accepted) |
| History kept forever | Bounded extra read work | Stored bytes (`× copies × backups`) | Chain restart: −53.5% pack bytes for +22.5% rebuilt bytes/read |

- **RAM/disk for speed (e.g., 5% for 50%):** Usually yes if felt cold (> 5 ms), fixed bound fits at max instances, gated where it pays, and format/upgrade costs counted. Refuse if `O(N)`, cross-call warm-only, or unmeasured.
- **Speed for RAM/disk (e.g., 5% for 50%):** Usually yes off hot path or when < 5 ms or removing `O(N)` RAM risk — **only if timed under real concurrency.**

## 6. Axis-by-axis quick rules & hidden costs

- **Caches:** fixed byte/entry bound (never sized by input); judged cold; cross-call lifetime requires owner approval; isolate speculative prefetch in a probation segment so it cannot evict real reads; separate connection reuse from cached data.
- **RAM:** report peak **and** retained RSS (driver buffers like `tokio-postgres` stay at peak: splitting inserts to ≤ 256 KiB in the same flight cut retained RSS 73.0 → 57.6 MiB, `PR #822`). Treat estimated bounds as promises to measure.
- **Disk:** report raw + relative stored bytes, allocated blocks, written bytes/op, and tiny-input overhead; verify derived disk data on use.
- **CPU:** place compression/encoding where it runs once; skip where it cannot pay (e.g., files < 128 KiB kept whole; keep delta only if strictly smaller); report CPU beside wall time.
- **Threads:** never add workers to pass a gate; judge under concurrency ([concurrency.md](concurrency.md)).

**Hidden costs to count before proposing:** write-path upkeep (possibly inside a serial section); enforcing flags/hooks in one single write hook (not 11 call sites); storage format/schema upgrade rules for old data; verification in compaction, diagnostics, and strict tests; retained connection buffers; contention under concurrent load; peer/kernel memory.

## 7. Procedure, memory budget table, and proposal template

1. Confirm Phase 1 is exhausted; count the bottleneck with a cause sentence.
2. Name spent and saved axes; price where they live; gate behind a capability flag (pin other paths unchanged).
3. Write the **memory budget table** (no `O(N)` row; no refusal past bound):

| Resident structure | Bound per instance | Total at max instances | Past the bound |
| --- | --- | --- | --- |
| Deferred unlink orphans | 4,096 (~360 KiB est.) | ~5.6 MiB at 16 | Exact SQL row write; nothing fails |
| Speculative cache share | ≤ ¼ of shared cache | Fixed | Speculation evicts only speculation |

4. Measure all 6 axes cold, 2 sizes, 1 and N instances; count hidden costs.
5. Submit the proposal to the owner and record the decision (keep refused trade-offs recorded too):

```text
Trade-off:   spend <axis> <before> -> <after> (<+x%> of <denominator>)
             to save <axis> <before> -> <after> (<-y%> of <denominator>)
Rate/zone:   <y>:<x> -> <favourable | close | unfavourable | lopsided>
Measured:    cold, both arms, <n> sample, sizes <a> and <b>; 1 and <max> instances
Conditions:  felt / bounded (<bound>; past it: <behaviour>) / multiplied (<total>) /
             payer (<where>) / frequency (<hot|rare>) / reversibility (<runtime|format>) /
             concurrency (<load>) / guarantees unchanged
Gate:        <flag/deployment>; other paths pinned unchanged by <test>
Recommend:   <accept | refuse | owner's call>, because <one sentence>
```
