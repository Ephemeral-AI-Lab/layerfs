# Round trips and databases

Use this when you change or review code that talks to a database (in-process like
SQLite, or networked like PostgreSQL) or any other remote service.

**In short:**

- Price a lookup per backend: in-process it is a function call; networked, a wait.
- Cut sequential waits, not statements: trips grow with depth in bounded windows,
  never with the number of items touched.
- Count round trips, not only time: by role and phase, cold, at sizes above every
  cache and threshold. Then add real latency and check that time follows trips.
- Keep the invariants: same stored bytes, in-process path unchanged unless meant, one
  writer with short holds, one attempt, a named bound on every window and statement.
- Durability is not a speed knob: lowering a guarantee is the owner's decision.
- A derived shortcut (a hint, a cached list) is verified on use; it can cost speed,
  never correctness.

Terms: LayerFS gives every agent call its own writable **Workspace**; the **Store** is
the one database of committed history; a **Commit** saves a Workspace into it,
publishing in the **publication lane**, a short serial section with one writer.

## Price a lookup per backend

**Signal:** code written for an in-process database now runs against a networked one,
or a loop awaits one query per item.

**Do:** before batching, write down what one lookup costs on each backend you ship, and
batch only where the lookup is a wait.

| Cost | In-process (SQLite) | Networked (PostgreSQL) |
| --- | --- | --- |
| One lookup | function call, microseconds | 0.065 ms (loopback) to 0.34 ms (port forwarder); ~11.4 ms at +10 ms |
| One dependency level | cheap; walk level by level | one or more round trips per level |
| Read-ahead, batching | adds work unless it also cuts statements | the default |
| One large statement | no lasting cost | driver buffers may stay at peak size |
| Opening a connection | pragmas, a helper thread | TCP connect plus statement prepares |
| Extra index bytes | the user's local disk | shared server disk |

**Why it works:** the same code has two prices (all measured). A call that sends 18 statements costs
0.8 ms in-process and 214 ms at +10 ms (`stat` of the root). At +10 ms, the
LayerFS file and history calls ran 57–419× slower than on SQLite; locally only 5–33×
([#818](https://github.com/Ephemeral-AI-Lab/layerfs/issues/818#issuecomment-7203237505)).

**Costs and limits:** put a networked-only optimization behind a flag the backend sets
("a lookup costs a round trip"). LayerFS added ancestor lists to its PostgreSQL catalog
to cut chain-walk waits and gave SQLite nothing, where the walk was already
microseconds ([hidden-trade-offs.md](../trade-off/hidden-trade-offs.md) has the numbers). **Don't** apply a
networked fix to the in-process path "for consistency": it adds work and bytes there.

Moving code from one backend to the other carries the old price list with it; how to
re-price before switching: [carried-assumptions.md](../diagnose/carried-assumptions.md).

## Cut waits, not statements

### Round trips follow depth, in bounded windows

**Signal:** per-phase trips grow with the changed-item count at a fixed tree depth; a
loop awaits one read per directory, file, page or value.

**Do:** collect the IDs the operation already knows, then ask for all of one level in
one statement (`= ANY($1)`) or one pipelined message. Cut each batch into windows
bounded by rows or bytes, never sized to the whole operation.

**Why it works:** the cost moves from items × reads per item × phases to levels ×
windows. Adding 10,000 files in 3,942 directories took 26,740 round trips per Commit
before and 203 after (measured, cold local PostgreSQL); an npm install of 10,002 files
went from 5,309 to 270
([round trips follow depth](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/store-access/round-trips-follow-depth.md)).

**Costs and limits:** depth is the floor: level d+1's IDs come from level d unless the
format changes. Windows need named bounds (LayerFS: 128 directories, 256 pages or
1,024 rows, at most 2–4 MiB); bigger messages grow driver buffers (invariant 6).

### Read each page once and hand it on

**Signal:** the same page IDs appear in several phases; a fixed-size cache overflows at
some change size and every later phase rereads.

**Do:** walk once, record each fact where it is computed and pass it on; keep only a
bounded per-window cache, never one for the whole operation. Ask where each answer was
first known: do not fetch back what the call already computed.

**Example:** past about 1,000 changed files a 512 KiB cache overflowed and four Commit
phases reread the same values: 1,164 + 114 + 1,084 + 1,084 reads for 1,000 deep edits.
Walking once took that case from 4,848 to 950 trips, 91 after later work (measured).
Still open: project import reads back every file length its scan already knew: 10,142
lookups at 10,000 files (measured,
[#818](https://github.com/Ephemeral-AI-Lab/layerfs/issues/818#issuecomment-7203068532)).

### Send dependent writes as one fenced flight

**Signal:** each batch is its own BEGIN, lock, write, COMMIT, each a round trip.

**Do:** pipeline the batch as one message with the ordinary path's lock, ack order and
failure handling.

**Example:** 54 separate save publications cost 216 trips; one flight per batch took
the npm-install Commit from 713 to 453 (measured,
[#816](https://github.com/Ephemeral-AI-Lab/layerfs/issues/816#issuecomment-7187186832)).
A one-message Workspace Commit went from 54 to 3 round trips (reported in
[#803](https://github.com/Ephemeral-AI-Lab/layerfs/pull/803)).

### Join or pipeline only where a wait disappears

**Signal:** a proposal joins "locate" and "read" into one statement, or rewrites SQL.

**Do:** count the path's sequential waits first. Joining helps only where the locate
is still its own trip.

**Example:** joining locate and read in Commit construction moved 568 trips to 569,
472 statements in both arms (measured): the locates were already batched. Pipelining
independent reads did help: `branch.list` 13 → 6 calls, 125.2 → 86.3 ms warm at 10 ms
RTT (measured); an SQL rewrite was dropped as `EXPLAIN (ANALYZE, BUFFERS)` showed no
bad plan ([PR #1045](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1045)).

**Don't** count statements and call it progress. Measure each mechanism alone and keep
only what gains. More local fixes: [micro-optimizations.md](micro-optimizations.md).
The full catalog of costly shapes: [costly-access-patterns.md](costly-access-patterns.md).

## Count correctly

**Signal:** only time is reported; every test size fits under the caches; counts have
no role, phase or cache state; a server statement total is used as round trips.

**Do:**

1. List every cache and threshold on the path with its size. Measure two sizes above
   all of them, one shape per threshold (flat and nested, few and many versions). A
   slope that changes between sizes is a finding.
2. Count round trips (exchanges that waited for a reply) by role (writer, readers)
   and phase, cold, cache state named. Compare only counts taken the same way.
3. Statement counters are not round trips: a pipelined flight is many statements in
   one trip, and server statistics may count nested trigger checks (about 30,000 in
   one LayerFS import). Count top-level calls only.
4. Calibrate one trip (median `SELECT 1`). Add latency only inside the database's
   network namespace, never on the host. The dial is not the delay (8.2 ms → +10.6 ms).
5. Check time(+d) − time(0) ≈ trips × d. Far above means missed waits (handshakes, a
   second connection); below can mean parallel sessions.

**Why it works:** loopback hides trips. An npm-install Commit took 1,731 ms at 729
trips and 1,725 ms at 270 trips: time said nothing changed. At +10.6 ms the same arms
took 8,426 and 3,924 ms; the 270-trip arm added 2,199 ms, under 270 × 10.6 (measured,
[count above every threshold](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/measurement/count-round-trips-above-every-threshold.md)).

**Example:** project import looked fine until a threshold was crossed (measured,
[#818](https://github.com/Ephemeral-AI-Lab/layerfs/issues/818#issuecomment-7203068532)):

| Import case | Round trips | Threshold crossed |
| --- | ---: | --- |
| 1k files in 10 directories | 286 | none |
| 1k files in one directory | 2,246 | 512+ children takes a per-child path |
| 10k files in 100 directories | 10,953 | the 4,096-entry lookup cache overflows |
| 10k files in one directory | 31,041 | both |

Ten times the files cost 38 times the trips. Caches hide trips too: one Commit
counted 52 warm and 90 cold; the warm count hid the reader trips
([state the cache behind a cap](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/measurement/state-the-cache-behind-a-cap.md)).
**Don't** judge against a cap counted under another cache state; measure the control
arm under the same state first.

## Query plans and runtime profiles

**Signal:** a claim rests on a plan alone, or on a stopwatch alone.

**Do:** keep both per hot statement. The plan (`EXPLAIN QUERY PLAN`; `EXPLAIN
(ANALYZE, BUFFERS)` on PostgreSQL) for the exact statement, schema and inputs. The
runtime profile from the engine: executions, rows visited, VM steps, sorts, reprepares,
BLOB work (SQLite: `sqlite3_trace_v2` profile events, `sqlite3_stmt_status`). A plan is
a strategy; the profile is the work that ran. Multiply by the caller's loop.

- An indexed SEARCH does not prove bounded work: residual filters, index SCANs, nested
  loops, correlated subqueries, temporary sorts and recursion can still visit every
  row. Neither does a `LIMIT`, a set-based `DELETE` or a small result.
- Page with a key (keyset: `WHERE key > last ORDER BY key LIMIT n`), never a growing
  `OFFSET`, which rereads every skipped row. Use prepared statements for repeated work.
- Add a covering index only where it removes lookups at acceptable write and storage
  cost, documented per index. Read metadata and lengths without payload BLOBs.
- Keep transactions short. Release locks before remote fetches, construction or
  process waits. No per-mutation checkpoint, `VACUUM` or `ANALYZE`.
- Profiler times can be inclusive: never sum nested spans; scope counters to one
  operation. Never parse `EXPLAIN` text at runtime.

**Costs and limits:** if your build lacks a plan or profile, say so and leave the claim
unqualified; a stopwatch is no substitute
([optimization guide §4](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/general/optimization-guide.md)).

## Invariants an optimization keeps

Change how many messages are sent and when; never what is stored, what is guaranteed,
or how much memory may be used.

1. **Same bytes.** The same result identity and the same stored, inserted and reused
   counts as the control arm, on every backend. A reorder can move a dependency: one
   LayerFS reorder published a save while a file it referenced was still deferred
   ([#821](https://github.com/Ephemeral-AI-Lab/layerfs/pull/821)). A change meant to
   alter storage reports raw byte deltas instead.
2. **The in-process path unchanged unless meant.** Gate the batched path on a backend
   flag; pin in-process statement counts, moved only on purpose with identical results.
3. **No format change, server-side walk, second connection or lock change without the
   owner.** Each trades a round trip for a contract (an upgrade for every existing
   database, new failure custody).
4. **One writer, short holds.** Reads and construction stay before the serial section;
   only head check, merge and publish run in it. In-lane work that grows with data
   size is a defect, however tempting it is to read next to the write.
5. **One attempt.** No automatic retry, refresh or replay; a lost reply is reported,
   never resent. Sweep drop and kill faults at every server message of a new flight
   (LayerFS swept 202 Commit positions). A failed read publishes nothing.
6. **Bounded statements and windows.** Fewer trips means bigger messages, and some
   drivers (tokio-postgres) keep buffers at peak size per connection for life. 4–16
   MiB batch statements raised memory retained after a Commit from 58,708 to 72,992
   KiB; 256 KiB statements in the same flight, still one trip, gave 57,556 KiB
   (measured, [PR #822](https://github.com/Ephemeral-AI-Lab/layerfs/pull/822)). Report
   peak memory unrounded: +10.36% against a +10% limit, then +2% after the split.
7. **Pinned counts move only with a measured cause**, in the commit that moves them.
   LayerFS once left two pins stale, caught only in the full pass before merge.

## Durability is not a speed knob

**Signal:** a diff or benchmark sets `synchronous=OFF`, `synchronous_commit=off`,
`fsync=off`, removes a flush, or runs on a weaker setting than the product ships.

**Do:** treat a change to a durability or consistency setting as a guarantee change,
chosen by the owner by name, never a free win. Weaker settings suit only data the
product declares disposable.

**Example:** LayerFS's Store first ran SQLite with `synchronous=OFF`. The owner moved
it to WAL with `synchronous=NORMAL`, and PostgreSQL from `off` to `local`
([PR #732](https://github.com/Ephemeral-AI-Lab/layerfs/pull/732)), then removed the
Store's `OFF` setting from product, tests, diagnostics, measurements and snapshot
copies, so no benchmark could run on weaker guarantees than the product ships
([PR #757](https://github.com/Ephemeral-AI-Lab/layerfs/pull/757)). Its safety gate has
not run, so no power-loss guarantee is claimed. Workspace change files stay unsynced:
they are disposable.

**When a guarantee is narrowed for speed, document the exact window.** Full drive-cache
flushes on every checkpoint pushed three macOS tests past their 120 s ceiling, so the
owner kept them only for idle and last-close checkpoints. The doc names the window
left: a routine macOS `fsync` does not flush the drive cache, so power loss can lose
pages ([SQLite checkpoints](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/engine/store/sqlite.md#checkpoints)).
Trap: a checkpoint thread opened at `OFF` would mark log frames copied that never
reached disk. **Don't** ship or measure a "fast mode" that guarantees less.

## Derived data: verified on use

**Signal:** an optimization stores something derivable (an ancestor list, a location
hint, a cached count) to skip waits.

**Do:** verify it on use against the authoritative record and the bytes it names. On
a mismatch drop it, count it stale and rebuild once from authoritative reads; a second
failure stands. Make staleness an error in a strict mode for tests and benchmarks.
Have compaction and diagnostics check it. A backend without it keeps its old
statements exactly.

**Why it works:** the shortcut can cost speed, never correctness. LayerFS's ancestor
lists follow it; numbers in [hidden-trade-offs.md](../trade-off/hidden-trade-offs.md), design context in
[macro-design.md](macro-design.md).

## Review and pre-merge checklist

1. No loop awaits one call per item; a batched form on another route is reused.
2. No later phase rereads what an earlier phase read or the call already computed.
3. A write batch is one fenced flight; a metadata-only change or deletion reads no
   content or subtree it never uses.
4. Every window, statement and cache has a named row or byte bound, never the whole
   operation; peak memory is reported unrounded, worst case per process stated.
5. Trips counted per phase and role, cold, above every cache and threshold, flat and
   nested; a latency arm in the database's namespace shows added time ≈ trips × delay.
6. A plan and a runtime profile for each changed hot statement.
7. One sample per arm; a missed target goes to the owner; no-gain mechanisms dropped.
8. Same result identity and stored bytes as the control arm, on every backend.
9. In-process statements identical (or moved on purpose, pinned, same results); the
   batched path behind a backend flag.
10. No format change, server-side walk, second connection or lock change without the
    owner; nothing new inside the serial section.
11. Drop and kill sweeps at every server message of each new flight; no retry.
12. Every derived value verified on use, counted when stale, strict in tests.
13. Durability settings untouched; a narrowed guarantee is owner-approved, its window
    documented.

Caveats: one sample per arm; "before" counts (26,740, 5,309) came from an older harness with
statement logging on and hold to order of magnitude only.

## Sources

- Lessons: [round trips follow depth](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/store-access/round-trips-follow-depth.md),
  [costly patterns](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/store-access/costly-patterns.md),
  [rules to preserve](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/store-access/rules-to-preserve.md),
  [count above every threshold](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/measurement/count-round-trips-above-every-threshold.md),
  [state the cache behind a cap](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/measurement/state-the-cache-behind-a-cap.md).
- Guides: [optimization guide §4](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/general/optimization-guide.md),
  [Store](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/engine/store/README.md),
  [SQLite](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/engine/store/sqlite.md),
  [PostgreSQL](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/engine/store/postgresql.md),
  [chain hints](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/core/physical-storage/README.md).
- Issues and pull requests: [#810](https://github.com/Ephemeral-AI-Lab/layerfs/issues/810),
  [#815](https://github.com/Ephemeral-AI-Lab/layerfs/issues/815),
  [#816](https://github.com/Ephemeral-AI-Lab/layerfs/issues/816),
  [#818](https://github.com/Ephemeral-AI-Lab/layerfs/issues/818),
  [#732](https://github.com/Ephemeral-AI-Lab/layerfs/pull/732),
  [#757](https://github.com/Ephemeral-AI-Lab/layerfs/pull/757),
  [#803](https://github.com/Ephemeral-AI-Lab/layerfs/pull/803),
  [#821](https://github.com/Ephemeral-AI-Lab/layerfs/pull/821),
  [#822](https://github.com/Ephemeral-AI-Lab/layerfs/pull/822),
  [#1045](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1045).
