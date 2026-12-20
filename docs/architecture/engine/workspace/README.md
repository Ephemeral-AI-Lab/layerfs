# Workspace

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

The filesystem semantics of a mounted Workspace: a complete mutable view of one immutable committed root, composed from demand-read base objects and the Workspace's own overlay rows.

| | |
| --- | --- |
| Layer | [Engine](../README.md) |
| Crates | `layerfs-vfs` (its `construction/` belongs to [Commit](../commit/README.md)) |
| Source | [`base`](../../../../engine/crates/layerfs-vfs/src/base), [`operations`](../../../../engine/crates/layerfs-vfs/src/operations), [`mutation`](../../../../engine/crates/layerfs-vfs/src/job), [`workspace`](../../../../engine/crates/layerfs-vfs/src/binding), [`ports`](../../../../engine/crates/layerfs-vfs/src/ports) under `engine/crates/layerfs-vfs/src` |
| Uses | [Overlay](../overlay/README.md), [Core: Objects](../../core/objects/README.md), [Core: Files](../../core/files/README.md), [Core: Filesystem trees](../../core/filesystem-trees/README.md) |
| Used by | [Store calls](../store-calls/README.md), [Commit](../commit/README.md), [Kernel routes](../kernel-routes/README.md), [Daemon](../daemon/README.md) |
| Flows | [A Workspace session](../../flows/workspace.md), [A Commit](../../flows/commit.md) |

## Picture

```text
 any process that sees the mount            SDK file.* calls
        | ordinary syscalls                        |
        v                                          v
 +---------------+                          +-------------+
 | Kernel routes |  kernel visits           | Store calls | MutationPlan
 +---------------+                          +-------------+
        |                                          |
        v                                          v
 +------------------------------------------------------------------+
 | Workspace: Route, base cell (BaseView), Serials                  |
 |   Operations (lookup, stat, list, read) ---> Mutation (plan,     |
 |                                               NamespaceJob)      |
 |   Base: BaseView over CanonicalClient    Ports: OverlayRead,     |
 |         + shared CanonicalCache                 OverlayJobs, ... |
 +---------|-------------------------------------------|------------+
           | demand reads, outside every overlay lock  | one short job
           v                                           v
 +--------------------------+           +------------------------------+
 | global Store: immutable  |           | Workspace overlay file:      |
 | objects of the base root |           | names, inodes, cells, records|
 +--------------------------+           +------------------------------+
```

Base I/O never happens under the overlay lock, and an overlay job does no
Store I/O ([`ports/overlay.rs`](../../../../engine/crates/layerfs-vfs/src/ports/overlay.rs)).

## What it does

### The effective view

```text
 active generation    names, inodes, cells (newest)     a row decides;
 captured generation  sealed rows not yet installed     a whiteout hides
 committed base       immutable root in the Store       the name below;
                                                        no row falls through
```

| Behaviour | Detail | Source |
| --- | --- | --- |
| Whole tree | `.git` and its index, ignored files, dependencies, symlinks, caches and output are all visible; nothing filters names by Git rules or any pattern | [`base/read.rs`](../../../../engine/crates/layerfs-vfs/src/base/read.rs), [`operations`](../../../../engine/crates/layerfs-vfs/src/operations) |
| Mount without a scan | `BaseView::open` acquires the root object once and checks its `InodeScope`; it lists, copies and mirrors nothing | [`base/read.rs`](../../../../engine/crates/layerfs-vfs/src/base/read.rs), [`bind/run.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/bind/run.rs) |
| No Exec identity | Kernel visits carry a mount, serial and handle only; no type names an Exec, command or process | [`visit.rs`](../../../../engine/crates/layerfs-vfs/src/operations/kernel/visit.rs) |
| Shared frontier | A change is published to the one overlay file the Workspace owns and is visible to every later call, whoever launched it | [`job/run.rs`](../../../../engine/crates/layerfs-vfs/src/job/run.rs) |
| Atomic operation | All effects of one operation publish in one overlay transaction, or none do | same |
| Lost reply | `Outcome::Applied` carries a `Publication`; the reply attempt releases it, sent or not, and never undoes it | [`operations/outcomes.rs`](../../../../engine/crates/layerfs-vfs/src/operations/outcomes.rs) |
| Per call or per task | The crate has no notion of a tool call or task: one Workspace serves any number of sequential or concurrent calls and Commits | [`binding/state.rs`](../../../../engine/crates/layerfs-vfs/src/binding/state.rs) |

### Base

```text
 BaseView { client: Arc<CanonicalClient>, identity, root (checked) }
   inode | child | list | stat | readlink | plan_read | content | at(root)
        |
 CanonicalClient: read_canonical_batch(ids <= 4,096)
        +--> CanonicalCache hit? -> bytes
        +--> miss: one upstream demand; len <= 16 MiB; the fetched
             object's identity == the id demanded; total <= 32 MiB
```

| Behaviour | Detail | Source |
| --- | --- | --- |
| Demand reads | Every answer reads only the objects it needs: inode table pages, directory pages, metadata root, file mapping (`plan_read` at most 128 KiB) | [`read.rs`](../../../../engine/crates/layerfs-vfs/src/base/read.rs) |
| Older roots | `at(root)` lets a read window that names an older root (an unlinked file, a captured reader) read it after an install moved on | same |
| Authentication | On mount reads through `StorePorts`, every fetched object is hashed to its `ObjectId` once, where Storage decodes it, and handed on as a `VerifiedObject`; a plain-byte provider (including Commit validation's `Built` wrapper) has its answer hashed by the verified read's default, and the client compares the identity with the id it demanded, on a demand, a read-ahead and a sibling prefetch (layerfs-project#392); provider errors stay with the source and are never cached | [`fetch.rs`](../../../../engine/crates/layerfs-vfs/src/base/fetch.rs) |
| Cache | Two-segment bounded allowance: normal LRU over objects (charge `len + 256`), file lengths (`8 + 256`) and portable metadata (`16 + 256`), plus a FIFO probation segment capped at `1/4` of the allowance (16 MiB on the 64 MiB daemon; 4 MiB on the 16 MiB Store-service) exclusively for speculative small-file sibling prefetches (1st demand hit marks used in place; 2nd demand hit promotes to normal LRU; at `1/4` only oldest probation entries are evicted so speculative payloads cannot displace > `1/4` of tree/metadata entries; chunked read-ahead bypasses probation into normal LRU). An object larger than the space left after the sibling reservation bypasses retention; eviction never changes authoritative state. Entries are shared: a payload call whose objects are all cached is lent them without a copy (`lend_canonical_batch`, layerfs-project#413), so an entry evicted while lent is freed when that call ends (at most one call's bytes per read beyond the charge); a call with a miss is one demand that copies, as before | [`cache.rs`](../../../../engine/crates/layerfs-vfs/src/base/cache.rs) |
| Inode values | A value a walk of an immutable inode table checked is kept by table root and serial and answered again without walking the pages, by every client of the cache, the memory-only one included (a LOOKUP, OPEN and READ of one file each ask it). A fixed table of at most 4,096 slots and at most 1/64 of the allowance, apart from it like the decoded pages; a later value for the same slot replaces it; an absent serial is not kept. A lookup of an unremembered file also keeps the values of the siblings it asked for (layerfs-project#287) | [`inode_memo.rs`](../../../../engine/crates/layerfs-vfs/src/base/inode_memo.rs), [`read.rs`](../../../../engine/crates/layerfs-vfs/src/base/read.rs) |
| One cache per Store binding | A daemon's `Store` creates one `CanonicalCache` (daemon default 64 MiB) and every Workspace client shares it | [`store/open.rs`](../../../../engine/crates/layerfs-store-service/src/store/open.rs), [`outcome.rs`](../../../../engine/crates/layerfs-daemon/src/install/outcome.rs) |
| Constructed objects | A Commit stages the tree objects it built (at most 1/8 of the allowance, file payload excluded) and `admit_constructed` places them only after its root is known published. Before that, the Commit's validation reads its candidate from them (`ConstructedObjects::object`) through a private allowance | [`cache.rs`](../../../../engine/crates/layerfs-vfs/src/base/cache.rs) |
| Lengths | Asked of the length port and remembered; a lookup of an unremembered file also fetches up to 128 sibling lengths in one demand and merges small files (`<= 8 KiB`) into a directory-keyed sibling group. A Commit asks the lengths of one captured inode page's base files in one demand and fetches their roots in bounded batches (`base_files`, [Construction](../commit/construction.md#base-files-of-one-inode-page-810-f5)) | [`fetch.rs`](../../../../engine/crates/layerfs-vfs/src/base/fetch.rs), [`read.rs`](../../../../engine/crates/layerfs-vfs/src/base/read.rs), [`batch.rs`](../../../../engine/crates/layerfs-vfs/src/base/batch.rs) |
| Sibling prefetch | Singly linked small files (`0 < len <= 8 KiB`) are remembered by name under the immutable filesystem root and parent serial. Directory groups, binding indexes and name bytes share at most 1/16 of the cache allowance. A sequential first-window read ramps from 8 to 32 to 128 files and requests at most 1 MiB of canonical bytes in one per-object demand. This demand uses the admitted reader's kept pack cache. Its first reply owns the requested root; successful siblings enter probation and sibling-specific failures do not replace the requested result. The Store retains the demanded object's original failure, or a whole-demand failure, in the owning request. A read without an unambiguous binding or a provider without grouped per-object results uses the ordinary point read. A finished directory may carry the ramp to the first known name of another directory in the same immutable root | [`streams.rs`](../../../../engine/crates/layerfs-vfs/src/base/streams.rs), [`fetch.rs`](../../../../engine/crates/layerfs-vfs/src/base/fetch.rs), [`read.rs`](../../../../engine/crates/layerfs-vfs/src/base/read.rs) |
| Acquisition counters | Whole-file payload batches and metadata-bearing object batches are classified from the returned objects. A mixed batch can count toward both. Chunk-only batches contribute to neither; a read-ahead batch that carries the next window's mapping leaves (layerfs-project#413) counts as a metadata batch, and FileLengths has its own Store port counters. Metadata rereads count previously evicted canonical metadata, including directory, inode and mapping pages. Every eviction of an unread probation entry contributes to the unused-prefetch counter | [`fetch.rs`](../../../../engine/crates/layerfs-vfs/src/base/fetch.rs), [`cache.rs`](../../../../engine/crates/layerfs-vfs/src/base/cache.rs) |
| Read-ahead | A base read that continues a followed stream of chunked content fetches ahead up to 8 MiB past it: mapping pages at most 32 a level, then one chunk demand of at most 1,023 chunks the cache lacks; the stream records where that stopped, and a later read reads ahead again from there (layerfs-project#272 P4a); streams live with the cache (allowance / 16 MiB of them); a cache under 16 MiB, a memory-only client, a random read or a whole-file object never reads ahead. On a mount (a client with a fresh source, layerfs-project#413) a stream's first fetch is made in the read that continues it, with that read's own range, in one demand, but reaches only 2 MiB past it (main: a whole window), so a pattern of two adjacent reads (a header sniffed, a split read) waits for 2 MiB; every later fetch runs behind the read, on a thread of its own, once the stream has less than 6 MiB fetched past the read, and fetches 6 MiB from where its fetches stopped (to the end of the file when less than 1 MiB would be left), so a fetch-bound reader never waits on an idle Store. So a stream has less than 12 MiB fetched past its read (13 MiB at the end of a file), within the two windows (16 MiB) its allowance holds. Each read-ahead demand, inline or behind, also carries the mapping leaves (named by the bottom branch pages its walk decoded) of the next 8 MiB, while it has room under its chunk bound, so the next read-ahead finds the pages it walks cached and is one demand, its chunks: about 16 demands for a mounted 64 MiB read (main: 20, two per window). Both run under fresh demand custody (`StorePorts::fresh`) and are counted (`inline_read_aheads`, `background_read_aheads`), so a failure is counted (`read_ahead_failures`) and is no read's (the read is served on its own demand), and nothing is retried; a failed first fetch leaves its range fetched for the stream, so the reads within it are served on their own demand and the stream reads ahead again behind the read that leaves less than 6 MiB of it; at most one fetch runs per stream and one behind the reads per followed stream in all; the first fetch, too, is registered as the stream's running fetch before its demand, and a read whose range a running fetch covers waits for it, so no chunk is fetched twice; a dropped stream cancels its fetch, which then demands nothing more. Without a fresh source the read fetches its own range and the window ahead first, and that failure is the read's | [`ahead.rs`](../../../../engine/crates/layerfs-vfs/src/base/ahead.rs), [`streams.rs`](../../../../engine/crates/layerfs-vfs/src/base/streams.rs) |
| Kept walk | A base read of chunked content walks the mapping with the walk its stream kept (`ReadStream`) when the previous read of that content root ended where it starts, so a sequential stream acquires and decodes each mapping page once, not once per read; at most one walk per followed stream, each holding its pending page entries and one decoded leaf, no page bytes (layerfs-project#413) | [`ahead.rs`](../../../../engine/crates/layerfs-vfs/src/base/ahead.rs) |
| Directory link counts | Derived from the number of child directories: listed in windows of 256 rows / 64 KiB and remembered by content root (`DIRECTORY_COUNT_CAPACITY` 16,384); after a Commit, changed directories' counts are remembered under their new roots | [`link_counts.rs`](../../../../engine/crates/layerfs-vfs/src/base/link_counts.rs) |
| Memory-only client | `CanonicalClient::resident` answers from the cache inside an owner job; objects over 64 KiB are not copied; resident whole-file payloads (`<= 64 KiB`) reply in one copy directly from the read visit (counting as a demand hit for probation promotion and propagating framing errors); chunked files and misses leave the visit undecided | [`fetch.rs`](../../../../engine/crates/layerfs-vfs/src/base/fetch.rs), [`operations/kernel/read.rs`](../../../../engine/crates/layerfs-vfs/src/operations/kernel/read.rs) |

### Mutation

```text
 caller          Workspace               overlay lock (one job)      Store
   | Operation      | next_serial (creating ops only)                    |
   |--------------->| prepare_mutation: no SQL, no base I/O              |
   |                |--- round 1 ------------>| decide over rows        |
   |                |<-- Needs[...] ----------| writes nothing          |
   |                | supply(view) ----- no lock held ------------------>|
   |                |<------------------------------------ base facts ---|
   |                |--- round 2 ------------>| decide again; apply:    |
   |                |<-- Applied{publication}-| one transaction         |
   |<-- Outcome ----|  reply attempt -> reply_attempted(publication)     |
```

| Behaviour | Detail | Source |
| --- | --- | --- |
| Plan stages | `MutationPlan`: `Owner` -> `accept` -> `Base` (`supply`) -> `Owner` ... -> `Finished`; `accept` takes one owner result and finishes on any publication or error | [`plan.rs`](../../../../engine/crates/layerfs-vfs/src/job/plan.rs) |
| Job outcome | `Applied { publication, inode }`, `Unchanged`, `Needs(Vec<Need>)` or `Refused(Refusal)`; only `Applied` changes state | [`run.rs`](../../../../engine/crates/layerfs-vfs/src/job/run.rs) |
| Changes | One job emits `Changes`: inodes, names (`Bound` or `Removed`, stamped `inherited`), `created`, a symlink `cell`, one `write` with `claims`, `detached`, `moved_directory`, `predecessor` | same |
| Facts | `Eval` decides from a local row, else a base fact, else returns a `Need`; supplying a bound name also supplies its inode and the rest of a destination path, so an undisturbed operation settles in two jobs. `FACT_WINDOW` (768) refetches, never refuses | [`eval.rs`](../../../../engine/crates/layerfs-vfs/src/job/eval.rs), [`facts.rs`](../../../../engine/crates/layerfs-vfs/src/job/facts.rs) |
| Driver | `Workspace::mutate` loops job / accept / supply for a caller that owns a `SourceView`; SDK writes use the same loop, kernel requests use `kernel_mutation_visit` | [`driver.rs`](../../../../engine/crates/layerfs-vfs/src/job/driver.rs), [`change/mutation.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/change/mutation.rs) |
| Newer state wins | Another operation may publish between two rounds; the next round decides over the rows current in its own job | [`run.rs`](../../../../engine/crates/layerfs-vfs/src/job/run.rs) |

### State, serials and install

| Behaviour | Detail | Source |
| --- | --- | --- |
| Binding | `Workspace { route, base: Arc<RwLock<BaseView>>, serials, operation_client }`; `open` or `bind` binds a checked root; `scoped(client)` shares the base cell and serials with one operation's provider | [`state.rs`](../../../../engine/crates/layerfs-vfs/src/binding/state.rs) |
| Route | `Route { namespace > 0, engine != 0, incarnation != 0 }`; every source, file, capture and kernel mount is checked against its engine, else `Stale` | [`route.rs`](../../../../engine/crates/layerfs-vfs/src/binding/route.rs) |
| Source view | `view_for_source(BaseSource)` checks engine and current root (`BaseChanged`); `stat` reads overlay, base, then overlay again, so a row published meanwhile wins | [`view.rs`](../../../../engine/crates/layerfs-vfs/src/binding/view.rs) |
| Serials | Reserved from the scope's `InodeSerials` allocator `SERIAL_REFILL` (1,024) at a time, outside every lock; consumed, never recycled; one call makes at most one allocator request; an optional low-water refills early | [`serials.rs`](../../../../engine/crates/layerfs-vfs/src/binding/serials.rs) |
| Install | `prepare_base_install(capture, root)` opens the new root with no lock; `install_prepared_base` holds the base write lock for one SQL step (`overlay.install`, the same for a merged root), with nothing fallible after it; later changes stay | [`install.rs`](../../../../engine/crates/layerfs-vfs/src/binding/install.rs) |
| Kernel pins | Serials a mount's kernel reads from a local copy (FUSE read passthrough), each pinned by its open until RELEASE (only an open that can pass through, after its base read; an install counter shows it an install it did not see); a merged Commit refuses a pinned serial whose content it changes or that it brings back after the Workspace removed it, lets a metadata-only change or a removal through, and fences the other changed ones while it installs; `install_prepared_base` checks the pins among the fenced serials once more (`KernelReferenced`). A mapping is not pinned once its open closed. Shared by every scoped view | [`pins.rs`](../../../../engine/crates/layerfs-vfs/src/binding/pins.rs) |

### Ports

| Port | Calls | Implemented by | Source |
| --- | --- | --- | --- |
| `OverlayRead`, `OverlayJobs` | Inode, name, name window, cell, read window; `namespace(job)` | `Overlay` directly; `OwnerClient` under the Workspace lock | [`ports/overlay.rs`](../../../../engine/crates/layerfs-vfs/src/ports/overlay.rs), [`overlay.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/ports/overlay.rs) |
| `OverlayFileRead` | `file_read` (works after the last name is gone), `captured_read` | same | [`ports/files.rs`](../../../../engine/crates/layerfs-vfs/src/ports/files.rs), [`files.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/ports/files.rs) |
| `OverlayCapturedNamespace`, `OverlayCapturedRuns` | Replayable pages of captured inodes and names, symlinks, digests, predecessors; one captured run step | same | [`captured_namespace.rs`](../../../../engine/crates/layerfs-vfs/src/ports/captured_namespace.rs), [`captured_runs.rs`](../../../../engine/crates/layerfs-vfs/src/ports/captured_runs.rs) |
| `OverlayOperationRecords` | Guarded key/value records, windows of 64 | same | [`operation_record.rs`](../../../../engine/crates/layerfs-vfs/src/ports/operation_record.rs), [`operation_record.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/ports/operation_record.rs) |
| `FileLengths`, `FileDigests` | Store length of a content root; BLAKE3 digest to saved root, `FILE_DIGEST_WINDOW` 1,024 | `CanonicalClient`, `StorePorts`, `StoreDigests` | [`lengths.rs`](../../../../engine/crates/layerfs-vfs/src/ports/lengths.rs), [`digests.rs`](../../../../engine/crates/layerfs-vfs/src/ports/digests.rs), [`commit/digests.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/digests.rs) |

Every port method is one short overlay job: an error after the attempt is
the exact outcome, never retried. Replaying a sealed captured page is
reading, not retrying.

## Invariants

| Rule | Enforced by |
| --- | --- |
| A Workspace is the complete tree, including `.git` and ignored files | No name filter anywhere in [`operations`](../../../../engine/crates/layerfs-vfs/src/operations) or [`base`](../../../../engine/crates/layerfs-vfs/src/base) |
| Mount binds the root without scanning, copying or restoring it | `BaseView::open`: one root acquisition and a scope check ([`read.rs`](../../../../engine/crates/layerfs-vfs/src/base/read.rs)) |
| Different Branches reuse identical objects by `ObjectId`: Workspaces of any Branch on one daemon share one cache keyed by object identity, so no entry is keyed by root and install needs no invalidation | `Cache.objects: BTreeMap<ObjectId, ..>` ([`cache.rs`](../../../../engine/crates/layerfs-vfs/src/base/cache.rs)); one `CanonicalCache` per `Store` ([`store/open.rs`](../../../../engine/crates/layerfs-store-service/src/store/open.rs)) |
| A cached entry grants no authority; the cache owner restricts sharing to one authorization context | [`cache.rs`](../../../../engine/crates/layerfs-vfs/src/base/cache.rs) `CanonicalCache` |
| An overlay job does no Store, provider or content I/O; missing base facts become `Need`s | [`ports/overlay.rs`](../../../../engine/crates/layerfs-vfs/src/ports/overlay.rs), [`eval.rs`](../../../../engine/crates/layerfs-vfs/src/job/eval.rs) |
| One attempt per operation; a finished plan refuses another `accept` or `supply` | [`plan.rs`](../../../../engine/crates/layerfs-vfs/src/job/plan.rs) |
| Base facts stay true while a source is owned, because install waits for source release | [`facts.rs`](../../../../engine/crates/layerfs-vfs/src/job/facts.rs), [`state.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/state.rs) |
| Inode serials come from the scope's allocator, never invented or reused | [`serials.rs`](../../../../engine/crates/layerfs-vfs/src/binding/serials.rs) |

## Limits and failures

| Limit or failure | Value or error | Source |
| --- | --- | --- |
| One write, one read, one listing window | `WRITE_WINDOW` 256 KiB, `READ_WINDOW` 128 KiB, `PAGE_ROWS` 1,024 names (whiteouts included); larger work is several windows | [`file/write.rs`](../../../../engine/crates/layerfs-vfs/src/operations/file/write.rs), [`file/read.rs`](../../../../engine/crates/layerfs-vfs/src/operations/file/read.rs), [`namespace/list.rs`](../../../../engine/crates/layerfs-vfs/src/operations/namespace/list.rs) |
| Total files, names, edits or Workspace size | No cap | [`operations/outcomes.rs`](../../../../engine/crates/layerfs-vfs/src/operations/outcomes.rs) |
| Largest file offset | `i64::MAX`; past it `Refusal::TooLarge` (EFBIG) | [`file/write.rs`](../../../../engine/crates/layerfs-vfs/src/operations/file/write.rs) |
| Name length | 255 bytes | [`namespace/list.rs`](../../../../engine/crates/layerfs-vfs/src/operations/namespace/list.rs) |
| Definite pre-effect refusals | `Refusal`: EEXIST, ENOENT, ENOTDIR, EISDIR, ENOTEMPTY, EPERM, EOPNOTSUPP, EINVAL, EMLINK, EFBIG and ancestry cases | [`operations/outcomes.rs`](../../../../engine/crates/layerfs-vfs/src/operations/outcomes.rs) |
| One base demand | At most 4,096 ids, 16 MiB per object, 32 MiB returned | [`fetch.rs`](../../../../engine/crates/layerfs-vfs/src/base/fetch.rs) |
| Base root changed under a source | `WorkspaceError::BaseChanged` | [`view.rs`](../../../../engine/crates/layerfs-vfs/src/binding/view.rs) |
| Stale route or engine | `OverlayError::Stale` | same |
| Poisoned base or serial lock | `WorkspaceError::BindingPoisoned` | [`state.rs`](../../../../engine/crates/layerfs-vfs/src/binding/state.rs) |

## Demonstration

The tests use an in-memory content Store, a fresh overlay file in the temp
directory and a counting serial allocator; no Docker, root or mount.

| Test or example | Command | Platform | Shows |
| --- | --- | --- | --- |
| [`view.rs`](../../../../engine/crates/layerfs-vfs/tests/namespace/view.rs) | `cargo +1.85.1 test --locked -p layerfs-vfs --test namespace view` | Linux, macOS | Listing under mutation, no name or inode cap, known install keeping later changes |
| [`mutation_plan.rs`](../../../../engine/crates/layerfs-vfs/tests/namespace/mutation_plan.rs) | `cargo +1.85.1 test --locked -p layerfs-vfs --test namespace mutation_plan` | Linux, macOS | No base demand in owner rounds; `Needs` without a revision change; exactly one publication; no re-entry |
| [`shared_cache_client.rs`](../../../../engine/crates/layerfs-vfs/tests/file/shared_cache_client.rs) | `cargo +1.85.1 test --locked -p layerfs-vfs --test file shared_cache_client` | Linux, macOS | One demand for exactly what is missing, exact LRU eviction, re-authentication after eviction; canonical lengths from the cache in request order, the misses asked once, none in resident mode (#272) |
| [`verified_fetch.rs`](../../../../engine/crates/layerfs-vfs/tests/file/verified_fetch.rs) | `cargo +1.85.1 test --locked -p layerfs-vfs --test file verified_fetch` | Linux, macOS | A fetched object is verified once: one under another identity, or past the object ceiling, is refused on a demand, a budgeted demand, a read-ahead and a sibling prefetch, with and without a sibling port, and nothing of a refused answer reaches the cache |
| [`directory_links.rs`](../../../../engine/crates/layerfs-vfs/tests/namespace/directory_links.rs) | `cargo +1.85.1 test --locked -p layerfs-vfs --test namespace directory_links` | Linux, macOS | Exact child-directory counts, maintained and derived |
| [`read_ahead.rs`](../../../../engine/crates/layerfs-vfs/tests/file/read_ahead.rs) | `cargo +1.85.1 test --locked -p layerfs-vfs --test file read_ahead` | Linux, macOS | Sequential base reads fetch the next 8 MiB in one demand; random reads fetch nothing ahead |

## Pages

| Page | What it covers |
| --- | --- |
| [Operations](operations.md) | Each filesystem operation: namespace changes, listing, attributes, file reads and writes, recognition, and kernel visits. |
