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
        +--> CanonicalCache hit? -> a reference to the cached body (#393)
        +--> miss: one upstream demand; len <= 16 MiB; the fetched
             object's identity == the id demanded; total <= 32 MiB
```

| Behaviour | Detail | Source |
| --- | --- | --- |
| Demand reads | Every answer reads only the objects it needs: inode table pages, directory pages, metadata root, file mapping (`plan_read` at most 128 KiB) | [`read.rs`](../../../../engine/crates/layerfs-vfs/src/base/read.rs) |
| Reply body | A planned range (`BaseRead`) answers either as `emit` writes it, or as one body (`shared`, layerfs-project#393): a whole-file or single-chunk range as a `SharedSlice` of the body the cache holds; a multi-part chunked range is flattened once because a reply is one slice | same |
| Evicted file lengths | A lookup of a singly linked, immutable base file can recover its length from the bounded sibling window if view, parent, name, serial and content root all match. It restores the ordinary charged length entry; a miss uses the existing listing and provider path. No new index, I/O or prefetch decision is added to a hit. | [lengths](../../../../engine/crates/layerfs-vfs/src/base/lengths.rs), [streams](../../../../engine/crates/layerfs-vfs/src/base/streams.rs) |
| Older roots | `at(root)` lets a read window that names an older root (an unlinked file, a captured reader) read it after an install moved on | same |
| Authentication | On mount reads through `StorePorts`, every fetched object is hashed to its `ObjectId` once, where Storage decodes it, and handed on as a `VerifiedObject`; a plain-byte provider (including Commit validation's `Built` wrapper) has its answer hashed by the verified read's default, and the client compares the identity with the id it demanded, on a demand, a read-ahead and a sibling prefetch (layerfs-project#392); provider errors stay with the source and are never cached | [`fetch.rs`](../../../../engine/crates/layerfs-vfs/src/base/fetch.rs) |
| Cache | Two-segment bounded allowance: normal LRU over objects (charge `len + 256`), file lengths (`8 + 256`) and portable metadata (`16 + 256`), plus a FIFO probation segment exclusively for speculative small-file sibling prefetches (1st demand hit marks used in place; 2nd demand hit promotes to normal LRU; chunked read-ahead bypasses probation into normal LRU). It may use the free room of the allowance, so a second Workspace that reads the same small files finds them (layerfs-project#412); of a full allowance it keeps at most `1/4` (16 MiB on the 64 MiB daemon; 4 MiB on the 16 MiB Store-service): what it holds past that is the first to leave, oldest first, whatever needs the room, and at `1/4` a prefetch evicts only the oldest probation entries, so speculative payloads cannot displace > `1/4` of tree/metadata entries. The LRU is exact and one for all three kinds: a hit moves its entry to the young end of one linked order ([`recency.rs`](../../../../core/crates/layerfs-content/src/object/recency.rs)) by changing the links of four entries, and making room takes the oldest entries and looks at no other, so an admission holds the lock for what it evicts alone and entries in constant use stay whatever comes in beside them. An object larger than the space left after the sibling reservation bypasses retention; eviction never changes authoritative state. Objects, prefetches and lengths are each found by identity in a hash table; one that is less than a quarter full after an eviction shrinks to twice its entries, so the memory of evicted entries goes to the next ones or back. An entry is one `Arc<Vec<u8>>` body every reader of that object shares (layerfs-project#393): a hit lends it, in the normal segment and in probation, and a miss is one body for the cache and its reader. Eviction drops the cache's reference and charge; a reader still holding the body keeps those bytes alive outside the charge until it drops them | [`cache.rs`](../../../../engine/crates/layerfs-vfs/src/base/cache.rs) |
| Inode values | A value a walk of an immutable inode table checked is kept by table root and serial and answered again without walking the pages, by every client of the cache, the memory-only one included (a LOOKUP, OPEN and READ of one file each ask it). What a stat derived from the value's roots, which are as immutable, is kept in the same slot: a file's length, or a directory's entries and child directories. A fixed table of at most 4,096 slots and at most 1/64 of the allowance, apart from it like the decoded pages; a later value for the same slot replaces it; an absent serial is not kept. A lookup of an unremembered file also keeps the values of the siblings it asked for (layerfs-project#287) | [`inode_memo.rs`](../../../../engine/crates/layerfs-vfs/src/base/inode_memo.rs), [`read.rs`](../../../../engine/crates/layerfs-vfs/src/base/read.rs) |
| One cache per Store binding | A daemon's `Store` creates one `CanonicalCache` (daemon default 64 MiB) and every Workspace client shares it | [`store/open.rs`](../../../../engine/crates/layerfs-store-service/src/store/open.rs), [`outcome.rs`](../../../../engine/crates/layerfs-daemon/src/install/outcome.rs) |
| Constructed objects | A Commit stages the tree objects it built (at most 1/8 of the allowance, file payload excluded) and `admit_constructed` places them only after its root is known published. Before that, the Commit's validation reads its candidate from them (`ConstructedObjects::object`) through a private allowance | [`cache.rs`](../../../../engine/crates/layerfs-vfs/src/base/cache.rs) |
| Lengths | Asked of the length port and remembered; a lookup of a file whose length neither the cache nor its inode value's slot holds also fetches up to 128 sibling lengths in one demand and merges small files (`<= 8 KiB`) into a directory-keyed sibling group. A stat by inode number has no directory at hand: with a cache of at least 4 MiB it asks with the file's length those of the files after it in its leaf of the inode table, at most 128 in one demand, and a failure there is only that of the file it belongs to. A Commit asks the lengths of one captured inode page's base files in one demand and fetches their roots in bounded batches (`base_files`, [Construction](../commit/construction.md#base-files-of-one-inode-page-810-f5)) | [`lengths.rs`](../../../../engine/crates/layerfs-vfs/src/base/lengths.rs), [`read.rs`](../../../../engine/crates/layerfs-vfs/src/base/read.rs), [`batch.rs`](../../../../engine/crates/layerfs-vfs/src/base/batch.rs) |
| Sibling prefetch | Singly linked small files (`0 < len <= 8 KiB`) are remembered by name under the immutable filesystem root and parent serial. Directory groups, binding indexes and name bytes share at most 1/16 of the cache allowance. A sequential first-window read ramps from 8 to 32 to 128 files and requests at most 1 MiB of canonical bytes in one per-object demand. Files among these that the cache still holds are passed over and count as used then, those in probation as put there then, so that what the batch fetches pushes out older entries and not what the next reads come to (layerfs-project#412: 13,800 files of 4,000 bytes, 52.6 MiB, read again made 216 demands, now 110). This demand uses the admitted reader's kept pack cache. Its first reply owns the requested root; successful siblings enter probation and sibling-specific failures do not replace the requested result. The Store retains the demanded object's original failure, or a whole-demand failure, in the owning request. A read without an unambiguous binding goes by its run (next row); one through a provider without grouped per-object results uses the ordinary point read. A finished directory may carry the ramp to the first known name of another directory in the same immutable root, also when the walk read larger files in between, which are not remembered here (layerfs-project#412: 9 % fewer demands of a cold walk of a source tree) | [`streams.rs`](../../../../engine/crates/layerfs-vfs/src/base/streams.rs), [`fetch.rs`](../../../../engine/crates/layerfs-vfs/src/base/fetch.rs), [`read.rs`](../../../../engine/crates/layerfs-vfs/src/base/read.rs) |
| Runs of small files | A small file the cache lacks and whose name is not remembered comes with the ones after it in the inode table when the reads go through files in the order of their inode numbers, as a walk over an imported tree does (layerfs-project#412). A tree of more names than the sibling allowance holds, about 20,000, is read again without them: nothing lists a folder again whose files' lengths are known, or whose names the kernel has kept. The first three files of a run are read alone, for a reader of two files here and there or of the first few of each folder stops there; the fourth is demanded with the next 7 numbers, a later one with as many as the run has read files, at most 128 numbers and 1 MiB in one demand. Their rows are on the inode pages the reads come to next; lengths that are not remembered are asked for in one demand. A page or a file behind the read that cannot be read is no failure of that read (`SiblingReads::guessing`). A read that passes over a small file, goes back or jumps away leaves its run; empty files, links and larger files do not end it. A file its run has fetched already and the cache lacks, because it is on its way for another reader or was evicted, is read alone. 32 runs are followed for all Workspaces. What a run fetches enters probation. While that holds more than its limit, what a run of 128 files or more fetches takes the room from there instead and stays like a file read alone, so a part of a tree larger than the allowance stays from one pass to the next. 33,280 files of 4,000 bytes read again: 13,274 demands with their names kept by the kernel, now 268 and in later passes 211 | [`runs.rs`](../../../../engine/crates/layerfs-vfs/src/base/runs.rs), [`fetch.rs`](../../../../engine/crates/layerfs-vfs/src/base/fetch.rs), [`cache.rs`](../../../../engine/crates/layerfs-vfs/src/base/cache.rs) |
| Acquisition counters | Whole-file payload batches and metadata-bearing object batches are classified from the returned objects. A mixed batch can count toward both. Chunk-only batches contribute to neither; a read-ahead batch that carries the next window's mapping leaves (layerfs-project#413) counts as a metadata batch, and FileLengths has its own Store port counters. Metadata rereads count previously evicted canonical metadata, including directory, inode and mapping pages. Every eviction of an unread probation entry contributes to the unused-prefetch counter | [`fetch.rs`](../../../../engine/crates/layerfs-vfs/src/base/fetch.rs), [`cache.rs`](../../../../engine/crates/layerfs-vfs/src/base/cache.rs) |
| Read-ahead | A base read that continues a followed stream of chunked content fetches ahead up to 8 MiB past it: mapping pages at most 32 a level, then one chunk demand of at most 1,023 chunks the cache lacks; those it has count as used then, so that the demand pushes out older entries and not what the next reads come to (layerfs-project#412: a 64 MiB file read again made 505 demands, now 24); the stream records where that stopped, and a later read reads ahead again from there (layerfs-project#272 P4a); streams live with the cache, eight for each 16 MiB of its allowance (layerfs-project#412: one that is forgotten between two of its reads starts again and waits for the Store at every read); a cache under 16 MiB, a memory-only client, a random read or a whole-file object never reads ahead. Each such demand also carries the mapping leaves of the next 8 MiB (named by the bottom branch pages it walked, and kept neither here nor decoded) while it has room under its chunk bound, so the next read-ahead finds the pages it walks cached and is one demand (layerfs-project#413). Those leaves are not part of a stream's earned or shared step: they ride up to one window, at most 32 pages a level. A fetch made inside a read fails that read. A client with a fresh source (`StorePorts::client`, layerfs-project#413) makes a stream's first fetch in the read that continues it, 2 MiB past it, and every later one behind the reads, on a thread the cache keeps for such fetches: once the stream has less than one step fetched past the read (no more than one step for a short-read file), one step from where its fetches stopped (to the end of the file when less than the step (at most 1 MiB) would be left). The step is a window (8 MiB) for a whole-file stream of a file larger than 64 MiB, and three quarters of a window (6 MiB) for a whole-file stream of a file of at most 64 MiB or for a stream that began inside its file; a whole-file stream of a file of at most 64 MiB that has served no more than 33 MiB, while at most four streams are followed, gets a quarter window (2 MiB) instead (with more, the shared room already cuts every step), so a reader stopping near 32 MiB wastes at most two short steps. There are at most as many such threads as fetches may run at once, a stream alone always gets the one started first, and they end with the cache: a new thread per fetch cost a mounted sequential read half as much CPU again, and one that ended after a pause left its allocator arena, grown to the cache's size, behind with every read. A thread with nothing to fetch for 1 s reports the pause once, and the daemon has the heap trimmed ([Giving memory back](../daemon/README.md#giving-memory-back)). Those are the steps of a stream that began at the start of its file. One that began inside it, as a build's do in its libraries (thousands of places, mostly one to three reads each), gets at most twice what it has read per fetch, or 256 KiB if that is more, and its next fetch starts once less than that is left, so its steps grow to the same sizes only as it reads on (`Ahead::earned`, layerfs-project#412). When the streams that programs go on reading have earned more in all than one whole step for each 16 MiB of the allowance, every step is cut alike, to half of that in all and at least 256 KiB each, so that the cache does not drop what is fetched before it is read: with eight files read whole at once, a quarter each (`Streams::share`, layerfs-project#412). A stream at the end of its file, or not read by any of the last 128 reads, does not count. A client without a fresh source (Commit, captured, tests) fetches whole windows inside its read; the earned and shared steps above are for the fetches behind the reads. So a stream has at most two steps fetched past its read (at most two windows, 16 MiB). A fetch behind the reads runs under demand custody of its own (`StorePorts::fresh`): it is counted once its thread accepts it (`background_read_aheads`); a fetch that returns an error, panics, or whose thread cannot start is counted in `read_ahead_failures`, fails no read by itself, nothing is retried, and the reads of its range are served on their own demand. A demand whose outcome is unknown, as a failed disk read is on SQLite, quarantines the pooled reader that served it: its exact cause is kept in the pool's bounded reporting history (`Store::reader_failures`, `StoreSession::Quarantined`), and the Workspace's later reads borrow a healthy pooled reader. A fetch behind the reads starts once its stream's last fetch has ended and while fewer fetches run in all, those inside reads counted, than one for each 16 MiB of the allowance; a read that finds no place fetches a step itself (at most what its stream has earned, or its part), even over an earlier fetch of its stream that still runs; a read whose range a running fetch of its own Workspace covers waits for it, so that Workspace fetches no chunk twice; a stream, its fetch and its kept walk belong to that Workspace's closing token, and no read continues, waits for or cancels another Workspace's by reading the same content: both may fetch a chunk the cache lacks. A Workspace whose fetches use up what all may run behind the reads leaves the others fetching inside their reads, up to 8 MiB at a time; a dropped stream, or a Workspace whose closing token is set, cancels its fetch, which then demands nothing more and is no failure; a Workspace close waits for that fetch and for the other demands its mount borrowed, while another Workspace's fetch is not waited for. The daemon's observations carry both counters (section 10, `immutable_cache`) | [`ahead.rs`](../../../../engine/crates/layerfs-vfs/src/base/ahead.rs), [`fetchers.rs`](../../../../engine/crates/layerfs-vfs/src/base/fetchers.rs), [`streams.rs`](../../../../engine/crates/layerfs-vfs/src/base/streams.rs) |
| Kept walk | A base read of chunked content walks the mapping with the walk its stream kept (`ReadStream`) when the previous read of that content root ended where it starts, so a sequential stream acquires and decodes each mapping page once, not once per read; the walks kept last, one for each 16 MiB of the allowance, each holding its pending page entries and one decoded leaf, no page bytes (layerfs-project#413). When more files than that are read in turn, and in random reads, each read starts a walk again, over the decoded pages below | [`ahead.rs`](../../../../engine/crates/layerfs-vfs/src/base/ahead.rs) |
| Decoded pages | Apart from the allowance, at most 16 MiB of decoded pages, charged by their rows, each kind releasing its own oldest first: the inode and directory pages of the trees (layerfs-project#364) and, in at most an eighth of it (2 MiB, the mapping of about 800 MB of chunked content), the mapping pages of files (layerfs-project#412). A read or read-ahead that finds a page there neither asks the cache or the Store for it nor decodes it, and checks it again where it met it: its entry count as a root or an inner page, and the level, bytes and extents its parent or file state gives. A random 4 KiB read answered from memory spent half its instructions on decoding the same two pages again. The canonical bytes of a mapping page only reads use may therefore age out of the cache; an edit of the file demands them again | [`decoded.rs`](../../../../core/crates/layerfs-content/src/filesystem/tree/pages/decoded.rs), [`walk.rs`](../../../../core/crates/layerfs-content/src/file/mapping/walk.rs) |
| Directory link counts | Derived from the number of child directories: the directory's leaf pages read 32 at a time, the kinds of its names resolved 4,096 at a time with at most 256 inode pages a demand, and the number remembered by content root (`DIRECTORY_COUNT_CAPACITY` 16,384); after a Commit, changed directories' counts are remembered under their new roots | [`link_counts.rs`](../../../../engine/crates/layerfs-vfs/src/base/link_counts.rs) |
| Walk windows | A cold directory costs its LOOKUP one demand for its page and one for its entries' values, and the first look at one of its files one for their lengths. The directories a walk of a tree has still ahead are kept in the order it comes to them, as far as what was read names them: at most 512 directories and 64 unmeasured a walk, 256 walks, about 1.2 MiB for all Workspaces together. A LOOKUP that comes to the very directory listed next, past all that lies below the one before it, tells a walk; from then on the LOOKUP of a cold directory the walk has ahead first reads a window, this directory and the next ones, 8 the first time and then 64, with at most 1,024 entries together: their pages in one demand, the entries' values in one, and the files' lengths in one once the walk has looked at a file. It fills the caches above, and the LOOKUP finds what it needs there. Several walks of one tree (git's threads) each keep their own way. A path down the tree and a LOOKUP out of order ask for nothing more. An object a window cannot read is no failure of its LOOKUP, which reads what it needs itself; a window's demand that fails as a whole is its LOOKUP's failure, and nothing is asked for again (`SiblingReads::guessing`). A directory whose child-directory count is remembered begins no window: a tree whose pages left the memory before their counts is read as without this row | [`walk.rs`](../../../../engine/crates/layerfs-vfs/src/base/walk.rs) |
| Memory-only client | `CanonicalClient::resident` answers from the cache inside an owner job; objects over 64 KiB are not answered; resident whole-file payloads (`<= 64 KiB`) reply directly from the read visit as a slice of the cached body, no copy (layerfs-project#393; counting as a demand hit for probation promotion and propagating framing errors); the reply keeps that body alive until it drops; a changed file's visit takes the same slice for the span its rows leave to the base, and the reply is composed after the job; chunked files and misses leave the visit undecided | [`fetch.rs`](../../../../engine/crates/layerfs-vfs/src/base/fetch.rs), [`operations/kernel/read.rs`](../../../../engine/crates/layerfs-vfs/src/operations/kernel/read.rs) |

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

### Ports

| Port | Calls | Implemented by | Source |
| --- | --- | --- | --- |
| `OverlayRead`, `OverlayJobs` | Inode, name, name window, cell, read window; `namespace(job)` | `Overlay` directly; `OwnerClient` under the Workspace lock | [`ports/overlay.rs`](../../../../engine/crates/layerfs-vfs/src/ports/overlay.rs), [`overlay.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/ports/overlay.rs) |
| `OverlayFileRead` | `file_read` (works after the last name is gone), `captured_read` | same | [`ports/files.rs`](../../../../engine/crates/layerfs-vfs/src/ports/files.rs), [`files.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/ports/files.rs) |
| `OverlayCapturedNamespace`, `OverlayCapturedRuns` | Replayable pages of captured inodes and names, symlinks, digests, predecessors, the bytes of small files; the captured runs of a file, one job's worth | same | [`captured_namespace.rs`](../../../../engine/crates/layerfs-vfs/src/ports/captured_namespace.rs), [`captured_runs.rs`](../../../../engine/crates/layerfs-vfs/src/ports/captured_runs.rs) |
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
| Different Branches reuse identical objects by `ObjectId`: Workspaces of any Branch on one daemon share one cache keyed by object identity, so no entry is keyed by root and install needs no invalidation | `Cache.objects: IdentityMap<..>` ([`cache.rs`](../../../../engine/crates/layerfs-vfs/src/base/cache.rs)); one `CanonicalCache` per `Store` ([`store/open.rs`](../../../../engine/crates/layerfs-store-service/src/store/open.rs)) |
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
| [`read_ahead.rs`](../../../../engine/crates/layerfs-vfs/tests/file/read_ahead.rs) | `cargo +1.85.1 test --locked -p layerfs-vfs --test file read_ahead` | Linux, macOS | Sequential base reads fetch the next 8 MiB in one demand; random reads fetch nothing ahead; a stream that began inside its file has what it earned fetched, and eight files read at once share the cache's room |
| [`walk.rs`](../../../../engine/crates/layerfs-vfs/tests/file/walk.rs) | `cargo +1.85.1 test --locked -p layerfs-vfs --test file walk` | Linux, macOS | A walk's demands grow with its windows and not with its directories, also with several walks side by side, and its answers are the ones of single lookups; no length without a look at a file; a lookup no walk led to reads one directory; directories that left the memory are read with the others; an unreadable directory fails its own lookup alone, and a Store that is down is asked once by each |

## Pages

| Page | What it covers |
| --- | --- |
| [Operations](operations.md) | Each filesystem operation: namespace changes, listing, attributes, file reads and writes, recognition, and kernel visits. |
