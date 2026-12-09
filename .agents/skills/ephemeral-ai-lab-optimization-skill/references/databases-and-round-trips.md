# Databases, round trips, and costly access patterns

Use this when writing or reviewing code that talks to an in-process database (SQLite), a networked database (PostgreSQL), or any remote service where one call can become many waits.

## 1. Price a lookup per backend and gate fixes

Before batching or caching, price one lookup on every backend you ship:

| Cost | In-process (SQLite) | Networked (PostgreSQL) |
| --- | --- | --- |
| One lookup | Function call (microseconds) | 0.065 ms (loopback) – 0.34 ms (forwarder); ~11.4 ms at +10 ms |
| One dependency level | Cheap; level walk is fine | ≥ 1 round trip per level |
| Batching / read-ahead | Adds overhead unless statements drop | Default requirement |
| One huge statement | No lasting buffer cost | Driver buffers can stay at peak size for connection life |
| Opening a connection | Pragmas, helper thread | TCP handshake + prepared statements |
| Extra index bytes | User's local disk | Shared server disk |

At +10 ms, LayerFS file/history calls ran 57–419× slower on PostgreSQL than SQLite (18 statements for `stat /`: 0.8 ms vs 214 ms, `#818`). **Gate networked optimizations behind a backend capability flag** ("a lookup costs a round trip") and pin the in-process path's statement counts unchanged. Never port a networked fix back to an in-process path "for consistency". (For re-pricing before a backend swap, see [diagnose.md](diagnose.md).)

## 2. Cut sequential waits, not statements

- **Round trips follow depth, in bounded windows:** collect IDs the operation already knows and fetch one tree level per statement (`= ANY($1)`) or pipelined message, sliced by row/byte bounds (e.g., 128 dirs, 256 pages, 1,024 rows, ≤ 2–4 MiB — never sized to the whole job). Depth is the floor; moves cost from `items × reads × phases` to `levels × windows` (10k-file Commit: 26,740 → 203 trips; `npm install`: 5,309 → 270, `#810`/`#816`; caveat: those "before" counts came from an older harness with statement logging on and hold to order of magnitude only).
- **Read each page once and pass facts forward:** walk once, pass computed facts to later phases, and bound any cache to one window. Never refetch what the call already computed (e.g., 512 KiB cache overflowed at ~1k files and forced 4 phases to reread: 4,848 → 950 → 91 trips).
- **Send dependent writes as one fenced flight:** replace per-batch `BEGIN`/lock/write/`COMMIT` with one pipelined message preserving lock, ack order, and one-attempt failure handling (54 publications: 216 trips → one flight/batch cut `npm install` 713 → 453; Workspace Commit 54 → 3 trips, `#803`, `#816`).
- **Join or pipeline only when a wait disappears:** count sequential waits first. Joining already-batched locates + reads moved 568 → 569 trips with 472 statements in both arms (`#815`, dropped). Pipelining independent reads did cut `branch.list` 13 → 6 calls (`#1045`).

## 3. Catalog of 15 costly access patterns (review & diagnosis)

All counts are cold local PostgreSQL round trips (1 sample, `#810`–`#824`).

### One dependent call per item
| # | Pattern | Signal | Fix | Cost seen |
| --- | --- | --- | --- | --- |
| 1 | Walk per changed container | Waits in diff/bindings grow with changed dirs | Diff a window of containers per statement or reuse earlier comparison | 15,570 locates + 1,558 reads (10k files/3,942 dirs); fixed |
| 2 | Base read per touched/removed container | Each changed dir root fetched singly | Batch window roots into one demand (256 IDs) | 7,359 trips (10k add); fixed |
| 3 | Write round trip per batch/publication | Separate BEGIN/lock/write/COMMIT per batch | Decide first; send one fenced flight | 216 trips for 54 pubs → 713→453; fixed |
| 5 | Base read per changed item on metadata-only edit | `chmod`/`touch` reads file length/content | Decide a whole page together; leave inherited items unread | 725 → 36 trips, 0 content reads; fixed |
| 9 | Cold per-item reader reads | Warm counts hide per-page cold fetches | Plan, then fetch a window of known IDs | 25–38 reader trips/Commit; open |
| 10 | Per-item loop behind cache/size threshold | Fine at 1k, explodes at 10k | Count above every threshold; multi-row statement per window | 31,041 trips (10k files in 1 dir); open (`#818`) |
| 12 | History depth as nested wait chain | Version loop does full lookup + path walk per version | Batch version chain, then resolve paths per level | `blame` 100 versions: 2,325 trips, 31.2 s (+10 ms) vs 173 ms SQLite; open |

### Same data read twice
| # | Pattern | Signal | Fix | Cost seen |
| --- | --- | --- | --- | --- |
| 4 | Cross-phase rereads | Same page IDs read in multiple phases after cache overflows | Walk once, hand facts forward; per-window cache only | 4,848 → 950 → 91 trips (1k deep edits); fixed |
| 11 | Refetching known values | Query fetches length/state earlier step already produced | Trace where first known; pass it along | 10,142 length lookups in 10k import; open (`#818`) |
| 13 | Path walked twice in one call | Uncached precheck walks path, then main read walks again | Skip inapplicable precheck; reuse first walk | `stat` depth 7: 73 trips, 918 ms (+10 ms) vs ~5 ms SQLite; open |

### Unneeded work, message shape, and unshared helpers
| # | Pattern | Signal | Fix | Cost seen |
| --- | --- | --- | --- | --- |
| 6 | Reading a whole removed subtree | Delete reads all deleted pages; slow in-process too | Design change to account for deletion without reading subtree (batching won't cure local work) | Delete 11,439 entries read 1,417 pages / 1,649 objs (1,075 ms PG, 904 ms SQLite); open |
| 14 | Fixed per-call setup waits | Cheapest call (`stat /`) runs many single queries (project, branch, commit) | Fetch per-call context in one statement | 18 trips for `stat /` (214 ms at +10 ms); open (`#818`) |
| 7 | Huge statements on long-lived connection | One statement binds whole batch; retained RSS jumps | Split into byte-bounded statements (≤ 256 KiB) inside the same flight | Retained RSS 58.7 → 73.0 → 57.6 MiB (`PR #822`); fixed |
| 8 | Locate + read as two waits | Lookup immediately followed by fetch | Pipeline per level; join only if locate is still its own wait | Joining moved 568 → 569 trips; lesson |
| 15 | Batched helper used on one route only | Batched sibling exists elsewhere | Find batched helpers first; route slow callers through them | Unused half of #8, #10, #11, #14; open (`#818`) |

**Symptom → patterns:** Waits grow with changed items at fixed depth → `1, 2, 3, 5, 9` · Fine at 1k, explodes at 10k → `4, 10` · Grows with history → `12` · Tiny call takes tens of waits → `13, 14` · Slow in-process too → `6` (needs design change) · RSS rose after trip cut → `7` · Fewer statements, same waits → `8`.

**Diff review questions:** (1) Any `await`/query inside an item/page/container loop? (2) Any phase rereading earlier data or recomputed facts? (3) Do deletes or metadata-only changes read unneeded content/subtrees? (4) How many transactions/flights per batch? (5) What bounds the largest single message and every window? (6) What does the cheapest call cost, and does it repeat per item/version? (7) Does a batched helper already exist? (8) Were counts taken cold, by role, above every threshold, with a latency arm?

## 4. Count round trips and profile query plans honestly

- **Count round trips (reply waits) by role (writer, readers) and phase, cold, at two sizes above every cache/threshold** (flat and nested). Never confuse statement totals (or trigger counts) with round trips.
- **Add latency inside the DB's network namespace** (never on the host); calibrate one trip with `SELECT 1`, and check `time(+d) - time(0) ≈ trips × d`. Far above means missed waits (handshakes, extra connections); below can mean parallel sessions.
- **Keep both query plan AND runtime profile per hot statement:**
  - Plan (`EXPLAIN QUERY PLAN`; PostgreSQL `EXPLAIN (ANALYZE, BUFFERS)`) for exact SQL, schema, and inputs.
  - Runtime profile (`sqlite3_trace_v2` / `sqlite3_stmt_status`: executions, rows visited, VM steps, sorts, reprepares, BLOB work) multiplied by caller loop count. Never trust a plan or stopwatch alone; never parse `EXPLAIN` at runtime.
  - An indexed `SEARCH` or `LIMIT` does not prove bounded work (watch for residual filters, index `SCAN`, nested loops, correlated subqueries, temp sorts, recursion).
  - Always use keyset paging (`WHERE key > last ORDER BY key LIMIT n`), never growing `OFFSET`. Read metadata/lengths without payload BLOBs. No per-mutation checkpoint, `VACUUM`, or `ANALYZE`.
  - Test physical layouts under concurrent writers, vacuum, and crash rules — static row width hides write amplification and bloat ([experiences.md](experiences.md)).

## 5. Seven invariants + durability & verified hints

1. **Same bytes:** identical result identity and stored/inserted/reused counts as control on every backend (a reorder in `PR #821` published a save while a referenced file was still deferred).
2. **In-process path unchanged unless intended:** gate on capability flag; pin in-process counts.
3. **No format change, server-side walk, extra connection, or lock change without owner approval.**
4. **One writer, short holds:** reads and construction run before the serial section; work inside the lane that grows with tree, history, or branch count is a defect.
5. **One attempt:** no automatic retry, refresh, or replay. Drop/kill fault-sweep every server message of every new flight (LayerFS swept 202 Commit positions). Failed reads publish nothing.
6. **Bounded statements and windows:** split large batch statements inside one flight so connection driver buffers don't retain peak RAM (report peak RSS unrounded, e.g., `+10.36%` vs `+10%`, `PR #822`).
7. **Pinned counts move only with a measured cause**, in the commit that moves them.

- **Durability is not a speed knob:** never flip `synchronous=OFF`, `synchronous_commit=off`, `fsync=off`, or drop flushes as a "free win" or "fast benchmark mode" (LayerFS removed SQLite `synchronous=OFF` everywhere so benchmarks match shipped guarantees, `PR #757`). Narrowing a guarantee requires owner approval and documenting the exact failure window (e.g., macOS routine vs idle `fsync`). Unsynced settings fit only explicitly disposable state (e.g., Workspace overlays).
- **Derived data (hints, ancestor lists, cached counts) must be verified on use** against authoritative records/bytes: on mismatch, drop, increment a stale counter, and rebuild once; fail on a second mismatch. Turn staleness into a hard error in strict test/benchmark mode (`stale == 0`) and verify in compaction/diagnostics.
