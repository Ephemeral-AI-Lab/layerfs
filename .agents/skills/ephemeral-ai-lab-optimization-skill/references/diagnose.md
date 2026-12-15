# Diagnose: finding slowness, scaling ladders, and carried assumptions

Use this before changing any code when a path is slow, when you need to prove how cost grows at unseen sizes, or when you replace or add a component behind an existing interface (database, storage tier, transport, runtime, machine type).

## 1. Locate where time goes before scaling

1. **Split by phase.** Time each phase separately (e.g., mount, command, Commit, unmount) and attack the dominant one.
2. **Compare with a reference arm** doing the same work without your layer (raw filesystem, passthrough, plain SQL). In LayerFS, the gap to FUSE passthrough is LayerFS's own cost; passthrough-to-native is the kernel crossing floor.
3. **Form amplification ratios** at every boundary: requests/syscall, jobs/request, statements/job, round trips/item, bytes read/byte changed. Ratios far above the reference pinpoint the guilty layer.
4. **Ladder the suspect** to measure growth order.

## 2. Instrument first

You cannot ladder what you cannot count. Land any missing counters as a zero-behaviour-change commit first — it becomes the baseline arm.

| Boundary | Count | Common instruments |
| --- | --- | --- |
| Caller → code | Calls, wall time per phase | Phase spans (never sum nested inclusive spans) |
| Code → kernel | Syscalls, kernel requests by type | `strace -c`, filesystem request counters |
| Code → database | Statements, rows visited, VM steps, round trips, connects | SQLite `sqlite3_trace_v2` / `sqlite3_stmt_status`; PostgreSQL `pg_stat_statements` + client round-trip counter |
| Queues & locks | Wait time vs service time, peak queued | Per-class `queue_wait` and `service` counters |
| Storage | Bytes read/written, objects fetched | `/proc/<pid>/io`, storage counters |
| CPU | Where cycles go | Sampling profiler / flame graph (`perf`) |
| Memory | Peak and retained RSS, split by kind | `VmHWM`/`VmRSS` (`/proc/<pid>/status`), `smaps_rollup` |

**Instrumentation rules:**
- Use existing counters first; report unavailable profilers/counters explicitly rather than guessing from wall time or writing 0.
- Keep heavy tracing (e.g., statement logging) out of timed arms and label instrumentation overhead.
- **Server time ≠ client wait; statements ≠ round trips.** A pipelined flight sends many statements in one trip. One LayerFS `blame` ran ~13,005 statements in 428 ms of server time while the client spent ~5.08 s (92%) waiting (measured, 1 sample).
- **Prove counter attribution under concurrency.** A process-wide or session-wide total can absorb overlapping calls and invent fake scaling (a shared Store session counter invented a `k = 1.573` exponent for 1-file `fs.rm`; own-work windows dropped it to `0.03`, `#367`).
- **Negative-control a plausible constant before blaming it.** Vary the suspected constant; if the count does not move, instrument the real path instead of tuning the wrong knob (`BATCH_BYTES` was not even on the mounted read path; see [experiences.md](experiences.md)).
- **Measure at production arrival spacing** when synchronization, quiescence, or kernel grace periods are involved: back-to-back loops can hide idle-gap lock waits (e.g., `cgroup.procs` writer locks after 0.3–1 s idle, `PR #719`).
- A count test asserting work (not time) is the cheapest regression guard.

### Symptom → likely cause

| Symptom | Likely cause |
| --- | --- |
| Work is fast, call is slow | Fixed per-call cost (setup, connect, mount, first page) |
| More lower-level requests than reference arm | Request amplification at that boundary |
| Same requests, many jobs/statements each | Per-request overhead |
| Counts normal, wait counters high | Queueing or contention ([concurrency.md](concurrency.md)) |
| Few statements, many rows/VM steps each | Query shape (scans, missing index, offset paging) |
| Slow only on first touch | Cold reads — judge cold, never credit warm |
| Server time small, wall time large | Sequential waits (see §5 below) |
| Fine alone, slow beside another instance | Contention or shared budget |
| Per-unit work rises as size grows | Wrong scaling order — run a ladder before editing |

## 3. Scaling ladders and growth exponents

One size says nothing about scaling. Run two ranges:

| Range | Rungs | Purpose |
| --- | --- | --- |
| **Tiny** | `1, 10, 100` | Fixed per-call cost and pre-cache per-item cost (fixed cost masks order; never read scaling order here) |
| **Realistic** | `1k, 10k, 30k, 100k` (1M if users reach it) | Real growth order across caches and thresholds |

- **Spacing:** Decades (×10) give clear ratios; include an intermediate rung (`30k`) so thresholds between decades cannot hide. Doublings (`1×, 2×, 4×`) work for exact counters.
- **Place rungs below and above every cache, batch, page, and path-switch threshold** on the path (e.g., 512-child directory switch, 4,096-entry cache). A slope change between steps signals a crossed threshold.
- **Marginal per-item cost** subtracts fixed cost: `(cost(n2) - cost(n1)) / (n2 - n1)`.

### Growth exponent: `k = log(cost(n2) / cost(n1)) / log(n2 / n1)`

| Order | Per 2× | Per 3.33× (30k→100k) | Per 10× | `k` | Verdict |
| --- | --- | --- | --- | --- | --- |
| `O(1)` | 1.0 | 1.0 | 1.0 | 0 | Good |
| `O(log n)` | ≈ 1.1 | ≈ 1.1 | ≈ 1.2–1.3 | ≈ 0.1 | Good |
| `O(n)` | 2.0 | 3.33 | 10 | 1 | Good if `n` is data the call must touch |
| `O(n log n)` | ≈ 2.1 | ≈ 3.7 | ≈ 12–13 | ≈ 1.1 | Fine for sorting / indexed work |
| `O(n^1.3)` | ≈ 2.5 | ≈ 4.8 | ≈ 20 | 1.3 | **Superlinear finding** (even inside budget) |
| `O(n²)` | 4.0 | ≈ 11 | 100 | 2 | **Reject** |
| `O(n³)` | 8.0 | ≈ 37 | 1,000 | 3 | **Reject** |

- **Use counts for the verdict, time for user impact.** Single-sample time exponents are noisy leads to confirm with counters.
- **Per-item view:** divide cost by `n`. Rising ≥ 1.3× per rung is superlinear.
- **Linear is not automatically fine:** `O(n)` in untouched data (whole tree for a 1-file edit) is a [macro-design.md](macro-design.md) bug.

### Dimensions to ladder (vary one at a time)

| Dimension | Ladder | Expected |
| --- | --- | --- |
| Item count | `1k, 10k, 100k` | ≤ linear in touched items |
| Shape (flat vs nested) | `100k` in 1 dir vs 1,000 dirs | Similar; large gap flags per-dir or per-child path |
| Item size | `1 MiB, 100 MiB, 1 GiB` | Linear in bytes read; `O(1)` for fixed edit |
| Depth | `1, 8, 64` levels | ≤ linear in depth |
| History | `10, 100, 1,000` versions | `O(1)` or `O(log H)` for latest-state reads |
| Position (paging/offset) | First, middle, last page | Identical per page |
| Call number (over time) | Call 2 vs 10 vs 100 | Identical per call; growth across calls = `O(N²)` total |
| Concurrency | `1, 4, 16` instances | Flat per instance until a real resource saturates |
| Latency (remote DB) | `+0, +1, +10 ms` | Added time `≈ trips × delay` |

Check **dimensions that should not matter** (fixed change on larger base, latest read on deeper history, last page vs first — all must stay flat) and ladder **peak RSS** (flat when windowed) and **stored bytes** (constant overhead/item).

**Ladder protocol:** Write rungs, shapes, counters, cache state, and timeout before running. Run cold, one sample per rung, recording counts, time, peak RSS, and stored bytes. Compute per-step ratios and exponents. Never drop/shrink the top rung or raise timeouts after results: report a timeout as `FAIL` with the trend, and report superlinear rows as findings even if they fit a budget (in LayerFS, 10k/30k/100k `cat` at 191/175/253 µs/file ≈ `n^1.31` and `git status` at 212/260/356 µs/file ≈ `n^1.26` fit the 45 s budget yet were filed as superlinear findings, `layerfs-project#288`). Pin the verified shape with a two-size count test (e.g., merge-base 8/16/32: 333/1,165/4,365 → 123/235/459 statements, `PR #1018`).

## 4. Carried assumptions: re-price when a component changes

Code silently absorbs the price list of the component it was built against. A drop-in replacement keeps the interface and rewrites every price: what was free (per-item lookup, per-level walk, per-phase reread, per-step transaction) becomes a network wait, disk seek, or lock. **"It was fast before" is only a measurement of the old component.**

### Swaps that rewrite the price list

| Old component | New component | What becomes expensive |
| --- | --- | --- |
| In-process DB | Networked DB | Per-item queries, level walks, rereads, reconnects (every call = wait) |
| Local disk | Network / object storage | Small reads, metadata calls, listings, read-after-write |
| Memory | Disk / spill file | Random access, pointer chasing, small writes |
| One thread / instance | Many threads / instances | Shared locks, contention, per-thread/per-instance RAM × N |
| Loopback test | Real network | Round trips, handshakes, chatty protocols |
| Native FS | VM / container bind mount | Every file op, page faults on mapped binaries |
| Fast local SSD | Slower / shared storage | Syncs, random I/O, small writes |

**Signals you are carrying an old assumption:** new component is far slower while its own server/I/O time is tiny; new/old ratio grows with item count, depth, history, or added latency (`time ≈ waits × latency`); gap vanishes on loopback; reviews say "it's fast/local" without counts.

### Re-pricing procedure (before building the swap)

1. **Write both price tables** from target deployment measurements (cost per call, byte, transaction, connection, sync; latency; concurrency limits).
2. **Inventory free patterns** in existing code (loops with calls, level walks, cross-phase rereads, per-step transactions, fixed per-call setup, reconnects).
3. **Count on the old component** at realistic sizes — counts exist even when their old price was near zero.
4. **Predict `counts × new prices`** against budgets before coding. If it misses, fix the design up front, not via "tuning later".
5. **Measure under the new component's real conditions** — real or injected latency (in the component's own network namespace, never on the host), cold, on a ladder (`+0, +2, +10 ms`), checking `added time ≈ waits × latency`.
6. **Fix per pattern** ([databases-and-round-trips.md](databases-and-round-trips.md)); price any cache/tier as a Phase 2 trade-off ([trade-offs.md](trade-offs.md)).
7. **Gate new-component fixes** on a capability flag; pin the old path's counts unchanged — never port a networked fix back to an in-process path "for consistency".
8. **Keep per-component arms** in every benchmark thereafter.
9. **Ship design mitigations with the switch** (or report their absence with counts).

**LayerFS proof (`SQLite → PostgreSQL`, `#420`, `#506`, `#758`, `#810`, `#818`):** SQLite ran a 1-file Commit in ~110 local statements (already on record before PostgreSQL was written — enough to predict 0.1–1 s at 1–10 ms RTT). The swap deferred its host cache and reused SQLite's call shapes behind the same seam. Result (measured, 1 sample): 10k-file import 40.38 s vs 1.72 s; `file.blame` (1k versions) 5,506 ms vs 406 ms (92% waiting); `npm install` Commit 5,309 trips / 5.9 s vs 2.1 s; cold reads 12.7× slower. Loopback hid the problem (729 vs 270 trips read 1,731 vs 1,725 ms locally, but 8,426 vs 3,924 ms at +10.6 ms). Per-level bounded batching later cut 10k-file Commit from 26,740 → 203 trips (`#810`, `#816`); ancestor lists gated to PostgreSQL cut cold reads 1,247 → 257 trips while leaving SQLite untouched (`PR #774`).

## Don't

- Don't read growth order from tiny rungs, one size, or sizes below caches/thresholds.
- Don't accept "fits the budget" as "scales", or average away rising per-item counts as noise.
- Don't judge a networked component on loopback, warm caches, or server-time alone.
- Don't defer a design-critical mitigation without counting what shipping without it costs.
