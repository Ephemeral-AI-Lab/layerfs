# Concurrency and contention

Use this when you add threads, workers, locks, queues or serial sections, or judge a
change that will run with many concurrent users.

**In short:**

- Threads do no less work. They spend cores and per-thread memory to buy wall time, and
  that spending multiplies with every concurrent request. Parallelize rare bulk work;
  keep the per-request path single-producer.
- Keep the serial section O(1): do the heavy work before the lock and only the atomic
  step inside. Work in a serial section that grows with data size is a defect.
- Hold a lock for one short job, never across I/O, a whole command or a whole commit.
  Fetch what you need outside, then run the job again.
- Share nothing mutable between tenants: each one gets its own state, connection and
  memory budget, so tenants never contend and cost scales linearly.
- Queue correct work and let it wait its turn; don't fail it with `Busy`, a deadline or
  a waiter cap, and never retry. Keep short, unrelated work out of a long FIFO.
- Pay background debt off the reply path, with a bound so it cannot run away.
- Measure at 1 and many instances, and report contended and uncontended calls apart. A
  change validated on serial runs is unproven.

Terms: LayerFS gives every agent call its own writable **Workspace**; its changes live
in the **overlay**, a private SQLite file. The **Store** is the one database holding
committed history; a **Commit** saves a Workspace into it, publishing in the
**publication lane**, the short serial section with one writer.

## Threads do no less work

**Signal:** a diff raises a worker count, adds a helper thread or second producer, or
splits a per-request loop across a pool; the report shows wall time only.

**Do:** report wall time, total CPU time, peak RSS and thread count, at one instance and
at the concurrency the product supports. Parallelize work that is rare and runs alone
(a one-time import, initialization). Keep a path that runs once per request
single-producer, and hand its output through a bounded queue to one consumer.

**Why it works:** with W concurrent requests and T threads each, a pool turns W × 1
threads into W × T competing for the same cores, plus T × per-thread buffers each. At
W ≥ cores the wall-time gain is gone and the memory stays. One producer per request
keeps CPU at W and memory at W × one queue.

**Costs and limits:** an uncontended request runs slower. Say how much and let the owner
accept it; never buy it back with workers.

**Example:** LayerFS builds each Commit on one producer thread, which streams objects
through one FIFO queue (32 messages, batches of at most 256 KiB or 512 objects: 8 MiB
in flight at the default small-file threshold) to the Commit thread's single save
([construction](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/engine/commit/construction.md)).
Dropping the earlier parallel workers made six construction cases 1.50–1.65× slower;
one diagnostic took 2,290.09 ms against 1,458.89 ms (measured). The owner accepted the
loss as recorded rather than restore the workers
([0.1.6 waivers](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/release-notes/0.1.6/waivers.md)).
Namespace Init, a rare bulk job, keeps its parallel workers
([measurement workflow §3, item 8](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/general/agent-measurement-policy.md)).
A small Commit makes only about a dozen hand-overs, so each wait polls 200 µs before it
parks: the hand-off costs little without a spinning thread.

**Don't** add a worker, loop or queue slot to pass a gate. Report `FAIL` and the loss.

## Keep the serial section O(1)

**Signal:** the tail of contended calls grows as data grows while uncontended calls stay
flat; time inside a lock rises with tree size, history length or item count.

**Do:** split the operation. Everything that grows with the change or the data (build,
encode, compress, save, read) runs before the lock. Inside it: re-check the state you
depend on, apply, publish. Make reads never take the writer's lock. If the inside step
must sometimes do more (a merge after a moved head), bound it by the change, never by
the size of what did not change.

**Why it works:** with C calls arriving together, each waits for the holds ahead of it:
C × hold. A hold that grows with tree size N makes the wait C × O(N); an O(1) hold keeps
it C × constant, so contention stays bounded as data grows.

**Costs and limits:** concurrent writers still serialize. That is fine only if the hold
stays short and writes collide rarely; check both.

**Example:** a LayerFS Commit whose Branch head moved merges inside the lane. The merge
named its changed paths with two breadth-first walks of the whole tree. In a history
replay it held the lane 51.6 ms p50 and pushed the p95 of Commits that did not merge to
294 ms. Naming paths top-down, descending only into directories that differ, cut the
merged lane hold to 6.3 ms p50; the unmerged Commit p95 fell to 37 ms and `fs.write` p95
428 → 42 ms. Uncontended Commits stayed at 8.8 ms p50 (measured, one replay per arm
under host load near 9–11;
[F-025 record](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/352/fixes/007-a2-f025-merge-in-lane.md)).
LayerFS now treats lane work that grows with tree, history or Branch count as a defect
([Store](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/engine/store/README.md#the-publish-lane-in-a-commit),
[concurrency model](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/architecture/83-store-concurrency-model.md)).

**Don't** fix lane waits by sharding, a second database or concurrent writers. Shorten
the hold first; anything beyond that is an owner decision.

## Hold a lock for one short job

**Signal:** a lock held across a database call, a network read, a whole command or a
whole commit; unrelated calls on one handle stall together; lock-wait counters rise.

**Do:** make each job under the lock one atomic step over local state. When a job needs
a fact it does not have, it returns "needs X" having written nothing; the caller fetches
X outside the lock and runs the job again over the state current then. Count lock waits
and hold times per job class. Keep reads and diagnostics off the writer's queue. Take a
lock once per request, not once per counter.

**Why it works:** the hold becomes O(local job), not O(remote latency). Other users of
the lock wait for one short step, never for someone's I/O.

**Costs and limits:** a job may run twice when its fact was missing, and another writer
can publish between the rounds, so the second round must decide again, not trust the
first. Bound how much a job may use from cache before it must return.

**Example:** each Workspace has one lock over its overlay connection. A job "performs at
most one transaction and does no provider I/O"; a missing base fact makes it return
`Needs`, the request reads the fact outside and visits again
([Workspace operations](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/engine/workspace/operations.md#kernel-visits),
[overlay](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/engine/overlay/README.md)).
Neither Commit thread holds it across Store I/O. In the other direction, LayerFS once
resolved project lookups and read SQL counters through the Store's writer session: reads
queued behind a held lane, p95 100 ms against 14.8 ms for reads no lane overlapped
(measured, diagnostic replays). Moving them to reader sessions removed the wait
([F-018 record](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/352/fixes/007-a1-f018-reads-behind-publication-lane.md)).
At the micro scale, finishing a FUSE request under one lock acquisition instead of
three cut served time per request by 4–5% on two 100k-file cases (measured, one
sample; [#1042](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1042)).

## Share nothing mutable between tenants

**Signal:** a shared cache, pool, connection or memory budget for all users; one busy
tenant slows the others; per-tenant cost rises with tenant count.

**Do:** give each tenant its own mutable state, its own connection and its own memory
budget. Share only data that never changes once written, which needs no lock to read.
Then price every per-tenant resource times the maximum tenant count.

**Why it works:** with nothing mutable shared, there is no cross-tenant lock, writer or
eviction to fight over. Each tenant's cost is its own work, so throughput scales with
cores until a real resource saturates.

**Costs and limits:** per-tenant memory multiplies. A shared budget would have been
smaller; a private one must be small and fixed.

**Example:** every LayerFS Workspace keeps its metadata, payload and operation records
in its own overlay file with its own connection, writer and page cache; the daemon
shares only committed immutable content and the global Store
([AGENTS.md](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/AGENTS.md#layerfs-mental-model)).
The price is visible: the 4 MiB page cache per Workspace is 64 MiB at 16 Workspaces and
1 GiB at the 256 maximum (configuration arithmetic). A raise to 32 MiB was refused:
unmeasured, and 8 GiB at 256 Workspaces
([hidden-trade-offs.md](../trade-off/hidden-trade-offs.md)).

## Queue correct work; don't fail it

**Signal:** a wait with a deadline that returns `Busy`; a waiter cap that returns
`Capacity`; a sleep-poll loop; a retry on contention; short operations stuck in the same
queue as long ones.

**Do:** queue writers first-in first-out with no deadline. A waiting thread blocks on a
condition variable or one blocking kernel lock, never a sleep-poll. Give the queue only
typed exits: the resource closing, a cancel, a broken invariant. Make one attempt per
operation, with no automatic retry, busy handler or replay. A wait for readiness is not
a retry. If short, unrelated work shares a FIFO with long holds, give it its own path.

**Why it works:** a deadline turns load into failure: a Commit queued behind a large
one is correct work, and `Busy` throws it away. A waiter cap counts the wrong thing:
the waiters are threads that already exist. Retries add load at the worst moment and can
apply an outcome twice.

**Costs and limits:** a stuck holder stalls the queue; cancellation belongs to the
caller. A separate path for short work costs a connection and must still respect every
lock the main path takes.

**Example:** LayerFS once gave writers a 2 s admission window and a 1,024-waiter cap.
Commits queued behind large ones failed `Busy`. Now admission blocks FIFO with no
deadline and no cap; exits are `Closed`, `Cancelled` or `Unknown`
([F-040 record](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/352/fixes/038-f040-untimed-writer-admission.md)).
Mount and unmount bookkeeping on PostgreSQL queued behind unrelated Commit writes in that
FIFO; a lazily opened peer session took them out, and a test now bounds a mount beside
a blocked writer at 1.5 s where it waited about 3 s (test bound, not a timing sample;
one more connection, opened only by a daemon that mounts,
[#866](https://github.com/Ephemeral-AI-Lab/layerfs/pull/866)). Limit still documented:
the PostgreSQL lane wait has a 30 s lock timeout that returns `Busy`
([Store limits](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/engine/store/README.md#limits-and-failures)).

**Don't** raise a timeout or a cap to make a contended run pass. More cases:
[hidden-constraints.md](../prove/hidden-constraints.md).

## Pay background debt off the reply path, with a bound

**Signal:** the first call after a big operation is slow; a foreground job drains a
whole cleanup backlog; a background thread and foreground calls fight for one lock.

**Do:** queue cleanup and let one background thread do it one bounded step at a time.
Foreground work goes first: the background thread yields a lock a foreground caller is
waiting for. Track the debt; past a fixed bound, a writer pays a few steps itself. A
terminal close deletes the backlog with the state instead of draining it.

**Why it works:** a reply waits for at most one step in progress, not the backlog. The
debt bound keeps space and work from running away when the background thread is never
scheduled.

**Costs and limits:** one more thread, and space held until a step reaches it. Locks
are often not fair, so the yield must be built in, not assumed.

**Example:** an unmount right after a Commit drained that Commit's reclamation before
answering, work the unmount then deleted with the file: 24–57 ms of its own work became
0.2–2.7 s in a repro and 0.3–16 s in a multi-agent build (measured,
[#679](https://github.com/Ephemeral-AI-Lab/layerfs/issues/679)). Now one reclaim thread serves
all of a daemon's Workspaces round-robin, one step at a time, parks a Workspace a foreground
job waits for, and a writer helps only past 8 MiB owed, at most 16 steps
([lifetimes](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/engine/overlay/lifetimes.md)).

## Optimize the uncontended path; keep contention correct

**Signal:** a proposal to speed up collisions (concurrent writers, sharded locks) when
users rarely collide; one latency number mixes contended and uncontended calls.

**Do:** estimate how often calls really overlap. Make the uncontended call fast and flat
as data grows; make the contended one correct (applied once or refused with its
outcome), bounded, and growing with nothing but the change. Report the two series apart.

**Why it works:** the uncontended call is what each user pays. Contention tuning costs
complexity on every call to help a rare case.

**Example:** LayerFS agents work through tool calls separated by model latency, so two
Commits on the same Branch at the same instant are rare. A replay with no delays merged
20–30% of Commits in the lane, against about 1% when calls were serialized (measured):
a stress test, not the user's experience. It reports uncontended and contended latency
separately, and judges speed on the first
([concurrency model](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/architecture/83-store-concurrency-model.md)).

## Measure under the concurrency it will see

**Signal:** a thread, memory or lock change validated on one instance or serial
commands; memory judged without timing the load it can slow.

**Do:** run 1 and many instances (LayerFS: 1, 4, 16) on the same workload, cold. Report
wall, CPU, peak RSS per process and in total. Expect the result to change with the count,
in either direction.

**Why it works:** contention costs only appear under load. A change that removes a
thread can remove a lock wait serially and add one at 16 instances.

**Example:** limiting glibc to 2 malloc arenas looked like a memory win; with eight busy
Workspaces on eight processors it doubled Commit time, and 4 arenas added about a fifth
(measured). The daemon keeps one arena per processor, at least 8, with an 8 MiB mmap
threshold ([Sandbox backends](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/control/sandboxes/backends.md)).
Cutting FUSE receive loops per mount from 2 to 1 cut Workspace-lock wait 31.0 → 1.8 ms, but its
audit marked it "validated on serial commands only"
([R7 handoff](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/307/HANDOFF-R7-BEAT-A2-20261009-2.md)).
Deferring unlink cleanup cut a 100k-file delete 11.6% on one Workspace and 23.4% at 16,
with peak RSS flat at both (measured, one sample each; cold cache state not verified,
[#1042](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1042)).

## Checklist

- [ ] Wall, total CPU, peak RSS and thread count reported, at 1 and many instances.
- [ ] No worker, loop or queue slot added to pass a gate; per-request path single-producer.
- [ ] Serial section holds only check, apply and publish; nothing in it grows with data.
- [ ] No lock held across I/O, a whole command or a whole commit; reads off the writer.
- [ ] Mutable state per tenant; per-tenant memory × maximum tenants stated.
- [ ] Queues FIFO without deadline or waiter cap; typed exits only; one attempt, no retry.
- [ ] Short unrelated work not stuck in a long FIFO.
- [ ] Cleanup off the reply path; foreground first; debt bounded.
- [ ] Contended and uncontended series reported apart; speed judged uncontended.

Caveats: every timing above is one sample per arm. Replay and 16-Workspace numbers ran
on a loaded or unverified host and hold to order of magnitude. The #1042 numbers predate
its review fixes; re-qualification at the final head was left pending, and a later isolated
cold check of the delete hit its 25 s deadline in both arms.

## Sources

- Rules: [AGENTS.md](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/AGENTS.md),
  [measurement workflow](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/general/agent-measurement-policy.md),
  [0.1.6 waivers](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/release-notes/0.1.6/waivers.md),
  [Store concurrency model](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/architecture/83-store-concurrency-model.md).
- Architecture: [Commit construction](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/engine/commit/construction.md),
  [Store](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/engine/store/README.md),
  [overlay](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/engine/overlay/README.md),
  [overlay lifetimes](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/engine/overlay/lifetimes.md),
  [Workspace operations](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/engine/workspace/operations.md),
  [FUSE](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/engine/kernel-routes/fuse.md),
  [Sandbox backends](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/control/sandboxes/backends.md).
- Fix records: [F-018](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/352/fixes/007-a1-f018-reads-behind-publication-lane.md),
  [F-025](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/352/fixes/007-a2-f025-merge-in-lane.md),
  [F-040](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/352/fixes/038-f040-untimed-writer-admission.md),
  [R7 handoff](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/307/HANDOFF-R7-BEAT-A2-20261009-2.md).
- Issues and pull requests: [#679](https://github.com/Ephemeral-AI-Lab/layerfs/issues/679),
  [#768](https://github.com/Ephemeral-AI-Lab/layerfs/issues/768),
  [#866](https://github.com/Ephemeral-AI-Lab/layerfs/pull/866),
  [#1042](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1042).
- Related: [hidden-trade-offs.md](../trade-off/hidden-trade-offs.md),
  [choosing-a-trade-off.md](../trade-off/choosing-a-trade-off.md),
  [hidden-constraints.md](../prove/hidden-constraints.md),
  [round-trips-and-databases.md](round-trips-and-databases.md),
  [macro-design.md](macro-design.md).
