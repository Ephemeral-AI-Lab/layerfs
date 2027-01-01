# Construction

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

How one captured generation becomes one canonical filesystem root in the Commit's Save, within [Commit](README.md).

| | |
| --- | --- |
| Source | [`layerfs-vfs/src/construction`](../../../../engine/crates/layerfs-vfs/src/construction), [`src/workspace/commit/captured.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/captured.rs), [`pipeline.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/pipeline.rs), [`producer.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/producer.rs) |

## Driver (`store/captured.rs`)

```text
 BoundWorkspace::commit_captured(options)
   admit_commit
   commit_admitted( construct = |save, capture, _| {
       acquire_captured_reader, acquire_operation      (two owner jobs)
       ConstructPool::construct(save, Staging{save.sink()}, |objects, sink|
           CapturedNamespace::new(
               workspace, overlay, reader, owner, private_notes, &file_notes)
               .with_digests(StoreDigests)          (Store construct pool)
               .construct(policy, capacities, objects, sink))
       classify(result, first original cause)
   })
   size and hints use attempt.notes (private MergeRecords), then drop it
   (or drop it before merge_candidate when the Branch head moved)
   release_captured   (reader, then operation owner; their reclamation
                       stays queued; handed to the reclaim thread
                       after the answer)
```

| Piece | What it does | Source |
| --- | --- | --- |
| `commit_captured`, `commit_captured_via` | Product constructor: the driver plus owner acquisition and release | [`captured.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/captured.rs) |
| `commit` | Same driver with a caller-supplied constructor (driver tests, `Service::execute`) | [`run.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/run.rs) |
| `Staging` | On the Commit thread, forwards each `FinalizedObject` to the Save's sink and offers it to `ConstructedObjects` for the shared cache | [`captured.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/captured.rs) |
| `classify` | Turns a Content label back into the first original cause (`Owner`, `Content` with provider, `Workspace`) | [`captured.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/captured.rs) |
| Policy | `store.policy().construction()`: the same policy Init uses | [`captured.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/captured.rs) |

The request number of both owners is the capture's generation number; only
Commit acquires them, one capture at a time, so it is unique.

## Namespace construction (`construction/namespace`, `driver.rs`)

```text
 CapturedNamespace::construct
  1 bind     reader engine == route engine; base rebound to reader.root()
  2 begin    CONTEXT record (unsealed)
  3 names    pass over captured names  -> HEADER per changed parent;
             remember same-path base files (at most 65,536 hints);
             PostgreSQL: a captured page's names looked up together
  4 values   pass over captured inodes -> VALUE; changed files built;
             the HEADER of a directory that came and went taken back
  5 seal     CONTEXT record with totals
  6 update   Cursor over sealed records -> Content
             update_filesystem_streamed_backed -> new FilesystemRootId
```

| Inode row | Value built | Content entry point | Source |
| --- | --- | --- | --- |
| Fresh file whose digest names a saved root | That root, reused | none | [`inodes.rs`](../../../../engine/crates/layerfs-vfs/src/construction/namespace/inodes.rs) |
| Fresh file below 32 KiB | The same root and offer as in the next row, from its complete bytes, read [several files to a job](#small-new-files-of-one-inode-page) | `construct_bytes_with_predecessor` | [`namespace/small_files.rs`](../../../../engine/crates/layerfs-vfs/src/construction/namespace/small_files.rs) |
| Other fresh file | New file root from captured runs; a rename predecessor, else the base file at the same path, is offered as delta base; on PostgreSQL those of a page are [resolved together](#earlier-versions-of-one-inode-page-414) | `construct_runs_with_predecessor` | [`file/owner.rs`](../../../../engine/crates/layerfs-vfs/src/construction/file/owner.rs) |
| Base file whose bytes the capture left (mode, mtime or link count only) | Base content root kept: no Store read, no construction (`files_kept`) | none | [`namespace/base_files.rs`](../../../../engine/crates/layerfs-vfs/src/construction/namespace/base_files.rs), [`file/kept.rs`](../../../../engine/crates/layerfs-vfs/src/construction/file/kept.rs) |
| Changed base file whose content is stored whole before and after | One object from its complete runs: the bytes the capture left come from the retained `FileView`, the others from the overlay, each read once. No edit plan, no record; the root is the plan's | `construct_next_whole` | [`file/owner.rs`](../../../../engine/crates/layerfs-vfs/src/construction/file/owner.rs) |
| Other changed base file | Indexed edits over the retained `FileView`; its length and root come from its page's window. Changed mapping pages are [held in memory](../../core/files/edits.md#held-pages) until they are final; the file's private `MergeRecords` holds its edit plan only, 64 edits to a record and one job to at most 64 KiB of records (scratch record format version 2: old version-1 rows are refused rather than misread; private Commit notes only, never in the Workspace overlay or the Store); the last `EDITS_AHEAD` edits and one job's records are kept | `apply_indexed_edits_view` | [`file/owner.rs`](../../../../engine/crates/layerfs-vfs/src/construction/file/owner.rs) |
| Fresh symlink | Target from the capture | `emit_symlink` | [`inodes.rs`](../../../../engine/crates/layerfs-vfs/src/construction/namespace/inodes.rs) |
| Fresh directory | Page built by Content from its header; one without names gets a header for no change | streamed update | [`inodes.rs`](../../../../engine/crates/layerfs-vfs/src/construction/namespace/inodes.rs) |
| Base inode whose kind, content, links, mode and mtime all match its row | Base row kept exactly | none | [`inodes.rs`](../../../../engine/crates/layerfs-vfs/src/construction/namespace/inodes.rs) |
| Changed mode or time (a time-only change included, layerfs-project#387) | Fresh metadata tree, or base tree patched | attribute build or patch | [`inodes.rs`](../../../../engine/crates/layerfs-vfs/src/construction/namespace/inodes.rs) |
| Non-root row with `nlink` 0 | Skipped (tombstone); of a directory created in the capture the header goes, if names left under it had one written | none | [`normalize.rs`](../../../../engine/crates/layerfs-vfs/src/construction/namespace/normalize.rs) |

### Base files of one inode page (#810 F5)

Before its rows are built, each captured inode page (at most `PAGE_ROWS` =
1,024 rows) decides its live base regular files together
([`namespace/base_files.rs`](../../../../engine/crates/layerfs-vfs/src/construction/namespace/base_files.rs)):

```text
 page rows + their base records (one lookup_inodes demand, as before)
   for the live base regular files of each RECORD_ROWS (64) rows:
     captured_written_files  one job, one statement: a data row, a piece or
       bytes past what is inherited?  None: kept::inherited(overlay) for each
     no content of its own  and  size == base length -> kept
   base length: remembered for that root, else in the one length demand
   one length demand  (FileLengths::file_lengths: undecided + to open)
   BaseView::base_files: their roots fetched into the cache in batches
     of at most 4 MiB (and 1/4 of the allowance) by the lengths' bound
   per row: kept -> base content root; opened -> captured_file_in(window)
```

| Rule | Detail | Source |
| --- | --- | --- |
| When a file is kept | Every byte of `[0, size)` is the lower view's byte at the same offset **and** `size` equals the base file's length. With one retained layer the overlay answers the first part for up to 64 files at once: the layer has no data row, no reference piece and `inherited_cutoff` at its size. A row from before a cut counts as content there; such a file is opened and its construction keeps the root. With more layers each file is asked alone (`kept::inherited`: one inherited gap from offset 0, no live cell in any retained layer, no cutoff or end making a byte zero, no reference piece). A shrink leaves inherited bytes over the shorter size, so the length check is what rejects it; any other overlay state is constructed as before | [`file/kept.rs`](../../../../engine/crates/layerfs-vfs/src/construction/file/kept.rs) |
| Why it is exact | With those facts the existing path normalizes zero edits and returns the base root; keeping that root gives the same value, and mode and mtime are still decided by the row (`unchanged`, `metadata`) | [`inodes.rs`](../../../../engine/crates/layerfs-vfs/src/construction/namespace/inodes.rs) |
| Base length | A pure function of the immutable content root: the cache's remembered length (only provider answers and a published Commit's own whole-file objects are remembered), else the window's provided length | [`base/batch.rs`](../../../../engine/crates/layerfs-vfs/src/base/batch.rs) |
| Opened files | One length demand per page (the provider's answer, checked against the opened view as before) and one or more bounded prefetch batches; a root over the batch bound is read on its own when opened | same |
| Failures | One attempt. A failed question about one file is that file's custody (as a failed preparation keeps it); a failed question about several, length demand or batch is the namespace's original failure | [`namespace/base_files.rs`](../../../../engine/crates/layerfs-vfs/src/construction/namespace/base_files.rs) |
| Memory | One page's lengths and at most one batch in flight; fetched roots live in the existing bounded cache allowance | [`base/batch.rs`](../../../../engine/crates/layerfs-vfs/src/base/batch.rs) |

### Small new files of one inode page

A new file has its own row, its bytes and nothing below them, so the page
that holds its row can say what to read. The page's small new files (1 byte
to 32 KiB) form groups of at most 32 files and one `READ_WINDOW` of bytes,
and `captured_small_files` answers a group in one owner job with one
statement over the rows of its serials
([`namespace/small_files.rs`](../../../../engine/crates/layerfs-vfs/src/construction/namespace/small_files.rs)).

| Rule | Detail |
| --- | --- |
| Given | A file whose rows are its own dense bytes from the first to the last, without a gap. A hole, a mask, a piece of committed content, a row from before a cut or a second retained layer leaves the file out, and its captured runs build it |
| Group | Ends at a symlink and at a file that is neither empty nor a small new one, whose rows the statement would pass over, and before the 33rd file |
| Lock | One job holds the Workspace lock for at most 64 rows and one `READ_WINDOW`, as a job of captured runs does |
| Rows of the page | A file's construction uses the inode row of its page, new or changed, and does not ask for it again |
| Failures | One attempt. A refused read is the namespace's original failure, as that of a page is. A refused object is the file's own custody |
| Memory | The bytes of one group |

### Earlier versions of one inode page (#414)

A tree built again (`rm f` then a new `f`, `git checkout`, a compiler's
output) replaces its files with new inodes. Each is offered the base file it
replaced as a delta base. On a provider that supports batched chain reads
(PostgreSQL) those earlier versions are resolved together
([`base/earlier.rs`](../../../../engine/crates/layerfs-vfs/src/base/earlier.rs));
on SQLite each is resolved as its file is constructed.

```text
 names pass, per page of captured names (at most 1,024)
   BaseView::children    their parents' inodes, the directory pages, then the
                         children's inodes: one demand wave per tree level
 values pass, per page of captured inodes (at most 1,024)
   BaseView::earlier     the earlier inodes: one wave per level; then one
                         length demand for all their roots, and the roots
                         in batches
     files of at least the small-file threshold (constructed in chunks):
       an earlier version stored whole has no chunk to offer: dropped
   Earlier::root         before each run of chunked files: their earlier
                         mappings, one demand per mapping level for the run
   construct the page's files
```

| Rule | Detail |
| --- | --- |
| Batch bound | At most 4 MiB, and a quarter of the cache's allowance, by an upper bound known before the demand: a root by its length, a mapping by its extent count. A larger root is read on its own; a larger mapping is read by its own file, a page at a time |
| Mapping pages asked for | The branch pages the file's page hints collect (at most 64) and the other pages that start before the new file ends. What the alignment reads past that end it reads itself. Over a long run of zeros, or after repeated insertions, the alignment skips some of those leaves: they are read for nothing, within the batch bound, and one of them lost or damaged refuses a Commit that one file at a time would not |
| Small files | Constructed whole. The earlier root is read with the page's others before the file is built, as one file at a time reads it, and named to the Save as a delta base |
| A file equal to a small file's earlier version | Its own, or another's when files trade their bytes. The Save keeps the stored object and drops the bytes just built. The stored one is read too, on its own file's page, so the Commit is refused if it is damaged. A file already [reused by its digest](#namespace-construction-constructionnamespace-driverrs) names no earlier version and reads nothing |
| Damaged earlier version | The Commit is refused in construction, before the page's first file is built: every earlier root is read, and its content and its catalogue length are checked, whether the Save uses it or not. The Save cannot be left to find it: it may try a file against what it remembers of an object an earlier Commit of the same open stored, and answer a Commit whose file cannot be read. A root whose bytes the Workspace's cache still holds is not read from the Store again, in a batch or one file at a time, so damage done since is not noticed. An old chunk's payload is read only when the Save tries a changed chunk against it, as one file at a time |
| Lost earlier version | Refused, whatever the new bytes, once the reader finds it missing: the page's length demand asks for every earlier root, its length remembered or not. A reader that remembers where the object was does not notice the loss, in a batch or one file at a time |
| Failures | One attempt. A failed demand is the namespace's original failure, before history publication. A page of names is asked for whole, also past the limit on names offered an earlier version, so a directory or inode page only those names need refuses the Commit when it is lost or damaged |
| What is stored | The same roots, records and stored bytes as one file at a time: the offers are the same, only the demands are shared |
| Memory | One page's rows and mapping states; one batch in flight; fetched objects live in the existing bounded cache allowance |

[`replaced.rs`](../../../../engine/crates/layerfs-vfs/tests/captured_namespace/replaced.rs)
compares both ways object by object and offer by offer;
[`replaced_files.rs`](../../../../engine/crates/layerfs-store-service/tests/commit/replaced_files.rs)
pins the round trips and what is stored on both backends.

### Acknowledged Save bodies

While a PostgreSQL captured Commit accepts output, payload packs with
acknowledged winning locators may occupy the unused portion of the existing
2 MiB published-body cache. Metadata keeps its existing priority. Save
reads authenticate a retained body through the same complete-pack checks as
a fetched body. A missing or evicted body is fetched by its winning locator. For
single-group reads of a multi-group whole-file pack, the Save retains the
authenticated requested group in its existing dependency pack allowance.
Once the retained groups of a pack cover half its bytes, the next read keeps
the whole authenticated pack instead, so its remaining groups are served from
the cache. Other pack formats and multi-group demands keep their ordinary
admission.

[Published body admission and eviction](../../../../core/crates/layerfs-storage/src/read/source/fetch.rs)

### Batched inode leaf reads

On captured Commits whose provider supports batched chain reads, the sorted
inode merge uses the next 1,024 checked final serials to identify stored
leaf siblings that the edit reaches. It requests up to 64 leaves through
the existing authenticated read port. Canonical pages, IDs, inline
change records and one decode slot fit within 1 MiB. The pages also
charge the existing sorted scratch budget. The merge consumes the
pages in serial order and fetches newly required neighbours on demand.
Once the sealed input exceeds one 64-row record job, validation, reference
reduction, and the inode-leaf and directory-root cohorts consult the
captured base's existing authenticated cache, reusing up to 2 MiB of
resident canonical bytes per demand. Only missing pages go
through the Save read port. Reads of newly accepted Save objects keep
their separate capability. A failed group returns its original provider
error. A failed captured PostgreSQL construction drops its unsent
producer batch. Earlier acknowledged Save batches remain registered
under the normal Save custody rules.

[Read planning and consumption](../../../../core/crates/layerfs-content/src/filesystem/tree/pages/read_ahead.rs)

### Pooled values on the PostgreSQL writer

When a captured Save needs more than 4,096 stored ordinals for one existing
512 KiB pooled-value window, the writer sends the first 4,096 and the
remainder as two ordinary immutable statements in one flight. The
published, held, and Save-private values stay on their existing paths.
Each statement checks the Store generation. Replies are decoded in order
through the existing checked packed-block reader.

The flight asks for at most 7,182 values, or 524,286 bytes of decoded
payload. Each requested ordinal can select at most one packed-block row,
counting the predecessor at the start of each run. The existing 4,000-byte
body cap and wire framing bound both replies below 32 MiB even for sparse
requests or malformed block contents. Retained caches and publication
are unchanged. SQLite, Init, and a demand of at most 4,096 ordinals
keep one ordinary statement per slice.

### Logical accounting after construction

For a captured Commit whose sealed headers and values exceed one record
job, the sorted inode merge observes each changed serial's
original and final canonical values. That includes link-count changes,
fresh values and removals released with a dropped directory. It records
the same file roots and signed weights as the inode-table difference.
Full windows of 1,024 weighted roots occupy 48 KiB each in the namespace's
private notes. Its partial window is resident, together with
the existing bounded changed-directory hints. The count reads one
window at a time.

After Save finish, the Commit uses these observations only when the
selected before and after roots match the construction roots. It resolves
lengths through the authoritative Storage reader, including for a held
Save. Merge and whiteout rewrites with different roots use the immutable
inode-table difference. Small captured Commits and Namespace Init retain
their existing count paths. The Commit retains the operation
owner through accounting and its existing outcome and release boundaries.
A record or length refusal ends that attempt before history publication.

### Captured directory binding hints

The same route records each new or changed name binding
as the canonical directory merge consumes it. The final inode merge checks
each contributing parent's rebuilt root against its surviving directory
value. A parent with a final tombstone contributes no binding hints. A mismatched proof fails the capture. If a final inode replaces a
directory listing without an observed directory merge, Commit uses the
canonical binding comparison for that root pair. Provisional and certified blocks live in the namespace's private notes
(`MergeRecords`) and are read back from that backing; Commit drops them with
the backing after hints are collected or recorded, never in the Overlay.

One record holds at most 64 events and 17,408 bytes of encoded payload.
A binding uses 17 bytes plus the full name in each stream. A provisional
end-of-parent marker uses 41 bytes. The reader checks order across records
and carries one write batch of at most 4,096 hints. An indexed keyset
read holds up to 64 record blocks and 64 KiB of encoded bytes. Batches to the
notes backing stay inside the same 65,536-byte retained-input envelope. An exact
root-pair match lets Commit read the certified blocks kept in the notes backing:
a batch within one hint transaction is collected before Save completion, and a
larger batch is recorded after the held Save publishes. A different root pair
selects the canonical directory comparison.
A failed record job returns the original error with any acknowledged writes
in their existing custody.

[Record format and proof](../../../../core/crates/layerfs-content/src/filesystem/construction/captured_bindings.rs)

### Base directory reads (#810 F3)

Step 6 rewrites every changed base directory from its stored root page,
without reading one page at a time:

| Read | Grouping | Bound | Source |
| --- | --- | --- | --- |
| Base root pages the update rewrites | Content's directories phase takes rows a window of whole base-read batches at a time (`batch × max(1, 256 / batch)`; 256 at the default batch 32). One inode demand per level resolves the existing parents of the window; the base roots of its rewritten directories are then read in row order in grouped demands of at most `PAGES_AHEAD` = 256 ids, and each row decodes the page handed to it (`Engine::fetched_root`) instead of a point read | 256 pages of at most 8,192 bytes (2 MiB) and one window of rows; deeper pages of a large directory are still read as the merge reaches them | [`directory/read_ahead.rs`](../../../../core/crates/layerfs-content/src/filesystem/tree/directory/read_ahead.rs), [`operation.rs`](../../../../core/crates/layerfs-content/src/filesystem/construction/operation.rs), [`pages/finish.rs`](../../../../core/crates/layerfs-content/src/filesystem/tree/pages/finish.rs) |
| Chains of a grouped demand's stored objects | The Save's read (`Save::read_objects`) locates the chains of the stored objects of a demand of more than one a level at a time, one locate per level for all of them (`read::prefetch::chains`, as the Store's own reads do), before rebuilding each object. Where the Store's reads page (hints trusted, and batched group reads as on PostgreSQL, or known chains) it pages them as they do (#272 P1b): by physical place, one `read_groups` of at most 2 MiB per page, each pack planned as its acquisition would be (PostgreSQL takes packs up to 256 KiB whole, so the Save's later demands find them cached), that page's chains walked and its objects rebuilt before the next page is read, so a page's packs cost one trip instead of one each. Once the rest of a demand is compact inode rows alone, it pages nothing and keeps the one prefetch. When several paged objects fail, the Save's remembered failure is the first in physical order; objects not paged fail in demand order, as before | The Save's pack cache | [`save/provider.rs`](../../../../core/crates/layerfs-storage/src/save/provider.rs) |

A grouped demand runs once. On failure it returns the provider's original
error at the group's first row and ends construction before history
publication. Earlier acknowledged Save batches remain in the Store. Each
batch uses a transaction separate from history publication. See
[Save wave registration](../../../../core/crates/layerfs-storage/src/save/prepare/wave.rs)
and the [Commit driver](../../../../engine/crates/layerfs-store-service/src/workspace/commit/run.rs).
Save reads begin with locator hint binding disabled. The pooled leaf
preparation reuses the grouped chain walk for the same demand and prepares
another window at the first unresolved leaf outside the current one. The
retained value budget stays 512 KiB. Wave selection walks the chains of
its own stored leaf bases after the guarded base verification has ended.
The captured PostgreSQL Save's canonical inode chain reads may keep complete
metadata packs up to 128 KiB each. The same 2 MiB dependency cache pays for
their full encoded length and holds nearby groups for subsequent chain steps.
Promotion checks the range plan's directory first, and complete bodies use
the existing pack authentication. The grouped PostgreSQL reply identifies
each pack's result. A missing or malformed pack named only by a chain hint
can invalidate that hint. The same failure on a pack named by an
authoritative locator, or an error of the whole query, ends the read.
The reads preserve the resulting roots and stored objects. `commit_batched_directories.rs` pins the counts and
`commit_fault/directories.rs` faults the steps (every one with `--all-steps`) of a grouped read
([Demonstration](README.md#demonstration)).

Backed validation reads the existing parent inodes of up to 128 streamed
directory headers in one demand per level. It holds only header descriptors
until processing their names and keeps placement guards in the original
64-row classification windows.

The indexed release seed groups the immutable base-inode lookups of whole
backing waves into a window of up to 256 rows. It writes the original guarded
jobs in FIFO order. The final pass shares each level’s base reads across up
to 256 rows, the first reads of these pages when no name was removed, and
emits final rows in serial order. Descendant release
advances its frontier after each page.

Validation keeps the consecutive suffix of the fresh inode serials whose
absence was checked against the base. Binding classification reuses that proof
for children in the suffix, charging the same logical demand without reading
the inode table again. The proof holds two serials across allocation batches
and leaves the classification window and memo bounds in place.

Every read goes through the captured reader, the attempt's sealed records or
the immutable base bound to the reader's root; current active state is never
read, so mutations made after the capture are absent from this root and
present in the next. A Commit never materializes a native tree or calls
Project Init.

## Records (`namespace/records.rs`, `cursor.rs`)

```text
 namespace private notes (MergeRecords, 4 MiB budget, scratch spill)
  key = kind (u32) .. serial (u64, big-endian)  -> key order = serial order
  +---------------------+-------------------------------------------+
  | CONTEXT 0x434E_0000 | reader identity, base, totals, sealed     |
  | HEADER  0x434E_0001 | parent serial -> changed-name count       |
  | VALUE   0x434E_0002 | serial -> dense rank if fresh, then the   |
  |                     | typed final inode value                   |
  +---------------------+-------------------------------------------+
  each changed file: its own private MergeRecords (4 MiB budget)
```

| Rule | Value | Source |
| --- | --- | --- |
| Changes per guarded job | At most `RECORD_ROWS` = 64, ordered by kind then serial | [`normalize.rs`](../../../../engine/crates/layerfs-vfs/src/construction/namespace/normalize.rs), [`types.rs`](../../../../engine/crates/layerfs-overlay/src/contract/types.rs) |
| Cursor windows held | `WINDOWS` = 16 per record kind, each at most `RECORD_ROWS` (64) rows; of the names the last pages read, `PAGE_ROWS` (1,024) names in all. A page that goes on over several directories has at most `NAMES_ACROSS` (128) names, because the job that reads it holds the Workspace lock. A pass goes on from a held window or page, and a held page also answers the check of each of its names: a change within them is read once, whatever the number of passes. A pass that comes to the next changed directory reads its page on over the directories after it, so many small ones share a page; a directory asked for out of its turn (the parent of a renamed directory) is read alone | [`cursor.rs`](../../../../engine/crates/layerfs-vfs/src/construction/namespace/cursor.rs) |
| Rows of one page job | A captured page (inodes, names) has up to `PAGE_ROWS` (1,024) rows and is read in jobs of `JOB_ROWS` (256): a job holds the Workspace lock, and whoever waits for it comes in between them | [`captured_namespace.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/ports/captured_namespace.rs) |
| Second attempt on one backing | Refused by the guarded `CONTEXT` write (guarded on absence); every Commit attempt gets a fresh private backing | [`normalize.rs`](../../../../engine/crates/layerfs-vfs/src/construction/namespace/normalize.rs) |
| Digest lookups | `FILE_DIGEST_WINDOW` = 1,024: one `file_roots` and one `record_file_digests` call per captured inode page | [`digests.rs`](../../../../engine/crates/layerfs-vfs/src/ports/digests.rs) |

Working notes never touch the Workspace's overlay. The namespace's notes are
one `MergeRecords` and each changed file's edit plan gets one fresh
`MergeRecords` of its own (private records have no per-file part, so one
file's notes are used at a time). Each is resident up to 4 MiB
(`COMMIT_NOTES_BYTES`) and past that spills to an unlinked private file in the
Store's configured spill folder (or, when none is set, the process's
temporary folder on a local disk), opened directly from that scratch
directory with no Store connection, no SQLite writer and no Workspace
lock; dropping it frees the memory and the file. On a folder that is not a
local disk only a Commit whose notes pass their budget fails, and its
changes stay in the Workspace. Content's filesystem state reads and writes the
namespace's notes through `Backing`
([`records.rs`](../../../../engine/crates/layerfs-vfs/src/construction/namespace/records.rs)).
`store-service` wraps each private `MergeRecords` so its first spill refusal's exact
`PersistenceError` is kept beside the notes: a refused build, count or hint read reports
it as `CommitError::Storage` (the same refusal class a merge's records report), never
`NoteRecords`' generic Content label.
After the build the namespace's notes are handed back for the logical size
count and binding hints and dropped once the hints are written. When the
Branch head moved and the candidate has to merge, they are dropped before the
merge so two sets of notes are never resident, and size and hints are computed
from the merged trees instead.

## Outcome (`outcome.rs`)

| Type | Holds | Source |
| --- | --- | --- |
| `CapturedNamespaceAttempt` | `result` (`FilesystemResult` or a Content label), `logical_changes` (post-build count inputs), `notes` (returned namespace notes backing, dropped after hints or before merge), `custody` | [`outcome.rs`](../../../../engine/crates/layerfs-vfs/src/construction/outcome.rs) |
| `CapturedNamespaceCustody` | `reader`, `operation`, `records`, failing `file`, first `failure`, `work` | [`outcome.rs`](../../../../engine/crates/layerfs-vfs/src/construction/outcome.rs) |
| `CapturedNamespaceWork` | Counted work: rows, pages, headers, values, files, reuse, record jobs, phase times, and `file_chunk_ns`: the consumer's wall on the changed files' whole-file runs, after each run and after the last (chunking, hashing, mapping and accepting), inside `file_ns`. A file built from indexed edits, or from bytes read with its neighbours, reads no whole-file run and adds nothing | [`outcome.rs`](../../../../engine/crates/layerfs-vfs/src/construction/outcome.rs), [`file/source.rs`](../../../../engine/crates/layerfs-vfs/src/construction/file/source.rs), [`file/owner.rs`](../../../../engine/crates/layerfs-vfs/src/construction/file/owner.rs) |
| `CapturedConstruction` | Store-side receipt: work, counters, unreleased owners, release error, and `CommitHandoff`, both threads' hand-off walls | [`outcome.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/outcome.rs) |

Exactly one of `file`, `failure` and `records.failure` holds the first
failure. `construct` consumes the attempt, so a failed attempt cannot run
again; the custody value releases nothing on `Drop`.

## One producer (`store/pipeline.rs`, `store/producer.rs`)

```text
 Commit thread: capture -> begin_save -> queue its job --.   (holds the Save)
                accept batches, answer reads  <-----------+-- queue: 32 msgs
                await its job -> finish -> publish -> install
 construct pool (up to 4 per Store, started lazily on demand; no Save):
   job:          names -> values (one file at a time) -> update
```

| Rule | How the source holds it | Source |
| --- | --- | --- |
| Small construct pool per Store | `ConstructPool` starts `layerfs-commit-construct` threads lazily as concurrent Commits need them, up to `MAX_CONSTRUCT_THREADS` (4), and joins them when the Store drops (an `UpToDate` Commit starts none; sequential work keeps one thread). Every Commit's producer is one job in the shared FIFO queue, so up to 4 Workspaces construct in parallel without head-of-line blocking while thread count stays bounded. The pool's lock is held only to enqueue, pop, start a thread lazily, or signal teardown, never while a job runs, waits on its Save pipe, or is joined | [`pipeline.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/pipeline.rs), [`handle.rs`](../../../../engine/crates/layerfs-store-service/src/store/handle.rs) |
| A job owns its Commit and nothing else | Each job carries what its producer reads (`StoreOperation`, captured reader, operation owner, and `Arc<dyn HistoryCatalog>` for digests) with a queue and a completion channel of its own. `Pipe`, `CapturedNamespace`, `StoreDigests` and the history handle drop on the construct thread before the answer reaches the Commit thread; `StoreOperation` returns with the attempt for `classify` (or drops on unwind). Nothing of a Commit stays for the next, a refused or unwinding one included | [`captured.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/captured.rs), [`pipeline.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/pipeline.rs) |
| One `Storage` handle per Commit | `Producer::take` returns the Workspace's idle handle, else the Store's idle one, else a new one (`keeping_ordinals`); a taken handle is in no slot. A completed Commit keeps its handle for the next. A handle dropped in order first returns the ordinals it kept (`release_kept_ordinals`, one write, never retried): a Workspace close whose handle finds the Store's idle slot taken (the one of the two whose kept ordinals end later is released, the other kept) or whose overlay close fails (the handle stays idle), a Store close (`Store::release_producer`, also when an SDK release finds a call still running) and a Commit that failed definitely, with the unused rest of a Save that failed; a Commit refused `Busy` or by a lock timeout keeps its handle for the next Commit instead; an unknown outcome leaves them lost (#768). `branch.merge` and `branch.publish` save without a Workspace: they take the Store's idle handle the same way for the length of the call and return it when the call ends, however it ends (`Store::lend_producer`), so they need no reservation of ids for a few new pages | [`producer.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/producer.rs) |
| One file under construction | The values pass builds each changed file in turn on the one producer thread | [`normalize.rs`](../../../../engine/crates/layerfs-vfs/src/construction/namespace/normalize.rs) |
| Objects in emission order | One FIFO queue; the Commit thread, which owns the `!Send` Save, accepts each batch in order | [`pipeline.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/pipeline.rs) |
| Hand-off walls are observations | `CommitHandoff` on the Commit's receipt holds the Save thread's wall accepting objects and answering reads (`accept_ns`, traced as `save.accept`) and waiting for the producer's next message or its result (`wait_ns`, immediate receives included), and the producer's wall handing messages to the queue (`blocked_ns`, non-blocking sends included) and waiting for a read's answer (`read_wait_ns`). The two threads' walls overlap each other and the Commit's phases, so none adds to another; all are zero until the pipeline has run | [`pipeline.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/pipeline.rs), [`outcome.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/outcome.rs) |
| Same-Save reads see every earlier object | A read hands over the pending batch, then asks on the same queue and waits. No canonical-length lookup (#272) crosses it: the pipe keeps the default no-answer, so a read through it is served in today's waves. Construction reads a chunked base through the base's `CanonicalClient`, which asks lengths of its own upstream (one lookup per segment lookahead of more than 32 objects); the merge marker scan asks the Save on the calling thread | [`pipeline.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/pipeline.rs) |
| Bounded memory | The hand-over queue is `QUEUE_SLOTS_SQLITE` = 8 messages (SQLite) or `QUEUE_SLOTS_PG` = 32 messages (PostgreSQL); a batch holds at most `BATCH_BYTES` 256 KiB and `BATCH_OBJECTS` 512, or one larger object alone: 2 MiB in flight on SQLite and 8 MiB on PostgreSQL at the default small-file threshold (half a wave each); one larger object occupies its slot alone | [`pipeline.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/pipeline.rs) |
| Captured ports off kernel workers | The producer thread runs the captured ports, each one short owner job; it is never a kernel receive or request-service worker | [`captured_namespace.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/ports/captured_namespace.rs) |
| No lock across Store I/O | Neither thread holds the Workspace lock between jobs | [`jobs.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/jobs.rs) |
| Shared encoder | Content builds objects, Storage `SaveSink` saves them, Persistence writes them | [`captured.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/captured.rs) |

| Failure | What happens |
| --- | --- |
| The Save refuses an object | The Commit thread stops accepting and closes the queue; the producer's next hand-over is refused. The Save's error is the first cause (`CommitError::Construction` with the producer's result as `original`); later objects are dropped |
| A same-Save read fails | The Save keeps the read's error; the producer gets the read's Content error |
| Construction fails | The producer ends with its first original cause; the Commit thread drops the Save unfinished |
| The producer panics | Its sender closes, the Commit thread stops waiting, and the panic resumes on the Commit thread; the job's state is dropped on the construct thread, which then serves the next Commit |
| A construct thread cannot be started | `CommitError::Context`, before queueing the job; no thread is added, and later Commits may still start one |
| The construct pool is closed when a Commit queues its job | `CommitError::Context`, before any construction; it cannot be while the Store lives, since only the Store's drop closes it |

Nothing is retried or replayed. Each wait polls its queue for `POLL` (200 µs)
before it parks, because a small Commit makes only about a dozen hand-overs.
Commit has no deadline or cancellation of its own; the no-change `UpToDate`
shortcut runs before any construct thread is started, so a Store whose
Commits were all `UpToDate` has none. Traced, the producer's own
`construct` tree is attached below `captured.namespace`, beside `save.accept`
(the Commit thread's time accepting objects and answering reads). That tree
grows with the changed files, as a merge's does with its entries, so all
phases of a Commit together attach at most 768 of the recording's 1,024
nodes and the rest is left for the phases after them.

One producer per Commit, and the Store's bounded construct pool (at most 4
threads), hold by construction, and no setting or environment variable changes
either: [`producer_profile.rs`](../../../../engine/crates/layerfs-daemon/tests/store/producer_profile.rs)
shows the Store's first Commit starting one thread and later sequential
Commits adding none, and [`pipeline.rs`](../../../../engine/crates/layerfs-store-service/tests/commit/pipeline.rs)
checks sequential, 8-way concurrent, parallel-with-large, and refused Commits
while verifying construct threads stay within 1..=4 and exit when the Store
drops. Project Init keeps its own parallel profile
([Project Init](../project-init/README.md)).

## Related

- [Commit](README.md): capture before, publish and install after.
- [Overlay](../overlay/README.md): captured generations and operation records.
- [Core: Files](../../core/files/README.md), [Core: Filesystem trees](../../core/filesystem-trees/README.md): the Content algorithms called here.
- [Core: Physical storage](../../core/physical-storage/README.md): the Save the objects go to.
