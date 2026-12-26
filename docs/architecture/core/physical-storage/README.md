# Physical storage

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

How finalized canonical objects become records in immutable packs, how they
are read back authenticated, and the ports a persistence backend implements.

| | |
| --- | --- |
| Layer | [Core](../README.md) |
| Crates | `layerfs-storage` |
| Source | [`pack/`](../../../../core/crates/layerfs-storage/src/pack), [`save/`](../../../../core/crates/layerfs-storage/src/save), [`read/`](../../../../core/crates/layerfs-storage/src/read), [`port/`](../../../../core/crates/layerfs-storage/src/port), [`src/`](../../../../core/crates/layerfs-storage/src), [`encoding/`](../../../../core/crates/layerfs-storage/src/encoding) |
| Uses | [Objects](../objects/README.md) |
| Used by | [Engine: Store](../../engine/store/README.md), [Engine: Store calls](../../engine/store-calls/README.md), [Engine: Commit](../../engine/commit/README.md), [Engine: Project Init](../../engine/project-init/README.md) |
| Flows | [A Commit](../../flows/commit.md), [Project Init](../../flows/init.md) |

## Picture

```text
  FinalizedObject (canonical bytes, role, references, predecessors)
        |
 +------v------------------ Save (one producer) ----------------------+
 | PendingBatch --> wave: locate, reuse or select --> lane group      |
 |  (512 objects,          FULL / STORED / PREFIX /  --> seal pack    |
 |   publication bytes)    COPY/INSERT (encoding.md) --> Publication  |
 +------------------------------------|-------------------------------+
                                      | reserve() / publish()
 +--------------------- PackPersistence (engine backend) -------------+
 |  policy locate locate_chains read_packs read_groups                |
 |  read_pack_selection read_scoped_pack inode_values signatures      |
 |  reserve publication_pack_cost publish                             |
 +------------------------------------^-------------------------------+
                                      | locate_chains() / read_groups()
                                      | / read_scoped_pack()
 +--------------------- Reader (one operation) -----------------------+
 | locate --> prefetch chains --> acquire groups --> PackCache        |
 |        --> resolver: decode base first, hash, compare with the id  |
 +--------------------------------------------------------------------+
        v
  canonical bytes, each checked against its ObjectId and, in a verified
  read (VerifiedObject), handed on with it, hashed once
```

`Storage` ([`src/handle.rs`](../../../../core/crates/layerfs-storage/src/handle.rs))
is the handle over one `PackPersistence`. It reads the policy once, derives
`StorageCapacities`, owns the locator cache and, from its first Save, the
signature ring, and opens one Save at a time. The SQLite and PostgreSQL
implementations live in
`layerfs-persistence` ([Engine: Store](../../engine/store/README.md)). Product
paths open the Normal profile (SQLite WAL, `synchronous=NORMAL`); Durable
execution is `NOT_RUN — disabled by owner until explicit reauthorization`.

## What it does

### Packs

```text
 offset 0       8      12      16      20      24
 +--------------+------+-------+-------+-------+
 | "LFPACK\0\0" | ver  | groups| used  |   0   |   control area, LE u32
 +--------------+------+-------+-------+-------+
 | directory: exactly `groups` entries         |
 |  ordinary, chunk, singleton: 16 B           |
 |   start | encoded len | decoded len | codec |
 |  whole file: 4 B start                      |
 +---------------------------------------------+
 | group bodies ... ending exactly at `used`   |
 +---------------------------------------------+
 group body: count | end[0] | end[1] | ... | record 0 | record 1 | ...
```

| Lane | Holds | Writes | Also reads | Group codec |
| --- | --- | --- | --- | --- |
| `Ordinary` | every tree and metadata role, pooled inode leaves, program pages | 26 | 9, 19, 24 | raw or zstd level 1 |
| `Chunk` | chunk payload records | 25 | 10, 15, 20 | raw |
| `WholeFile` | compact whole-file records (no lengths; raw = canonical − 23) | 23 | 11, 14, 17, 18 | raw |
| `Singleton` | one whole-file record too large for a 256 KiB pack | 16 | 13 | raw |

Every other version is `UnsupportedPolicy { field: "pack framing version" }`,
including 21 and 22 of the retired pooled value-group lane; older versions
with reserved directory slots keep their own body offset
([`pack/layout.rs`](../../../../core/crates/layerfs-storage/src/pack/layout.rs)).
A pack's key is `ObjectKey`, the SHA-256 of all its bytes, computed once by
`PublishedPack::seal`.

| Assembly step | Rule | Source |
| --- | --- | --- |
| Group | seals when its frame would pass `GROUP_TARGET` 48 KiB or 512 KiB canonical; body ≤ 64 KiB (ordinary, chunk) | [`src/policy.rs`](../../../../core/crates/layerfs-storage/src/policy.rs), [`pack/assemble.rs`](../../../../core/crates/layerfs-storage/src/pack/assemble.rs) |
| Compression | ordinary groups only, kept when the frame plus its entry fits the raw body | `compress_group_body` in [`encoding/codec.rs`](../../../../core/crates/layerfs-storage/src/encoding/codec.rs) |
| Queue | all lanes share 256 KiB and 512 rows; flush on pressure, reference closure or finish | [`publish/seal.rs`](../../../../core/crates/layerfs-storage/src/save/publish/seal.rs) |
| Fit | `append_fits`: ≤ 16 groups and ≤ the lane's pack limit, charged exactly | [`pack/layout.rs`](../../../../core/crates/layerfs-storage/src/pack/layout.rs) |
| Place | next pack id from the Save's reserved block, one-pass assembly, one SHA-256 | `Packer::place` in [`publish/seal.rs`](../../../../core/crates/layerfs-storage/src/save/publish/seal.rs) |

A sealed pack is never appended to. A Store compaction may build it again
from the records it keeps: `retain_records` in
[`pack/repack.rs`](../../../../core/crates/layerfs-storage/src/pack/repack.rs)
copies each kept record as stored, frames changed groups through the same
group builders, and returns the new pack only after it validates and every
kept record compares equal to its source. On read, the header and directory are
checked before any body: magic, version, reserved word, group count, `used`
length, directory continuity, codec per lane, strictly increasing record ends.

### Saves

```text
 begin_save --> the handle's kept id block, else reserve(packs 4096, ordinals 16384)
 accept(obj) x N --> PendingBatch (512 objects or publication_bytes)
   bound reached --> wave:
     locate ids, references and predecessors (slices <= 4,096 ids) that
       the Save does not hold itself (packer index, deferred objects)
     duplicate in wave or stored with same role+length --> reused
     new --> every reference stored/pending/sealed? else MissingDependency
         --> select representation (encoding.md) --> lane group
     flush: signature-ring changes, then publish ready packs
 finish --> last wave; seal every lane; publish, releasing the ordinal tail past
            the 128 a keeping handle keeps (every unused ordinal on any other
            handle); keep the unused ids on the handle
       --> WriteOutcome
 release_kept_ordinals --> before an orderly drop of a keeping handle: one
            publication releasing its kept ordinals (same conditional rewind)
```

| Rule | Source |
| --- | --- |
| A stored object with the same role and length is reused and **not read back**; a role or length mismatch is `Collision`; a corrupt stored copy fails at its first read | [`prepare/wave.rs`](../../../../core/crates/layerfs-storage/src/save/prepare/wave.rs) |
| `publication_bytes`: 4 MiB − 1 by default and on SQLite, 16 MiB − 1 on PostgreSQL; an object larger than the bound goes alone | [`src/policy.rs`](../../../../core/crates/layerfs-storage/src/policy.rs), [`prepare/batch.rs`](../../../../core/crates/layerfs-storage/src/save/prepare/batch.rs) |
| Reservation blocks size allocation windows only: packs 4,096 (1–8,191), ordinals 16,384 (1–131,072); a refill replaces the window. A finished Save leaves its unused pack ids on the handle (`IdBlock`), and the next Save on it reserves only when a range runs out (#768). A keeping handle (`Storage::keeping_ordinals`: the Store service's Commit producers, which live between Commits) also keeps the first `KEPT_ORDINALS` (128) unused ordinals, and its last publication releases the tail past them; any other handle releases every unused ordinal there, as before #768. The release rewinds the Store's counter when nothing was reserved after the block (a tail that is not rewound is lost, as before). The owner of a keeping handle returns its kept ordinals before every orderly drop (`Storage::release_kept_ordinals`: one publication of the same conditional rewind, sent once; a successful Commit never sends it): a Workspace close that finds the Store's idle slot taken (of the two idle handles the one whose kept ordinals end later, or that keeps none, is released: ordinal blocks are reserved in increasing order, so only it can still end the counter; the other takes the slot, `Storage::kept_ordinal_end`) or whose overlay close fails (the handle stays idle, without its ordinals), a Store close (`StoreService::close`, a daemon's `close_bound`, and an SDK Store release whose service a running call still holds) and a Commit that failed definitely, on its exit before it settles (on PostgreSQL that write takes the lane row, bounded by the lock timeout). A Commit refused for a lane or lock wait (`Busy`, `BusyOp`, a lock timeout) sends no release: its handle keeps the block for the Workspace's next Commit. Only a crash, an unknown outcome or a refused release (a quarantined session) loses them, ≤ 128 per handle; a returned block not adjacent to the counter (another handle reserved after it) is not rewound and stays a gap of ≤ 128, as a finish's tail always was. A dropped handle also loses its ≤ 4,096 unused pack ids (`i64`, never released: 2^63 ÷ 4,096 ≈ 2.25 × 10^15 handles). Measured burn (ordinals below the counter no stored value took, per Commit, over 11 cycles of W Workspaces on one service each mounting, committing one small file and unmounting, then the close; SQLite and PostgreSQL alike, `ordinal_burn` harness, not committed): sequential, W = 1 and 2 lose nothing in steady state (≤ 128 once per service), W = 3 loses 132 per cycle (44 per Commit: one dropped handle's block is not adjacent); with the W Commits on threads at once, W = 2 loses nothing in steady state (one 16,362 at warm-up) and W = 3 loses about 16,380 per cycle (5,460 per Commit: two new handles reserve 16,384 concurrently and one tail is not adjacent). Before #768 (26f007e113) the sequential shapes lost nothing and the threaded ones 8,191 (W = 2) and 10,921 (W = 3) per Commit. The `u32` ordinal space (4,294,967,295) therefore lasts about 97.6 million Commits at W = 3 sequential, 786,000 at W = 3 threaded (393,000 before) and is not consumed by burn at W ≤ 2; the bounds are 128 per dropped kept handle (33.5 million drops) and 16,384 per colliding new handle (262,144 collisions). A Save that ends uncertain (a reservation or publication with an unknown outcome, or a held last publication handed to a caller whose transaction's outcome is unknown) drops the block. One that fails definitely or is dropped unfinished (an in-lane step Save, a fused fallback's merge Save, a refused finish, a held last publication whose carrying transaction was refused, `PreparedTail::refused`) leaves its unused pack ids and ordinals, from the first ones it did not assign to its reserved ends (the end before a release that did not apply), on the handle (`State::unused_rest`), and the failed Commit returns the ordinals; the ids it assigned stay below them, never reused. A handle a running SDK call gives back after its Store's release is dropped unreleased (≤ 128 ordinals). Ids are never reused: an allocator moves back only by that conditional rewind over ids never assigned, and a compaction copies both counters or abandons when they moved | [`publish/reservation.rs`](../../../../core/crates/layerfs-storage/src/save/publish/reservation.rs), [`publish/reservation.rs`](../../../../core/crates/layerfs-storage/src/save/publish/reservation.rs), [`src/handle.rs`](../../../../core/crates/layerfs-storage/src/handle.rs) |
| Pooled inode leaves: a value keeps the ordinal a named base leaf gave it or one assigned earlier in this Save (memo ≤ 131,072, cleared whole); otherwise the next ordinal. Values publish before any leaf naming them; nothing is rebuilt from history | [`select/pooled.rs`](../../../../core/crates/layerfs-storage/src/save/select/pooled.rs) |
| Publication: reference-closed (an open group a ready member names is sealed first), topologically ordered (a cycle is `Integrity`), split before 8,191 rows or `publication_bytes`, a pack always in the batch of its first row; one `publish` per batch. A Workspace Commit holds the last batch for its one write transaction (#768): while held, the handle's own reads see its rows, values and pack bodies, and rows whose pack an earlier batch published, from the held set (`read/held.rs`) | [`publish/register.rs`](../../../../core/crates/layerfs-storage/src/save/publish/register.rs), [`source/held.rs`](../../../../core/crates/layerfs-storage/src/read/source/held.rs) |
| First writer wins: `Published.lost` lists locators already present; each lost id is read back and compared, a difference is `Collision` | same |
| The Save's own objects (#414): the packer indexes every member it holds, open, queued or sealed into a ready pack, in one hash map that changes exactly where a member moves (a failed seal or flush, which may drop members it took, rebuilds it from the groups and packs); every "pending?", "sealed where?", length and "which lane holds one of these ids?" question is one probe, and registration finds its packs by id. Membership locates only ids the Save does not hold (slices are still cut over all of them), a ring proposal it holds is not located, and registration's closure walk looks at each sealed pack once. An object packed twice is `Integrity` | [`publish/seal.rs`](../../../../core/crates/layerfs-storage/src/save/publish/seal.rs), [`prepare/wave.rs`](../../../../core/crates/layerfs-storage/src/save/prepare/wave.rs) |
| Published window (#414): while a Save is open, the rows its acknowledged publications won go into a FIFO window of `SAVE_PUBLISHED_LOCATORS` (14,336) rows (about 7 MiB, freed when the Save ends) instead of the shared locator cache; a demand that misses the cache takes its rows from the window into the cache, as a held row is taken, with no locate. Lost ids never enter it and invalidated ones leave it. A completed Save moves its newest 4,096 rows into the cache; an unfinished one drops them | [`source/window.rs`](../../../../core/crates/layerfs-storage/src/read/source/window.rs), [`src/policy.rs`](../../../../core/crates/layerfs-storage/src/policy.rs) |
| Ring locators (#414): while a Save is open, the winner of each non-lost FULL file it admitted to the similarity ring is kept when its publication is acknowledged, also when a wave split over several publications put its ring row in a later one or its pack in an earlier one (#1382), one row per ring slot (`SAVE_RING_LOCATORS`, 8,192, about 2.7 MiB with the index), never in the shared cache. On a provider with batched reads, the ring's entries of earlier Saves (up to 8,191) are located together once a Save, in pages of 2,048 ids (at most 4 statements), their rows moved out of the cache; the fill waits until the Save has located as many ring proposals alone as it has pages, so a Commit with few ring proposals sends main's one-id locates and one with more sends at most twice their statements before the fill answers the rest. A demand takes a ring row as it takes a window row, so a ring proposal sends no locate. Lost or invalidated ids leave; everything is dropped when the Save ends, so no row outlives a catalog the Save held | [`source/ring.rs`](../../../../core/crates/layerfs-storage/src/read/source/ring.rs), [`select/representation.rs`](../../../../core/crates/layerfs-storage/src/save/select/representation.rs) |
| Kept own packs (#414): while a Save is open, each metadata pack of its acknowledged publications, and each WholeFile-lane pack holding a FULL file it admitted to the similarity ring (the only ones proposed as bases; such a file may come in a later publication of the same wave than its pack), is kept as the publication's own `Arc`, least recently used dropped first past `SAVE_OWN_PACK_BYTES` (16 MiB); chunk-lane packs are not kept. A kept-lane pack the Save reads back from the Store is kept again; a FULL file the Save lost keeps no pack. A joined locate names the kept packs resident, so the Store returns none of them. `published_body` serves them after the held and published bodies, validated as a fetched body is, so selection's chain cost and acquisition of a ring base, and the Save's own metadata bases, read nothing back. A dropped pack goes to the Save's pack spill when the Store was given one (`port::PackSpills`; below), else it is read from the Store again; everything is dropped when the Save ends | [`source/own_packs.rs`](../../../../core/crates/layerfs-storage/src/read/source/own_packs.rs) |
| Save pack spill (#414): a Save on a PostgreSQL Store whose producer has a merge spill folder decides once, at the first pack it drops from memory, whether it spills. It does not when the folder is gone, or when its disk has less free than every spill in the process may still write (`SPILL_PROCESS_BYTES`, 4 GiB, less what they hold) plus `SPILL_FREE_FLOOR_BYTES` (1 GiB), about 5 GiB free less what the spills hold; such a Save reads dropped packs from the Store as before, counted `spill_off`, not an error. Spilling Saves then keep the floor, less at most one pack (about 16 MiB) charged but not yet written per spilling Save; other users of the folder are not counted. A folder that is there but cannot be used or examined fails the Save. A spilling Save writes each pack it drops once to a private file on the local disk of the process doing the Save (the merge spill container, engine store README: kind `PACK`, key the pack id, value the sealed bytes as published), a local insert on the Save thread (a slow local disk delays its next publication). Bounds, not errors: 2 GiB or `SAVE_SPILL_PACKS` (65,536) packs per Save, and `SPILL_PROCESS_BYTES` (4 GiB) of every Save's spill in the process, counted in file bytes (each pack plus 8 KiB and about 0.1% for its 4 KiB pages); past one the Save spills no more packs and still serves those it spilled. `published_body` reads a spilled pack before the Store, authenticates it (length and SHA-256 against the pack's key, as a Store reply) and keeps it in memory again. Every refused spill call, and a record missing or not authenticating (`Integrity`), fails the Save: no switch to Store reads on an error. Spilled packs are not named resident in a joined locate nor by `published_has`, so a joined reply or a planned page read may still fetch a spilled metadata pack from the Store. The file goes with the Save however it ends. SQLite Stores and Stores with no spill folder have no spill. 19 GB Commit at 10 ms: 1,640 Store pack reads become spill reads (200 MB written, 157 MB read) and the Commit takes 8-15% less time; process CPU and RSS are in the PR's measurements | [`source/own_packs.rs`](../../../../core/crates/layerfs-storage/src/read/source/own_packs.rs), [`pack_spill.rs`](../../../../engine/crates/layerfs-persistence/src/storage/pack_spill.rs) |
| Wave absent marks (#414): while a Save is open the absent set holds up to `SAVE_ABSENT_MARKS` (65,536, about 3 MiB) ids instead of 4,096; it is still cleared at each wave's demand, so it is the wave's membership table and a wave of more objects than one locate page keeps the marks of its first pages. With the window, ring locators, kept packs and their tables, a Save's own state peaks near 33 MiB in memory; a spilling Save adds at most about 5 MiB of spilled-pack table and its spill file's 2 MiB page cache | [`source/fetch.rs`](../../../../core/crates/layerfs-storage/src/read/source/fetch.rs) |
| One Save per handle (`Integrity("one save per storage handle")`); separate handles may save concurrently | [`save/state.rs`](../../../../core/crates/layerfs-storage/src/save/state.rs) |
| Acknowledged batches stay published if the Save later fails; after a failed `accept` the Save is terminal (`Aborted`); dropping it unfinished invalidates the signature ring and drops the handle's kept ids and published bodies and values | [`save/operation.rs`](../../../../core/crates/layerfs-storage/src/save/operation.rs) |

**A Save as a pipeline (#342, #345).** A captured Save (a Workspace Commit)
overlaps its waves instead of running them one after another:

| Stage | How | Source |
| --- | --- | --- |
| Encode ahead | While the Save thread admits a membership slice, the process's encode workers (`layerfs-encode`, the cores less two, at most 8, started at the first slice offered to them and kept) encode the FULL records of its new objects in slice order. A slice with fewer than two of them, or under 512 KiB of their canonical bytes (`MIN_BYTES`), is not offered: there the workers cost more CPU than they take off the Save thread, for at most a few milliseconds (#1440). Admission takes a worker's record, waits for one being encoded, or claims and encodes an unclaimed object itself, so each record is encoded once and the stored bytes are those of the serial path. A slice is a job on one queue that every Save of the process shares; leaving it stops further claims. A worker keeps its 16 MiB encode region, and from its first trial a region just large enough for the decoder, while any slice of the process is open, and gives both up when none is: for at most eight workers, however many Saves run; of the encode regions only the pages the codec touched are resident | [`prepare/ahead.rs`](../../../../core/crates/layerfs-storage/src/save/prepare/ahead.rs) |
| Trial ahead | Just ahead of admission (at most 16 chunks: at the default cutoff of 128 KiB about 1.5 MiB with bases stored FULL and about 5 MiB with the longest chains, at the largest cutoff, 1 MiB, about 32 MiB with those) the Save thread finds and reads the declared base of each chunk whose delta trial is certain to be wanted, and an encode worker decodes and authenticates that base and encodes the PREFIX record against it; chunks after one another that name one base share its read. A trial is certain when its base is stored and the losing memo would try it whatever the trials before it turn out to be. Only chunks have trials ahead. A trial and its result pass through the chunk's own slot, which takes one trial in its life: a worker that finishes a trial dropped meanwhile throws its result away. A landing that loses any object drops everything prepared: the base's chain may have been judged through the copy that lost. So does a waiting record stored again FULL (`publish/unsettled.rs`), and a trial whose walk met an object this Save made and has not stored is not kept: its chunk is judged at its admission, after that record was checked. Only the failure of a base read as a call stays, for its chunk's turn, so that read is not made again. The Save thread waits for a worker that has the trial or the FULL record of the chunk it admits, without a time limit. A chunk takes its trial after the landings its own admission causes. Selection takes the record in its turn and still decides, counts and orders everything | [`prepare/trials.rs`](../../../../core/crates/layerfs-storage/src/save/prepare/trials.rs) |
| Publish behind | A captured wave publishes on a publication peer, a connection the Save owns, while the Save prepares the next: up to `IN_FLIGHT` (4) waves at once, each its own transaction. Each commits only after the wave sent before it committed (`publish_captured_after`), so the Store commits them in the order one session would; a wave whose predecessor did not commit is `Cancelled` with nothing written. Until a wave lands its batch is held, so the handle's reads see it. A delta may be chosen on an object of a wave still in flight: it is noted, and the waves up to its base land before it is sent; a record a reader would refuse on the winner's chain is stored again FULL (#1439, `publish/unsettled.rs`, [encoding.md](encoding.md)). With no peer free (`publication_peer` answers `None`, never a wait), the wave publishes on the handle | [`publish/register.rs`](../../../../core/crates/layerfs-storage/src/save/publish/register.rs), [`publish/unsettled.rs`](../../../../core/crates/layerfs-storage/src/save/publish/unsettled.rs), [`port/persistence.rs`](../../../../core/crates/layerfs-storage/src/port/persistence.rs) |
| Finish | Every wave in flight lands, oldest first, before the tail publishes, an ordinal release or a failure returns; dropping the Save waits for them, so nothing it sent runs behind it, and its peers close | [`save/operation.rs`](../../../../core/crates/layerfs-storage/src/save/operation.rs) |

Measured on a 1.8 GB build-output Commit against PostgreSQL (#342 bench,
2026-12-20): full Commit 11.5 s to 4.5 s, relink 4.8 s to 2.4 s, about 10%
more process CPU on the full Commit; concurrent Commits on one daemon (2 to
16 Workspaces) all pass, with throughput no higher than before from 4 up.

`WriteOutcome` reports inserted and reused objects, FULL and PREFIX records,
packs, stored, metadata and canonical bytes; `Storage::save_work` returns
invocation counts and wall time for nine Save stages, and each recent
Save's `SaveProfile`, whose `IndexProfile` counts its locates by call site,
the Store calls its handle waited on (locates, pack reads, group reads) with
their wall,
the membership ids it held itself, packer lookups and the members they
compared, encode-ahead records by worker and by the Save, window and ring
hits and bytes, its kept packs (`OwnPacksProfile`: hits, Store pack reads
by site, origin, lane and age, repeats; #414; a Commit returns its Save's
as `CommitSuccess::save`), and its preparation waves by what ended each
(`object_bound_waves`, `byte_bound_waves`, `finish_tail_waves`: the object
bound is named where both bounds held at one accept, and the tail is the
batch the finish drained, when it held any; #346)
([`save/work.rs`](../../../../core/crates/layerfs-storage/src/save/work.rs)).
The same profile's `OffThreadProfile` holds what other threads did while the
Save thread ran its stages: the summed encode wall of the records admission
took from encode workers (`encode_ns`) and the Save thread's own wall across
those takes (`wait_ns`, a part of `full_ns`, immediate takes included), and
the call wall (`publish_ns`) and count (`published`) of the publications
publication peers acknowledged. A publication that failed or is uncertain is
counted nowhere. These walls overlap the Save thread's stages and each
other: a stage's `wall_ns` is the Save thread's own, and no off-thread sum
adds to it
([`select/counters.rs`](../../../../core/crates/layerfs-storage/src/save/select/counters.rs),
[`prepare/ahead.rs`](../../../../core/crates/layerfs-storage/src/save/prepare/ahead.rs),
[`publish/register.rs`](../../../../core/crates/layerfs-storage/src/save/publish/register.rs)).
Two things are called seal: a group/pack seal inside a Save, and the Store
seal (`SqliteHandles::seal`,
[`config/sqlite.rs`](../../../../engine/crates/layerfs-persistence/src/config/sqlite.rs)),
which consumes the sole SQLite session for an offline handoff and refuses
with `Busy` while a `Storage`, `Reader` or `Save` is retained. A live daemon
keeps its Store open across Saves.

### Reads

```text
 canonical_lengths(ids) <= 4,096 ids; begin_demand, then 1 locate, no body
                        (a Save answers its pending, deferred, resolved and
                        sealed objects from memory; it never seals or
                        reserves for a lookup); an absent id is no answer
 Save::prelocate(ids)   a plain Save with batched chain reads only
                        (PostgreSQL; nothing on SQLite, nothing on a Save
                        that joins metadata reads): begin_demand, then 1
                        plain locate per 4,096 ids of those the Save does not
                        hold; locators into the LocatorCache; no body read; a
                        failure makes the Save terminal (#355 merge walk)
 read_objects(ids)      <= 4,096 ids, <= 32 MiB canonical (read_objects_within:
                        <= the caller's budget, checked before any fetch)
   1 locate     LocatorCache, then PackPersistence::locate_chains (<= 4,096 ids)
   2 cohorts    with chains: the roots one page covers, a page being one
                read_groups call of <= 2 MiB returned for the roots' and their
                chains' uncached groups, consumed before the next page
                (a Save's slice on PostgreSQL: two pages a call, <= 4 MiB);
                without: packs that fit the 2 MiB pack cache together, in
                order, then the whole-pack batch
   4 prefetch   level by level: acquire groups, read base ids, bind each base
                to its chain member or locate it; a level that locates also
                locates the deeper bases its members' cached records name
   5 fetch      PackCache::acquire_groups(missing groups)
   6 decode     resolver: walk chain, decode base first, hash each object;
                a failure on a hinted chain rebuilds once without hints
   --> canonical bytes in demand order
```

| Part | Rule | Source |
| --- | --- | --- |
| Locator checks | each id asked once and returned at most once; pack id and descriptor agree; length ≤ 16 MiB, group < 256, record < 8,191 | [`source/fetch.rs`](../../../../core/crates/layerfs-storage/src/read/source/fetch.rs) |
| Locator cache | 4,096 entries, clock eviction that skips the current demand. A kept Workspace Commit producer on a provider with batched chain reads grants authoritative inode leaves and branches three passes to hold their locators through repeated metadata walks. Ring winners get no extra pass: the open Save's ring locators hold them (#414). Other roles and hinted locators receive one pass. Other Storage handles use one pass for every entry. After publication, the handle keeps won locations (in the open Save's published window, else in the cache) and invalidates lost ones. Eviction walks the map in id order (`range` per probe, O(log n)); it is left as it was since the window stopped the per-row flood (#414) | [`source/locator_cache.rs`](../../../../core/crates/layerfs-storage/src/read/source/locator_cache.rs) |
| Absent set | 4,096 ids (65,536 while a Save is open, see Wave absent marks), cleared at each demand; a base named by a stored record drops its negative mark before it is asked again | [`source/fetch.rs`](../../../../core/crates/layerfs-storage/src/read/source/fetch.rs) |
| Whole-pack batch | when the provider takes packs whole (`whole_pack_bytes`: 4,120 B default, 256 KiB on PostgreSQL), a cohort's small uncached packs are read in one `read_packs` call | same |
| Chain hints (#758) | every locate wave calls `locate_chains`; a malformed answer (unasked root, two chains for one root, more members than the role's depth, a member outside the locator bounds or with length 0, a directory that is not exactly `body[0..body_offset)`) is `Integrity("port chain locator")`, and the whole answer (rows and chains) is checked before any of it is kept. When a walk decodes base `X` from a record whose chain has a member there, `X` is bound to that member and kept as a hinted locator, so the walk's own locate sends nothing; a hinted locator serves only the demand that bound it (every demand starts by evicting them). A member whose id differs from `X`, whose pack descriptor contradicts a known one, or a list that does not end exactly at a FULL record, is stale: dropped, counted (`chain_hint_stale`) and the walk locates on. A pack descriptor only a bound member gave is a hint too: forgotten with the hints and at the next demand. It is confirmed, and counts as authoritative from then on, by any later `remember_pack` of an equal descriptor: a locate row, a whole-pack reply (length and digest authenticated), but also a group read's ranged admission or a pack-cache hit, which carry the descriptor the group was read under and may be the member's own; so a member's descriptor whose group was read is not forgotten with the hints. A descriptor that contradicts a still-marked one makes the hint stale (counted once; strict refuses) and drops every hint at once, so a later failure of that walk at a hinted element is not rebuilt on a read (the failure stands); one that contradicts a confirmed descriptor fails as `inconsistent pack descriptor`. Pack ids are never reused, so either contradiction means a provider answered a chain unlike its own pack row. A failure a hint can cause (`ObjectMissing`, a provider `Missing`, an `Integrity` that is not a provider defect such as a malformed answer) on a chain holding a hinted locator evicts every hinted locator, turns hints off until the next demand and rebuilds once; a second failure stands, and a provider defect is never rebuilt. On a read, pooled leaves and program pages bind no member (their pool reader has no rebuild): their bases are located from authoritative rows. A chain walk level that has to locate also carries the deeper base ids that the chains of the bases it locates point at (`Fetch::chain_ahead`): member `k` gives the position of the level-`k` base, and the base id the record there names is read from bytes the pack and decoded-group caches already hold, which are only peeked (`PackCache::peek_group`, `GroupCache::peek`, `delta::read::cached_base`), as a guess for level `k + 1`. A chain whose base is already cached (bound from a member, or located earlier) is not followed: a chain a read binds binds its deeper bases with no locate. A group a guess needs decoded is decompressed into a decoded-group cache of that call's own (512 KiB, least recently used eviction, dropped after it) and reused while held there, so a level whose groups fit decodes each once; a body over 512 KiB is never kept and a level that interleaves more distinct groups than fit decodes an evicted one again. Every such decompression is counted in `prefetch_group_decodes`; presence checks set no locator-cache referenced bit. The guesses fill at most the rest of that locate's page of 4,096 ids, so they join only a locate the level makes anyway; a wrong guess's row is still cached, or remembered as absent, adding locator-cache pressure, and a guessed row whose authoritative descriptor contradicts a still-marked member descriptor makes the hint stale, as any authoritative row does. Nothing is trusted: their rows are authoritative, and every level still takes its base id from the record at its base's authoritative location, so a wrong guess (a stale member, a record that cannot be parsed) only leaves the next level to locate as before, with nothing counted stale. A program page's chain then costs the page's locate and one more for all its levels instead of one per level. A Save's demands, and the reads a Save makes of its lost registrations' winners, bind no member: a list says where a base was when it was made, and another writer's record of that base can be the stored one, with a chain of its own (#1439). They use chains to prefetch groups and to name ids. Before a page's objects are admitted, the ids below each stored base whose chain selection may walk (for an ordinary object its first stored predecessor of an ordinary role whose cost the Save does not know; for a program page its first advisory predecessor when stored with the page's role) are read from the bytes at its members' places and located in one call (`locate_bases`, `Fetch::chain_ids`). Selection then walks each chain by its records and their rows, with no locate per level; where a list leads elsewhere, or there is none, the walk locates level by level. Without trusted chains (SQLite, or after a stale hint until the next demand) no such locate is sent | [`source/hints.rs`](../../../../core/crates/layerfs-storage/src/read/source/hints.rs), [`delta/read.rs`](../../../../core/crates/layerfs-storage/src/encoding/delta/read.rs) |
| Group reads (#758) | a demand is paged: each page is the longest leading run of consumers (a read's roots in physical order, each page's chains walked and objects rebuilt before the next page is planned, as a Save's read of its stored roots also does (#272 P1b); a Save's own objects in admission order) whose uncached groups and chains' groups fit one `read_groups` call of ≤ 2 MiB returned, with the cached groups the run needs counted too, so the pack cache keeps the whole page while the run is consumed; the next page is planned only then. A first consumer that does not fit alone has the packs that fit read. Ranges come from `GroupPlan::ranged` (whole only for a singleton or a pack within the 4,120 B control prefix, however sparse or many the ranges) where a directory is known (from the chain locate, or from the packs the handle published), else the whole pack; a Save read's page plans each pack as its acquisition would (`GroupPlan::new` with the provider's `whole_pack_bytes`, so PostgreSQL takes packs up to 256 KiB whole, and without a directory a pack is taken whole only within that bound), and a later demand of the same Save finds them cached, as it did when it acquired pack by pack; once the rest of a Save demand is compact inode rows alone, it pages nothing and takes one prefetch, compact packs decided over those rows; a pack that does not fit a call is acquired as before. `Ranges` answers pass through `AcquiredPackRead::acquire` over the directory and returned bytes, so framing checks are those of a scoped read, and every answer is admitted to the pack cache as it came (`PackCache::admit_groups`), with no second read; answers out of request order are `Integrity("group read reply")`. A pack only chain members name is a hint: a member contradicting a known descriptor is left out, and a `Missing` or `Malformed` call, or an answer that fails admission, for such a pack makes the hints stale (counted, off until the next demand) while the read goes on as before; a failure of a pack the rows themselves name stays hard. Where every group read is a round trip (`batched_chain_reads`: PostgreSQL), the pages of a Save's slice are read two at a time (#433): one `read_groups_classified` call of at most `GROUP_READ_BYTES` (4 MiB) asks for a page and the one after it, which is planned before the first is admitted. The second page's answers, at most one page of 2 MiB, wait for their turn and are used only for the identical request (pack identity and ranges); if the page then turns out otherwise, it is read as before. A failed pack in it fails, or marks the hints stale, in that turn. What is left is dropped when the slice ends | [`source/pages.rs`](../../../../core/crates/layerfs-storage/src/read/source/pages.rs), hints: [`source/hints.rs`](../../../../core/crates/layerfs-storage/src/read/source/hints.rs) |
| Pooled chains (#768) | the pool reader's walk (pooled inode leaves and program pages, `encoding/pool`) prefetches like the ordinary walk: a level whose group is not held asks `prefetch_chain` first, so with batched chains the group, its members' and its local chain's groups come in one `read_groups`. Where the walk binds no member (a pooled leaf; a program page; any walk of a Save), the locate of a level's base also carries the deeper base ids `chain_ahead` reads from the cached members (`Fetch::locate_ahead`), so a chain of depth 8 costs one group read and two locates instead of nine of each. Nothing new is trusted: located rows are authoritative and each level still takes its base from its record | [`encoding/pool/read.rs`](../../../../core/crates/layerfs-storage/src/encoding/pool/read.rs), [`source/hints.rs`](../../../../core/crates/layerfs-storage/src/read/source/hints.rs) |
| Local chains (#758) | when the provider's `batched_chain_reads` is true, the same group read also takes the chains the handle's own cache knows: the `base` of rows it published, followed through authoritative locators only (a lost row is invalidated, so its winner is located again) until a base is not cached or the record is FULL. A Save admits each slice a page at a time: the stored predecessors of the objects that are not stored themselves (an exact reuse reads none), with their chains. Default false (SQLite): nothing changes; PostgreSQL turns it on and answers `locate_chains` from stored ancestor lists ([PostgreSQL delta chains](../../engine/store/postgresql.md#delta-chains)) | [`source/hints.rs`](../../../../core/crates/layerfs-storage/src/read/source/hints.rs), [`prepare/wave.rs`](../../../../core/crates/layerfs-storage/src/save/prepare/wave.rs) |
| Bases of one pack | a Save whose provider does not batch chains reads, at the first payload base it needs from a pack, the groups of all bases that the admitted slice names in that pack, in one acquisition; not in a file whose trials keep losing ([Selection](encoding.md#delta), step 3b), whose skipped bases are left out of the group reads too | [`prepare/wave.rs`](../../../../core/crates/layerfs-storage/src/save/prepare/wave.rs) |
| Strict hints | `Storage::set_strict_hints(true)`, for tests and benches only: a stale hint fails `Integrity("delta chain hint")` | [`src/handle.rs`](../../../../core/crates/layerfs-storage/src/handle.rs) |
| Read units | `GroupPlan` sees the directory, then takes the pack whole (singleton, small, wanted groups ≥ half or > 4 ranges, already kept) or coalesced ranges, scratch ≤ 2 MiB. A demand for every group of a Chunk pack skips the density arm (singleton and small packs still go whole; a partial Chunk demand and every WholeFile or metadata demand keep the rule) and takes its one coalesced range as units: it leaves no unread sibling to reuse, and each object it returns is authenticated by its id, so the pack's SHA-256 is not computed. For a whole pack the pack cache makes room before it is read, not after, and lends the memory of the body that leaves, so a read holds no whole pack beyond the cache's 2 MiB. A range is read into a buffer of its own and cut into one unit per group, a transient copy outside the 2 MiB cache bound (up to roughly twice the pack body per in-flight read) for a range that holds several groups; each unit keeps its validated directory view (so unit hits do not re-validate the directory), is admitted under the same 2 MiB and 4,096-entry bounds, and is evicted on its own | [`source/units.rs`](../../../../core/crates/layerfs-storage/src/read/source/units.rs), [`pack/units.rs`](../../../../core/crates/layerfs-storage/src/pack/units.rs), [`pack/cache.rs`](../../../../core/crates/layerfs-storage/src/pack/cache.rs) |
| After a Save | the metadata pack bodies (2 MiB, oldest evicted first) and inode values (512 KiB) this handle's Saves published, added after each acknowledged publication, serve the next Saves' own reads and `Storage::reader_after_save` (#768); a plain `reader` still fetches. A Save that does not finish clears them. A published, held or kept body is handed on as the `Arc` the publication holds, never a copy of it (layerfs-project#393): into the `PackCache`, whose whole entries are `Arc<Vec<u8>>` charged as before, into `PackAcquisition::Whole`, and as a Save's sealed pack. The charge is the cache's own: eviction drops its reference, and a reader still holding the body keeps it alive. `Source::pack_bytes` still answers owned bytes | [`source/fetch.rs`](../../../../core/crates/layerfs-storage/src/read/source/fetch.rs), [`pack/cache.rs`](../../../../core/crates/layerfs-storage/src/pack/cache.rs) |
| Packs a Save read (#412) | a finished Save leaves the pack bodies and decoded groups it read with its handle, the most recently used 256 KiB of each (`KEPT_READ_BYTES`), for the reader that continues it (`Storage::reader_after_save`), which hands them on when it ends (`Reader::leave`), and for the next Save, so small Commits that write against the same few packs do not fetch them each time. An owner that keeps many handles at rest drops them (`Storage::forget_reads`): of the Store service only its one idle handle, which passes from file call to file call, keeps them, a mounted Workspace's does not. They answer for a pack only when the Store has just named it for an object, and each use checks the pack's descriptor and the object's identity as a fetched body's. A Save that does not finish leaves none, nor does a reader that ends with a failure | [`src/handle.rs`](../../../../core/crates/layerfs-storage/src/handle.rs), [`pack/cache.rs`](../../../../core/crates/layerfs-storage/src/pack/cache.rs) |
| Pages carried through a Commit (#1409) | while the guard of `Storage::carrying_pages` lives (one Workspace Commit), a Save also keeps the inode pages it writes and those it writes against among the objects it resolved (`SAVE_RESOLVED_CACHE_BYTES`, 4 MiB with the chain memo, least recently read released first). When it finishes, that cache moves to the handle, where `Storage::reader_after_save` reads from it, each page hashed against its id again, and then to the next Save (a Commit that merges after a refused fused publication opens one), with the stored values and authenticated chain elements of the Save's pooled reader. A page written as a delta on a page the Save had yet to publish is not handed on: that one may have lost to another writer's copy, so a reader of the Commit that needs the page rebuilds it as it was stored, and fails if it cannot. A Commit that merged reads every inode page its merge wrote. The merge, the logical count and the binding hints then rebuild none of the other pages, and a head page written against one of them is rebuilt from it. It answers reads only: a Save still proves what it refers to against the Store. A Save that does not finish drops it, and the Commit's end drops it | [`src/handle.rs`](../../../../core/crates/layerfs-storage/src/handle.rs), [`prepare/resolved.rs`](../../../../core/crates/layerfs-storage/src/save/prepare/resolved.rs), [`read/provider.rs`](../../../../core/crates/layerfs-storage/src/read/provider.rs) |
| Kept caches | `Reader` for one operation; `ReadCache` and `Send`able `KeptReads` (3 MiB) across demands | [`read/provider.rs`](../../../../core/crates/layerfs-storage/src/read/provider.rs) |
| Per-object reads (#818 H5) | `Reader::read_objects_each`, `Storage::read_each_with` / `read_each_kept` (and `AuthenticatedObjects::read_canonical_each`, `reads_each_at_once` true): the same demand as `read_objects` (same calls, caches and counters on healthy input) with one result per id. While it runs (`Fetch::per_object`), every page, chain-level and reconstruction group read and the whole-pack batch is one `read_groups_classified` call instead of `read_groups` / `read_packs` (same packs, same count of calls; other readers are unchanged), so a pack refused among several (`Missing`, `Malformed`, or an answer that fails admission or its frame check; a member-only pack still makes the hints stale, and is refused when `Missing`) is kept refused for the rest of the demand, never planned or acquired again. Its locates call `locate_chains_each` (same statements and count): an id located in a pack whose row is gone (PostgreSQL) is not located again in that demand and its result, and that of every id that needs it as a base, is `Io(Malformed)`, the error its point read returns, while the rest of the demand proceeds. The demand's bounds, its locate, a level's locate, a failed call (classified or not, a leaf window's value lookup included) and a session or transport failure (any `Io` but a provider `Missing` or `Malformed`, `Busy`, `UnknownOutcome`) fail the call. Any other failure is the result of exactly the ids that need the failed unit, the one each id's point read returns: an absent id or base, a refused pack or a pack's acquisition, a record's base, a chain past the depth bound, a pooled leaf's rebuild or a stored value the window's lookup does not find, a body that fails to decode or hash | [`read/objects.rs`](../../../../core/crates/layerfs-storage/src/read/objects.rs), [`read/prefetch.rs`](../../../../core/crates/layerfs-storage/src/read/prefetch.rs), [`source/per_object.rs`](../../../../core/crates/layerfs-storage/src/read/source/per_object.rs), [`source/hints.rs`](../../../../core/crates/layerfs-storage/src/read/source/hints.rs), [`encoding/pool/read.rs`](../../../../core/crates/layerfs-storage/src/encoding/pool/read.rs) |
| Verified reads (layerfs-project#392) | `Reader::read_objects_within_verified` and `read_objects_each_verified`, `Storage::read_kept_verified`, `read_captured_kept_verified` and `read_each_kept_verified`, and `AuthenticatedObjects::read_verified_batch`, `read_verified_batch_within` and `read_verified_each`: the same demands, calls, caches and counters as their byte forms, each answer a `VerifiedObject` holding the identity the resolver hashed the object to ([Objects](../objects/README.md)). A pooled inode leaf and a program page answer the identity their reconstruction checked, a memo hit the identity the memo holds. A caller that checks the object against the ID it demanded compares identities and hashes nothing again | [`read/provider.rs`](../../../../core/crates/layerfs-storage/src/read/provider.rs), [`read/objects.rs`](../../../../core/crates/layerfs-storage/src/read/objects.rs), [`encoding/delta/read.rs`](../../../../core/crates/layerfs-storage/src/encoding/delta/read.rs), [`encoding/pool/read.rs`](../../../../core/crates/layerfs-storage/src/encoding/pool/read.rs), [`encoding/pool/program_page.rs`](../../../../core/crates/layerfs-storage/src/encoding/pool/program_page.rs) |
| File lengths | `Reader::file_lengths`: whole files from locator length − 23 without payload; chunked or empty files read only their file state; this attests no payload. `file_lengths_each` / `Storage::lengths_each_with` give one result per id under the per-object rule | [`read/length.rs`](../../../../core/crates/layerfs-storage/src/read/length.rs) |
| Counters | `Storage::diagnostics`: cumulative counts per handle (port calls, acquisition choices, bytes, cache hits, `chain_*` and `group_read*`), never timings | [`source/counters.rs`](../../../../core/crates/layerfs-storage/src/read/source/counters.rs) |

### Ports

| `PackPersistence` method | Contract |
| --- | --- |
| `policy` | the persisted `StoragePolicy`, once per handle |
| `locate` | ≤ 4,096 distinct ids; absent ids omitted |
| `locate_chains` | `locate` plus, per located delta root, at most one `LocatedChain` (members nearest base first, each an optional id, `PackInfo`, group, record and canonical length, the last one FULL) and the `PackDirectory` of packs it names; default `locate` and no chains |
| `locate_chains_each` | `locate_chains` for a per-object demand (#818 H5): a located row whose pack row the answer cannot give is listed in `unpacked` instead of refusing the page, and the other rows and chains answer as `locate_chains` does; default `locate_chains` with nothing listed |
| `read_groups` | one answer per `GroupRead` in request order: `Whole(PersistedPack)` or `Ranges` (the bytes of each requested range, unauthenticated); ≤ 2 MiB requested per call; an empty range list asks for the whole pack; default `read_packs` per 2 MiB of whole packs |
| `read_packs` | whole packs ≤ 2 MiB in total, or one singleton, each a length- and SHA-256-checked `PersistedPack` |
| `read_pack_selection` | strict selected read: the whole pack is scanned and hashed, chosen ranges kept; default `BackendUnavailable` |
| `read_scoped_pack` | selected units, framing checked, not hashed; each used object is authenticated by its id; default `BackendUnavailable` |
| `inode_values` | ≤ 4,096 ascending ordinals in one statement |
| `signatures` | ≤ 8,192 signature-ring rows in insertion order |
| `reserve` | one block of pack ids and/or ordinals |
| `publish` | one atomic `Publication` (packs, locators insert-if-absent, inode values, signatures, released ordinals (since #768 the tail past the `KEPT_ORDINALS` (128) a keeping handle keeps, or alone, a handle's kept ordinals returned before its orderly drop)); each locator carries its record's logical delta `base`, which a provider may store in any form or ignore; returns `Published { lost }` |

[`port/persistence.rs`](../../../../core/crates/layerfs-storage/src/port/persistence.rs)
also has `whole_pack_bytes`, `batched_chain_reads` (default false; a provider
whose every read is a network round trip returns true), `publication_bytes`
and `publication_pack_cost`.
A reply that differs from the plan is `Integrity`; a missing selected read is
`BackendUnavailable`, never a whole-read fallback.

| `PersistenceError` | Meaning | `StorageError` |
| --- | --- | --- |
| `Busy` | lock or session held; no write effect | `Busy` |
| `BackendUnavailable`, `Missing`, `Malformed` | unavailable, absent, or a reply outside the port grammar | `Io` |
| `Refused { status }` | definite refusal; `"Capacity"` is out of space | `Io`; `is_capacity_refusal()` |
| `Uncertain` | outcome unknown | `UnknownOutcome`, never resent |

`Acquisition` ([`port/acquisition/`](../../../../core/crates/layerfs-storage/src/port/acquisition))
is Project Init's working-row port: owner `{ operation, epoch }` (stale is
`Stale`), read windows of 512 rows / 256 KiB, write windows of 4,096 rows /
1 MiB, breadth-first order with children by name bytes; nothing is retried.

### Reuse and read cost

Three kinds of reuse can meet in one Save:

```text
  previous file  [ A ][ B ][ C ][ D ]     new file  [ A ][ B*][ C ][ E ]
  A, C   same canonical bytes and ID  --> exact reuse, nothing written
  B*     different bytes, B offered   --> FULL vs PREFIX against B
  E      different, no candidate      --> FULL or STORED
  new pages and file state            --> written; then namespace, history
```

| Delta chain cost | Value | Source |
| --- | --- | --- |
| Depth (default) | whole file 16, chunk 8, pooled metadata 8; 0–50 accepted | [`src/policy.rs`](../../../../core/crates/layerfs-storage/src/policy.rs) |
| Canonical work per chain | 4 × cutoff (512 KiB at 128 KiB; 4 MiB at 1 MiB) | `CHAIN_CANONICAL_CUTOFFS` |
| Encoded work per chain | 2 × cutoff (256 KiB at 128 KiB) | `CHAIN_ENCODED_CUTOFFS` |
| Selection test | chain decoded bytes + target length ≤ 4 × cutoff, chain encoded bytes + target length ≤ 2 × cutoff | [`delta/select.rs`](../../../../core/crates/layerfs-storage/src/encoding/delta/select.rs) |
| Re-based delta (#758 fix 4) | a delta against a re-based chain root is kept only when its record is at most half the FULL record, so a chain's anchor reads at most the root's FULL plus half the target's FULL record (1.5 FULL records only when both are the same size; [encoding](encoding.md)) | `rebased_delta_kept` in [`delta/select.rs`](../../../../core/crates/layerfs-storage/src/encoding/delta/select.rs), [`delta/program_page.rs`](../../../../core/crates/layerfs-storage/src/encoding/delta/program_page.rs) |

Stored-byte savings cost read work: a 4 KiB logical read may need a whole
chunk, a complete group and several delta bases, and a whole-file object is
decoded whole before slicing. Neither reuse nor delta promises reads
proportional to the bytes requested.

## Invariants

| Rule | Enforced by |
| --- | --- |
| Reads verify what they decode: every chain element is hashed against its locator's id, and the object leaves the resolver with that identity | `Resolver::resolve_at` in [`delta/read.rs`](../../../../core/crates/layerfs-storage/src/encoding/delta/read.rs), `canonical_from_body` in [`pool/read.rs`](../../../../core/crates/layerfs-storage/src/encoding/pool/read.rs), `reconstruct_branch` in [`pool/program_page.rs`](../../../../core/crates/layerfs-storage/src/encoding/pool/program_page.rs) |
| A chain hint costs speed, never correctness: it is checked against the record and the bytes, and a provider without chains (SQLite) sends exactly the statements it did before | [`source/hints.rs`](../../../../core/crates/layerfs-storage/src/read/source/hints.rs) |
| A whole pack across the port matches its length and SHA-256 key | `PersistedPack::authenticate` in [`pack_read/persisted.rs`](../../../../core/crates/layerfs-storage/src/port/pack_read/persisted.rs) |
| A pack's key is computed once, at seal | `PublishedPack::seal` in [`port/persistence.rs`](../../../../core/crates/layerfs-storage/src/port/persistence.rs) |
| Header and directory are validated before any body; no trial decoding | `parse_control_header`, `visit_directory` in [`pack/layout.rs`](../../../../core/crates/layerfs-storage/src/pack/layout.rs) |
| A publication is closed under direct references | `register_ready` in [`publish/register.rs`](../../../../core/crates/layerfs-storage/src/save/publish/register.rs) |
| Locators are insert-if-absent; the first writer wins and a loser is compared | [`port/persistence.rs`](../../../../core/crates/layerfs-storage/src/port/persistence.rs), [`publish/register.rs`](../../../../core/crates/layerfs-storage/src/save/publish/register.rs) |
| One attempt per port call: no retry, no second codec, no whole-pack fallback | [`src/error.rs`](../../../../core/crates/layerfs-storage/src/error.rs) |
| A Store's policy row is validated at open and never migrated | `StoragePolicy::validated` in [`src/policy.rs`](../../../../core/crates/layerfs-storage/src/policy.rs) |
| `unsafe` only in the audited zstd module | `#![deny(unsafe_code)]` in [`lib.rs`](../../../../core/crates/layerfs-storage/src/lib.rs) |

## Limits and failures

| Limit or failure | Value or error | Source |
| --- | --- | --- |
| Pack (ordinary, chunk, whole-file) / singleton | 256 KiB / 16 MiB + 4,096 | [`src/policy.rs`](../../../../core/crates/layerfs-storage/src/policy.rs) |
| Groups per written pack / readable older pack; records per group | 16 / 256; 8,191 | [`pack/layout.rs`](../../../../core/crates/layerfs-storage/src/pack/layout.rs), [`src/policy.rs`](../../../../core/crates/layerfs-storage/src/policy.rs) |
| Canonical object | 16 MiB, else `CapacityExceeded { what: "encoding.canonical_length" }` | [`delta/full.rs`](../../../../core/crates/layerfs-storage/src/encoding/delta/full.rs) |
| Read demand | 4,096 ids and 32 MiB (or the caller's smaller budget, from located lengths before any fetch), else `CapacityExceeded { what: "storage.read_objects" / "storage.read_canonical_bytes" }`; unknown id `ObjectMissing` | [`read/objects.rs`](../../../../core/crates/layerfs-storage/src/read/objects.rs) |
| Length lookup | 4,096 ids, else `CapacityExceeded { what: "storage.canonical_lengths" }`; an absent id answers `None`; a locate failure is the caller's, never retried | [`read/length.rs`](../../../../core/crates/layerfs-storage/src/read/length.rs) |
| Pack above the read's visibility ceiling | `VisibilityCeiling` | [`delta/read.rs`](../../../../core/crates/layerfs-storage/src/encoding/delta/read.rs) |
| Disk full | `Refused { status: "Capacity" }`; `is_capacity_refusal()` | [`src/error.rs`](../../../../core/crates/layerfs-storage/src/error.rs) |
| A declared bound refused | `CapacityExceeded { what, limit, actual }`; also `is_capacity_refusal()`, and `ProviderFailure` (not absence) to a provider read, never disk exhaustion | [`src/error.rs`](../../../../core/crates/layerfs-storage/src/error.rs) |
| Reference not stored | `MissingDependency` | [`prepare/wave.rs`](../../../../core/crates/layerfs-storage/src/save/prepare/wave.rs) |

## Demonstration

In-memory `PackPersistence`
([`tests/support/memory_metadata.rs`](../../../../core/crates/layerfs-storage/tests/support/memory_metadata.rs))
or no provider; no platform gate, feature, Docker or environment. Each
command gets a wall timeout of at most 120 s.

| Test or example | Command | Platform | Shows |
| --- | --- | --- | --- |
| [`physical_formats.rs`](../../../../core/crates/layerfs-storage/tests/pack/physical_formats.rs) | `cargo +1.85.1 test --locked -p layerfs-storage --test pack physical_formats` | any | Each framing recognized by its version, unknown versions refused, bounds enforced, directories sized to their groups |
| [`verified_pack_read.rs`](../../../../core/crates/layerfs-storage/tests/port/verified_pack_read.rs) | `cargo +1.85.1 test --locked -p layerfs-storage --test port verified_pack_read` | any | A wrong length, digest or domain is refused |
| [`base_budget.rs`](../../../../core/crates/layerfs-storage/tests/encoding/base_budget.rs) | `cargo +1.85.1 test --locked -p layerfs-storage --test encoding base_budget` | any | A base over the chain budgets is refused and the object stored FULL; a corrupt base inside them fails the Save |
| [`capacity_refusal.rs`](../../../../core/crates/layerfs-storage/tests/port/capacity_refusal.rs) | `cargo +1.85.1 test --locked -p layerfs-storage --test port capacity_refusal` | any | Only `Refused { status: "Capacity" }` counts as full disk |
| [`chain_hints.rs`](../../../../core/crates/layerfs-storage/tests/read/chain_hints.rs) | `cargo +1.85.1 test --locked -p layerfs-storage --test read chain_hints` | any | A hinted chain is read with one locate and one group read; stale and misplaced members, and member packs that do not answer as named, fall back and are counted, or fail strict; malformed answers are refused and keep nothing; a provider defect is not replayed; a hinted locator serves one demand; program pages and pooled leaves bind no member on a read, yet a program page's chain below its first level is located in one locate from the bases its members' cached records name, and a member off the chain only brings back the per-level locates, with nothing stale; a chain a read binds adds no guess to another chain's locate, and the guesses count every decode and, when a level's groups fit the call's 512 KiB decoded-group cache, decode each group once; a Save binds no member; a fresh-handle Save of a chained history, and of a directory whose pages are programs, sends one locate per wave, one more for all that lies below its bases, and one group read per page, not a locate per base per level, and stores the default port's bytes; a misplaced member under a program base changes nothing the Save stores, and an element's role is its row's; a program base's own wrong row fails with its own error; a Save walks no chain selection does not walk; a member whose record leads back to the root changes nothing either; an authoritative descriptor that contradicts a member's makes the hint stale and the read stays correct; a pack descriptor only a stale member gave goes with the hints; a group read is admitted with no second read; full rewrites send the default calls |
| [`rebased_fraction.rs`](../../../../core/crates/layerfs-storage/tests/encoding/rebased_fraction.rs) | `cargo +1.85.1 test --locked -p layerfs-storage --test encoding rebased_fraction` | any | A drifting whole file and a drifting extent page store FULL (whole) once a re-based delta would pass half the FULL record, and every version's read stays within the root's FULL, half a FULL and one one-version delta per further level; a re-based PREFIX that loses the comparison anyway is not counted in `rebased_full` |
| [`inode_pages.rs`](../../../../core/crates/layerfs-storage/tests/encoding/inode_pages.rs) | `cargo +1.85.1 test --locked -p layerfs-storage --test encoding inode_pages` | any | Inode-table branch chains on a 50,000-inode table: edits within one leaf grow each chain to the metadata depth cap and re-base onto its root, keeping every program (no branch whole, `rebased_full` 0); the same table under spread edits stores both re-based root-branch programs whole (`full_branches` = `rebased_full` = 2) because each passes half the whole branch; every table reads back value for value and every branch page byte for byte |
| [`groups.rs`](../../../../core/crates/layerfs-storage/tests/read/groups.rs) | `cargo +1.85.1 test --locked -p layerfs-storage --test read groups` | any | Ranged and whole answers, the per-call byte bound, request order, a cached range refusing its pack under another digest, corrupted ranges caught |

## Pages

| Page | What it covers |
| --- | --- |
| [Encoding](encoding.md) | `encoding/`: codec frames, FULL/STORED/PREFIX selection, chain decoding, pooled leaves and program pages, pack units and the pack cache. |
