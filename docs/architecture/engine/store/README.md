# Store

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

The one global Store: every project's history and immutable objects in one SQLite file or one PostgreSQL schema, written by one writer at a time.

| | |
| --- | --- |
| Layer | [Engine](../README.md) |
| Crates | `layerfs-persistence` |
| Source | [`config/`](../../../../engine/crates/layerfs-persistence/src/config), [`backend/`](../../../../engine/crates/layerfs-persistence/src/backend), [`history/`](../../../../engine/crates/layerfs-persistence/src/history), [`metadata/`](../../../../engine/crates/layerfs-persistence/src/storage/metadata), [`storage/`](../../../../engine/crates/layerfs-persistence/src/storage), [`storage/`](../../../../engine/crates/layerfs-persistence/src/storage), [`blocks/`](../../../../engine/crates/layerfs-persistence/src/storage/blocks), [`sql/`](../../../../engine/crates/layerfs-persistence/sql) |
| Uses | [Core: Physical storage](../../core/physical-storage/README.md), [Core: History](../../core/history/README.md), [Core: Telemetry](../../core/telemetry/README.md), [Bridge](../bridge/README.md) (process identity of GC intent owners) |
| Used by | [Store calls](../store-calls/README.md), [Project Init](../project-init/README.md), [Commit](../commit/README.md), [Daemon](../daemon/README.md), [Control: Stores and projects](../../control/stores-and-projects/README.md), [Control: Backups](../../control/backups/README.md), [Control: Doctor](../../control/doctor/README.md) |
| Flows | [A call, end to end](../../flows/call.md), [Project Init](../../flows/init.md), [A Commit](../../flows/commit.md), [Fork and merge](../../flows/merge.md) |

## Picture

```text
 StoreSelection --open--> Handles
                            |
     +----------------------+----------------------+
     v                      v                      v
 storage                 history                acquisition (Init)
 StorageProvider /       HistoryProvider        working tables
 PostgresStorage         (core HistoryCatalog)
 (core PackPersistence)     |
 metadata/ objects/         |
 storage/ (bounds)          |
     |                      |
     +---- Mechanics -------+---- HistoryStatements
                 |
        Engine::Sqlite(Session) | Engine::Postgres(Session)
                 |                        |
   admission turn -> dir flock      admission turn -> store_lane row
   -> BEGIN IMMEDIATE               -> READ COMMITTED write
                 v                        v
        one Store file (WAL)       one schema in a PostgreSQL database
```

Code above `backend/` holds no SQL. History, the Metadata and Objects bounds
and publication validation are shared; they reach an engine through two
traits, `Mechanics` and `HistoryStatements`
([`seam.rs`](../../../../engine/crates/layerfs-persistence/src/backend/seam.rs)).
History SQL is written once as SQLite text and runs on PostgreSQL unchanged
except the statements PostgreSQL replaces
([`statements.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/history/statements.rs)).

## Compaction decisions and reports

Both databases use [the same threshold and receipt](../../../../engine/crates/layerfs-persistence/src/gc/compact.rs).
A nonempty Store rebuilds when reclaimable bytes reach 10% of the bytes stored
at the mark. SQLite includes all dead records in retained packs. PostgreSQL
includes only those records it can repack. On a fresh run, both report wholly dead
pack bytes as the bound and refined totals. When PostgreSQL resumes cleanup,
the saved totals also include the bytes reclaimed by repacking retained packs.
SQLite reports the value of its free pages. PostgreSQL reports zero reusable bytes with `postgresql-in-place`.
A resumed run uses the same receipt builder as a new run.

## What it does

| Behaviour | Detail | Source |
| --- | --- | --- |
| What one Store holds | Every project (LayerStack), its Layers, Branches and Commits, and every pack, object location, inode value block and binding hint block they reach. Nothing converts a Store from one kind to the other. | [`history.sql`](../../../../engine/crates/layerfs-persistence/sql/sqlite/schema/history.sql), [`metadata.sql`](../../../../engine/crates/layerfs-persistence/sql/sqlite/schema/metadata.sql), [`store.sql`](../../../../engine/crates/layerfs-persistence/sql/postgresql/schema/store.sql) |
| Selection | `StoreSelection` is `Sqlite(PersistenceConfig)` or `Postgres(PostgresSelection)`; both engines are always built. | [`selection.rs`](../../../../engine/crates/layerfs-persistence/src/config/selection.rs), [`postgresql_options.rs`](../../../../engine/crates/layerfs-persistence/src/config/postgresql_options.rs) |
| Open | `Handles::open_writable` / `open_read_only` with a binding key and a nonzero cursor key; the open checks the table set, binding, catalog id and recorded schema. A read-only open refuses every write before `BEGIN`. | [`sqlite.rs`](../../../../engine/crates/layerfs-persistence/src/config/sqlite.rs), [`postgresql.rs`](../../../../engine/crates/layerfs-persistence/src/config/postgresql.rs) |
| Handles | `storage` (pack publication, reads, allocation), `history` (`HistoryProvider`) and `acquisition` (Init's working tables) share one session: one connection and one admission queue. | [`sqlite.rs`](../../../../engine/crates/layerfs-persistence/src/config/sqlite.rs) |
| File-only operations | `Handles::file` gives `StoreFile` for SQLite (`snapshot`, `heads_digest`, idle `checkpoint`); `None` for PostgreSQL. | [`selection.rs`](../../../../engine/crates/layerfs-persistence/src/config/selection.rs) |
| Close | `Handles::close` closes admission; queued and later calls fail `Closed`. | [`admission.rs`](../../../../engine/crates/layerfs-persistence/src/backend/admission.rs) |
| History catalog | `HistoryProvider` implements the core `HistoryCatalog`; each call is one transaction (`run(false, ..)` to read, `run(true, ..)` to write; the two lookup aids with no lane row on PostgreSQL) on either engine. | [`catalog.rs`](../../../../engine/crates/layerfs-persistence/src/history/catalog.rs), [`transaction.rs`](../../../../engine/crates/layerfs-persistence/src/history/statement/transaction.rs) |
| Allocation | `reserve` advances `next_pack_id` and `next_ordinal` in one write; a publication may hand back an unused ordinal tail only while the cursor still ends there. | [`metadata/allocation.rs`](../../../../engine/crates/layerfs-persistence/src/storage/metadata/allocation.rs) |
| Locations and signatures | `locate` accepts only rows asked for, once each; `object_location` is insert-only, so the first publication of an object wins and later ones report it `lost`. The signature ring is an upsert by slot that keeps the newer stamp. | [`locations.rs`](../../../../engine/crates/layerfs-persistence/src/storage/metadata/locations.rs), [`signatures.rs`](../../../../engine/crates/layerfs-persistence/src/storage/metadata/signatures.rs) |
| Value and hint blocks | Inode values and binding hints live in append-only blocks of at most 4,000 bytes and 255 entries, each ending in a CRC32C checked on every decode. Encoding is field packing only, so each entry expands to its exact canonical bytes. A group of 64 serials has one hint block of every write that named one of them, in any project, so `bindings_of_many` reads at most 8,192 blocks in one statement and the rest in further ones, and it copies only the names of the serials asked for. `recent_bindings`, for the list of a Workspace's changes, reads the newest blocks first and in parts of one statement each: the first takes 8 KiB and 64 blocks of a group, each further one eight times as much, and none more than 2 MiB of all groups together (and one block of each). It keeps the names of the serials asked for, and a block that does not decode counts as missing. The caller checks each part against its tree before it asks for the next, only for the groups with a serial still open, and for three parts at most. | [`blocks/`](../../../../engine/crates/layerfs-persistence/src/storage/blocks), [`metadata/values.rs`](../../../../engine/crates/layerfs-persistence/src/storage/metadata/values.rs) |
| Object reads | `read_packs`, `read_pack_selection` and `read_scoped_pack` read rows that never change once visible, so they run without `BEGIN`. SQLite takes the core defaults of `locate_chains` and `read_groups` (`locate`, whole packs), ignores a published locator's `base` and keeps `batched_chain_reads` false; PostgreSQL answers them from ancestor lists and ranged reads and turns it on ([delta chains](postgresql.md#delta-chains)). | [`storage/objects.rs`](../../../../engine/crates/layerfs-persistence/src/storage/objects.rs) |
| Storage publication | `publish` validates a batch without SQL, then writes packs, locations, value blocks, the released ordinal tail and signatures in one short write. | [`publication.rs`](../../../../engine/crates/layerfs-persistence/src/storage/publication.rs) |
| The publish lane | `publish_lane()` holds one admission turn plus the cross-process writer (SQLite) or the `store_lane` row (PostgreSQL) across several short transactions, so a Commit's head check, merge step and publish run as one step. | [`sqlite/lane/publication.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/lane/publication.rs), [`backend/postgresql/lane.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/lane.rs) |
| Diagnosis | Read-only audits over one pinned snapshot; see [Diagnostics](diagnostics.md). | [`diagnostic/`](../../../../engine/crates/layerfs-persistence/src/diagnostic) |

### History calls

```text
 layer_stack (project)                 branch "feature"
   head_layer_id ---> L2                 base_layer_id ---> L1
                      | parent           head_commit_id --> C3
                      v                                     | parent
                      L1 <---- base_layer_id of C1,C2,C3    v
                      |                                     C2 -> C1
                      v
                      L0 (genesis)
```

| Catalog call | One write transaction does | Refusals and outcomes | Source |
| --- | --- | --- | --- |
| `initialize_layerstack` | Insert the stack and its genesis Layer | name or identity taken: `Integrity` | [`layerstack.rs`](../../../../engine/crates/layerfs-persistence/src/history/graph/layerstack.rs) |
| `fork` | Insert one Branch row at a Layer, or at a Commit in the source Branch's history (head, same-run, absorption and first-parent checks in the write transaction; unpublished non-first-parent DAG verification runs in a read transaction without holding the writer lane and revalidates the head and epoch); nothing is copied | Commit not in history: `NotInHistory`; concurrent head or epoch change during ancestry verification: `Conflict` | [`branch.rs`](../../../../engine/crates/layerfs-persistence/src/history/graph/branch.rs), [`catalog.rs`](../../../../engine/crates/layerfs-persistence/src/history/catalog.rs) |
| `commit_branch` | Check the expected head and base (and `required_head`), insert or verify the Commit, record its lineage, advance the Branch from the head it read | moved head: `HeadMoved` unless `force` with the same base; another `required_head`, or an advance that matches no row: `HeadMoved`; same root: `UpToDate` | [`commit.rs`](../../../../engine/crates/layerfs-persistence/src/history/graph/commit.rs) |
| `add_layer`, `add_layer_with_root` | Publish a Branch Commit as a Layer on the stack head and record the Layers it overwrote. The prepared root can differ from the source Commit in file mtimes. | `HeadMoved`, `StackMoved`, `BaseMismatch`; outcomes `UpToDate`, `NoChanges` | [`layerstack.rs`](../../../../engine/crates/layerfs-persistence/src/history/graph/layerstack.rs) |
| `merge_branch` | Check both sides still sit at the merged nodes, then insert a new Branch: a fast-forward to a Layer or Commit, or a merge Commit with `second_parent` | moved side: `StackMoved` / `HeadMoved` | [`merge.rs`](../../../../engine/crates/layerfs-persistence/src/history/graph/merge.rs) |
| `reserve_inodes` | Consume a half-open inode range for a scope; serials are never recycled. On PostgreSQL one pipelined message (#818 W4) | another catalog's scope: `Integrity`; past `i64::MAX`: `Capacity` | [`allocation.rs`](../../../../engine/crates/layerfs-persistence/src/history/counters/allocation.rs), [`reserve.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/history/reserve.rs) |
| `record_bindings`, `record_file_digests` | Append binding hint blocks; insert digests of chunked files only. Both are lookup aids: on PostgreSQL each takes no lane row, so no publication waits for it | — | [`hints.rs`](../../../../engine/crates/layerfs-persistence/src/history/index/hints.rs), [`digests.rs`](../../../../engine/crates/layerfs-persistence/src/history/index/digests.rs) |

A Commit id derives from its root, parent, base Layer, second parent and
metadata; an identical row is verified, not inserted again. A forced Commit
records the head it displaced. LWW decisions and merge units are encoded in
the `lww` column ([`facts.rs`](../../../../engine/crates/layerfs-persistence/src/history/counters/facts.rs)).
The merged tree itself is built before `merge_branch` by
[Store calls](../store-calls/README.md).

`layer_lineage`, `commit_lineage`, `absorbed` and `reach` answer
`merge_base`, `is_ancestor`, `relation`, `commit_history` and `ancestry_contains` by
walking run segments and merges, never single Commits; answers are exact and
have no budget. A Store written before these tables gains them at writable
open, filled once by `backfill_lineage`
([`records.rs`](../../../../engine/crates/layerfs-persistence/src/history/lineage/records.rs),
[`ancestry.rs`](../../../../engine/crates/layerfs-persistence/src/history/lineage/ancestry.rs),
[`backfill.rs`](../../../../engine/crates/layerfs-persistence/src/history/lineage/backfill.rs)).

### The publish lane in a Commit

```text
 Store-half Commit (store-service)                   lane   Store writer
 capture; construct candidate; Save                    -    short writes
 read head; moved? merge with head                     -    reads
 Save.finish; count; binding hints; validate           -    short writes
 history.publish_lane()  ---------------------------> HELD
   re-read head; moved again? merge what landed        |    read, writes
   commit_branch: head check, insert, advance          |    1 write tx
 drop(lane)  <---------------------------------------- free
 install the new base
```

A merge that conflicted publishes nothing and so takes no lane; when the
in-lane step is what conflicts, the lane is released before validation and
the local install. `branch_snapshot` reads a Branch with its stack, base root and head Commit in
one statement. Work that grows with the Commit runs before the lane
([`run.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/run.rs)).
`fork`, `merge_branch` and `add_layer` check their expected heads inside their
own write transaction, which the one writer already orders.

### Counting a saved tree and its new names

After the Save is finished, the new tree's logical size and new names are taken
from what changed since a root whose size is known. The usual Commit has both
from its own construction and compares no trees. Two finished trees are compared
by a Branch merge, and by a Commit whose construction does not have exactly those
two roots: it merged with a head that moved, or hidden paths were taken out of
its tree.

The comparison is one walk
([`changes::between`](../../../../engine/crates/layerfs-store-service/src/store/changes.rs)):
it counts the logical bytes, with file lengths from the Store catalogue, and
notes the directories whose listing changed. The binding hints are then read
from those directories (`record_directory_bindings`), and only a change of more
directories than Content retains is walked a second time. A Branch merge compares
the left side's stored root, which the known size and the recorded names belong
to, with the merged, stamped root, also when `units` took the other side's copy
of a folder or a hidden path left that side first. Equal roots add nothing and
read nothing.

### Merge records

A merge's records (`Store::merge_records`: `branch.merge`, its merge units,
`branch.publish`'s time stamps, a Commit's merge and time stamps before the
lane, and taking hidden paths out of a tree from before their hide, which a
Commit's merge in the lane may also do) are that
one operation's working state. They stay in the process doing the work and
are never sent to the Store: a merge costs the Store no transaction on either
engine ([`merge_records.rs`](../../../../engine/crates/layerfs-persistence/src/storage/spill/merge_records.rs),
[`memory_rows.rs`](../../../../engine/crates/layerfs-persistence/src/storage/spill/memory_rows.rs),
[`merge_rows.rs`](../../../../engine/crates/layerfs-persistence/src/storage/spill/merge_rows.rs)).
The resident budget is a parameter of `MergeScratch::begin(resident_bytes)`;
merges pass `RESIDENT_BYTES` (8 MiB, kept as merge's budget).

```text
 records <= begin budget (8 MiB for merges)   in memory in 64-key packed rows;
                                              windows seek from `after` (no
                                              re-scan from the first key), no
                                              statement, no file
 past it                                      one private SQLite file of this
                                              operation in the spill folder;
                                              a 256 KiB write-back buffer flushed
                                              in one local transaction; point reads
                                              by (kind, key); `keys_after` windows
                                              as key ranges (flushing first);
                                              `entries_after` returns key and value
                                              together (<=64 rows, <=64 KiB of
                                              values) from buffer and file merged
                                              in memory without a flush per window
 end, refusal, panic, kill                    the file goes with its one connection
```

| Rule | Value | Source |
| --- | --- | --- |
| Spill folder | the folder of the process's overlay template, set once at assembly (`Store::set_merge_scratch`): the host worker's and SDK's private `layerfs-store-v2-<pid>-<random>/` (in `TMPDIR` when that is on a local disk, else in the home's `tmp/` when the home is one of this build's or a worker's root, else in `TMPDIR`: chosen by that rule alone, and a folder that cannot be made refuses the Store's open `Failed`, never another folder tried; one not on a local disk takes the folder, and merges past the bound there are refused; made as `.layerfs-store-pending-<pid>-<random>/`, locked, then renamed to its name in the same folder, so a sweep never meets one unlocked and concurrent opens never sweep each other's (a process ended between the two leaves an empty pending folder, never removed); locked by its process, removed with its service, and after a kill by the next process making one in the same folder, which removes only this user's unlocked `layerfs-store-v2-*` folders, and only where the folder's locks cover every process (a local disk, tmpfs or overlayfs) and no other user can rename its entries (this user's and private, or sticky); an older build's unlocked `layerfs-store-<pid>-` folders are left to the system), a Sandbox daemon's `overlay/` on the Sandbox's disk, set by the one constructor of every daemon path (opened at startup, installed). Never `TMPDIR` blindly, never `SQLITE_TMPDIR` | [`service.rs`](../../../../engine/crates/layerfs-store-service/src/service.rs), [`admin/open/service.rs`](../../../../control/crates/layerfs-store/src/admin/open/service.rs), [`serving.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/serving.rs) |
| Disk only | the folder must pass the Store's filesystem check (ext4, xfs, btrfs; apfs, hfs): a tmpfs folder is never used, and a merge past the bound there is refused `Unsupported`, naming the folder and its filesystem. The check is the SQLite lock allowlist, so a daemon whose folder is on zfs, f2fs or bcachefs refuses a merge past 8 MiB on a PostgreSQL Store too, where it spilled to the server before | [`local_disk.rs`](../../../../engine/crates/layerfs-persistence/src/storage/local_disk.rs) |
| No name | created `0600` under `.layerfs-merge-<pid>-<random>-<n>`, configured, then unlinked; a process killed between the two leaves the name: in a daemon's `overlay/` the next daemon removes it as it assembles, before any merge (`MergeScratch::sweep` in the daemon's Service constructor), and a host worker's or SDK's folder goes whole (see Spill folder) | [`merge_rows.rs`](../../../../engine/crates/layerfs-persistence/src/storage/spill/merge_rows.rs) |
| Settings | `locking_mode=EXCLUSIVE`, `journal_mode=MEMORY`, `synchronous=OFF`, `temp_store=MEMORY`, `cache_size` 2 MiB, `mmap_size=0`, each read back; table `record(kind, key, value)` with a rowid and a unique index on `(kind, key)`, so a row up to 4 KiB stays on its page. Every statement (point read, key window, key/value window, put, delete) reads that index: `MergeRecordsWork`'s `spill_scan_steps`, `spill_sorts` and `spill_auto_indexes` (SQLite's statement counters) stay 0, and a test holds them there | same |
| Memory | resident budget passed to `begin(resident_bytes)` (8 MiB for merges, charged 48 bytes plus value length per record); at the spill those plus a 2 MiB page cache; spilled, the 256 KiB buffer, the page cache and one flush's journal in memory. Resident rows pack 64 values per row (`memory_rows.rs`) so a window from `after` visits at most its own rows (`MergeRecordsWork::window_visited`) rather than keys before `after`. `MergeRecords` also answers `entries_after` (key and value in one job) from memory, or from the buffer snapshot merged with file ranges when spilled (file rows whose key the buffer already holds are answered from the buffer and not collected from the file; file ranges read at most the page's remaining row count and 64 KiB value budget of unbuffered rows, and a file row that does not fit the remaining byte budget is left for the next page after merging earlier buffered entries rather than collected and discarded; `spill_rows_read` counts file rows collected into those chunks) Packed-row `values`, `keys` and `offsets` vectors (and outer `rows`) shrink their allocated capacity with `shrink_to_fit` after a mutation once capacity exceeds twice their length plus 8, so replacing large values with small ones or deleting slots releases packed capacity instead of pinning history high-water outside the logical charge. `MergeRecordsWork::pending_allocated_bytes` (reserved vector bytes sampled by `work`, `flush` or `end`, combined by maximum of samples in `add`; a sample rather than an unobserved between-call maximum) exposes this buffer memory in the merge work telemetry that `Store::merge_record_work` aggregates; `churned_row_capacity_stays_bounded` checks it stays bounded under replace and delete churn | [`memory_rows.rs`](../../../../engine/crates/layerfs-persistence/src/storage/spill/memory_rows.rs), [`merge_records.rs`](../../../../engine/crates/layerfs-persistence/src/storage/spill/merge_records.rs) |
| Disk | about 1.0 to 1.7 times the operation's peak live record bytes (values of 100 bytes to 60 KiB, random keys), freed at its end; a spill, not a cap. Concurrent operations each have their own | same |
| Failures | the call is refused with the class as its code and a message in words naming the folder: `Capacity` (`the merge spill in <dir>: …`) for a full disk, `Failed` (`the merge spill in <dir>: disk I/O error`) for a write past a quota or file size limit (SQLite's I/O error), `Unavailable` (`the merge spill in <dir>: …`) for a folder removed or unwritable after assembly, `Unsupported` (`the merge spill directory <dir> is on filesystem tmpfs (0x1021994), not ext4, xfs or btrfs; …`, or `cannot be examined: …`) for one missing or not on a local disk at assembly, `Unavailable` (`this Store was opened without a merge spill directory …`) for a Store with none; nothing is published and nothing is left | same, [`lookup.rs`](../../../../engine/crates/layerfs-store-service/src/lookup.rs) `merge_failure` |
| Save pack spill (#414) | a PostgreSQL Store's producer hands each Save `MergeScratch::pack_spills`: one more file of this container in the same folder, with the same rules (no name, settings, disk only, goes with its connection), holding the own packs the Save dropped from memory under kind `PACK` (`0x5041434b`), keyed by the big-endian pack id, each put its own local transaction. The Save decides once, at its first drop, whether it spills: not if the folder is gone (removed since assembly), or if its disk has less free (`statvfs`) than what every spill in the process may still write (4 GiB less what they hold, the smaller of a read before and one after `statvfs`) plus a 1 GiB floor; such a Save reads the Store as before, counted `spill_off`, not an error. Spilling Saves then keep the floor, less at most one pack (about 16 MiB) per spilling Save. Disk: at most 2 GiB or 65,536 packs per Save and 4 GiB for every Save in the process together, in file bytes (an atomic budget charged each pack plus 8 KiB and about 0.1% for its pages, which are 4 KiB, set and read back, at each put and given back when the spill drops); a bound reached stops new puts, not the Save. Failures: a folder that is there but cannot be used, and a refused open, put or read fail the Save with that refusal (`... the pack spill in <dir>: ...`), as a merge spill fails its merge, and a record missing or not authenticating fails it `Integrity` | [`packs.rs`](../../../../engine/crates/layerfs-persistence/src/storage/spill/packs.rs), [`store/handle.rs`](../../../../engine/crates/layerfs-store-service/src/store/handle.rs) `producer` |

## Invariants

| Rule | Enforced by |
| --- | --- |
| One global database per Store; no sharding or second database | One `Session` per open; the exact table set is checked at open: [`sqlite/schema.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/schema.rs), [`postgresql/schema.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/schema.rs) |
| One writer at a time: FIFO admission per session, then a cross-process lock (a directory `flock` on Linux and macOS, or the `store_lane` row) | [`admission.rs`](../../../../engine/crates/layerfs-persistence/src/backend/admission.rs), [`writer_admission.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/lane/writer_admission.rs), [`postgresql/session/profile.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/profile.rs) |
| Waiting for a turn is readiness, never a retry; the queue has no time limit and a holder that unwinds releases its turn | [`admission.rs`](../../../../engine/crates/layerfs-persistence/src/backend/admission.rs) |
| Short holds: only head check, merge step and publish run under the lane | [`run.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/run.rs) |
| Reads never take the lane or the cross-process lock | [`sqlite/session/transaction.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/session/transaction.rs), [`readers.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/bind/readers.rs) |
| Normal / WAL / synchronous=NORMAL is the only SQLite profile, selected explicitly by every opener; Durable is refused | [`service.rs`](../../../../engine/crates/layerfs-store-service/src/service.rs), [`init.rs`](../../../../engine/crates/layerfs-project/src/store/init.rs), [`live.rs`](../../../../engine/crates/layerfs-project/src/store/live.rs), [`receive.rs`](../../../../engine/crates/layerfs-daemon/src/install/receive.rs) |
| One attempt per operation: no retry or replay, and `busy_timeout=0` except while a SQLite write begins, when `BEGIN IMMEDIATE` waits up to 1 s for the WAL write lock ([SQLite](sqlite.md)); `Unknown` quarantines the session and every later call fails without SQL, except the PostgreSQL Store service's writer and readers, whose next call opens one new connection (at most one attempt per public call) and settles what the closed one left, resending nothing ([writer reopen](postgresql.md#writer-reopen)) | [`error.rs`](../../../../engine/crates/layerfs-persistence/src/backend/error.rs), [`sqlite/session/transaction.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/session/transaction.rs) |
| Published packs, units, locations and value blocks never change; a block overlapping a stored one fails its publication | Triggers and insert-only statements: [`objects.sql`](../../../../engine/crates/layerfs-persistence/sql/sqlite/schema/objects.sql), [`sqlite/metadata/values.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/metadata/values.rs) |
| Pack ids never go back; inode serials are never recycled | [`metadata/allocation.rs`](../../../../engine/crates/layerfs-persistence/src/storage/metadata/allocation.rs), [`counters/allocation.rs`](../../../../engine/crates/layerfs-persistence/src/history/counters/allocation.rs) |
| Every value a writer depends on is fixed at creation or read inside its own write transaction | [`seam.rs`](../../../../engine/crates/layerfs-persistence/src/backend/seam.rs), [`commit.rs`](../../../../engine/crates/layerfs-persistence/src/history/graph/commit.rs) |
| Open never converts or migrates across format versions, nor beyond the named additive steps (`add_gc_columns`, `add_binding_hints`, `add_lineage`, `add_merge_scratch`, `add_file_digests`, `add_gc`, `add_kept_node`, `add_position_state`), and a current Store, one that recorded this build's schema source, runs none of them (#776). An older-format Store is upgraded only by the explicit `store upgrade` call (`layerfs_persistence::upgrade`, #804), never by an open | [`sqlite.rs`](../../../../engine/crates/layerfs-persistence/src/config/sqlite.rs), [`upgrade/`](../../../../engine/crates/layerfs-persistence/src/upgrade) |
| Every opener of a SQLite Store shares one kernel and a local filesystem | [`kernel_guard.rs`](../../../../engine/crates/layerfs-store-service/src/store/kernel_guard.rs) |
| Every opener holds whole-Store authority; there is no per-Branch scoping between openers | The handles expose the whole catalog: [`sqlite.rs`](../../../../engine/crates/layerfs-persistence/src/config/sqlite.rs) |

Durable persistence: the `Durable` SQLite variant still compiles, but its
execution is `NOT_RUN — disabled by owner until explicit reauthorization`.
Every opener selects `Normal` by name, and new code must too: the
Rust enum's `#[default]` attribute still sits on the retained `Durable`
variant, so an unnamed profile is a defect. A Normal Store survives
process termination; a kernel or VM crash can lose the commits since the
last synchronized checkpoint, and its safety gate has not run, so no
power-loss guarantee is claimed
([`postgresql_options.rs`](../../../../engine/crates/layerfs-persistence/src/config/postgresql_options.rs)).
A PostgreSQL Store has no profile; its write setting is `synchronous_commit`.

## Limits and failures

| Limit or failure | Value or error | Source |
| --- | --- | --- |
| Platform for SQLite | macOS or Linux; elsewhere `BackendUnavailable` | [`sqlite.rs`](../../../../engine/crates/layerfs-persistence/src/config/sqlite.rs) |
| Direct opening for Store calls | Linux on ext4, xfs or btrfs, macOS on apfs or hfs (one shared kernel); else `Unsupported`, no fallback. A directory on 9p (a WSL2 Windows drive under `/mnt`) is refused for that place before its mode is checked, since 9p shows `0777` whatever `chmod` does | [`kernel_guard.rs`](../../../../engine/crates/layerfs-store-service/src/store/kernel_guard.rs) |
| Cross-process writers (Linux and macOS) | Directory `flock` on the Store's parent directory; an uncoordinated raw SQLite writer still gets SQLite `Busy` | [`writer_admission.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/lane/writer_admission.rs) |
| PostgreSQL lane wait | `lock_timeout_ms`, default 30,000; then `Busy` | [`postgresql_options.rs`](../../../../engine/crates/layerfs-persistence/src/config/postgresql_options.rs) |
| Rows per publication or `reserve` | `TRANSACTION_ROW_LIMIT` 8,191 | [`publication.rs`](../../../../engine/crates/layerfs-persistence/src/storage/publication.rs) |
| Bytes per publication | `publication_bytes`: 4 MiB − 1 canonical and physical on SQLite, 16 MiB − 1 on PostgreSQL; a single payload pack with one object is exempt | [`publication.rs`](../../../../engine/crates/layerfs-persistence/src/storage/publication.rs), [`postgresql/objects/provider.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/objects/provider.rs) |
| Ids per `locate`, `read_packs`, `inode_values` | at most 4,096 | [`locations.rs`](../../../../engine/crates/layerfs-persistence/src/storage/metadata/locations.rs), [`storage/objects.rs`](../../../../engine/crates/layerfs-persistence/src/storage/objects.rs) |
| Ordinals | end ordinal at most 2^32; else `Capacity` | [`metadata/allocation.rs`](../../../../engine/crates/layerfs-persistence/src/storage/metadata/allocation.rs) |
| Signature ring | 8,192 slots | [`signatures.rs`](../../../../engine/crates/layerfs-persistence/src/storage/metadata/signatures.rs) |
| SQLite disk margin | a pack batch must leave `STORE_HEADROOM_BYTES` (64 MiB) after counting its bytes twice; else `Capacity` | [`headroom.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/lifecycle/headroom.rs) |
| Schema version 1 Store (SQLite `user_version` 16–18, 22–24, a 1.x Store) | refused at open by name (`SchemaVersion1`); nothing converts it: `store upgrade` has no step for it and the schema-1 conversion was removed (owner, 2026-11-25, #804); PostgreSQL version 1 is `Integrity` | [`error.rs`](../../../../engine/crates/layerfs-persistence/src/backend/error.rs), [`connection.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/session/connection.rs) |
| PostgreSQL Store of `SCHEMA_VERSION` 6 (LayerFS 2.0.0, before the unique object id key, #389) or 7 (before the prefix index was dropped, #1417) | refused at open by name (`PostgresSchema6`, `PostgresSchema7`: "not opened by this release; upgrade it in place with `layerfs store upgrade <store>`"); converted only by that call, in one transaction (see [Format upgrade](#format-upgrade)) | [`error.rs`](../../../../engine/crates/layerfs-persistence/src/backend/error.rs), [`postgresql/schema.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/schema.rs) |
| Store written before LayerFS 2.0.0: SQLite schema version 2 (`user_version` 36–38, 42–44), 3 (56–58, 62–64) or 4 (76–78, 82–84); PostgreSQL `SCHEMA_VERSION` 3, 4 or 5; before each Commit recorded its attempt (#776 R1), its author (#1104) or, under that name, its caller | refused at open by name (`SchemaVersion2`, `SchemaVersion3`, `SchemaVersion4`, `PostgresSchema3`, `PostgresSchema4`, `PostgresSchema5`: "written before LayerFS 2.0.0 and not opened by this release; keep it, unmount its Workspaces and run `layerfs store upgrade <store>` on it once with …", the release that `OLD_STORE_UPGRADER` names) | [`error.rs`](../../../../engine/crates/layerfs-persistence/src/backend/error.rs), [`connection.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/session/connection.rs), [`postgresql/schema.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/schema.rs) |
| Work in the lane that grows with tree size, history or Branch count | a defect; lineage walks follow runs, not history length | [`records.rs`](../../../../engine/crates/layerfs-persistence/src/history/lineage/records.rs) |

| `BackendError` | `PersistenceError` | `HistoryError` | Meaning |
| --- | --- | --- | --- |
| `Busy` | `Busy` | `Busy` | Another writer held the lock |
| `Closed` | `Refused "Closed"` | `OwnershipUnavailable` | Store closed before this call's turn, or (PostgreSQL) a nested write found its lane lost and rolled back |
| `Rejected` | `Refused "Rejected"` | `OwnershipUnavailable` | PostgreSQL refused a new connection |
| `Cancelled` | `Refused "Cancelled"` | `OwnershipUnavailable` | A signal interrupted the writer wait (Linux and macOS) |
| `ReadOnly` | `Refused "ReadOnly"` | `ContinuityUnavailable` | Write on a read-only session |
| `Capacity` | `Refused "Capacity"` | `Capacity("persistence")` | A bound or the disk margin was reached |
| `Integrity` | `Malformed` | `Integrity("persistence")` | Stored or supplied data broke a rule |
| `SchemaVersion1` | `Refused` (no upgrade) | `Integrity` | A schema version 1 SQLite Store |
| `SchemaVersion2`, `SchemaVersion3`, `SchemaVersion4` | `Refused` (names `store upgrade` with `OLD_STORE_UPGRADER`) | `Integrity` | A SQLite Store of schema version 2 (no Commit attempt), 3 (no Commit author) or 4 (the Commit caller still named `author`) |
| `PostgresSchema2` to `PostgresSchema7` | `Refused` (version 2: create a new Store; versions 3 to 5: names `store upgrade` with `OLD_STORE_UPGRADER`; versions 6 and 7: names `store upgrade`) | `Integrity` | A PostgreSQL Store of schema version 2, 3 (no Commit attempt), 4 (no Commit author), 5 (the Commit caller still named `author`), 6 (no unique object id key) or 7 (the prefix index still there) |
| `UnsupportedSchemaVersion` | `Refused` | `Unsupported` | Diagnostic open of an unknown layout |
| `Unknown` | `Uncertain` | `UnknownOutcome` | Outcome unknown; session quarantined, its connection closed and the writer lane released ([SQLite](sqlite.md#quarantine), [PostgreSQL](postgresql.md#session)); the PostgreSQL Store service's writer and readers reopen at their next call ([writer reopen](postgresql.md#writer-reopen)) |

Source: [`error.rs`](../../../../engine/crates/layerfs-persistence/src/backend/error.rs).

## Demonstration

| Test or example | Command | Platform | Shows |
| --- | --- | --- | --- |
| [`heads.rs`](../../../../engine/crates/layerfs-persistence/tests/history/heads.rs) | `cargo +1.85.1 test --locked -p layerfs-persistence --test history heads` | macOS, Linux (no-sidecar check Linux only) | Project, fork and Commit change the heads exactly; a snapshot has the same heads |
| [`writer_admission.rs`](../../../../engine/crates/layerfs-persistence/tests/sqlite_session/writer_admission.rs) | `cargo +1.85.1 test --locked -p layerfs-persistence --test sqlite_session writer_admission` | macOS, Linux (`Cancelled` Linux only) | FIFO order, `Closed` on close, writers queued behind the lane, self re-entry refused, the directory lock across processes and concurrent opens, its hand-over, and `Cancelled` |
| [`counters_during_lane.rs`](../../../../engine/crates/layerfs-persistence/tests/sqlite_session/counters_during_lane.rs) | `cargo +1.85.1 test --locked -p layerfs-persistence --test sqlite_session counters_during_lane` | any (the foreign-lane case macOS, Linux) | Counter reads return while another thread holds the lane, and while the session waits for another session's lane |
| [`quarantine_release.rs`](../../../../engine/crates/layerfs-persistence/tests/sqlite/quarantine_release.rs) | `cargo +1.85.1 test --locked -p layerfs-persistence --test sqlite quarantine_release` | macOS, Linux; needs `python3` | An uncertain write, alone or nested in a held lane, closes its connection and frees the lane: a raw writer and a second session write at once, and the first session stays quarantined |
| [`lane_liveness.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql_session/lane_liveness.rs) | `LAYERFS_TEST_POSTGRES_URL=… cargo +1.85.1 test --locked -p layerfs-persistence --test postgresql_session lane_liveness` | a PostgreSQL server; prints `NOT_RUN` without the variable | A quarantined session closes its connection (no backend is left idle in its aborted transaction) and the lane row is free; a nested write after its lane connection was terminated fails `Closed` and writes nothing; passing the lane waits for a transaction holding the lane row or the barrier, and is `Busy` at the lock timeout |
| [`sessions.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql_gc/sessions.rs) | `LAYERFS_TEST_POSTGRES_URL=… cargo +1.85.1 test --locked -p layerfs-persistence --test postgresql_gc sessions` | a PostgreSQL server; prints `NOT_RUN` without the variable | The pinned counts of a mount register and release on both engines; a mount on one session refuses a compaction and a removal on another and the reverse; register and release do not wait for another session's held lane; a release after the row was deleted elsewhere, and a stale register, leave no key held ([GC admission](postgresql.md#gc-admission)) |
| [`postgresql_session_keys.rs`](../../../../engine/crates/layerfs-persistence/tests/standalone/postgresql_session_keys.rs) | `LAYERFS_TEST_POSTGRES_URL=… cargo +1.85.1 test --locked -p layerfs-persistence --test postgresql_session_keys` | a PostgreSQL server; prints `NOT_RUN` without the variable | A registration on a Store that moved to a later generation is `StaleStore` and leaves no advisory key held ([PostgreSQL: Session](postgresql.md#session)) |
| [`compact.rs`](../../../../engine/crates/layerfs-persistence/tests/sqlite_compact/compact.rs) | `cargo +1.85.1 test --locked -p layerfs-persistence --test sqlite_compact a_rebuild_collects_a_deleted_project` | macOS, Linux | A rebuild takes a deleted project out whole, with its logical bytes, and leaves the other project as it was |
| [`binding_hint_blocks.rs`](../../../../engine/crates/layerfs-persistence/tests/metadata/binding_hint_blocks.rs) | `cargo +1.85.1 test --locked -p layerfs-persistence --test metadata binding_hint_blocks` | macOS, Linux | Hints merge across blocks without repeats |
| [`acquisition.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql/acquisition.rs) | `LAYERFS_TEST_POSTGRES_URL=… cargo +1.85.1 test --locked -p layerfs-persistence --test postgresql_acquisition` | a PostgreSQL server; prints `NOT_RUN` without the variable | Creating a PostgreSQL Store, refusing a second create, and Init's acquisition over it |

The commands above assume the test environment in [Testing](testing.md): `TMPDIR` and
`CARGO_TARGET_DIR` on ext4, xfs or btrfs (apfs or hfs on macOS).
[`tools/ci/test_store_ext4.sh`](../../../../tools/ci/test_store_ext4.sh) sets both
and refuses anything else before cargo starts.

## Pages

| Page | What it covers |
| --- | --- |
| [SQLite](sqlite.md) | The SQLite backend: schema, sessions, lane, profile, checkpoints, seal, snapshot, heads, acquisition and the former merge tables. |
| [PostgreSQL](postgresql.md) | The PostgreSQL backend: schema, open checks and authority, connections, transactions, publication, acquisition, access and status. |
| [Diagnostics](diagnostics.md) | Read-only Store audits: observations, the SQLite and PostgreSQL audits, table coverage and the structural fallback. |
| [Testing](testing.md) | The filesystem the Store suites need, the harness that enforces it, and the PostgreSQL test server. |

## Format upgrade

`layerfs_persistence::upgrade` (#804) is the only code that converts a
Store across format versions. Each engine has an ordered chain of steps
(`upgrade/chain.rs`); a step converts exactly one version to the next and
the whole chain from the Store's version to the latest runs in one
transaction, checked once before COMMIT. SQLite has no step in this release:
its latest format is the one LayerFS 2.0.0 wrote. Each step embeds, as frozen
shipped text under [`sql/upgrade/`](../../../../engine/crates/layerfs-persistence/sql/upgrade),
every recorded source it accepts and the exact target it produces; nothing
is derived from the current schema constants. Anything else is refused
`Unsupported`, unchanged.

| Engine | Format (raw) | Step | Status |
| --- | --- | --- | --- |
| SQLite | 5 (`user_version` 96–98, 102–104; LayerFS 2.0.0) | — | latest |
| SQLite | 2 to 4 (36–38, 42–44, 56–58, 62–64, 76–78, 82–84; written before LayerFS 2.0.0) | none | refused with [the release that upgrades them](#a-store-written-before-layerfs-200) |
| SQLite | 1, transient 39–41/45–47, retired 1–15 | none | refused by name |
| SQLite | above 104 (a LayerFS `application_id`) | none | `newer`, refused with `upgrade::NEWER` ("newer than this build"), never as outdated |
| PostgreSQL | 6 (LayerFS 2.0.0) | 6 → 7 (#389): the unique `object_location_object_id` key, the `history_serial_seq` and `binding_hint_seq` sequences started from the rows, 64 `store_totals` shards | variants `6` (a fresh schema-6 Store) and `6-upgraded` (one an earlier build brought to schema 6) |
| PostgreSQL | 7 | 7 → 8 (#1417): `object_location_prefix` dropped | variants `7` (a fresh schema-7 Store) and `7-upgraded` (one an earlier build brought to schema 7) |
| PostgreSQL | 8 | — | latest |
| PostgreSQL | 3 to 5 (written before LayerFS 2.0.0) | none | refused with [the release that upgrades them](#a-store-written-before-layerfs-200) |
| PostgreSQL | 1, 2 | none | refused by name |
| PostgreSQL | above 8 | none | `newer`, refused as newer than this build, never as outdated |

The format is read without a full open (`sqlite_format`: the header as the
newest committed WAL frame of page 1 shows it, or the main file; no lock and
no connection; `postgresql_format`: one connect and one `SELECT`), so it
works on a Store this build refuses. An upgraded Store's `attempt` column
(and, when it was upgraded from schema 3 or older, its `caller` after it)
ends the `commit` column list; open compares against the Store's own live
definition, and the doctor's schema checks admit that order beside the
shipped one ([`schema.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/diagnostic/schema.rs),
[`diagnostic/schema.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/diagnostic/schema.rs)).
The runs are on the [SQLite](sqlite.md#format-upgrade) and
[PostgreSQL](postgresql.md#format-upgrade) pages.

### A Store written before LayerFS 2.0.0

Only builds before LayerFS 2.0.0 wrote SQLite formats 2 to 4 and PostgreSQL
formats 3 to 5. The pre-release 2.0.0-rc.2 is one of them: it wrote SQLite
format 3 and PostgreSQL format 4. No stable 2.x release wrote any of these
formats. This release has no step for them: it refuses such a Store and changes
nothing in it. Keep the Store until it is upgraded. A LayerFS 1.x Store is
format 1, which no 2.x release upgrades.

An earlier release upgrades them: the pre-release
[`nightly-20261228-0319`](https://github.com/Ephemeral-AI-Lab/layerfs/releases/tag/nightly-20261228-0319)
on the GitHub releases page. The [installer](../../../install/README.md) takes
its tag with `--version`. The refusal names it (`OLD_STORE_UPGRADER` in
[`error.rs`](../../../../engine/crates/layerfs-persistence/src/backend/error.rs)),
so it has to stay published. LayerFS 2.0.1 has the same steps, but answers
`Busy` for some Stores that this one upgrades (#1613). Both print version
2.0.1. The commit tells them apart: `layerfs --version --json` of the
pre-release prints
`"version":"2.0.1","commit":"c4dda4357882ff5e1bfd3f47db68c519e3766604"`.

- **Find one:** `layerfs store list --with format` names each Store's format,
  also for a Store that does not open. `unknown` means that its machine or
  server did not answer: start it and ask again. The list covers one home. A
  bucket does not record a backup's format; the backup file's header does (4
  bytes, big-endian, at offset 60: 96 to 104 is format 5, 36 to 84 is format 2
  to 4).
- **Upgrade it:** unmount the Store's Workspaces, then run `layerfs store
  upgrade <store>` on it once with that release. With a mount left it answers
  `Busy` and changes nothing.
- **A PostgreSQL Store that is not in the home,** because this release's
  `store connect` refuses it: connect it with that release first, then upgrade
  it there.
- **If you have only a backup of a SQLite Store:** restore it with that release
  under a new name, which upgrades the restored Store, and back that up again.
- **An early format 2 file,** one without the table `gc_intent`, is refused by
  that release too, with `no such table: gc_intent`: see below.

**An early format 2 file** takes one step more. A build of commit `dcd0fa2c30`
adds the table when it opens the Store. It refuses a home of today, and the
pre-release refuses its home, so the Store goes from one to the other as a
backup. Below, `old` is that build (`cargo +1.85.1 build --locked --bin
layerfs` in a checkout of the commit) and `pre` the pre-release.

1. Make an empty home for the old build. It reads `LAYERFS_HOME`, not
   `LAYERFS_ROOT`.

   ```sh
   export LAYERFS_HOME=~/layerfs-old
   echo $LAYERFS_HOME
   old home init
   ```

   Set it in every terminal you use for `old`, and check with `echo
   $LAYERFS_HOME` first. Without it, that build looks at `~/.layerfs`, your
   real home, refuses it, and prints a fix that moves it aside: **do not run
   that fix.**

2. Bring the Store there. If you have a backup of it, connect its bucket and
   restore it under a new name:

   ```sh
   old backup connect b <bucket url> --access-key <id> --key-stdin < secret.txt
   old backup restore b shop shop-early
   ```

   If you have only the Store, copy its folder, name the machine as that build
   does, and connect a bucket or a prefix that holds no file `shop` yet:

   ```sh
   mkdir -p ~/layerfs-old/store
   cp -Rp ~/.layerfs/home/store/shop ~/layerfs-old/store/shop
   sed -i.bak 's/"machine":"[a-z]*-host"/"machine":"native"/' ~/layerfs-old/store/shop/record.json
   old branch list shop/web
   old backup connect b <bucket url> --access-key <id> --key-stdin < secret.txt
   ```

3. Back it up there: `old backup create shop-early b`, or `shop`.
4. In your own home, restore that backup with the pre-release under a new name:
   `pre backup connect b …` with the same address, unless it is connected, then
   `pre backup restore b shop-early shop-2`.
5. This release opens `shop-2`. Look at its files, then back it up again.
6. Then delete `~/layerfs-old`: it holds a copy of the Store and the saved
   login of the bucket.

### The next format change

Freeze the present schema (`tools/store_format.py new-step`) and capture the
fixtures it lacks, add one step and raise the latest format. SQLite format 5
has its three: a Store written new, and two that an earlier release upgraded,
whose columns stand in two other orders. PostgreSQL format 8 has none yet:
capture it first, new and upgraded.

SQLite's next step is 5 → 6: it goes into the shipped chain
([`step.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/upgrade/step.rs)
`Shipped`), whose floor becomes 5, and it must accept all three fixtures of
format 5. PostgreSQL's next step is 8 → 9.

With a SQLite step a real SQLite Store converts again. These tests went with
the old steps and have to come back with it:

- **A restore that upgrades:** `backup restore` of an older backup runs the
  step on its download, and the installed Store is current
  (`worker_upgrade_engine`). No test covers this today, as the command takes
  only the shipped steps.
- **A stop** (Ctrl-C, SIGTERM, a stop through the call surface) in `convert`,
  in `verify` and at `commit` (`layerfs-cli` `stage_stop`, `layerfs-api`
  `upgrade_cancel`).
- **A kill** in `convert` and after the COMMIT (`stage_stop`,
  `store_process`).

Until then the engine's tests stop and kill a run through a small step of
their own (`tests/support/small_step.rs`). In `layerfs-store` and `layerfs-api`
a made-up worker and a made-up dead upgrade stand in for the command, and a
PostgreSQL Store is stopped in a real `convert`.
