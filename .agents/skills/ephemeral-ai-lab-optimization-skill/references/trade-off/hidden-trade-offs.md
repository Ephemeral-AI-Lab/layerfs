# Hidden trade-offs: spotting them, and making them honestly

Use this when a speedup may have been bought with RAM, disk, cache, CPU or cores that
nobody reported, or when the free wins are gone and you must spend one resource to
save another.

**In short:**

- A speedup reported as time alone is a claim with five axes missing. Ask for RAM,
  disk, cache, CPU and threads; a missing axis is unknown, not zero.
- A new cache, memo, index, derived column, buffer or thread pool in the diff is a
  trade-off, never a free win, whatever the label says.
- Price every resource where it lives and for how many copies run: per process ×
  processes × concurrent users, paid once or paid forever on someone's disk.
- Refuse lopsided trade-offs both ways: never ~50% more RAM or storage for ~5% speed, and
  never ~50% slower for ~5% less RAM or storage. Near-even trade-offs go to the owner.
- Gate a trade-off to the deployment where it pays; leave every other path doing exactly
  what it did before.
- Every resident structure gets a fixed bound and a stated "past the bound" behaviour
  that keeps working (stream, spill, take the old exact path), never a refusal.
- The owner decides every trade-off. Record the decision, the scope and the numbers.

Terms used here: a **Workspace** is a mounted writable view for one agent call; the
**Store** is the one database holding committed history; a **Commit** publishes a
Workspace's changes into the Store; the **overlay** is a Workspace's private SQLite
file of changes; the **publication lane** is the short serial section where a Commit
publishes. LayerFS runs its Store on SQLite (in-process) or PostgreSQL (over the
network).

## Spot a hidden trade-off

| Signal in the report or diff | What it often hides | Ask for |
| --- | --- | --- |
| Time reported with no RSS, stored bytes or CPU | The cost moved to an unreported axis | All six axes, both arms, relative and absolute |
| A new cache, memo, index, denormalized column, buffer or thread pool | A Phase 2 trade-off presented as Phase 1 | Its bound, its lifetime, its cold result |
| A cache sized by input, or living past the call | Memory that grows with data; warm credit | The first call on a fresh process, measured alone |
| Gain appears only on a second call or later page | An earlier call warmed something | Call one and call two reported apart; credit call one only |
| Memory quoted for one instance | The real cost is × processes × Workspaces × connections | Per instance and the total at the supported maximum |
| Counter falls far more than time does (or the reverse) | The gain is elsewhere, or the counter is not the cost (Amdahl) | Where the remaining time goes |
| A worker count, buffer size or cache policy changed with the result it rescues | The gate was passed by spending, not by removing work | The same change measured without the spending |
| Larger statements, batches or messages | Driver or kernel buffers kept at peak size afterwards | Retained RSS after the call, not just peak |

*Example (measured, one sample):* a warm-worker change in LayerFS cut `commit.get`
from 58.0 to 6.7 ms and the worker's peak RSS rose only 1.6 MiB in the test. But the
same change raised a per-session cache from 64 KiB to 16 MiB, so held sessions could
reach 128 MiB per worker. The 1.6 MiB was one instance on one workload; the
128 MiB worst case is what went to the owner
([PR #1007](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1007)).

## The six axes

| Axis | Spent as | Hidden cost | How to measure |
| --- | --- | --- | --- |
| Speed | the goal | gain off the bottleneck; differences under 5 ms per call | wall time per phase, p50 and p95, cold |
| RAM | buffers, batches, memos, in-memory indexes | × processes, connections, threads, Workspaces; kept after the call | peak and retained RSS per process; growth with input; at 1 and many instances |
| Disk | hints, indexes, wider rows, derived data | paid forever, × copies and backups; write amplification; format upgrade | stored bytes absolute and relative; bytes written per operation |
| Cache | RAM or disk kept for reuse | hides cold cost; invalidation; overflow; lifetime | cold and warm reported apart, judged cold; above capacity |
| CPU | compression, encoding, precomputation, verification | shared with everything else on the machine | CPU time beside wall time |
| Multithreading | cores and per-thread RAM for wall time | no less work; contention; ordering; × concurrent requests | wall and total CPU; peak RSS; against one worker |

**Costs outside the six axes.** Count them where the deployment pays them:

- **Network bytes and egress.** Batching, prefetch and replication move bytes as well as
  round trips. A prefetch that over-fetches spends bandwidth on guesses (LayerFS gates
  its sibling prefetch at ≤ 2× over-fetch on a random-read workload; one variant hit
  about 39× and was reworked to 1.1×, measured,
  [PR #1043](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1043)). Object storage and
  cross-region links often bill per byte and per request.
- **Money.** Server disk, managed database time, requests to a bucket. A trade-off that is
  cheap in bytes can be dear on the invoice; say who pays.

## The ratio rule, both directions

- Never take **~50% more storage or RAM for ~5% speed**.
- Never take **~50% speed loss for ~5% less storage or RAM**.
- ~5% for ~5%, both measured under the same conditions, may be fine. The owner
  decides, after seeing raw deltas on both axes.
- A lopsided trade-off made to hit a target is reward hacking, even when the target is
  met. If a frozen gate would force one, keep the gate's FAIL and ask the owner.

LayerFS's written policy states only the speed-versus-storage direction
([measurement workflow §3, item 9](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/general/agent-measurement-policy.md)).
The RAM direction rests on an owner ruling ([2026-10-09](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/307/PROMPT-R7-NEXT-AGENT-20261009.md)): memory
must not grow "too much" for speed, and memory use must be "bounded and justified for
multi workspace and multi exec workload". No number was given for "too much", so
don't invent one: state the bound per instance and the total across instances. Where
a number exists, use it exactly: LayerFS's Commit read work had a gate of peak RSS ≤
+10% per cell, and one cell's +10.36% was reported as a miss, not rounded to "about
10%" ([#816](https://github.com/Ephemeral-AI-Lab/layerfs/issues/816)).

Which trade-offs to take, by rate zone, condition and situation:
[choosing-a-trade-off.md](choosing-a-trade-off.md).

Two floors keep the rule honest. Under 5 ms per call, a time change is neither a
regression to chase nor a win to claim (measurement workflow §3, item 10). Counters,
storage and correctness get no floor.

## Making a trade-off: the procedure

Start only when the free wins are exhausted
([micro-optimizations.md](../improve/micro-optimizations.md), [macro-design.md](../improve/macro-design.md)).
A trade-off made early pays for what could have been free.

1. **Find the bottleneck by counts.** Round trips, bytes read, CPU time, lock wait,
   allocations. Spend only on the dominant one. Write the cause as a sentence with
   numbers before changing code.
2. **Name the trade-off.** Which axis is spent, which is saved, the expected amount of
   each. If you cannot name the spent axis, you have not found it yet.
3. **Price each resource where it lives.** A user's local disk is dearer than a
   shared server's. RAM per process becomes RAM × processes × Workspaces. A cost that
   is absent in one deployment makes the trade-off worthless there: an in-process
   database has no round trip to save. LayerFS prices a lookup at microseconds on
   SQLite and one round trip on PostgreSQL (0.065–0.34 ms locally, measured), so the
   same bytes buy different things on each.
4. **Gate it to where it pays.** Put the trade-off behind a capability flag the
   deployment sets. Every other path stays statement-for-statement unchanged, and a
   test proves it.
5. **Write the memory budget table** before measuring (example below). No row may
   grow with input; none may refuse work past its bound.
6. **Measure all six axes in both arms**, relative and absolute, cold, one sample
   each. Explain any gap between the counter and the time.
7. **Count the hidden costs** (next section).
8. **Take it to the owner** with the numbers and the scope. Record the decision.

**A memory budget table** (from a LayerFS lane that cut per-operation overhead on
100k-file trees, layerfs-project#287):

| Resident structure | Bound | Past the bound |
| --- | --- | --- |
| Overlay SQLite page cache | 4 MiB per mounted Workspace, unchanged: 64 MiB at the default 16, 1 GiB at the 256 maximum | pages are read back from the overlay file |
| Deferred unlink orphans | 4,096 per Workspace, ≈ 90 B extra each (estimate): ≈ 360 KiB per Workspace, ≈ 5.6 MiB at 16 | the next unlink writes its row exactly as before; nothing fails |
| One prefetch batch | ≤ 128 files and ≤ 1 MiB | the next batch on the next sequential read |
| Speculative entries in a shared cache | ≤ ¼ of that cache | speculation evicts only speculation |

Caveats: the 90 B is an estimate. After the lane merged, a single-sample re-time
found the daemon's peak RSS about 7–8 MiB higher on the new build than before it,
uninvestigated. An estimated bound is a promise to measure, not a measurement.

### Hidden costs to count

- **Keeping derived data current on writes.** Every write that changes the source
  must update the copy, possibly inside a serial section.
- **Correctness on every write path.** A flag, hint or deferred row that one write
  path forgets silently hides data. Set it in one place that every write passes. One
  LayerFS proposal set an "overlay written" flag by hand at 11 call sites;
  the merged version sets it in the single hook every writing statement runs through.
- **Format upgrade.** A new column or index is a storage format change: old data needs
  a rule for reading it.
- **Verification tooling.** Derived data needs a check in compaction and diagnostics,
  and a strict mode in tests that turns staleness into an error.
- **Retained buffers.** Bigger messages leave driver buffers at peak size for the
  connection's life.
- **Contention under concurrency.** A memory or thread change judged on one serial
  workload can collapse when many run at once.

## Axis by axis

### Caches

- Give every cache a fixed byte or entry bound, never one sized by input.
- Judge it cold. A gain that appears only once the cache is warm is reported, never
  credited. A cache that lives past one call needs the owner's approval, and its
  lifetime multiplies its RAM (until unmount, × every mounted Workspace).
- Report the first call on a fresh process and a later call apart, and say which gain
  came from reusing a connection and which from cached data.
- Isolate speculation: a prefetch must not evict what real reads need. Give it a
  share of the cache it cannot exceed.

### RAM

- State cost per instance × instances at the supported maximum. 4 MiB per Workspace
  is 1 GiB at 256 Workspaces.
- Measure retained RSS after the call as well as peak. *Example (measured, one sample
  each):* cutting Commit round trips made statements bigger, and the PostgreSQL
  driver kept two batch-sized buffers per writer connection. RSS retained after a
  Commit went 58,708 → 72,992 KiB; splitting inserts into statements of ≤ 256 KiB in
  the same round trip brought it to 57,556 KiB
  ([PR #822](https://github.com/Ephemeral-AI-Lab/layerfs/pull/822)).
- Report a missed sub-bound, however small. A read-batching change missed its ≤
  +0.9 MiB memory bound by 0.09 MiB; it went to the owner, who amended the bound
  ([PR #995](https://github.com/Ephemeral-AI-Lab/layerfs/pull/995)).

### Disk

- Stored bytes are paid forever, on every copy and backup. Report them absolute and
  relative, and bytes written per operation.
- Derived data on disk must be verified on use: a mismatch costs speed, never
  correctness.
- Know the fixed overhead your structure adds for tiny inputs. In LayerFS's model a
  new 4 KiB file costs 36,909 B of tree pages against 4,096 B in a plain layer
  (*modelled*): the price of constant history depth.

### CPU

- Compression, encoding and verification all spend CPU. Place them where they run
  once, not on every request; skip them where they cannot pay.
- LayerFS keeps files under 128 KiB whole (one object is cheaper to track than many
  tiny ones), tries exactly one delta per object on every save, and keeps it only if
  strictly smaller, because a tie buys a read dependency for nothing (*Math Zen*).
- Report CPU time beside wall time; a wall-time win that burns more total CPU is a
  trade-off.

### Multithreading

- Threads do no less work. They spend cores and per-thread RAM for wall time, and the
  cost multiplies with concurrent requests.
- Parallelize bulk work that is rare (a one-time import or initialization). Keep a
  per-request path single-producer when many requests run at once.
- Never add workers to pass a gate. Report the loss and let the owner absorb it.
- Judge a memory-for-threads change under the concurrent workload it will slow, not
  a serial one.

## Worked example: ancestor lists on PostgreSQL

From [#758](https://github.com/Ephemeral-AI-Lab/layerfs/issues/758) and
[PR #774](https://github.com/Ephemeral-AI-Lab/layerfs/pull/774).

- **Bottleneck.** Reading a delta-compressed object walked its chain one level at a
  time: microseconds per level on SQLite, two dependent round trips per level on
  PostgreSQL. On a real Store, 79% of a Commit's save round trips were single-pack
  base reads, and a small-file read averaged 11.4 trips (audit).
- **Trade-off named.** Server disk for latency: each location row stores its chain's
  ancestor positions (≤ 850 B), so one lookup wave fetches the whole chain.
- **Priced and gated.** The owner's decision: PostgreSQL gets "speed first; a larger
  catalog is accepted, and storage savings are still shown". SQLite gets nothing: its
  walk costs no wait, and its catalog sits on the user's disk. A capability flag is
  true only for PostgreSQL; a test pins SQLite to identical statement counts.
- **Measured (one sample).** Locator bytes 113.4 → 136.4 B (+20%), 192 → 231 MB on the
  real Store. A fixed-width encoding at 155.0 B (+37%) was rejected. Cold-read round
  trips 1,247 → 257 (≈ 4.9× fewer); time 661 → 316.7 ms (≈ 2.1×). With +1 ms delay,
  3,784 → 880.6 ms.
- **Ratio check.** +20% catalog bytes for ≈ 2.1× faster cold reads is not lopsided.
  The trip count fell ≈ 4.9× but time only ≈ 2.1×: the rest of the time lives
  elsewhere.
- **Misses kept.** The read still missed its own ≤ 300 ms row; that FAIL stayed on
  record and the owner accepted it. Cold reads grew 2.03× and client peak RSS +24.8%
  from 100 to 1,600 versions; that went to its own issue
  (layerfs-project#313),
  not accepted silently.
- **Hidden costs counted.** The lists are written inside the publish statement, so
  the serial section does a little more per Commit. A list is only a hint: verified
  on use, dropped and counted when stale, rebuilt once from authoritative reads, an
  error in strict test mode. Compaction verifies the lists and diagnostics check them.

Database pricing and the verified-hint pattern:
[round-trips-and-databases.md](../improve/round-trips-and-databases.md).

## Trade-offs LayerFS accepted and refused

| Trade-off | Outcome | Why |
| --- | --- | --- |
| Parallel Commit construction for wall time | Refused | One producer per Commit hands objects through a bounded queue; many Commits run at once. The 1.50–1.65× loss on removing parallelism (measured) was accepted instead. Bulk Init keeps its parallel profile |
| glibc `arena_max=2` to cut daemon RSS | Refused | With eight busy Workspaces on eight CPUs it doubled Commit time; 4 arenas cost +20% (measured). Kept one arena per CPU, at least 8, with an 8 MiB mmap threshold |
| Overlay page cache 4 → 32 MiB | Refused | Unmeasured; lives until unmount; 32 MiB × 256 Workspaces is 8 GiB (arithmetic). 4 MiB already holds one write window's transaction |
| Cache shared across paged calls | Refused | It sped up a page only after an earlier page warmed it |
| Kernel writeback caching by default | Refused; opt-in per mount | Review found capture faults for files created or renamed during a Commit; dirty pages also sit in the kernel, outside daemon RSS, and Commit must drain them first |
| GC mark memory 1.73 GB → 187 MB for a slower rebuild | Accepted by the owner | Large bounded RAM cut (measured, one Store) for a rebuild about 25% slower plus temporary sort files on disk (owner's session record, no tracked receipt) |
| Deferred unlink orphans, 4,096 per Workspace | Accepted | ≈ 360 KiB per Workspace (estimate) to skip one insert and one write transaction per deleted file; past the cap, the exact old path |
| Delta chain caps: 16 steps / 512 KiB whole files, 8 / 256 KiB chunks | Accepted design | Caps bytes as well as steps, since a few large steps cost a read as much as many small ones |
| Restart a full chain from its oldest piece instead of storing it whole | Accepted design | Pack bytes 2,585,612 → 1,201,562 (−53.5%) for more bytes rebuilt on read (*Math Zen*; label not stated there) |
| Halve the mean content-defined chunk size | A stated trade-off, not a default | Doubles the index; roughly halves the bytes an edit stores (*modelled*) |

## Checklist

- [ ] Free wins exhausted first; this change is labelled a trade-off
- [ ] Bottleneck found by counts; cause sentence written with numbers
- [ ] Spent axis and saved axis named, with expected amounts
- [ ] Each resource priced where it lives: per instance × instances, local or shared
      disk, deployment where the cost exists
- [ ] Gated by a capability flag; other paths unchanged, pinned by a test
- [ ] Memory budget table: every resident structure bounded, lifetime stated, past the
      bound streams or takes the exact old path; no total cap
- [ ] All six axes measured in both arms, relative and absolute, cold, one sample;
      peak and retained RSS; first call and later call apart
- [ ] Counter-versus-time gap explained
- [ ] Hidden costs counted: write-path upkeep, every write path, format, verification,
      retained buffers, contention under concurrent load
- [ ] Ratio rule holds both ways; misses reported exactly, not rounded
- [ ] Owner decided; decision, scope and numbers recorded

## Sources

Guides: [measurement workflow](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/general/agent-measurement-policy.md)
(§3 items 8–10), [benchmark rules](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/general/benchmark_rules.md),
[rules to preserve](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/store-access/rules-to-preserve.md).

Architecture: [Commit construction](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/engine/commit/construction.md),
[Sandbox backends](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/control/sandboxes/backends.md),
[FUSE](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/engine/kernel-routes/fuse.md),
[SQLite Store](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/engine/store/sqlite.md),
[physical storage](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/core/physical-storage/README.md).

Issues and pull requests:
[#758](https://github.com/Ephemeral-AI-Lab/layerfs/issues/758),
[#774](https://github.com/Ephemeral-AI-Lab/layerfs/pull/774),
[#816](https://github.com/Ephemeral-AI-Lab/layerfs/issues/816),
[#822](https://github.com/Ephemeral-AI-Lab/layerfs/pull/822),
[#852](https://github.com/Ephemeral-AI-Lab/layerfs/pull/852),
[#995](https://github.com/Ephemeral-AI-Lab/layerfs/pull/995),
[#1007](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1007),
[#1042](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1042),
layerfs-project#287,
layerfs-project#289,
layerfs-project#313.

Math Zen (mathzen.me): *"Canonical identity in LayerFS"*, *"CAS, CDC and delta together
in LayerFS"*, *"Commit and install in LayerFS"*, *"Content-defined chunking"*.

Owner rulings: memory bounded and justified for many Workspaces
([2026-10-09 prompt](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/307/PROMPT-R7-NEXT-AGENT-20261009.md)); GC memory trade-off accepted (2026-11-18, no tracked
receipt).

Related: [auditing-a-speedup.md](../prove/auditing-a-speedup.md),
[hidden-constraints.md](../prove/hidden-constraints.md),
[round-trips-and-databases.md](../improve/round-trips-and-databases.md).
