# LayerFS optimization

> **Status:** Current general guide.

One page for optimizing LayerFS: the binding rules, the working procedure, and the
checklist for one optimization iteration. It joins three former pages
(`optimization-guide.md`, `optimization-handbook.md` and `benchmark_instruction.md`,
merged on 2026-12-12) with their text unchanged; where the parts differ, Part 1 governs.

**Contents:** [Part 1: Rules](#part-1-rules) · [Part 2: Procedure](#part-2-procedure) · [Part 3: The optimization iteration](#part-3-the-optimization-iteration)

## Part 1: Rules

The binding performance-engineering rules, formerly the optimization guide.

> Owner-directed performance engineering rules, 2026-10-05. Binding for relevant
> implementation and optimization work; not a claim of product capability,
> benchmark qualification or measured improvement.

Read [root instructions](../../AGENTS.md), [core instructions](../../core/AGENTS.md),
the [cluster-one handbook](cluster_one_handbook.md),
[CAS/CDC/delta contracts](cas_cdc_deltaencoding_handbook.md) and the
[cluster-two design](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/303/README.md) for the owning contract.
Both workstreams implement in `core/`; root `crates/` is the v0.1.6 reference
until cluster two completes. Historical plans and experiments do not select a new
algorithm, dependency, persistence profile or performance gate.

The [optimization handbook](#part-2-procedure) is the working procedure
built on these rules: which counters exist, how to tell which layer amplifies
work, and which direction each finding points to. These rules govern it.

### 1. Mandatory scope and acceptance

Apply this guide when introducing/changing a hot path, query, index, payload
layout, ownership structure, FUSE/cache/scheduling behavior, construction path or
maintenance algorithm, and when diagnosing a performance finding. Documentation
or unrelated changes do not require an invented benchmark campaign.

1. Identify the authentic operation and the work responsible for its cost.
2. State worst-case, amortized and cumulative complexity with named variables.
3. Reject quadratic or worse scaling/amplification in supported operation paths.
4. Use SQLite's indexed/backed mutable state rather than a second custom mutable
   tree, graph index or growing resident state container.
5. Attribute FUSE requests, SQL work, queue waits, bytes/copies, residency and
   retained/reclaim work. SQLite debugging requires database EXPLAIN evidence
   and runtime database profiling; source inspection or faster wall alone is
   insufficient to support a SQLite optimization claim.
6. Preserve filesystem correctness, authority, capture/publication outcomes and
   resource ownership. Moving work to background or another process does not
   remove it from analysis or accounting.
7. Follow the existing [measurement workflow](../policy/agent-measurement-policy.md) and
   [benchmark rules](../policy/benchmark_rules.md); debugging does not permit resampling,
   warm credit, reduced workloads or relaxed budgets.

Known current-source violations remain findings with explicit correction scope.
Do not label a new design load-bearing while inherited quadratic work, input-sized
resident collections or artificial total-operation refusal still block it.

### 2. Diagnose mechanisms before tuning

```text
authentic operation + exact source/profile/workload
                     |
             declare cost/work model
                     |
       inspect source + query/request path
                     |
       count actual work and identify amplification
                     |
       propose change + correctness/resource obligations
                     |
       implement on ordinary production path
                     |
       scoped diagnostics and final covering proof
                     |
       qualified timing only under its frozen contract
```

Reuse existing receipts and source evidence first. A new diagnostic must answer
a cause: which requests, rows, pages, bytes, copies or dependencies grew, and why.
Do not repeat a passing unchanged timing arm to obtain a nicer number or infer
the cause from elapsed time alone. Label diagnostics and instrumentation overhead.

Use existing provider/kernel counters, external observers or legitimate product
telemetry. Do not patch third-party code, add test-only product APIs/features,
select a different algorithm for a benchmark or create a second product route.
Unsupported observations are reported unavailable; they are not invented as zero.

### 3. Complexity analysis and rejection of quadratic scaling

#### 3.1 Name every growing dimension

| Variable | Meaning |
| --- | --- |
| N | Relevant stored metadata/index population; identify Workspace-local versus shared database scope |
| M | Ordinary filesystem operations requested across the workload |
| K | Affected or returned keys/rows for the operation |
| B | Actual payload bytes requested, changed or emitted; account processed/read bytes separately |
| L | Logical file length, including sparse holes; do not equate it with B |
| F | Payload/edit fragmentation intersecting the operation |
| H | Prior generations, Commits or retained dependency history |
| D | Actual topology/dependency depth traversed |
| W | Concurrent Workspaces/process/service producers |
| Q | Admitted queued jobs/bytes and in-flight work |
| G | Eligible reclamation debt |
| R | Live retained data/owners; distinguish it from reclaimable debt |

State key-size/comparison, tree-depth, page-size and representation assumptions.
Bounded request bytes do not automatically bound F, SQL rows, base demands, journal
pages or native buffers. A batch/window bound is not a total-work complexity proof.

Analyze one operation, the complete command and repeated call/Commit lifetimes.
Include SQL inside loops, repeated passes, copying/reallocation, sorting, version
resolution, topology/reference checks and deferred disposal. Separate actual
input/output work from avoidable amplification. Showing O(N) for one operation
does not justify invoking it M=N times and producing O(N^2) work.

#### 3.2 Required work shapes

| Operation | Required direction / honest cost |
| --- | --- |
| Mutable point metadata lookup | Indexed O(log N), plus bounded key/page work; no unrelated population scan |
| Suitable covering/keyset range returning K rows | O(log N + K); non-covering row fetches can add O(K log N) work |
| K independent indexed mutations | O(K log N) metadata work plus actual payload/page/index work |
| Read/construct/copy B new bytes | Account B and canonical/read/copy amplification; no metadata-only claim |
| Capture | Stable ownership/domain transition without a K/B-sized copy; admission/drain wait still counted |
| Localized Commit | Affected keys/ranges/tree paths plus necessary verified topology/reference/release work |
| Reclaim K owned records | Output-sized total work through bounded weighted batches, not a whole-state scan per record |
| Repeated incremental Commit | No mandatory growth solely with H in current read depth, live versions or per-mutation work |

These are requirements to derive and demonstrate, not implemented complexity
claims. O(K) output, O(B) content processing and indexed O(K log N) updates are
not quadratic merely because they are nonconstant. Multiplicative dimensions
must be expanded when they can grow together; do not conceal N^2 as M*N or K*F.

Reject full-pair/ancestor materialization or repeated global validation introduced
only to accelerate another lookup. SQL-backed graph relations do not exempt
their storage, traversal or update algorithm from this rule. Required alias/cycle/
authority checks stay intact; redesign their evidence/access instead of skipping
them or raising a work limit.

#### 3.3 Patterns that must be rejected

| Pattern | Why it fails | Required direction |
| --- | --- | --- |
| Whole-node collection after every FORGET/RELEASE | M callbacks repeatedly scan N owners | Indexed ownership updates and separately scheduled targeted disposal |
| Rebuild growing file/BLOB after every tiny append | Sum of growing prefixes is quadratic copying | Fixed bounded append units/tails and explicit transitions |
| Repeated pages using increasing OFFSET | Complete enumeration revisits prefixes | Stable keyset cursor and indexed ordering |
| Linear membership search for every changed key | K changes against K resident entries yields K^2 | Indexed backed membership and bounded processing windows |
| Whole-base walk after each small rename/Commit | Repeated small operations pay unchanged N | Incremental checked topology/reverse-binding evidence; no hidden mount scan |
| Captured cursor filters a growing active population | Tiny capture cost follows unrelated inserts | Generation-selective index and fixed captured termination domain |
| Add a retained layer per Commit/failure/orphan capture | Read/consolidation depth grows with H | Bounded ownership/composition and proven reclamation progress |
| One base read per invalid byte/gap | Fragmentation recreates a request/IO storm | Grouped bounded read plan; expose extra bytes/copies |

Source/count analysis can establish rejection without waiting for an enormous
timing failure. For scaling diagnostics, prospectively define distinct size cases
and hold other dimensions controlled. Counts at N, 2N and 4N can test the derived
model; they are not permission to resample the same case or proof from a noisy
time ratio. Record preexisting sizes, affected work and the selected adversarial
shape rather than extrapolating from a favorable small smoke case.

### 4. SQLite is the mutable indexing and backed-state engine

#### 4.1 Scope of the SQLite rule

For cluster-two mutable inode/dentry lookup, ordering, captured membership,
dirty/touched sets, parent/reference relations, payload-unit location, operation
scratch and reclamation, use SQLite tables, keys, indexes and bounded cursors.
Do not introduce a competing custom persistent B-tree, interval/page store or
graph index, or an unbounded resident tree/graph mirroring that state.

Bounded standard caches and fixed processing buffers are allowed only with exact
identity/version keys and eviction that cannot lose authoritative/live state or
refuse more files solely because a cache is full. Large ownership/membership state
must remain addressable in backing; do not replace a total-workload cap with a
different resident container.

Cluster one's immutable canonical content/filesystem trees, CAS identities and
dependency grammars are existing public formats. Use their public constructors,
readers and update contracts; this rule does not replace those formats with SQL
or authorize reimplementing their trees in cluster two. Analyze inherited work
and correct genuine core constraints through the owning contract.

#### 4.2 Require the actual access plan and work bound

For each hot statement document the predicate, expected result/window size,
supporting key/index, ordering and transaction boundary. Both database EXPLAIN
and runtime database profiling are mandatory evidence for SQLite performance
debugging and optimization acceptance. Retain `EXPLAIN QUERY PLAN` for the exact
statement/schema/indexes and representative bound-input shape at the pinned
SQLite build. Use full `EXPLAIN` when the high-level plan does not resolve the
VM loop, temporary-state or execution mechanism under investigation. Pair that
plan with the scoped runtime profile defined below.

An indexed SEARCH is not proof that residual filtering is bounded. An index SCAN
can still visit the complete population. Nested loops, correlated subqueries,
temporary sorting and recursion can multiply work. Inspect the whole statement
and its caller loop. EXPLAIN's human-readable format is not a stable production
interface; do not add a runtime parser depending on its wording.

Required practices:

- Lead indexes with the actual namespace/predicate/order needed; use separate
  generation-selective access when lookup order cannot serve capture efficiently.
- Use prepared statements for repeated operations and keyset pagination rather
  than growing OFFSET. Inspect covering access where it removes unnecessary
  lookups without unacceptable write/index amplification.
- PostgreSQL plans a prepared statement again at each execution while it judges
  that cheaper than one plan for any values. Compare planning with execution time
  (`pg_stat_statements.track_planning`) for a statement that reads a few keys, and
  see [one plan per statement](../architecture/engine/store/postgresql.md#transactions).
- Project metadata/length without payload BLOBs for metadata operations. Binary
  payload remains BLOB; string concatenation is not a safe append/layout strategy.
- Bound actual touched rows, cells, pages and bytes. A set-based DELETE/UPDATE or
  LIMIT does not prove that its underlying scan or overflow-page work is small.
- Document every additional index's insert/delete/split/storage cost. No blanket
  rule to add indexes without measuring the whole access/mutation tradeoff.
- Keep transactions short and release owner/Workspace locks before base fetch,
  construction, remote delivery or process waits. No whole-Exec/Commit checkout.
- Reads must be internally consistent, but should not add unnecessary explicit
  BEGIN/COMMIT framing. Use a deliberate bounded snapshot/critical section where
  multiple statements require it; do not remove consistency for a statement count.
- Close/sequence incremental BLOB handles correctly. Updating their row can expire
  them; writable handles must not prevent COMMIT. Fixed-length BLOB I/O does not
  resize a value or make first-touch allocation/page work zero.
- No per-mutation checkpoint, VACUUM, ANALYZE or unbounded reclamation. Profile and
  maintenance changes are deliberate, prospective decisions, not error fallbacks.

Track statements, transactions, visited/returned rows, relevant VM/scan/sort work,
BLOB calls/bytes, copied/allocated bytes, dirty/journal/overflow/index pages and
owner wait/service. Identify unavailable counters and measurement scope. Do not
equate logical bytes, representation bytes, pager bytes and device bytes.

SQLite has one writer per database. Prepared statements, MEMORY/OFF or WAL do
not eliminate that capacity boundary. Fair bounded jobs and backpressure need
sustained service/debt evidence; more callers do not establish more throughput.

Primary mechanism references: [query planning](https://www.sqlite.org/queryplanner.html),
[EXPLAIN QUERY PLAN](https://www.sqlite.org/eqp.html),
[transactions](https://www.sqlite.org/lang_transaction.html) and
[incremental BLOB handles](https://www.sqlite.org/c3ref/blob_open.html).
Website text is not a deployed binary seal; implementation uses the pinned build.

#### 4.3 Require database profiling alongside EXPLAIN

EXPLAIN describes a strategy/program; it does not measure the work that actually
executed. Static opcode count is not runtime VM-step count. Overall Bash/FUSE/
Commit wall, connection settings called a persistence "profile", or an EXPLAIN
artifact alone do not satisfy the database-profiling requirement.

Collect a scoped runtime database profile from the actual owning engine. Use
SQLite's supported profiling facilities, such as `sqlite3_trace_v2` with
`SQLITE_TRACE_PROFILE` and `sqlite3_stmt_status`, or equivalent validated provider
statement/transaction/BLOB profiling that observes actual SQLite execution.
Record which mechanism and build features were used. Do not assume a trace hook
or optional scan-status facility is exposed by the pinned driver/build.

| Evidence | Required content |
| --- | --- |
| Statement identity | SQL/template identity, operation/Workspace scope, invocation counts, input cardinality/size/selectivity and result count |
| EXPLAIN artifacts | Selected indexes, scan/search/nesting/order/temporary-state analysis; full program where needed; schema/statistics/configuration and SQLite identity |
| Runtime statement profile | Actual execution count, elapsed observations and VM-step counts; returned/visited, full-scan, sort and reprepare observations when supported |
| Provider/transaction profile | Prepare/cache checkout, bind, step, row mapping, COMMIT/rollback and BLOB work as applicable; owner/queue wait separately attributed |
| Resource profile | Pager/journal/IO/copy/allocation work needed by the claim; unavailable observations labeled, not treated as zero |
| Correlation | Explain how the chosen plan, measured work and caller multiplicity support the cause and proposed change |

Statement profiler times may be approximate and inclusive; identify clock units,
resolution and boundaries. They are not automatically exclusive database CPU.
Never sum nested statement/COMMIT/transaction spans into a fabricated total.
Reset/snapshot counters through their owning scope and account for cached
statement reuse; cumulative connection statistics shared by several operations
are not automatically a profile of one Workspace or phase.

The current global provider already records actual VM steps and inclusive
statement/transaction/BLOB observations in
[SqlWork](../../engine/crates/layerfs-persistence/src/backend/sqlite/session/connection.rs)
and its [query execution](../../engine/crates/layerfs-persistence/src/backend/sqlite/session/query.rs).
Confirm observation coverage and aggregation before using it for a statement
claim. Global-provider profiling does not automatically profile the daemon's
separate overlay engine.

Retain the paired plan and profile with exact commands, source/build/workload/
schema/configuration identity, observation scope and instrumentation overhead.
Use bounded aggregation rather than an unbounded trace log. Profiling follows
the existing one-sample/cold-state/receipt rules; it does not authorize replay of
mutations, warm reruns or changes to the measured production path.

If a required explain/profile capability is unavailable, report the concrete
build/API/access limitation and keep the SQLite performance claim unqualified.
Continue independent analysis, but do not silently replace mandatory database
profiling with a stopwatch or mark the optimization accepted. Use supported
interfaces; no third-party patches or test-only product APIs.

Primary references: [SQLite tracing](https://www.sqlite.org/c3ref/trace_v2.html),
[PROFILE event semantics](https://www.sqlite.org/c3ref/c_trace.html) and
[runtime statement counters](https://www.sqlite.org/c3ref/stmt_status.html).

### 5. FUSE performance debugging

Attribute the complete syscall path rather than callback wall alone:

```text
ordinary process syscall
          |
kernel cache / FUSE request
          |
receive + validate + dispatch
          |
admitted job / queue / inode-resource wait
          |
Workspace plan -> short SQL service -> required immutable-base acquisition
          |
local mutation publication / bounded result
          |
reply-send attempt -> kernel/process observation

related lifecycle work: native attach, capture, Commit, detach and reclamation
```

Count request classes and payload/entry sizes: LOOKUP, GETATTR, READ, WRITE,
READDIR/PLUS, CREATE, LINK, RENAME, UNLINK, FLUSH, RELEASE and FORGET. Explain
which requests are necessary and which repeats could be removed safely.

Separate receive/dispatch, runnable service, blocked wait, base/transport demand
and reply work. Do not sum overlapping callback spans into a fabricated command
decomposition. Background-request settings do not bound all foreground requests,
and negotiated request bytes do not define every native receive allocation.

Inspect cache hits/misses, invalidations, lookup/open references, queued replies,
copies, disabled-trace allocations, receive buffers/stacks and actual residency.
Gate expensive formatting before disabled tracing. Use bounded aggregate
observations rather than an unbounded log or a printf for every callback.

Deferred replies must own borrowed arguments through bounded credits and exact
incarnation/attempt state. Queue saturation must not block all receivers while
waiting for a callback needed for progress. Do not add workers to disguise that
dependency cycle or a global lock. Lifecycle/release/demand work stays runnable.

No optimization removes permissions, changes stable identity, loses alias/page/
attribute coherence or allows writes to bypass capture. Keep kernel writeback off
on default mounts; it is a per-mount opt-in whose Commit drains first.
Mapped-write requests are a distinct supported-kernel route, not proof that
mount-wide writeback was enabled. Reply-send attempts are not kernel delivery
receipts; preserve locally published state after lost replies.

Cache/request/capability changes require a prospective profile and the owning
correctness/resource proof. Increasing TTL, request size, background depth or
thread count is not an explanation of the original cost. Copy acceleration must
use ordinary filesystem semantics with independent destination ownership, not
recognize a Bash command or bypass content/history contracts.

Use the pinned kernel/library APIs and available external observers. Report a
dependency capability gap rather than patching the crate or asserting that a
named flag implements an unavailable transport/callback.

References: [kernel FUSE controls](https://www.kernel.org/doc/html/v6.12/filesystems/fuse.html),
[I/O modes](https://www.kernel.org/doc/html/v6.12/filesystems/fuse-io.html),
[primary FUSE contract](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/303/fuse.md) and
[source-qualified request investigation](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/303/fuse-investigation/01-kernel-and-request-path.md).
Linux v6.12 is a mechanism reference, not an assumed deployment identity.

### 6. Workloads, lifetime and resource amplification

Cover the relevant dimensions, not just a convenient small-file/read-only case:

| Shape | Required analysis |
| --- | --- |
| Many tiny files/wide directories | Requests per name; indexed visits; row/cell/index overhead; enumeration and release work |
| Large streams and tiny appends | Bytes/copies/page work; bounded tail growth; first-touch and boundary amplification |
| Dense scattered edits/full-window overwrite | Dependence on F and prior history; bounded WRITE and READ/base-demand work |
| Sparse/shrink/regrow | Holes/cutoffs; logical versus processed bytes; stale cleanup and boundary visibility |
| Small Commit on a large base | Captured membership; unaffected base visits; validation/topology/reference work |
| Persistent logger/orphan across Commits | Live version count, read depth, failed-capture resolution and last-owner reclamation |
| Concurrent Workspaces/calls/Saves | Per-class service/wait, queue bytes, writer capacity, demand/finish/cleanup fairness |
| Fresh and retained mounts | Actual attach/detach costs versus valid same-mount caches; no forced remount or hidden prefetch |

Per-tool-call and per-task modes are both required; per-tool-call is common.
Either can execute short or long-lived commands. Do not infer a near-term exit,
Commit or unmount to justify deferred resource cleanup. Account repeated calls,
incremental Commits, failures and sustained activity over actual lifetime.

Bound whole-system residency: process heap, SQL pager/journal, scratch, object/
Save caches, native buffers, queues, kernel inode/dentry/page cache and backing
file cache. A buffer allowance or allocation length is not a measured resident
bound; a process/cgroup lifetime peak is not a phase-local peak.

Reclamation debt must have service capacity and reserved headroom. Count eligible
versus live retained state, bytes/pages/owners released and work remaining. Do not
hide unbounded deletion behind an early terminal reply or perform arbitrary old
cleanup in a tiny write. Preserve exact captured/read/orphan/uncertain custody.

### 7. Evidence, correctness and review record

Performance changes retain the ordinary production path and owning correctness
contract. Source reasoning and narrowly scoped public-behavior proof cover the
changed mechanism; final required checks follow [core instructions](../../core/AGENTS.md#checks-and-completion).
Do not write implementation-mirroring tests or rerun unchanged passing suites.

Freeze diagnostic size variants, identities, cache states, limits, worker/profile
settings and instrumentation prospectively. Reuse setup and unaffected evidence;
collect one sample per selected case/arm. Keep every nonpassing/unavailable line,
and separate diagnostics, independent proof and eligible performance claims.
No larger budget, reduced root, warm rerun or extra construction producer to pass.

The review record must state:

1. Authentic operation, source/tree/binary/profile/workload and observation scope.
2. Growing variables, worst-case/amortized/cumulative bound and assumptions.
3. Actual query/request path, supporting index and visited-versus-useful work;
   for SQLite, both EXPLAIN artifacts and correlated runtime database profile.
4. Counts of requests/statements/transactions, bytes/copies/pages, queues,
   residency, retained depth and reclamation; unknown observations labeled.
5. Proposed mechanism, expected work removed and speed/storage/memory tradeoffs.
6. Correctness, coherence, authority, publication/cancellation and custody proof.
7. Exact commands/evidence, outcomes, remaining findings and unrun work.

Use the [report template](../policy/benchmark_agent_report.md) for actual invocations;
this record does not replace a frozen benchmark contract or receipt. A quadratic
finding, hidden global scan, unsupported plan or unbounded retained structure
blocks optimization acceptance until corrected; a small timing win cannot waive it.

Supporting research: [combined investigation](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/303/fuse-optimization-investigation.md),
[mutation engine](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/303/fuse-investigation/02-mutation-engine.md)
and [lifecycle](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/303/fuse-investigation/03-per-call-lifecycle.md).
Their proposed algorithms and historical observations retain their qualifications.

## Part 2: Procedure

The working procedure, formerly the optimization handbook: diagnostic groups, existing counters, scaling checks and the candidate list.

> Working procedure for diagnosing and optimizing the cluster-two product,
> written 2026-10-09 at product identity `2b4dc28a6` (R6 closed). It is not a
> claim of product capability, benchmark qualification or measured improvement.
> No timed result of the mounted product exists yet.

This handbook says how to find out why something is slow and which direction to
take. The [optimization guide](#part-1-rules) holds the binding rules;
the [measurement workflow](../policy/agent-measurement-policy.md) and
[benchmark rules](../policy/benchmark_rules.md) hold the rules for any timed sample. Where
this handbook and one of those disagree, they govern.

Numbers quoted here are counts from functional receipts in the
[R4](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/307/R4-COMPLETION-20261008.md),
[R5](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/307/R5-COMPLETION-20261009.md) and
[R6](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/307/R6-COMPLETION-20261009.md) records, or context
from the #305 experiment as summarized in the
[proof plan](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/307/S8-PROOF-PLAN-20261008.md). Experiment
numbers are not comparison arms.

### 1. The one idea

Treat every slow case as an amplification to locate. Some layer turns one unit
of work from above into many units below. Find that layer, remove the
multiplication, and prove nothing else changed. Do not tune speed directly.

```text
one tool call
   |
   +-- mount:   bind root -> attach -> Ready
   +-- command: syscall -> kernel cache -> FUSE request -> dispatch
   |                -> owner jobs -> SQL statements
   |                -> Store reader -> object demands (cold only)
   |                -> reply
   +-- Commit:  capture -> construct namespace -> save -> publish -> install
   +-- unmount: detach -> drain -> revoke -> close
   +-- cleanup: maintenance turns until the namespace is gone
```

Each arrow is a place where one unit can become many. The ratios in section 4
measure each arrow.

### 2. Rules in short

The full text is in the optimization guide. These are the ones that decide most
situations.

- **Counts before time.** Make no code change until the cause is one sentence
  of the form "X grew because Y", with numbers.
- **One sample per case and arm.** Never rerun an unchanged case. Keep every
  receipt, including failures.
- **Pin everything.** Release build with the repository ARM flags, image,
  workload and cache class. Cache state is enforced, never assumed.
- **Compare like with like.** Product (`L`) against passthrough (`P`) against
  native (`N`), in the same cache class only.
- **A database claim needs both** the query plan and a runtime profile from the
  engine that executed the statement.
- **Keep a change only if** the counts drop, every affected proof still passes,
  and speed and storage are reported together.
- **Do not trade correctness.** Permissions, stable identity, cache coherence,
  kernel writeback off by default (a Workspace may opt in per mount), one
  attempted operation and original failures stay.
- **No test hooks in product source.** Use the existing counters. An
  observation that is unavailable is reported unavailable, not zero.
- **One change per commit**, each with its counts and its production LOC line.
- **Stop and write a proposal** for anything that changes an interface between
  crates, the canonical format, a persistence profile, the negotiated FUSE
  profile, a public contract or a threshold. Those belong to the owner.
- **Global Store profile is Normal / WAL / synchronous=NORMAL** (owner,
  2026-11-17), the only SQLite Store profile; Disposable / WAL / OFF was
  removed (owner, 2026-11-23). Durable is `NOT_RUN — disabled by owner until explicit reauthorization`.

### 3. Instruments that already exist

Start here. None of these needs new product code.

| What it counts | Type and fields | Source | How to read it |
| --- | --- | --- | --- |
| Requests per opcode for one connection | `OpcodeWork`: `opcodes[]`, `handoffs`, `inline`, `refused`, `terminal`, `unadmitted`, `forget_units` | [`request/accounting.rs`](../../engine/crates/layerfs-fuse/src/request/accounting.rs) | In the drain receipt after unmount |
| A mount's live request state | `NativeWork`: `received`, `admitted`, `queued`, `running`, `parked`, `retained`, `completed`, loop counts | [`control_native.rs`](https://github.com/Ephemeral-AI-Lab/layerfs/blob/2b4dc28a6d93aace6405a6baa5271e344b1cf5c2/core/crates/layerfs-bridge/src/control_native.rs) | Control Status while mounted; the unmount receipt afterwards |
| The dispatcher as a whole | `DispatchWork`: workers, mounts, `queued`, `running`, `parked`, `retained` | [`layerfs-fuse/src/dispatch`](../../engine/crates/layerfs-fuse/src/dispatch) | Through the native serving assembly |
| Owner jobs per class | `OwnerWork`: `admitted`, `completed[6]`, `queue_wait_ns[6]`, `service_ns[6]`, `outstanding`, `queued`, `peak_queued`, maintenance jobs and rows | [`overlay/queue.rs`](https://github.com/Ephemeral-AI-Lab/layerfs/blob/2b4dc28a6d93aace6405a6baa5271e344b1cf5c2/core/crates/layerfs-daemon/src/overlay/queue.rs) | The six classes are Read, Mutation, Capture, Lifecycle, OperationRecord and Source ([`commands.rs`](https://github.com/Ephemeral-AI-Lab/layerfs/blob/2b4dc28a6d93aace6405a6baa5271e344b1cf5c2/core/crates/layerfs-daemon/src/overlay/commands.rs)) |
| SQL work per statement family | `StatementWork`: `executions`, `rows_returned`, `rows_changed`, `vm_steps`, `fullscan_steps`, `sorts`, `autoindex_rows`, `reprepares`, bytes, `elapsed_ns` | [`backing/metrics.rs`](../../engine/crates/layerfs-overlay/src/backing/metrics.rs) | Fourteen families (`StatementKind`); foreground and maintenance are separate in `OwnerWork`; each job's completion carries its own receipt |
| Query plans of the overlay | `explain_*` functions per family | [`layerfs-overlay/src`](../../engine/crates/layerfs-overlay/src) | Reached through owner commands that return plans |
| Stored rows and pages | `StoredCounts` | [`backing/accounting.rs`](../../engine/crates/layerfs-overlay/src/backing/accounting.rs) | Plateau and leak checks |
| Base demands on the Store | `StoreWork`: `object_batches`, `object_ids`, `length_batches`, `length_ids`, `serial_reservations` | [`store/open.rs`](https://github.com/Ephemeral-AI-Lab/layerfs/blob/2b4dc28a6d93aace6405a6baa5271e344b1cf5c2/core/crates/layerfs-daemon/src/store/open.rs) | A warm phase must show zero object demands |
| Store reader pool | `ReadServiceWork`: `readers`, `quarantined`, `waiting`, `leased`, `peak_outstanding`, `grants`, `queue_wait_ns`, `maximum_queue_wait_ns` | [`store/read_service.rs`](https://github.com/Ephemeral-AI-Lab/layerfs/blob/2b4dc28a6d93aace6405a6baa5271e344b1cf5c2/core/crates/layerfs-daemon/src/store/read_service.rs) | Reader contention and quarantine |
| Namespace construction in a Commit | `CapturedNamespaceWork`: rows, pages, `parent_points`, `base_lookups`, headers, values, `files_constructed`, record jobs | [`construction/outcome.rs`](../../engine/crates/layerfs-vfs/src/construction/outcome.rs) | In the Commit success or failure |
| Storage read and save path | `Diagnostics`: locate, pack reads and selections, reservations, publish, payload reads, locator and pack cache hits and evictions | [`source/counters.rs`](../../core/crates/layerfs-storage/src/read/source/counters.rs) | In the Commit outcome |
| Global Store SQL | `SqlWork`: statements, actual VM steps, transactions; on PostgreSQL also `round_trips`, `prepares`, `connects` | [`sqlite/connection.rs`](../../engine/crates/layerfs-persistence/src/backend/sqlite/session/connection.rs) | Separate from the overlay engine |
| Kernel queue of one connection | `waiting`, `max_background`, `congestion_threshold` | the mount's own entry under the fusectl filesystem | Read only your own connection. Nothing writes there except the product's own abort |

Existing count tests show the pattern for asserting work instead of time:
`job_cost`, `startup_cost`, `e2_startup_receipts` and `product_commit_cost` in
[`layerfs-daemon/tests`](../../engine/crates/layerfs-daemon/tests).

External observers that need no product change: a syscall count of the command
on native ext4, the mount table, and per-process state under `/proc`. If a
profiler is unavailable in the pinned image, say so; do not patch a dependency
to get one.

### 4. Triage: which group is this?

**Step 1. Split by phase.** Time mount, command, Commit, unmount and later
cleanup separately. Work on the phase that dominates.

**Step 2. Form the ratios** for that phase.

| Ratio | From | Normal | Points to |
| --- | --- | --- | --- |
| FUSE requests per syscall | `OpcodeWork` against a native syscall count | near the passthrough arm's ratio | group B |
| Owner jobs per FUSE request | `OwnerWork.completed` against `handoffs` | about 5 today | group C |
| Statements per owner job | `StatementWork.executions` against jobs | a few | group E |
| VM steps per returned or changed row | `StatementWork` | small and flat | group E |
| Wait against service per class | `queue_wait_ns` against `service_ns` | wait well below service | group D |
| Object demands per cold request | `StoreWork` against requests | about 1, zero when warm | group F |
| Owner jobs per captured row | Commit work against rows | about 31 today | group H |
| Maintenance rows during the phase | `OwnerWork` maintenance | zero in a quiet phase | group J |

**Step 3. Pick the group.**

| What you see | Group |
| --- | --- |
| The command is fast, the call is slow | A: fixed cost |
| More requests than passthrough | B: kernel request volume |
| Same requests, many jobs per request | C: per-request daemon cost |
| Counts normal, wait counters high | D: queueing |
| Few statements, many VM steps each | E: overlay database |
| Slow only on first touch | F: cold base reads |
| Many tiny writes | G: write path |
| Commit dominated by record jobs | H: construction |
| Commit dominated by save or publish | I: Store save |
| Slowness right after an earlier unmount | J: cleanup |
| Fine alone, slow beside another Workspace | K: concurrency |
| Nothing above explains it | L: environment; then CPU and copies |
| Per-unit work rises as size doubles | Section 6, before anything else |

### 5. Diagnostic groups

Each group lists what to count, how to tell causes apart, the direction to
take, what not to do, and the proofs that must still pass afterwards. Test
names are binaries in `layerfs-daemon/tests` unless stated.

#### A. Fixed cost per call: mount, unmount

Matters most for one Workspace per tool call.

- **Count.** Jobs and statements from Mount to Ready (`startup_cost`,
  `e2_startup_receipts`); Store demands during bind (a warm bind makes zero
  object demands but still pays a history read); jobs in Revoke and Close; the
  drain wait; maintenance rows after `Unmounted`.
- **Tell apart.** Bind cost that follows the size of the root is a scan and is
  a defect: bind is meant to be bounded. Unmount time that follows the number
  of lookups held is FORGET retirement. Time between `Unmounted` and `Gone` is
  cleanup and is reported separately, never charged to the reply.
- **Direction.** Keep the daemon, Store, readers, immutable cache and overlay
  alive across calls. Remove per-mount work that does not depend on the mount.
  Make unmount wait only for what it owns.
- **Do not.** Prefetch or materialize the tree at mount; recreate the overlay;
  hide cleanup inside the next call.
- **Context.** The experiment's passthrough floor was mount 17–20 ms and
  unmount 5–18 ms on an empty base.
- **Proofs.** `native_mount`, `native_mount_routes`, `mounted_cycles`,
  `mounted_drain`, `startup_cost`.

#### B. Kernel request volume

The cheapest request is one the kernel never sends.

- **Count.** `OpcodeWork` per opcode for the command, on a fresh mount and
  again on the same mount. Compare with the passthrough arm under the same
  profile and with native syscalls.
- **Tell apart.**
  - LOOKUP or GETATTR repeating for the same name within 60 s: an
    invalidation or a reply that carried no lifetime.
  - Many LOOKUPs that end `ENOENT`: no negative-entry caching.
  - READDIR calls far above entries divided by 64: one window per reply.
  - One GETATTR per directory change: the cost of kept permissions.
  - FLUSH and RELEASE per open: elision is not negotiated.
  - Everything repeats on each fresh mount: kernel caches start empty per
    connection. Only the daemon's own caches carry over.
- **Direction.** Negative entries, adaptive READDIRPLUS, FLUSH elision, wider
  directory replies. Each needs a coherence proof first. For Git, check that
  inode number, change time and modification time are identical across mounts:
  in the experiment a second-mount `git status` took 0.58 s when identity
  survived and 4.4 s when it did not.
- **Do not.** Lengthen a lifetime, drop permissions, or turn on kernel
  writeback for default mounts to cut requests (it is a per-mount opt-in). Do not treat lifetime expiry as correctness.
- **Current profile.** 60 s entry and attribute lifetime (`TTL = 60 s`),
  `FUSE_NO_OPEN_SUPPORT` on default mounts, plain `READDIR` with
  `FOPEN_KEEP_CACHE | FOPEN_CACHE_DIR` for directory caching (child `Entry`
  invalidations before parent `Inode`, `READDIR` `InodeMemo` + `SiblingGroup`
  priming; `FUSE_DO_READDIRPLUS | FUSE_READDIRPLUS_AUTO` off by default),
  24-byte `KernelReference` (`SPILL_FOLDERS` + `lookup_spill`), inline
  `<= 14 B` `FileNames`, shared 16 MiB `DecodedPages`, `Storage::load_kept`
  with body-verified `Hints::payload_prefix` and `Places::told_base_place`,
  PostgreSQL `locate_places` plus streamed `ctid` `visit_packs` (`AHEAD_PACKS`
  256, `AHEAD_BYTES` 8 MiB, `HEAD_BYTES` `policy::PACK_LIMIT`) and open-flight
  `extra_call_texts`, safe-Rust 64-bit SWAR `bytes_scan` (`Finder`/`FinderFold`,
  no `memchr` dependency), writeback off unless the mount opted in,
  `default_permissions`, background depth 1
  ([`reply.rs`](../../engine/crates/layerfs-fuse/src/request/reply.rs),
  [`mount.rs`](../../engine/crates/layerfs-fuse/src/mount.rs)).
  Changing it is an owner decision.
- **Proofs.** `native_coherence`, `native_mutation`, `native_mount`,
  `mounted_install`.

#### C. Per-request daemon cost

Same number of requests as passthrough, but each costs more.

- **Count.** Owner jobs per handoff, by class. `inline` against `handoffs`.
  Bytes copied per byte requested.
- **Tell apart.** A request that takes a source, reads facts, takes a read
  ticket and releases is four round trips before any byte moves. Each round
  trip is a submit, a wake of the owner thread and a wake back. The experiment
  measured one FUSE `fstat` round trip at 44 µs unpinned and 5 µs on one CPU
  (a warm smoke, not a record), so wake-up latency can exceed the work.
- **Direction.** Fewer round trips: combine acquisitions that always occur
  together into one job; answer from already held state; serve more inline.
  Known candidate: every READ window takes a Store reader even when its bytes
  are wholly local (recorded limit in R6).
- **Do not.** Add workers or receive loops to hide round trips. Do not hold
  the owner across a Store read.
- **Proofs.** `filesystem_port`, `fenced_port`, `native_jobs`, `job_cost`,
  `native_coherence`, `mounted_parking`.

#### D. Queueing and admission

Counts are normal but time is spent waiting.

- **Count.** `queue_wait_ns` against `service_ns` per class; `peak_queued`;
  a mount's `parked` and `queued`; reader `waiting` and
  `maximum_queue_wait_ns`; the connection's kernel `waiting`.
- **Tell apart.**
  - High owner wait with low service: one SQL owner thread serves every
    class. A Commit's jobs wait among filesystem requests with no priority.
  - `parked` at 16: the mount's admission is full; later requests wait in the
    kernel.
  - Reader `waiting` above zero: the fixed reader set is leased out.
  - Kernel `waiting` rising while the daemon is idle: background depth 1 is
    throttling readahead, not the daemon.
- **Direction.** Shorter jobs, fewer jobs, and an explicit ordering rule where
  a starved class is shown. Size the reader set from evidence.
- **Do not.** Raise a limit to make a wait disappear without naming the
  dependency that caused it. A wait is never turned into a retry.
- **Limits today.** Per namespace: 16 ordinary, 16 Source and 2 Lifecycle
  slots. Per mount: 16 admitted and 2 received.
  See [the owner](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/architecture/21-daemon-owner.md) and
  [queue scheduling](https://github.com/Ephemeral-AI-Lab/layerfs/blob/313b6ee4d570772375bcff05727fd0e277f8c039/docs/general/workspace-queue-scheduling.md).
- **Proofs.** `owner`, `install_slots`, `admission_future`,
  `mounted_concurrency`, `mounted_parking`, `finite_service`.

#### E. Overlay database

- **Count.** Rank statement families by `executions` and by `vm_steps` over
  the slow phase. The overlay records `vm_steps`, elapsed time, returned bytes
  and the plan counters only for jobs that run while its daemon serves a traced
  request; a kernel request outside one leaves its attempts, executions and
  rows. For its plan, use `EXPLAIN` with those counts.
- **Tell apart.**
  - Many executions, few steps each: the caller asks too often. This is a
    batching problem (groups C and H), not a SQL problem.
  - Few executions, many steps each: a plan problem. Continue below.
- **Plan and profile together.** Take the family's plan from its `explain_*`
  function and the runtime counters from the same run. Bad signs: a `SCAN`
  where a `SEARCH` on an index was expected, `USE TEMP B-TREE`, an automatic
  index, `OFFSET` paging, and non-zero `fullscan_steps`, `sorts`,
  `autoindex_rows` or `reprepares`.
- **Other checks.** VM steps per row must stay flat as tables grow. Begin and
  Commit counts should match job counts: one short transaction per job.
  Returned blob bytes show payload copied through SQL.
- **Direction.** A covering index or keyset cursor for a real plan defect;
  otherwise reduce the number of jobs.
- **Do not.** Replace SQLite-backed state with a private in-memory tree. Do
  not hold a transaction across a file, a command or a Commit. The overlay
  stays MEMORY / OFF / EXCLUSIVE.
- **Proofs.** The `layerfs-overlay` tests, `job_cost`, `completion_storage`,
  `indexed_operation_record`.

#### F. Cold base reads

Slow on first touch, fast afterwards.

- **Count.** `StoreWork` object and length demands per request; storage
  `Diagnostics` for pack reads, locate, locator and pack cache hits, misses
  and evictions; reader grants and wait.
- **Tell apart.** One demand per miss with neighbours missing separately is no
  coalescing. Evictions during a single command mean the cache allowance is
  too small for the working set. Demands on a warm repeat mean the cache key
  or authority differs, which is a defect.
- **Direction.** Group neighbouring misses into one bounded read plan;
  prefetch inside the same demand only where the format already stores
  objects together; keep identical objects shared across Workspaces.
- **Do not.** Credit warmth to a cold phase. Do not key the cache by path or
  branch name. Do not retry a failed read: a failed cold read ends its own
  request with `EIO`.
- **Proofs.** `store_read_service`, `cold_failure_scope`,
  `mounted_failure_scope`, `native_mount_routes`, the `layerfs-storage` tests.

#### G. Write path

- **Count.** WRITE requests against bytes written; Mutation jobs; payload
  statements and `PayloadWork`; `AllocationWork`.
- **Tell apart.** Writeback is off by default, so every `write(2)` on a
  default mount is one publishing job and one transaction (a writeback mount
  sends the kernel's write-out instead). Ten thousand 100-byte appends are ten
  thousand jobs. Bytes copied above bytes written point to partial-cell
  rewrite. Statement work that grows with file length for a fixed append is a
  scaling defect (section 6).
- **Direction.** Cheaper single mutation: fewer statements per write, no
  rewrite of unchanged cell bytes, fixed append tails.
- **Do not.** Enable kernel writeback on default mounts or acknowledge a
  write before it is published.
- **Proofs.** `native_mutation`, `native_coherence`, `edit_backing`, the
  `layerfs-vfs` write and truncate tests.

#### H. Commit: capture and namespace construction

The largest known cost.

- **Count.** `CapturedNamespaceWork`; owner jobs by class during the Commit,
  especially OperationRecord; statements; `product_commit_cost`.
- **Known today.**
  - A small Commit of 24 captured rows: 564 owner jobs, 485 of them record
    jobs, and 2,366 statements.
  - A large one of 672 rows: 21,182 jobs, 19,076 of them record jobs, and
    87,578 statements. That is about 31 jobs and 130 statements per row.
  - About 35 record point reads and 4 writes per changed row, each its own
    job. Roughly half answer "is this serial new" and "does this directory
    have a header".
  - A one-file update reads 70 to 86 inode pages in the sorted merge.
  - Base inode metadata is patched for every captured row with no compare
    first. A mode-only change goes through the changed-file constructor.
  - A directory moved across parents under a stored non-root directory lists
    the moved subtree once.
- **Direction.** One job that returns many sealed records; grouped point
  questions per window instead of per serial; skip rows whose metadata is
  unchanged. The first two change an interface between crates and need the
  owner.
- **Do not.** Walk the base; add a second construction producer; change the
  canonical format to carry a parent pointer without a ruling.
- **Proofs.** `captured_namespace`, `captured_commit`, `product_commit`,
  `mounted_commit`, `mounted_install`, `mounted_commit_failures`,
  `product_commit_cost`, and the Init proofs when shared Content code changes.

#### I. Commit: Store save, publication, install

- **Count.** Storage `Diagnostics` (reservations, publish, pack writes,
  forced seals); `SqlWork` statements, VM steps and transactions on the
  global Store; History statements; the install job.
- **Tell apart.** Save cost that follows unchanged content means
  deduplication is not reached before encoding. Repeated pack searches during
  publication show as locate counts above objects published. A contended
  Store writer is one exact `Busy`, never a wait.
- **Direction.** Lower save transaction and batch cost; avoid repeated pack
  searches; keep the Store open across Commits.
- **Do not.** Seal per file or per Commit; call any `fsync`-family function;
  add a retry on `Busy`.
- **Proofs.** `store_commit`, `product_commit`, the `layerfs-storage`,
  `layerfs-persistence` and `layerfs-history` tests.

#### J. Cleanup and reclamation

- **Count.** Maintenance jobs and rows; `StoredCounts` before and after;
  database pages; the cleanup state of a closed namespace.
- **Tell apart.** Maintenance rows rising during a foreground phase mean an
  earlier unmount's cleanup is competing with it. Counts that do not return
  to baseline after a cycle are a leak. Pages that grow across identical
  cycles are a plateau failure.
- **Direction.** Output-sized work in bounded turns (64 rows today), indexed
  ownership updates, no whole-state scan per record.
- **Do not.** Report cleanup as part of the unmount reply, or skip it to make
  a later call look faster.
- **Proofs.** `mounted_cycles`, `mounted_drain`, `native_custody`, the
  `layerfs-overlay` lifetime tests.

#### K. Concurrency across Workspaces and processes

- **Count.** Per-mount `completed` on each Workspace over the same interval;
  every owner class advancing; reader leases per Workspace; `peak_queued`.
- **Tell apart.** One Workspace's progress stopping while another runs is a
  shared wait: the owner thread, the reader set or the two receive loops. A
  Commit on A that slows B is owner contention; B must still advance.
- **Direction.** Keep jobs short; never hold a shared resource across a base
  read; make sure a parked request does not occupy a receive loop.
- **Do not.** Add a global lock. Do not claim a fairness share: none is
  declared.
- **Proofs.** `mounted_concurrency`, `mounted_parking`, `mounted_cycles`,
  `finite_service`, `install_slots`.

#### L. Environment and build

Rule these out before blaming the product.

- A debug build. Every functional test so far ran one; a timed run needs a
  release build with the repository ARM flags.
- Store, overlay or scratch under the repository bind mount instead of the
  container's own filesystem.
- Other containers on the shared VM. Declare interference; never interrupt
  another owner's containers.
- Cache state that was assumed. A VM-wide cache drop proves nothing about
  residency and touches other owners.
- CPU placement. Unpinned round trips cost several times pinned ones.

Only after groups A to L are excluded, look at CPU and copies inside one
request: allocations per request, boxed futures, buffer copies between SQLite,
the payload cell and the reply.

### 6. Detecting worse-than-linear scaling

Do this with counts. Timing on a shared VM is too noisy to show an exponent.

1. **Name the dimensions.** Base size, changed rows, number of operations,
   file length, fragmentation, Commit history, concurrent Workspaces, queued
   work, cleanup debt. The guide's table gives the letters.
2. **Double one, hold the rest.** Run at 1×, 2× and 4×. For each counter
   compute the growth factor per doubling.

   | Factor per doubling | Shape | Verdict |
   | --- | --- | --- |
   | about 1 | constant | good |
   | about 2 | linear | good if the dimension is the output |
   | slightly above 2 | n log n | acceptable for indexed work |
   | about 4 | quadratic | reject |

3. **Check per-unit work.** Statements per changed row, jobs per request and
   VM steps per row must stay flat as the count grows.
4. **Check the dimensions that should not matter.** Work for a fixed change
   must not move when the base or unrelated rows grow. R4 showed identical
   validation counts at 1,103 and 69,647 inodes, and identical statement work
   beside 128 and 4,096 unrelated rows.
5. **Check across time.** The cost of cycle 10 must equal cycle 2. A
   per-operation cost that grows with operations already done is quadratic in
   total.
6. **Read the plan and the runtime flags** as in group E.
7. **Use adversarial shapes.** One huge directory, a deep tree, many hard
   links, a heavily fragmented file, thousands of tiny appends, many small
   Commits, many Workspaces. A small friendly case hides the problem.
8. **Turn the finding into a test** that asserts equal or bounded counts at
   two sizes, as the existing cost tests do.

Patterns the guide rejects on sight: a whole-state scan after every FORGET or
RELEASE; rebuilding a growing value after every append; `OFFSET` paging; a
linear membership search per changed key; a base walk after each small change;
a retained layer per Commit.

### 7. Procedure

1. **Prepare.** Harness arms for `L`, `N` and `P`; a sealed Store of the
   fixture; the per-file residency check. These are harness code under
   layerfs-benchmark, not product code. Read the
   [core harness guide](https://github.com/Ephemeral-AI-Lab/layerfs-benchmark/blob/main/fs-bench-pro/AGENTS.md) and the
   [report template](../policy/benchmark_agent_report.md) before each run.
2. **Baseline.** Every cell once, labelled exploratory and ineligible.
3. **Triage.** Split each cell by phase. Rank by gap to passthrough and
   native, weighted by how often a tool call pays it.
4. **Diagnose the top cell.** Counts, ratios, group, then that group's steps.
5. **Write the cause sentence.** If it cannot be written with numbers, go
   back to step 4.
6. **Write the candidate list** before changing anything.
7. **Apply one candidate per commit.** Recount; rerun the group's proofs;
   take one timed sample at the new identity; keep or revert. Owner direction
   2026-10-09: several ranked candidates, each its own commit with its own
   predicted counter, may share one final proof and one sample at the tip of
   the batch, as the
   [benchmark instruction](#finding-the-cost-scaling-round-trips-and-one-ranked-batch) describes.
8. **Check scaling** on the changed path and add a count test.
9. **Record** what was kept, rejected and proposed.
10. **End when the list is exhausted.** Bring the measured gaps to the owner,
    who sets the targets. No numerical target is invented here.

### 8. Direction order when several apply

1. Fewer round trips (groups C and H).
2. Fewer requests (group B), each with its coherence proof.
3. Less waiting (groups D and K).
4. Fewer copies and smaller constants (groups E, F, G, I).
5. Lower fixed cost per call (groups A and J).

A dependency install followed by a Commit is dominated by the first. A walk of
a large tree is dominated by the second. Let the counts decide between them.

### 9. Current candidate list

Status at `2b4dc28a6`. Nothing here is built or selected.

| Candidate | Group | Evidence | Needs the owner |
| --- | --- | --- | --- |
| Batched sealed-record read | H | 19,076 of 21,182 Commit jobs are record point jobs | yes: crate interface |
| Grouped point questions in Content's streamed row source | H | about 16 "is new" and 11 "has header" questions per new inode | yes: crate interface |
| Answer "is new" and "has header" from sorted key windows inside the producer | H | estimated to halve record reads | no |
| Read-compare before patching base inode metadata | H | patched for every captured row | no |
| Sibling page reads in the sorted merge | H | 70–86 inode pages per one-file update | shared with Init: rerun Init proofs |
| Narrow the territory gate to a moved directory's own chain | H | R4 item 11 | no |
| Local READ without a Store reader | C | every READ window takes a read ticket | no, if the read contract is unchanged |
| Combine source, facts and release round trips | C | about 5 owner jobs per request | no |
| Status that waits for, or does not need, a Lifecycle slot | D | 297 of 310 samples had no engine fields under load | yes: control behaviour |
| Ordering between Commit jobs and filesystem jobs | D | 30,327 jobs admitted during one Commit | yes |
| Negative entries, adaptive READDIRPLUS, FLUSH elision | B | request reductions seen in the experiment | yes: negotiated profile |
| Wider READDIR replies | B | one 64-name window per reply | check the cookie contract first |
| Save transaction and batch cost; repeated pack searches | I | #313 candidates 1 and 4 | no |
| Partial-cell copies; cache-hit cost under concurrency | G, F | #313 candidates 2 and 3 | no |
| Parent pointer or ancestry evidence | H | cross-parent directory move lists a subtree | yes: canonical format, proposal only |

### 10. What to write down

**Cause sentence.**

```text
<phase> of <case> spends <count> <unit> because <mechanism>;
expected <count> from <model>. Evidence: <receipt>, <counter>.
```

**Candidate entry.**

```text
Candidate:      <one line>
Group:          <A–L>
Counter:        <which count must drop, from what to what>
Risk:           <what could break>
Proofs to keep: <test binaries>
Owner decision: <none | which contract>
Outcome:        <kept | rejected | proposed>, receipt <path>
```

Receipts are append-only under the stage's `checks/` directory. A failed
attempt keeps its name and is never relabelled. Every commit carries the
production LOC comparison.

### 11. What never counts as a fix

- More threads, receive loops or background depth, without the named
  dependency they relieve.
- A larger limit, a longer cache lifetime, or a longer timeout.
- A path that recognises a benchmark command.
- Dropping permissions, coherence, identity or a validation.
- A retry, a busy handler or a replay of a failed operation.
- A second route, a private mutable mirror, or a helper producer.
- Rerunning an unchanged case until it looks better.

### 12. References

- Rules: [optimization guide](#part-1-rules),
  [measurement workflow](../policy/agent-measurement-policy.md),
  [benchmark rules](../policy/benchmark_rules.md).
- Design: [FUSE contract](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/303/fuse.md),
  [FUSE optimization investigation](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/303/fuse-optimization-investigation.md)
  (research), [engine](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/303/daemon-sqlite.md),
  [cache design](https://github.com/Ephemeral-AI-Lab/layerfs/blob/9df2eabf674974ddf6ffe3643d9235158493f17b/docs/general/sandbox-cache-design.md).
- Architecture: [owner](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/architecture/21-daemon-owner.md),
  [request service](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/architecture/75-native-request-service.md),
  [mount session](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/architecture/76-native-mount-session.md),
  [mutation coherence](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/architecture/77-native-mutation-coherence.md),
  [namespace construction](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/architecture/78-captured-namespace-construction.md),
  [product Commit](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/architecture/79-product-commit.md),
  [Store Commit](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/architecture/65-store-commit-composition.md),
  [forced teardown](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/architecture/80-forced-teardown.md).
- Scenario matrix, cache classes and owner rulings:
  [proof plan](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/307/S8-PROOF-PLAN-20261008.md).
- Priorities and component candidates: issues
  [#314](https://github.com/Ephemeral-AI-Lab/layerfs/issues/314) and
  [#313](https://github.com/Ephemeral-AI-Lab/layerfs/issues/313).

## Part 3: The optimization iteration

The per-iteration checklist and the metrics each iteration reports, formerly the benchmark instruction.

How an agent runs one optimization iteration against the mounted product
(cluster two: FUSE, daemon, Workspace, overlay) and which numbers every
iteration must report. It was written from the R7 run
([ledger](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/307/checks/r7-optimization-20261009/LEDGER.md),
[second handoff](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/307/HANDOFF-R7-BEAT-A2-20261009-2.md)).

This document adds no rule and lifts none, with one exception stated where
it applies: the owner's direction of 2026-10-09 to rank the opportunities and
apply them as one batch per iteration. Cache state, setup reuse, budgets,
sampling and verdicts are governed by the root [AGENTS.md](../../AGENTS.md)
sections 1 to 3, the [measurement workflow](../policy/agent-measurement-policy.md), the
[benchmark rules](../policy/benchmark_rules.md) and the owning family contract; report
layout for a registered benchmark family is governed by the
[report template](../policy/benchmark_agent_report.md). The binding
performance-engineering rules are in the [optimization guide](#part-1-rules)
and the fuller procedure, counter groups and scaling checks in the
[optimization handbook](#part-2-procedure); this document is the short
per-iteration checklist with the exact receipt fields. Where this document
and one of those differ, they govern.

### The iteration rule

One iteration is one ranked batch of separately counted changes, one commit
per change, and one sample per affected cell at the tip of the batch.

1. **Start from a receipt, not from an idea.** Take the latest sample of the
   cell and fill the metrics table below per unit of work (per created file,
   per READ, per 4 KiB written, per directory entry).
2. **Model the cost from source.** For each kernel request of the command,
   list its owner jobs, each job's statements and transactions, each Store
   read and each thread hand-off, with file and line. The model is accepted
   only when its totals reproduce the receipt's counts; state any residual.
3. **State the cause as a count and predict the count after the change**
   before editing: "the command spends N of X per unit because …; expected M
   from a model in which …". Give the order of growth for files, bytes and
   mutations; a change that adds a term depending on any of them is refused.
4. **Change one batch, one commit per cause.** Owner direction 2026-10-09:
   do not spend one full proof and one sample per candidate. Build the batch
   as described under [one ranked batch](#finding-the-cost-scaling-round-trips-and-one-ranked-batch):
   every change in it has its own cause sentence, its own predicted counter
   and its own commit, so it can be judged and reverted alone. Record every
   design decision a change relies on and where it is documented.
5. **Prove it at the cheapest tier that can refute it.** Tests for the
   changed behaviour and for every check a removed step used to make, at the
   tier the [loop-time table](#loop-time-three-tiers) gives for each moment:
   the count tests and the touched test binaries at every stage commit, the
   changed packages' suites on host and the mounted binaries in Linux when an
   implementer hands the tree back, and once at the tip of the batch the four
   packages on host and in the pinned Linux image, Clippy with warnings denied
   on both, `fmt --check` and the boundary guard. Every test command has a
   wall limit of at most 120 s.
6. **Sample every cell once at every stage commit.** One sample per cell
   from a clean, sealed HEAD, into a fresh append-only receipt (about 2
   minutes for the 12 C cells). Each commit is its own identity. No best-of,
   no repeat of an unchanged identity. A failed, incomplete or unrun
   selection keeps its receipt and its verdict.
7. **Decide by counts first, change by change.** Keep a change when its
   predicted counter moved as predicted, the verifier passes, no gate below is broken and
   storage is not worse. Command time decides only when it moves by more than
   the measured one-sample spread (about 10 % in R7: identical code gave
   416.4 ms and 452.5 ms). If the counter did not move, the model was wrong:
   revert or explain, and record it either way.
8. **Record the iteration** in the campaign ledger: cause, change, commit,
   decisions used, checks with receipt names, the before/after table, the
   verdict, and what remains per unit of work.

Gates on every kept change:

- No scan, sort, automatic index or statement re-prepare on a request path.
- No resident container that grows with files, bytes, directories or
  mutations; state lives in indexed rows or in fixed-capacity caches.
- No limit, queue, buffer, cache lifetime, thread count or timeout raised as
  the fix.
- Permission checks, kernel writeback (off by default; state the arm when a
  mount opts in), persistence profile and public
  contracts unchanged.
- No retry or replay; one attempted operation.
- No path that recognises a benchmark command or its data.
- Storage (Store and overlay, logical and allocated) not worse for the cell.

### Metrics every iteration produces

All of these come from the sample receipt
(`<n>-<cell>-<class>-<arm>-sample-<commit>/sample/receipt.json`). Counted
intervals are recorded for the measured command and for the measured mount,
each with a before and an end snapshot. Report raw nanoseconds and bytes; add
per-unit values beside them.

#### Outcome

| Metric | Receipt field |
| --- | --- |
| Row status, verifier, custody, cleanup, completion gaps | `row_status`, `verification_status`, `custody_status`, `cleanup_status`, `completion_gaps` |
| Phase wall time: mount, command, output streams, unmount, cleanup, verifier, commit | `phases.<name>` |
| Priced command against its limit | `complete_command_ns`, `complete_command_wall_stop_ns` |
| Cache class and whether the measured phase demanded Store objects | `cache.class`, `cache.object_demands`, `cache.residency` |

#### Kernel requests

| Metric | Receipt field |
| --- | --- |
| Requests per FUSE opcode (39 counters) | `opcodes.by_opcode` |
| How requests ended: handed off, answered inline, refused, forget units, terminal, unadmitted | `opcodes.disposition` |

#### Dispatch and threads

| Metric | Receipt field |
| --- | --- |
| Received, admitted, completed, receive units, steps, wake-ups, parked, retained | `mount` |
| Workers configured, entered, live; queued, running, parked | `dispatch` |
| Receive loops configured, created, entered, exited, joined | `loops` |

A serial command should show one step per completed request and zero
wake-ups.

#### Owner jobs

| Metric | Receipt field |
| --- | --- |
| Jobs per class: Read, Mutation, Lifecycle, Source, Capture, OperationRecord | `completed` |
| Queue wait and service time, total and per class | `owner.queue_wait_ns`, `owner.service_ns`, and the per-class arrays the summary helper decodes |
| Admitted, outstanding, queued, peak queued | `owner` |
| Maintenance jobs, rows, time and bytes during the interval | `owner.maintenance_*` |
| Peak request bytes held; scheduler state bytes | `owner.peak_credited_bytes`, `owner.scheduler_bytes` |

#### SQL, per statement family

Families: Startup, Begin, Commit, Rollback, Workspace, Inode, DirectoryEntry,
Payload, Frontier, Capture, OperationRecord, Lease, Explain, Reclaim. Request
work is `sql_foreground`; background work is `sql_maintenance`.

| Metric | Field in each family record |
| --- | --- |
| Statements issued | `attempts` |
| Executions including trigger and cascade sub-programs | `executions` |
| SQLite VM steps | `vm_steps` |
| Elapsed time | the statement-work observation (decoded by the statements helper) |
| Rows returned; rows changed, direct and total | `rows_returned`, `direct_rows_changed`, `rows_changed` |
| Bytes bound and returned | `bound_bytes`, `returned_value_bytes`, `returned_blob_bytes` |
| Must be zero on a request path | `fullscan_steps`, `sorts`, `autoindex_rows`, `reprepares` |

Write transactions are the Commit family's `attempts`.

In the overlay's records, `vm_steps`, the elapsed time, the returned bytes and
the counters of the last row cover the jobs that ran while the daemon served a
traced request, and no others. Attempts, executions, rows and bound bytes cover
every job.

#### Store and immutable cache

| Metric | Receipt field |
| --- | --- |
| Reader grants, reader queue wait, peak outstanding | `reader` |
| Object batches and ids, length batches and ids, serial reservations | `store` |
| Cache hits, misses, evictions, upstream batches, authenticated bytes | `cache` (the counter block inside the interval) |

#### Payload

| Metric | Receipt field |
| --- | --- |
| Cells written, partial cells, input bytes | `payload_foreground.write_cells`, `partial_write_cells`, `write_input_bytes` |
| Bytes copied and zeroed for cells and read windows | `cell_copy_bytes`, `cell_zeroed_bytes`, `read_local_copy_bytes`, `read_window_zeroed_bytes` |

#### Disk admission, pages and stored rows

| Metric | Receipt field |
| --- | --- |
| Preallocation calls, bytes requested, refusals, file metadata observations | `allocation_work` |
| Overlay logical, allocated and reserved-tail bytes | `allocation_state` |
| Database pages, free pages | `pages` |
| Rows per table kind (inodes, names, payload cells and bytes, custody, orphans, records, reply tickets) | `stored_counts` |

#### Storage and memory

| Metric | Receipt field |
| --- | --- |
| Store logical and allocated bytes | `observations.store_logical_bytes`, `store_allocated_bytes` |
| Overlay logical and allocated bytes | `observations.overlay_logical_bytes`, `overlay_allocated_bytes` |
| Daemon peak resident memory | `observations.daemon_vmhwm_bytes` |

Overlay allocated bytes include a fixed 256 MiB reservation past the end of
the file; compare logical bytes for growth and allocated bytes for the
storage verdict.

#### Derived values

- Every count divided by the unit of work, and jobs per request, statements
  per job, VM steps per statement.
- Time outside the owner: command time minus owner queue wait minus owner
  service, per request.
- Time per statement and per VM step, per family.
- Ratio to the target and, once a passthrough-arm sample of the same cell
  exists, ratio to that floor.

### The iteration report

One before/after table per sampled cell, in the ledger. Keep both counts and
times in it: a count without its time misleads (in R7, 45 % fewer statements
bought 18 µs because the cheap ones went).

| Measure | Before `<receipt> at <commit>` | After `<receipt> at <commit>` | Change |
| --- | ---: | ---: | ---: |
| Row / verifier | | | |
| Command ns; ratio to target | | | |
| Mount / unmount ns | | | |
| Requests, by opcode | | | |
| Owner jobs, by class | | | |
| Write transactions | | | |
| Statements / executions / VM steps | | | |
| Owner service ns / queue wait ns | | | |
| Command minus owner wait and service | | | |
| Wake-ups; steps per completed request | | | |
| Reader grants; Store batches | | | |
| Maintenance jobs during the command | | | |
| Scans / sorts / auto-indexes / re-prepares | 0 | 0 | 0 |
| Store logical / allocated bytes | | | |
| Overlay logical / allocated bytes | | | |
| Daemon peak resident memory | | | |

Below the table: the verdict (kept, reverted, or kept on counts with the time
not confirmed), the cause and the predicted count restated against the
result, the remaining cost per unit of work, and anything the sample did not
establish.

### Loop time: three tiers

Run the smallest tier that can refute the edit just made. Wall times are from
the R7 receipts (`330-links-*`, `331-links-*`, samples 580 to 591 and 652 to
703) and one run of the count tier on 2026-10-09; they are upper bounds per
binary summed, on this host.

| Tier | When | What runs | Wall |
| --- | --- | --- | ---: |
| Count | after every edit, and as the whole check of a stage commit | `check` of the edited package; the exact-count binaries; the test binaries the edit touches, by name | 9 s for the six binaries with nothing to rebuild, plus the compile of the edit |
| Sample | at every stage commit | seal, release build, one sample of every cell | about 2 minutes for the 12 C cells (652 to 703: 16:55:19 to 16:57:10), plus the release build after a product change |
| Hand-back | once per implementer assignment, before the tree changes hands | host suite of each package whose source changed; in Linux only what the host cannot run; `fmt --check` | 2 to 4 minutes |
| Gate | once per batch, at its tip | four packages on host and in Linux, Clippy on both, `fmt --check`, guard | about 10 minutes |

**The fast path (owner direction of 2026-10-09, decision L4-4 of the R7
ledger).** The first change of the fourth R7 lead ran about 90 minutes with no
sample: one implementer chained five stages, each stage ran both full daemon
suites (about 110 s on host and 145 s in Linux), and exact counts pinned in
unrelated test files were restaged over several attempts per stage. From that:

- A stage commit needs the count tier only. The count test decides whether the
  edit did what was predicted; the sample that follows, with each cell's
  verifier, is the second check. Full suites wait for the hand-back.
- Sample every cell at every stage commit. The sample is the cheapest
  end-to-end check there is and shows a regression in a cell the stage was not
  aimed at. Each commit is its own identity, so this is not resampling; a tip
  that was already sampled is not sampled again after the gate.
- One stage per assignment. An implementer hands the tree back clean after
  each stage commit; the lead samples, then decides whether the next stage is
  still worth its predicted saving.
- Order rows by risk as well as by saving. A row that removes statements and
  keeps semantics needs no new test and goes first. A row that changes
  accounting, custody or schema needs new tests and goes later, one at a time.
- Keep exact counts in one cost-test file per operation. A behaviour test that
  pins a statement or job count in passing breaks on every optimization of
  that path; when such a pin blocks a stage, change it to assert the behaviour.
- Write a receipt for the passing run and for a real failure, not for every
  intermediate attempt at a restaged number.
- Do not drop the mounted concurrency, forced-unmount, parking and install-race
  binaries. The cells are single-Workspace serial commands, so the verifier
  cannot see a break under concurrent callers, a second Workspace or unmount
  custody. They run at the hand-back and the gate, not at every stage.

**Count tier (about 30 s).** The receipt's per-request statements,
executions, transactions and jobs are reproduced in-process, with no mount,
no container and no release build, by tests that assert the exact numbers:
overlay `costs`, `compound`, `transactions`, `native_visit_fence`; workspace
`native_visit_cost` (the five jobs of one created file, family by family);
daemon `job_cost`. A predicted count is therefore checked here, seconds after
the edit, and the sample only confirms it.

```bash
RX_ONLY=costs,compound,transactions,native_visit_fence,native_visit_cost,job_cost \
  python3 -B target/rx-suite.py host <summary-file> layerfs-overlay layerfs-vfs layerfs-daemon
```

Restage a count test with the true new number in the same commit; never
loosen it to a range. If the path being changed has no such test, write it
first (two sizes, equal per-unit `DatabaseWork`): it is the fast loop for
every later edit of that path.

**Hand-back tier (2 to 4 minutes).** What each piece costs:

| Piece | Binaries | Test time | Wall |
| --- | ---: | ---: | ---: |
| overlay, host | 26 | 12.3 s | ≤ 49 s |
| workspace, host | 27 | 13.1 s | ≤ 63 s |
| daemon, host | 58 | 37.6 s | ≤ 162 s |
| daemon, Linux, all | 58 | 81.0 s | ≤ 151 s |
| daemon, Linux, the 21 binaries that run nothing on host | 21 | | ≤ 84 s |
| overlay, Linux | 26 | 5.5 s | ≤ 34 s |
| fuse, Linux | 4 | 0.2 s | ≤ 6 s |

- Most of the wall is per-binary start (lock, container, process), not
  tests: 70 of 151 s for the daemon in Linux, 124 of 162 s on host. Select
  binaries by name; do not run a package to reach one test.
- 21 daemon binaries run zero tests on host and are the only mounted
  coverage: `forced_producers`, `forced_smoke`, `forced_unavailable`,
  `forced_unmount`, `mounted_commit`, `mounted_commit_failures`,
  `mounted_concurrency`, `mounted_cycles`, `mounted_drain`,
  `mounted_failure_scope`, `mounted_fusectl`, `mounted_install`,
  `mounted_links`, `mounted_parking`, `native_application`,
  `native_coherence`, `native_custody`, `native_mount`,
  `native_mount_routes`, `native_mutation`, `observed_application`. Run
  these in Linux (pass the list as `RX_ONLY`) and the other 37 on host; the
  two full daemon suites then overlap on nothing that matters at this tier.
- A typical overlay-plus-workspace commit is 49 + 63 + 84 s. A commit that
  touches only one request path needs its package on host plus the mounted
  binaries that exercise that path.
- The slow binaries are `mounted_drain` 21 s, `mounted_concurrency` 13 s,
  `complete_installed_roots` 12 s, `mounted_install` 7 s; the next eight are
  3 to 5 s each. `complete_installed_roots` fails on both sides for a reason
  unrelated to this work, and `host_handoff` (host) and `shared_processes`
  (Linux) likewise: they belong to the gate, where a change in how they fail
  is seen, not to this tier.
- Before changing a constant or a count, search the tests for it and restage
  them in the same commit. In R7 a changed receive-loop count broke eight
  test binaries and a moved reply ticket three, each found one suite run at
  a time.
- Run `fmt` before the suites. Build with `--no-run` first.

**Gate (about 10 minutes).** The run walls above sum to 465 s; fuse on host,
workspace in Linux, the two test builds and Clippy (16 to 18 s for four
packages in Linux) were not timed separately and make up the rest. The
link-count fix ran the daemon host suite three times and the workspace suite
twice for one change: more than six minutes of repeated full runs (2 × 162 s
and 63 s) where the count and hand-back tiers would have caught each restaged
assertion.

**Sample.** One release build serves every cell at that HEAD
(`r7-iterate-all.sh <n> [cells]`). What makes a sample step repeat: a HEAD
that is not clean (so no implementer may be mid-edit), sample containers
retained from failed rows still holding idle daemons, a lock held by another
agent (export `R4_LOCK_WAIT`), and a stale test binary served by Docker after
a small edit (`touch` the file, rebuild, next attempt number).

No tier replaces the one above it, and none lifts the 120 s ceiling on a
test command.

### Finding the cost: scaling, round trips and one ranked batch

All of this is read from one existing receipt and from tests that take
seconds. It needs no new sample.

#### The round-trip ladder

Write one row per level, per unit of work, with the floor beside it. Example:
C01, receipt 579, per created file.

| Level | Per file | Floor | Receipt field |
| --- | ---: | --- | --- |
| Kernel requests | 5 | the requests the kernel must send for the command's system calls; a passthrough-arm sample of the cell shows them | `opcodes.by_opcode` |
| Thread hand-offs | 0 | 0 for a serial caller | `mount`: wake-ups, steps minus completed |
| Owner jobs | 5 | at most 1 per request that needs the database; 0 for one answerable from validated memory | `completed` |
| Write transactions | 3 | 1 per request that mutates; 0 per read | Commit `attempts` |
| Statements | 48 | one per row the operation must read or write; list the rows | `attempts` |
| Executions | 61 | statements plus the triggers that are required | `executions` |
| VM steps | 2,722 | the opcode count of each plan (`EXPLAIN`) with no loop | `vm_steps` |
| Reader grants, Store batches | 0 | 0 on a resident path; 1 batch per request on a cold one | `reader`, `store` |
| Bytes copied per byte written or read | | 1 | `payload_foreground` |

A level above its floor is a round-trip candidate. Its size is the excess
count times the unit cost of that level. Unit costs from the same receipt
(re-derive them from the current one):

| One | Costs |
| --- | ---: |
| request, outside the owner | 49 µs (243 µs over 5 requests) |
| owner job, service | 35 µs on average |
| write transaction, the COMMIT alone | 10.8 µs |
| statement | 3.0 µs on average; custody 4.2 µs, fence 3.0 µs |
| VM step | 53 ns |

One removed request is worth about a job plus 49 µs, or 28 average
statements. That is why the [handbook's direction order](#8-direction-order-when-several-apply)
starts with round trips and requests.

#### The scaling factor

A bad factor is a per-unit count that depends on something other than the
unit. Three checks, cheapest first.

1. **Ratios inside one receipt** that should be constants:

   | Ratio | Bad when | Meaning |
   | --- | --- | --- |
   | `vm_steps` ÷ `executions`, per family | far above the plan's opcode count | a loop over rows inside one statement |
   | `rows_returned` ÷ `attempts` on a point read | above 1 | a range where a key was meant |
   | `fullscan_steps`, `sorts`, `autoindex_rows`, `reprepares` | not 0 | a scan, a sort, a missing index, a statement compiled again |
   | `executions` − `attempts` | grows per unit | trigger or cascade work per row |
   | `cell_copy_bytes` ÷ `write_input_bytes`; `read_local_copy_bytes` ÷ bytes read | above 1 beyond one cell at each edge | copy amplification: cost follows the window or the file, not the edit |
   | `store.object_ids` ÷ `object_batches` | about 1 with many batches | point reads where a batch was possible |
   | reader grants ÷ requests | above 1 | one request re-entering the Store |
   | cache `evictions` during the command | not 0 | the working set exceeds a fixed cache; cost becomes a function of total size |
   | `owner.peak_queued`, maintenance rows, per unit | grows with units | a queue or a debt that builds |
   | `pages` growth ÷ bytes written | above the row format's ratio | page overhead (a 4 KiB cell is 1.14 pages today) |
   | `daemon_vmhwm_bytes` between two cells of one family | grows with units | a resident container |

2. **Two cells that differ in one dimension**, or the same cell's counts
   divided by its units: the per-unit columns must be equal. Any counter
   that is not proportional to the units is either a fixed cost (it does not
   move) or a scaling defect (it moves faster).
3. **A two-size test in-process.** Run the operation at N and 4N, and again
   beside 1× and 16× unrelated rows, and at cycle 2 and cycle 10; assert
   equal `DatabaseWork` per unit. The patterns to copy:
   `the_five_jobs_of_one_created_file_cost_exactly_this_at_any_directory_size`
   in workspace `native_visit_cost` and
   `a_fixed_small_change_costs_the_same_counted_work_as_the_base_grows` in
   daemon `captured_commit`. The
   [handbook, section 6](#6-detecting-worse-than-linear-scaling)
   gives the growth-factor table and the adversarial shapes.

Timing never shows an exponent here; one-sample spread is about 10 %.

#### The opportunity list

Fill the ladder and the ratios for every sampled cell in one pass, then list
every excess, not only the largest. One row per opportunity:

| Field | Content |
| --- | --- |
| Level and excess | "2 of 3 write transactions per file", "13 trigger runs per file" |
| Unit cost | measured, from the family or class time of this receipt |
| Predicted saving per unit | excess × unit cost |
| Cells and saved time | units of each affected cell × saving, and that as a share of the cell's gap to its target |
| Proving counter | the receipt field and the value it will have |
| Order of growth | unchanged, or the term removed |
| Decisions needed | none, a design note, or the owner |
| Scope | crates and files; tests that assert the old count |

Rank by saved time as a share of the gap, summed over cells, and break ties
towards the smaller scope. Use the measured time of the family, not the
statement count: in R7 the diet removed 40 of 88 statements per file and
bought 18 µs, because the cheap ones went, while custody held 37.5 µs in 9
statements. Check the list against the gap before starting: on C01 the time
outside the owner alone (243 µs a file) exceeds the target (183 µs), so no
ranking of database work reaches it and the first rows must be requests and
per-request cost.

Source models are the slow part (15 to 30 minutes each in R7). Start one
read-only agent per request family at the beginning of the iteration, in
parallel, each required to reproduce the receipt's counts exactly; the list
is written when they return, once.

#### One batch

Take rows from the top of the list into one batch while all of these hold:

- Each row has its own proving counter, in a different family, class or
  level from the others, predicted before editing. One sample then judges
  every row.
- Each row is its own commit and reverts alone. Two rows that edit the same
  statement or the same contract are one row.
- Rows that need an owner decision or change a public contract wait for it
  in a later batch.
- Commits go bottom-up by crate (overlay, workspace, fuse, daemon), each
  passing the count tier and followed by one sample of every cell, so the
  batch can be cut at any commit.
- One writer per crate at a time, one stage per assignment; research agents
  read with `git show <commit>:<path>` meanwhile.

Then: the hand-back tier when an implementer returns the tree, the gate once
at the tip, and one before/after table per cell with one line per row of the
batch (predicted counter, observed counter).

Reading the result:

- A row whose counter did not move as predicted had a wrong model: revert
  that commit alone, and record it. Its count test already said so at the
  count tier if one existed.
- Counts right and time better by more than the spread: keep the batch. The
  time belongs to the batch; do not divide it between rows.
- Counts right and time worse: the per-stage samples already show which
  commit moved it; revert that commit alone.

Five rows cost about five count tiers, five sample sets of about 2 minutes,
the hand-back tiers and one gate (about 30 minutes of checks) instead of five
gates and five sample sets (about 60).

### Root-cause analysis of a time

Work down this tree and stop at the first branch that holds most of the
time. Every number is in the receipt; the summary helper prints the first
two levels.

```
command time
├── owner queue wait                       owner.queue_wait_ns
│     per class wait against per class service; owner.peak_queued;
│     mount wake-ups; steps above completed; maintenance jobs in the
│     interval; reader queue wait
├── owner service                          owner.service_ns
│   ├── statements, per family             time, attempts, executions, vm_steps
│   │     time ÷ vm_steps high  → not SQL work: journal and pager (COMMIT is
│   │                             3 steps and 10.8 µs), page allocation
│   │                             (pages, allocation_work), blob bytes
│   │     vm_steps ÷ executions high → the plan: EXPLAIN, cursors, loops
│   │     executions − attempts high → triggers: which, and what each maintains
│   └── service minus statement time       encoding, validation, copies
│         (payload_foreground), Store reads inside the job (store, cache)
└── outside the owner                      command − wait − service
      requests × per-request cost: receive, decode, reply, kernel and
      client time. Not divided further by the receipt.
```

1. **Place it.** Phase first (`phases`: mount, command, unmount), then the
   three branches, per unit. C01 at 579: 420.5 ms = service 175 + wait 2 +
   outside 243. The largest branch is the subject; the others are not.
2. **Fixed or per unit.** A count that is the same in a small and a large
   cell is fixed cost (group A of the handbook); only the rest scales.
3. **Write the cause as a count**, as in step 3 of the iteration rule, and
   name the one counter that would be different if the cause were something
   else.
4. **Refute it with the cheapest check that can fail**, in this order:
   `EXPLAIN` and `EXPLAIN QUERY PLAN` on the real schema; a count test at
   two sizes; the source model reproducing the receipt; a sample. A check
   that cannot come out against the hypothesis is not a check.
5. **Confirm by prediction.** The change is the proof only if the predicted
   counter moved by the predicted amount and the total moved with it.

Traps met in R7:

- **Time moves between branches.** Step 9 took queue wait from 31.0 ms to
  1.8 ms and "outside" rose by 9.7 ms: the close job's time went from
  waiting in the queue to running before the next request was read. Step 5
  cut wait by 66.5 ms while "outside" rose by 98.2 ms. Judge the command
  total and all three branches together.
- **A count is not a time.** See the diet above. Rank and predict in
  microseconds.
- **"The database is slow"** when 58 % of the command is outside the owner.
- **Same counts, different time, under 10 %:** noise. Do not resample.
- **Same counts, different time, over 10 %:** the environment or the cache
  state, not the code. Check `cache.object_demands` and cache misses (the
  phase paid cold reads), `owner.maintenance_*` and `sql_maintenance`
  (cleanup from the warm-up still running), `allocation_work`
  (preallocation inside the phase), and other containers on the host.
- **A FAIL or NOT_RUN row has no performance number.** A FAIL's differences
  are in `sample/runtime.events.artifacts/*-verify.stdout`; a NOT_RUN's
  reason is in `sample/cache.stdout`. Fix the cause in the product or
  report the row; its timing is not evidence.
- **Allocated bytes are not growth.** The overlay's 256 MiB reservation is
  disk reserved past the end of the file, not memory and not data written.
- **"Outside" is one number.** Until per-thread CPU time and a
  passthrough-arm sample exist, say that it is undivided; do not assign it
  to the kernel or to the daemon.

### What the receipt does not yet contain

Until these exist, say so in the report instead of inferring them.

- Per-thread CPU time and context switches of the daemon around the measured
  command. Without them, time outside the owner is one undivided number.
- A passthrough-arm sample of each cell in the same harness, as the floor.
- Job time per opcode (today only per class), and pages written per commit.
- Trigger work separated from the statement that fired it (today only
  executions minus statements).
- The Commit phase, concurrent clients, and a 1×/2×/4× size series.

### What the metrics do not replace

They show where the cost is, not why. Each kept step in R7 needed the source
model of step 2; the report confirms or refutes that model. They also cover
only what was sampled: a change tuned on a serial command says nothing about
concurrent clients, Commit, or a cell that did not run.

### Helpers

`target/r7-summary.py <receipt.json>` prints the outcome, request, job,
statement, Store and storage rows; `target/r7-statements.py
<receipt.json>` prints per-family statements, executions, VM steps and time.
`target/rx-suite.py host|linux <summary-file> <package>...` builds once
and runs each test binary once under its own wall limit; `RX_ONLY=a,b,c`
restricts both the build and the run to the named integration-test binaries.
`target/r7-iterate-all.sh <first-receipt-number> [cells]` samples the
named cells from one build. All are in the git-ignored `target`
directory and are lost if it is cleaned. The array positions they decode are pinned to the product's
diagnostics source (`engine/crates/layerfs-overlay/src/backing/metrics.rs`
and the request accounting in `engine/crates/layerfs-fuse`); a changed family or
opcode list must be updated in the helper, which warns when the lengths
differ.
