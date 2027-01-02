# Diagnostics

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

Read-only audits of a [Store](README.md): one pinned snapshot, streamed observations, and engine checks, with no migration, checkpoint, repair or lane.

| | |
| --- | --- |
| Source | [`diagnostic/`](../../../../engine/crates/layerfs-persistence/src/diagnostic), [`diagnostic/schema.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/diagnostic/schema.rs), [`diagnostic/schema.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/diagnostic/schema.rs), [`live_objects.sql`](../../../../engine/crates/layerfs-persistence/sql/postgresql/schema/live_objects.sql) |

## Observations

```text
 caller (engine audit)
   Options { quick, deadline, cancelled }
   observer: FnMut(Observation)          <- streamed, caller keeps findings
        |
        v
 SqliteHandles::open_diagnostic(path)    PostgresHandles::open_diagnostic*
   .diagnose(options, observer)            .diagnose(options, observer)
        |  open failed?                         |
        v                                       v
 sqlite_structure(path, ..)               online physical checks
```

| Part | Meaning | Source |
| --- | --- | --- |
| `Observation { id, outcome, message, object, label, update }` | One stage, such as `store.snapshot`, `store.identity`, `store.schema`, `store.database.structure`, `store.history.lineage` or `store.ordinal_blocks`; messages never carry credentials | [`observation.rs`](../../../../engine/crates/layerfs-persistence/src/diagnostic/observation.rs) |
| `Outcome` | `Pass`, `Fail` (a concrete inconsistency), `Skipped` (excluded on purpose), `Unknown` (coverage not established); unsupported coverage is never a pass | same |
| `Options.quick` | Skip exhaustive pack, canonical object and namespace or content reads | same |
| `Options.deadline`, `cancelled` | Checked at SQL interruption and bounded readers; expiry leaves coverage incomplete, never a corruption verdict. When SQLite has either set, or a pinned PostgreSQL audit has a cancellation flag and sink, a watcher thread is admitted before the SQL it guards runs: one the OS refuses is `Refused { status: "Capacity" }` and that SQL does not run | same |
| `Resolver` | Bounded host resolution supplied by the control layer for PostgreSQL | same |

A SQLite audit runs in the kernel that holds the file. The control
[doctor](../../control/doctor/README.md) uses the worker's `store.diagnose`
schema cut for a SQLite Store on another machine. That cut reads identity,
schema and bounded admission views. Data scans use the engine audit.

## SQLite audit

SQLite clears an interrupt delivered between statements when the next
statement starts. During an audit, supplemental structure check or scratch
scan, the [watcher](../../../../engine/crates/layerfs-persistence/src/diagnostic/observation.rs)
continues to interrupt at 20 ms intervals after cancellation or deadline
expiry until the guarded work ends. Finishing the work wakes the watcher.
For a shared Store connection the read transaction owns the watcher and
joins it before commit, rollback or connection reuse.

```text
 audit: one read transaction on the original file, including WAL
   Store scope, physical:
     integrity_check(100) | quick_check(100) --> store.database.structure
     foreign_key_check (streamed)            --> store.database.foreign_keys
   catalog id, binding and incarnation      --> store.identity
   shipped schema and storage classes       --> store.schema, store.database.types
   history and lineage                      --> store.history.*
   content and head attribution              --> store.objects.*
 watcher (admitted first): deadline or cancel -> interrupt; joined
```

| Rule | Source |
| --- | --- |
| The pinned transaction includes committed WAL frames; a long audit keeps them in the log. | [`run.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/diagnostic/run.rs) |
| `open_diagnostic` never changes journal or checkpoint settings and never migrates. | [`sqlite.rs`](../../../../engine/crates/layerfs-persistence/src/config/sqlite.rs) |
| Saved schema text and every actual schema object are compared with the shipped format in the same transaction, so rewriting the saved definition after dropping a trigger does not pass. | [`diagnostic/schema.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/diagnostic/schema.rs) |
| `quick_check` excludes uniqueness and index/table equivalence; engine output is capped at 100 messages, and reaching the cap is `Unknown` coverage. | [`run.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/diagnostic/run.rs) |

Beside the audit, the doctor reads two bounded admission views on the same
diagnostic open, each in its own read transaction: `diagnostic_mounts` (the
live mount holders, `state <> 'done'`) and `diagnostic_done_audit` (one
page of the retained operator-audit rows, oldest first). Neither changes an
intent; a failed read is `Unknown`, never a release.

## Structural fallback

If the Store cannot open for verification, `sqlite_structure`
opens the file `READ_ONLY` under the Store open rule (with no `-shm` beside
it, one nonblocking lane admission protects its first read; a held lane
leaves coverage incomplete. With neither `-shm` nor `-wal` it opens
`READ_WRITE` but `query_only` and closes under the lane, so it leaves no
sidecar behind. See [SQLite: Session](sqlite.md#session)),
with `query_only`,
`busy_timeout=0`, and runs
`integrity_check(100)` or `quick_check(100)` in one transaction. It is a
separate observation, not the logical audit's snapshot, and it clears
nothing. Only `SQLITE_CORRUPT`, `SQLITE_NOTADB` or non-`ok` check rows
confirm a structural failure; busy, permission, I/O, a missing file or an
unknown application schema do not. With a deadline or a cancel flag its
watcher is admitted before the check's SQL: one the OS refuses is
`Refused { status: "Capacity" }`, the check refused and no structural
finding. A clean result says nothing about schema,
authority, objects or history
([`structure.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/diagnostic/structure.rs)).

## PostgreSQL audit

```text
 connection(selection, resolver, options)          preflight session
   hosts in configured order; each resolved address; Unix/TCP fallback;
   TLS by the configured policy and system trust     store.connection.*
   no overall deadline? one 10 s admission budget for both sessions
 open_diagnostic_admitted                          pinned session
   REPEATABLE READ READ ONLY; snapshot fingerprint   store.snapshot
   full Store audit, one savepoint per relation:
     verify_heapam / bt_index_check                  store.database.relations
   schema, catalog id, binding, incarnation again    store.schema/.identity
   live required objects vs normalized signatures    store.schema.objects
   inventory, decoders and live head attribution     store.history.*, ...
```

| Rule | Source |
| --- | --- |
| Authentication, database or schema access and a wrong saved binding are access or authority failures; dependent coverage is blocked and no corruption is inferred. The second open validates the saved identity again. | [`run.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/diagnostic/run.rs) |
| Admission compares the saved schema source and column definition with shipped constants on the server, from permission-independent catalogs; nothing unbounded is returned to the client to compare. | [`diagnostic/schema.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/diagnostic/schema.rs) |
| Required constraints, indexes, triggers, the trigger function and the ancestor-list functions are compared on the server in one `unnest` round trip with 220 normalized signatures from the shipped DDL; extra indexes are allowed; a different deparse on another server major is `Unknown`, not corruption. Nothing is created to do this. | [`contract.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/diagnostic/contract.rs), [`expected.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/diagnostic/expected.rs) |
| Heap tables, materialized views and sequences get `verify_heapam(check_toast, skip=none)`; ready, valid B-tree indexes get `bt_index_check(heapallindexed)`. Other relations are `Unknown` without a call. | [`run.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/diagnostic/run.rs) |
| Missing amcheck, a missing signature or denied execution is `Unknown`; SQLSTATE `XX001`/`XX002` or returned heap rows are a `Fail` for that relation. amcheck is never installed, `bt_index_parent_check` never called, offline checksums never claimed. Heap output is capped at 100 rows. | same |
| Randomized multi-host admission is refused rather than changing the saved selection's meaning. | [`driver.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/driver.rs) |
| During connection preflight, the driver reads the caller’s borrowed cancellation flag while preparing and executing each query. It checks at intervals of up to 20 ms without a relay thread. | [`connection.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/diagnostic/connection.rs) |
| For pinned sessions, cancellation is carried by a scoped, joined watcher that is admitted before the audited body runs: a thread the OS refuses is `Capacity`, and no check runs. The exporting session and its readers share up to 750 ms for server cancellation and `ROLLBACK`, and unacknowledged release leaves coverage incomplete. Nothing is replayed. | [`driver.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/driver.rs), [`run.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/diagnostic/run.rs) |

Opening validation owns the private session. Project diagnosis and verification
start the relay only after entering the session turn. These paths retain a
relay because the public stop flag is borrowed, while the driver and exported
snapshot readers share an owned flag. Dropping the sole completion sender
wakes the relay even on unwind. Readers and relay join before the next
turn. A stop before polling a SQL future rolls back without sending a cancel
request. A confirmed rollback permits reuse in that case. Once a cancel may
have been sent on another socket, even a confirmed rollback cannot establish
that the cancel arrived. That session stays quarantined, as does a session with
uncertain cleanup. A later check needs an explicitly opened fresh handle.
Nothing automatically reconnects. Reader shutdown remains independent.

Reads already admitted in the pinned transaction can stay valid after access
is revoked; a later denied read leaves coverage incomplete. Losing the backend
during a check is a provider failure, never invented corruption. Reports omit
passwords, credential-bearing URLs and raw driver parameters.

The doctor's machine reach check uses a separate read-only connection to
report missing privileges before checking the Store binding, because
`information_schema.tables` filters out relations the role cannot access.
Query deadline and connection closure are reported separately from SQLSTATE
errors. See [`access.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/server/access.rs).

## One project's data

Full Store verification checks that a Layer's effective root differs from its
source Commit only in regular-file and symlink mtimes. The structural phase
checks source Commit and Branch identities, stack membership, and the
visibility serial a Layer inherits from its source.
[`diagnostic/check/history.rs`](../../../../engine/crates/layerfs-persistence/src/diagnostic/check/history.rs)

`SqliteHandles::diagnose_project` and `PostgresHandles::diagnose_project`
check one project in one read view (a SQLite
read transaction; a PostgreSQL REPEATABLE READ READ ONLY view after the
same admission), writing nothing to the Store
([`project.rs`](../../../../engine/crates/layerfs-persistence/src/diagnostic/check/project.rs)).

```text
 the live layer_stack row by id (not retired)     missing -> Fail
 heads: main's head Layer, each live Branch's head Commit (else base Layer)
   -> scratch heads(root, label)                  missing/foreign -> Fail
 for each distinct root (progress done/total trees):
   qualify_root(root, stack scope, profile)       --> Fail | Unknown
   closure over references from the root, visited set in scratch:
     locate (absent -> Fail "missing"), Reader reconstruct, length,
     FinalizedObject::admit, validate_stored_children
 returns ProjectCoverage { trees, heads, objects, failed, incomplete }
```

| Rule | Source |
| --- | --- |
| The object checks are the whole-Store scan's; only the set differs: the closure of the project's heads instead of every `object_location` row. | [`project.rs`](../../../../engine/crates/layerfs-persistence/src/diagnostic/check/project.rs), [`store.rs`](../../../../engine/crates/layerfs-persistence/src/diagnostic/check/store.rs) |
| Heads, the visited set and the queue live in the scratch temporary database outside the Store, removed when its connection closes; resident state is bounded content windows and operation-owned reader caches. | [`scratch.rs`](../../../../engine/crates/layerfs-persistence/src/diagnostic/scratch.rs) |
| An object two trees of the project share is read once; each project's audit has its own visited set. | [`project.rs`](../../../../engine/crates/layerfs-persistence/src/diagnostic/check/project.rs) |
| An object whose own check failed still has its children visited; a context failure a missing child explains is left to that child's `missing` finding. | same |
| Scoped history and lineage run first. Content observations use `project.data` and carry the object ID and original head label. An unavailable read leaves coverage incomplete. | [`observation.rs`](../../../../engine/crates/layerfs-persistence/src/diagnostic/observation.rs) |

The audit attributes detailed content findings in the same pinned view
([verify.rs](../../../../engine/crates/layerfs-persistence/src/diagnostic/verify.rs)).
It inventories live heads and, when a finding names an object, builds one
disk-backed graph from their roots. An indexed reverse traversal identifies
the heads reaching each reported object. The scratch connection closes
before the result is returned.

## Content windows

A full Store audit reads locator inventory in 4,096-row pages and indexes it in private scratch by pack and identity. During the single pack sweep, each primary pack is scheduled once in increasing `pack_id` order, checked for length/digest/directory/record framing while filling the peer's decode caches (`audit_pack_into_cache`), and immediately used to reconstruct and authenticate its winning objects without a second pass or `locate_rows` round trips (locations are seeded in RAM from the inventory rows and fetched `PackInfo`). A dangling `object_location.pack_id` whose `pack` row is absent fails as `PersistenceError::Malformed` (`Outcome::Fail`), never `Outcome::Unknown`. Two winning locator rows for an identity are a content error, and the Store inventory still counts each physical row. Non-positive, missing, and malformed pack links still reach the catalog and object checks.

Content windows carry up to 1,024 identities and 8 MiB of staged encoded bodies, with one larger supported singleton allowed alone. Project scope takes frontiers of up to 1,024 identities from its visited table and drains windows in `pack_id` order. The scheduler retires results in FIFO order. It can reuse a PostgreSQL peer when its result arrives, even if an earlier result is pending. Consecutive slices of one pack stay on the same peer. Project findings return to frontier order before the visited table records first-parent labels.

SQLite keeps the read transaction on its owner thread. The owner fetches the next window while a checker reconstructs and validates the current one. Cache misses that need SQL go back to the owner. PostgreSQL uses `1 + 3` read-only `REPEATABLE READ` sessions on the admitted endpoint: one coordinator (which also runs the 1-round-trip `unnest` schema contract check) plus three connection-owning peer executors (`ahead = 0`, 3 in-flight jobs, no separate CPU worker pool or `HeldBlocks` queue). Each peer imports the coordinator's snapshot, executes its own pack fetches, decoding, authentication, and namespace/auxiliary checks against shared bounded caches, and closes cleanly on exit. The coordinator serves the same bounded pipeline over a single session only when the admitted driver has no single pinned endpoint for peers (`tx.diagnostic_peer()` returns `None`); if peer connection setup fails (`Driver::connect_peer`), `peer_fatal.fail(error)` aborts without fallback.

Snapshot-scoped and per-peer bounds (`diagnostic/shared.rs`, two-generation `young` + `old` maps totaling the stated bound; byte bounds count payload bytes and exclude `HashMap`/`BTreeMap`/`Arc`/`Vec` container overhead):

| Structure | Bound | Lifetime / past-bound behavior |
| --- | --- | --- |
| `SharedPacks` (metadata lane) | 12 MiB (`Arc<Vec<u8>>`) | Single audit; oldest generation evicted, refetched from snapshot |
| `SharedPacks` (payload lane) | 28 MiB (`Arc<Vec<u8>>`) | Single audit; oldest generation evicted, refetched from snapshot |
| `SharedContext.canonical` (non-`Chunk` `<= 64 KiB`) | 4 MiB | Single audit; oldest generation evicted, decoded again on miss |
| `SharedLocator` (metadata / payload) | 8,192 / 8,192 entries | Single audit; seeded during `store::inspect`, oldest generation evicted |
| `SharedContext.values` (inode ordinals) | 32,768 entries | Single audit; seeded from `store::blocks` (cleared on overlap), oldest generation evicted |
| `SharedContext.chunks` | 65,536 entries | Single audit; oldest generation evicted, re-checked on miss |
| Per-peer `PackCache` | 2 MiB / peer | Single audit; peer-local decoded pack cache, evicted on bound |
| Per-peer `GroupCache` | Bounded / peer | Single audit; peer-local decompressed group cache (`DECODED_GROUP_CACHE_BYTES`) |
| Per-peer `child_packs` | 8 MiB / peer | Single audit; peer-local dependency pack window |
| Per-peer `Locations` | 8,192 entries / peer | Single audit; peer-local locator window |
| Per-peer `Scratch` | 2 MiB SQLite page cache target | Temporary database for indexed namespace records |
| Primary pack windows | Up to three PostgreSQL windows or two SQLite windows | One job per peer or an active and a prefetched local window |
| Pipeline `MAX_PENDING` | 6 tickets | Bounds head-of-line completion buffer across `store`, `history`, and `auxiliary` |
| Active content window | 1,024 ids / 8 MiB / peer | Bounded; one larger supported singleton runs alone |

Core checks each extent against an authenticated chunk length. The reader can supply a length from this snapshot only after the chunk passed admission and payload decoding. The locator must be unique and agree on identity, role, ceiling and canonical length. A miss takes the ordinary canonical read path. A failed speculative read contributes no proof.

The history walk takes a ready node from the indexed scratch table, derives lineage, then decrements its children's remaining parent counts in pages of 256. This avoids a second walk and a full scan for every generation. Root and publication checks share the ordered queue in groups of four. File digests use groups of eight.

The first cancellation stops new windows and interrupts the owner's SQL and each active reader. PostgreSQL readers share a cancellation cleanup deadline, roll back before return, and are joined before the coordinator returns. SQLite closes its private scratch connections before the partial answer is returned. See [pipeline.rs](../../../../engine/crates/layerfs-persistence/src/diagnostic/pipeline.rs), [shared.rs](../../../../engine/crates/layerfs-persistence/src/diagnostic/shared.rs), [inventory.rs](../../../../engine/crates/layerfs-persistence/src/diagnostic/check/inventory.rs), and [readers.rs](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/diagnostic/readers.rs).

## Inventory and coverage

| Category | Validator | Quick | Source |
| --- | --- | --- | --- |
| `history_meta`, `store_policy`, `scope_allocator`, `store_totals` | Catalog identity and incarnation, frozen policy, allocation bounds, totals = sums of retained Layers, Commits, winning locations and pack descriptors | yes | [`catalog.rs`](../../../../engine/crates/layerfs-persistence/src/diagnostic/check/catalog.rs) |
| `layer_stack`, `branch`, `layer`, `"commit"` | Typed rows, identity derivation, heads, bases, parents, acyclic graph; namespace qualification once per root, scope and profile context | rows and graph yes; namespace no | [`history.rs`](../../../../engine/crates/layerfs-persistence/src/diagnostic/check/history.rs) |
| Commit facts | LWW and merge-unit grammar streamed in bounded windows | yes | [`facts.rs`](../../../../engine/crates/layerfs-persistence/src/diagnostic/check/facts.rs) |
| `layer_lineage`, `commit_lineage`, `absorbed`, `reach` | Rebuilt independently from first parents; saved run labels validated, never invented; exact overwrite counts | yes | [`lineage.rs`](../../../../engine/crates/layerfs-persistence/src/diagnostic/check/lineage.rs) |
| `pack`, `pack_unit`, `object_location` | Descriptors, framing of every record, canonical identity and every pooled or delta dependency through the existing readers | shape only | [`store.rs`](../../../../engine/crates/layerfs-persistence/src/diagnostic/check/store.rs), [`reader.rs`](../../../../engine/crates/layerfs-persistence/src/diagnostic/reader.rs) |
| `inode_value_block`, `binding_hint_block`, `content_signature`, `file_digest` | 4,000-byte bound before extraction, CRC and framing including unused blocks; ring arithmetic; file bytes hashed through a bounded sink | yes, except file bytes | [`auxiliary.rs`](../../../../engine/crates/layerfs-persistence/src/diagnostic/check/auxiliary.rs) |
| `init_*` | All three tables or none; the rows an import of an older version left are counted, never a failure | yes | [`acquisition.rs`](../../../../engine/crates/layerfs-persistence/src/diagnostic/check/acquisition.rs) |
| `merge_operation`, `merge_record` | Row shapes and owner relations; owners are never expired or deleted | yes | [`acquisition.rs`](../../../../engine/crates/layerfs-persistence/src/diagnostic/check/acquisition.rs) |

Scans use actual row keys, not contiguous ids, and include retained rows
outside current heads ([`store.rs`](../../../../engine/crates/layerfs-persistence/src/diagnostic/check/store.rs)).
Duplicate physical copies, first-wins forward locators, allocator gaps,
removed projects and retained unreachable data are legitimate. Advisory
blocks, signatures and digests are reported apart from authenticated content
loss. Graph closure and indexed scratch live in a private SQLite temporary
file outside the Store, removed when its connection closes
([`scratch.rs`](../../../../engine/crates/layerfs-persistence/src/diagnostic/scratch.rs)).
Quick checks can still take time that grows with the Store.

## Overwrite reconstruction

```text
 for each publication at height h (source Commit S):
   n       = newest Layer height in S's ancestry (immutable edges)
   earlier = greatest earlier publication height whose source is a local
             Commit ancestor of S, or a Commit first absorbed at or below n
   covered = min(max(n, earlier), h - 1)
   expected overwrote_count = (h - 1) - covered
```

This is the graph equation behind `covered` in
[`lineage/records.rs`](../../../../engine/crates/layerfs-persistence/src/history/lineage/records.rs)
and `add_layer` in
[`graph/layerstack.rs`](../../../../engine/crates/layerfs-persistence/src/history/graph/layerstack.rs),
evaluated before the publication joins the rebuilt absorption map. It reads
neither saved reach answers nor saved run labels, and invalid authoritative
graphs block it explicitly
([`lineage.rs`](../../../../engine/crates/layerfs-persistence/src/diagnostic/check/lineage.rs)).

The rebuilt absorption map keeps the deepest absorbed depth of each run per
height, and every one of those rows must be saved. A publication may also save
a shallower row of a run at the same height: when a parent Commits C on X and
merges a child's B that continues X's run, the walk reaches X through C's first
parent before it reaches B through the merge. Every saved row must therefore
name a Commit of that run at that depth, first absorbed at that height.

## Tests

| Test | Command | Shows |
| --- | --- | --- |
| [`store.rs`](../../../../engine/crates/layerfs-persistence/tests/diagnostic/store.rs) | `cargo +1.85.1 test --locked -p layerfs-persistence --test diagnostic store` | Audits of real Normal Stores with live WAL; damage found in full mode and named as excluded in quick mode |
| [`overwrite.rs`](../../../../engine/crates/layerfs-persistence/tests/diagnostic/overwrite.rs) | `cargo +1.85.1 test --locked -p layerfs-persistence --test diagnostic overwrite` | Exact overwrite reconstruction, including late publication and retained forks |
| [`sqlite_structure.rs`](../../../../engine/crates/layerfs-persistence/tests/diagnostic/sqlite_structure.rs) | `cargo +1.85.1 test --locked -p layerfs-persistence --test diagnostic sqlite_structure` | Raw structural errors stay distinct from unsupported schemas |
| [`threads.rs`](../../../../api/crates/layerfs-api/tests/store/threads.rs) `thread_limit_a_structural_check` | `cargo +1.85.1 test --locked -p layerfs-api --test store thread_limit_a_structural_check` | Linux, non-root (`prlimit`; `NOT_RUN` elsewhere): a structural check under a deadline whose watcher thread the OS refused to start answers `Refused { status: "Capacity" }`, changes no byte of the file, and the same check passes once threads are admitted |
| [`doctor_physical.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql_diagnostic/doctor_physical.rs) | `LAYERFS_TEST_POSTGRES_URL=… cargo +1.85.1 test --locked -p layerfs-persistence --test postgresql_diagnostic doctor_physical` | Per-relation amcheck coverage; a missing extension is `Unknown` |

The `diagnostic_*.rs` tests beside them damage one table family each
(framing, dependencies, content, namespace, history, facts, inventory) and
check that the audit reaches it. Without `LAYERFS_TEST_POSTGRES_URL` the
PostgreSQL tests return without checking anything.

## Related

- [Store](README.md): the tables and invariants being audited.
- [SQLite](sqlite.md), [PostgreSQL](postgresql.md): the sessions the audits open.
- [Control: Doctor](../../control/doctor/README.md): targets, worker routing and how findings are reported.
