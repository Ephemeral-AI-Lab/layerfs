# Concurrency and contention

Use this when adding or reviewing threads, workers, locks, queues, or serial sections, or judging any change that will run under concurrent users.

## 1. Threads do no less work

Adding threads or pools spends cores and per-thread RAM to buy wall time, and that spend multiplies by every concurrent request (`W` requests × `T` threads → `W×T` competing for cores and `W×T` buffers; once `W ≥ cores`, wall-time gains vanish while RAM stays).

- **Rule:** parallelize rare, standalone bulk jobs (e.g., one-time Namespace Init). Keep per-request paths **single-producer**, streaming through one bounded queue to one consumer.
- **Report:** wall time, total CPU time, peak RSS, and thread count at 1 and `N` concurrent instances.
- **Never** add workers, receive loops, or queue depth to pass a gate. Accept and report uncontended loss instead (LayerFS dropped parallel Commit workers; 6 construction cases slowed 1.50–1.65× and the owner accepted it; Commit uses 1 producer + 32-message queue of ≤ 256 KiB / 512 objects = 8 MiB max in flight, polling 200 µs before parking).

## 2. Keep the serial section `O(1)`

With `C` concurrent writers, waiting time is `C × hold`. An `O(N)` hold makes contention `C × O(N)`.

- **Rule:** move everything that grows with data or change size (reads, construction, encoding, compression, saves) **before** the lock. Inside the serial section, only re-check state, apply, and publish. Reads never take the writer's lock. Any rare in-lane merge must grow only with the change, never untouched tree/history/branch size.
- **Evidence:** In-lane merge in LayerFS once ran two whole-tree BFS walks, holding the lane 51.6 ms p50 and pushing unmerged Commit p95 to 294 ms. Top-down diff descending only differing dirs cut merged hold to 6.3 ms p50, unmerged Commit p95 to 37 ms, and `fs.write` p95 from 428 → 42 ms (`F-025`).
- **Don't** "fix" long holds by sharding, adding a second database, or concurrent-writer engines before shrinking the hold; anything beyond shortening the hold is an owner decision.

## 3. Hold a lock for one short atomic job

Never hold a lock across database/network I/O, a whole command, or a whole commit.

- **The `Needs` pattern:** each lock acquisition runs at most one local atomic transaction with zero provider I/O. If a needed fact is missing, return `Needs(X)` having written nothing; fetch `X` outside the lock, then re-acquire and re-decide over current state (since another writer may have published in between).
- **Keep reads and diagnostics off writer queues:** routing project lookups and SQL counters through the Store writer queued reads behind held lanes (100 ms p95 vs 14.8 ms unoverlapped, `F-018`); moving them to reader sessions removed the wait.
- **Coalesce redundant lock acquisitions:** finishing a FUSE request under 1 lock acquisition instead of 3 cut served time 4–5% on 100k-file cases (`PR #1042`).
- **Watch lock mode, not just contention:** replacing a writer lock (`cgroup.procs` migration triggering RCU grace-period waits after idle gaps) with a reader-side primitive (`clone3(CLONE_INTO_CGROUP)`) cut exec latency from 49–69 ms to 18–28 ms (`PR #719`).

## 4. Share nothing mutable between tenants

Shared caches, pools, connections, or budgets turn one busy tenant into everyone's bottleneck.

- **Rule:** give every tenant (e.g., Workspace) its own mutable state, connection, and small fixed memory budget; share only immutable committed data (lock-free reads).
- **Always multiply out:** price every per-tenant resource × maximum tenants (4 MiB overlay page cache × 256 Workspaces = 1 GiB; raising to 32 MiB = 8 GiB was refused unmeasured).

## 5. Queue correct work; don't fail it

- **Rule:** queue writers FIFO on a condvar or blocking kernel lock with **no deadline**, **no waiter cap**, and **no sleep-poll**. Allow only typed exits (`Closed`, `Cancelled`, broken invariant). One attempt per operation — no retries, busy handlers, or replays (a readiness wait is not a retry; retries amplify load and risk double-application).
- **Separate short unrelated work from long FIFOs:** mount/unmount bookkeeping on PostgreSQL used to stall ~3 s behind blocked Commit writes; a lazily opened peer session decoupled them (`#866`). (Exception: document any unavoidable platform lock timeout explicitly, e.g., PostgreSQL's 30 s lane timeout.)
- **Evidence:** LayerFS replaced a 2 s admission deadline and 1,024-waiter cap (which threw `Busy` on valid queued Commits) with untimed FIFO (`F-040`).

## 6. Pay background debt off the reply path, with a bound

- **Rule:** defer cleanup to one background thread working in bounded steps (e.g., round-robin across Workspaces). **Foreground goes first:** explicitly yield the lock when a foreground caller waits (do not assume lock fairness). Bound total debt so writers help past a ceiling (e.g., > 8 MiB owed → writer does ≤ 16 steps). On terminal close, delete the state outright instead of draining its backlog.
- **Evidence:** Unmount draining a fresh Commit's reclaim before deleting the overlay file inflated 24–57 ms unmounts to 0.2–2.7 s (up to 16 s in multi-agent builds, `#679`).

## 7. Optimize uncontended; keep contention correct; measure at 1 and `N`

- **Optimize the uncontended path** users normally hit; keep contended paths correct (applied once or cleanly refused), bounded, and growing only with the change. Report contended and uncontended latency separately (a zero-delay replay hit 20–30% merges vs ~1% under real agent cadence).
- **Validate under real concurrency (`1, 4, 16` instances), cold:** report wall, CPU, peak RSS per process and total. A change validated serially is unproven:
  - Cutting glibc to `arena_max=2` looked like a RAM win serially, but **doubled** Commit time with 8 busy Workspaces on 8 CPUs (4 arenas cost +20%); kept 1 arena/CPU (≥ 8) with 8 MiB mmap threshold.
  - Cutting FUSE receive loops 2 → 1 dropped Workspace-lock wait 31.0 → 1.8 ms, but audit flagged it "validated on serial commands only".
  - Deferring unlink cleanup saved 11.6% at 1 Workspace and 23.4% at 16 with flat RSS (`#1042`).

## Checklist

- [ ] Wall, total CPU, peak RSS, and thread count reported at 1 and `N` instances; contended and uncontended reported apart
- [ ] Per-request path single-producer; no worker/loop/queue slot added to pass a gate
- [ ] Serial section `O(1)` (check/apply/publish only); no lock held across I/O; reads off writer queue
- [ ] Tenant mutable state unshared; per-tenant RAM × max tenants stated
- [ ] Queues FIFO with no deadline/waiter cap, typed exits only, one attempt/no retry; short work decoupled from long FIFOs
- [ ] Background cleanup off reply path, foreground yields, debt bounded
