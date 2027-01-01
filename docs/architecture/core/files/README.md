# Files

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

Turning bytes into file objects and back: representation by length,
content-defined chunking, complete-file construction and bounded reads.

| | |
| --- | --- |
| Layer | [Core](../README.md) |
| Crates | `layerfs-content` |
| Source | [`file/`](../../../../core/crates/layerfs-content/src/file), [`src/policy.rs`](../../../../core/crates/layerfs-content/src/policy.rs) |
| Uses | [Objects](../objects/README.md) |
| Used by | [Filesystem trees](../filesystem-trees/README.md), [Compare and merge](../compare-and-merge/README.md), [Engine: Project Init](../../engine/project-init/README.md), [Engine: Commit](../../engine/commit/README.md), [Engine: Store calls](../../engine/store-calls/README.md) |
| Flows | [A Commit](../../flows/commit.md), [Project Init](../../flows/init.md) |

## Picture

```text
      bytes, Read stream or                 base root + ordered edits
      data/zero runs                        + replacement source
            |                                        |
            v                                        v
 +-----------------------------+      +-----------------------------+
 | Construction                |      | Edits (edits.md)            |
 |  pick representation by len |      |  no-op -> base root         |
 |  whole file / empty / chunk |      |  split / scan / concatenate |
 +-----------------------------+      +-----------------------------+
            |        |                       |            |
            |        v                       v            |
            |   +---------------------------------+       |
            |   | FastCdc: boundaries, zero runs, |       |
            |   | advisory predecessors (hints)   |       |
            |   +---------------------------------+       |
            v                 v                           v
 +-------------------------------------------------------------------+
 | ExtentBuilder (mapping): chunks, extent pages, file state         |
 |  --> caller's FinalizedConsumer, children before parents          |
 +-------------------------------------------------------------------+
 | Reads: caller's AuthenticatedObjects --> classify root -->        |
 |  one mapping walk (32 pages) --> payload calls (by length, 1 MiB) |
 |  --> sink, in logical order                                       |
 +-------------------------------------------------------------------+
```

The module opens no database, pack or file
([`lib.rs`](../../../../core/crates/layerfs-content/src/lib.rs)).

## What it does

### Representation

A file is one root object ID plus a logical length. The policy picks the
representation from the length
([`policy.rs`](../../../../core/crates/layerfs-content/src/policy.rs)).

| Length | Representation | Root object |
| --- | --- | --- |
| 0 | `Empty` | a `FileState` over an empty extent leaf |
| 1 to cutoff − 1 | `WholeFile` | one `WholeFile` object: `LFS5SML\0`, version 1, the bytes |
| cutoff and above | `Chunked` | a `FileState` over a B+tree of extent pages over `Chunk` objects ([Edits: Mapping](edits.md#filemapping)) |

The default cutoff is 131,072 bytes; a Store may record any power of two up to
1 MiB.

### Chunking

A chunked file is cut by `FastCdc`, a frozen two-byte rolling GEAR scanner
([`file/cdc.rs`](../../../../core/crates/layerfs-content/src/file/cdc.rs)).

```text
 one chunk, by its length so far
 0               8 KiB              16 KiB                       32 KiB
 |---- copy -----|-- strict masks ----|------- looser masks -------|
   no hashing      fewer cuts            more cuts            forced cut
 per byte pair (a, b):  h = (h << 2) + (GEAR[a] << 1); test SHIFTED mask
                        h = h + GEAR[b];               test mask
 after a cut: emit, h = 0; at end of input: emit the rest (may be < 8 KiB)
```

| Rule | Detail | Source |
| --- | --- | --- |
| Profile | min 8,192, target 16,384 (switches masks), max 32,768; shift 2, seed 0; fixed masks and 256 GEAR values; `profile_id()` hashes them all under `layerfs/fastcdc-profile/v1` | [`cdc.rs`](../../../../core/crates/layerfs-content/src/file/cdc.rs) |
| Read sizes never move a boundary | An odd trailing byte of one `Read` is paired with the next read's first byte | `process_pending_pair` in [`cdc.rs`](../../../../core/crates/layerfs-content/src/file/cdc.rs) |
| Bounded memory | One chunk buffer and one read buffer of 32 KiB each; never the whole input | [`cdc.rs`](../../../../core/crates/layerfs-content/src/file/cdc.rs) |
| Zero runs | A run of length L: the first 32 KiB is scanned, the interior is `n` identical 32 KiB chunks handed over as one repeat count, the rest is scanned; the partition equals byte-by-byte scanning | [`file/cdc.rs`](../../../../core/crates/layerfs-content/src/file/cdc.rs) |
| Frozen | The CDC profile ID is hashed into the mapping profile every file state records; a change fails old file states with `InvalidRecord("file state profile")` | [`mapping/codec.rs`](../../../../core/crates/layerfs-content/src/file/mapping/codec.rs) |
| Hints | `cut_candidates` reports every possible boundary; a candidate proves nothing | [`cdc.rs`](../../../../core/crates/layerfs-content/src/file/cdc.rs) |

The rolling value only picks boundaries; a chunk's identity is its object ID.

**Chunk delta hints.** Content never encodes a delta. It attaches advisory
predecessors to new chunks so Physical storage may store a PREFIX record
([Physical storage: Encoding](../physical-storage/encoding.md)).

| Route | Base | Matching | Bound | Source |
| --- | --- | --- | --- | --- |
| `construct_bytes_with_predecessor` | a caller `PredecessorBase` | a whole-file result: the base root as `OriginalBase`, unread; any other result: nothing, but the base's root and branch pages are still read, so a damaged one of them is refused | one | [`construction/bytes.rs`](../../../../core/crates/layerfs-content/src/file/construction/bytes.rs) |
| `construct_runs_with_predecessor`, chunked edits | the replaced file (for example a rename target) or the edited base | `Aligner`: re-anchored at every chunk equal to an old payload; otherwise the old payload sharing most bytes, else the successor of the nearest unchanged neighbour | 64 old extents ahead, 128 held | [`mapping/align.rs`](../../../../core/crates/layerfs-content/src/file/mapping/align.rs) |
| Whole-file edit result, `construct_next_whole` | the edited base root | `OriginalBase` | one | [`edit/apply.rs`](../../../../core/crates/layerfs-content/src/file/edit/apply.rs), [`construction/runs.rs`](../../../../core/crates/layerfs-content/src/file/construction/runs.rs) |

Chunks appended past the old end all get the old last chunk as hint; Storage
keeps trying it while it saves at least 1/8 of the FULL record. A whole-file
base offers chunks nothing. A base costs one root read and mapping pages,
never a payload read.

### Construction

| Entry point | Input | Notes | Source |
| --- | --- | --- | --- |
| `construct_bytes` | a slice of known length | representation from `bytes.len()` | [`construction/bytes.rs`](../../../../core/crates/layerfs-content/src/file/construction/bytes.rs) |
| `construct_stream` | any `Read` | buffers at most the cutoff; a longer prefix is chained back into the chunker without a reread | same |
| `construct_runs` | `FileRuns`: `Data(n)`, `Zero(n)`, `End` | same root as streaming the same bytes; full zero chunks and identical pages are reused; returns byte, chunk and page counts | [`construction/runs.rs`](../../../../core/crates/layerfs-content/src/file/construction/runs.rs) |
| `*_with_predecessor` | plus a base | same root, plus advisory hints | same files |
| `construct_next_whole` | the stored version and the `FileRuns` of a next version that is stored whole | the root an edit of the stored version gives, without an edit plan: the bytes go once into one pre-sized object; with no byte changed the stored root, and nothing is emitted | [`construction/runs.rs`](../../../../core/crates/layerfs-content/src/file/construction/runs.rs) |

```text
 validate policy --> probe up to cutoff --> representation(len)
   Empty:     empty ExtentLeaf, then FileState
   WholeFile: encode_whole_file, one object
   Chunked:   FastCdc --> each Chunk --> ExtentBuilder --> FileState last
 check: bytes scanned == builder length   else InvalidRecord("chunk accounting")
 --> ConstructedFile { root, logical_len, counters }
```

Engine callers: Project Init imports with `construct_stream`
([`import/files.rs`](../../../../engine/crates/layerfs-project/src/import/files.rs));
Commit builds captured files with `construct_runs`, its predecessor form,
`construct_next_whole` or an edit ([`file/owner.rs`](../../../../engine/crates/layerfs-vfs/src/construction/file/owner.rs)).
Complete construction (`encode_whole_file`), the edit route, and
`construct_next_whole` all reserve and write a whole-file payload directly
into one pre-sized canonical object via `begin_whole_file_object` (#1955).

### Reads and views

```text
 read_range(reader, root, start..end, sink)
   read root once --> WholeFile: slice the payload
                  --> FileState: check range, root page agrees with state
   mapping walk:    one resumable walk in logical order; on a miss, the
                    page and the following pages of its level the range
                    reaches, up to 32 per provider call (the next branch's
                    children fill a call that ends with its parent);
                    every page checked against its parent's summary
   payload calls:   ObjectBatcher over a lookahead of <= 1,024 chunks
                    > 32 chunks: one canonical_lengths lookup, then calls
                      cut by exact bytes <= 32 x 32,789 B (a longer
                      object is refused before any call; the provider
                      refuses an over-budget call before it fetches; each
                      object's length is checked after)
                    no lengths, or <= 32 chunks: waves of <= 32 chunks and
                      128 demands, cut where a wave read cuts them
   write slices in logical order, release the call, next call
   bytes written == end - start ?   else InvalidRecord("mapping coverage")
```

| Function or type | What it does | Source |
| --- | --- | --- |
| `read_all`, `read_all_bounded(max)` | whole file; the bounded form refuses a longer file with `BoundedCapacityExceeded { what: "read.logical_length" }` | [`read.rs`](../../../../core/crates/layerfs-content/src/file/read.rs) |
| `read_range` | exactly `start..end` or refused, never partly served under `Ok`; returns `ReadCounters` (with `length_lookups`, `length_ids`, `max_payload_bytes`) | same |
| `mapping::read_range_within`, `FileView::read_range_within` | the same read within a `ReadBudget`; `SMALL` for a reader that may stop early (`text/window.rs`'s scan) | [`mapping/read.rs`](../../../../core/crates/layerfs-content/src/file/mapping/read.rs), [`view.rs`](../../../../core/crates/layerfs-content/src/file/view.rs) |
| `ObjectBatcher`, `ReadBudget`, `Served` | ordered demands grouped into bounded calls; knows nothing of chunks: decoding and its checks are the consumer's. Its sink either writes each borrowed range or retains it as a `SharedSlice` of the authenticated chunk body | [`object/batch.rs`](../../../../core/crates/layerfs-content/src/object/batch.rs), [`mapping/read.rs`](../../../../core/crates/layerfs-content/src/file/mapping/read.rs) |
| `AuthenticatedObjects::canonical_lengths`, `read_canonical_batch_within` | lengths in request order without bodies, all or nothing, `None` when the provider has no answer (the default); a fetch within a byte budget, checked after the fetch by default. Every read asks the provider's shared forms, so a page or chunk a caching provider holds is lent, not copied (layerfs-project#393) | [`object/access.rs`](../../../../core/crates/layerfs-content/src/object/access.rs) |
| `inspect`, `classify` | `FileContent::WholeFile { logical_len }` or `Chunked(FileState)` | [`construction/bytes.rs`](../../../../core/crates/layerfs-content/src/file/construction/bytes.rs) |
| `FileView` | one base root read and classified once per operation (`open`, or `from_canonical` for a root already read), keeping the root's shared body; `whole_file_slice(range)` is a whole-file range as a `SharedSlice` of that body, `None` for a chunked base. `read_shared_range` returns one shared slice for a whole file and one per demanded chunk range, with the same bounds, checks and wave counters as the legacy sink (layerfs-project#393) | [`view.rs`](../../../../core/crates/layerfs-content/src/file/view.rs), [`mapping/read.rs`](../../../../core/crates/layerfs-content/src/file/mapping/read.rs) |
| `RangeCursor` + `PageCache` | several ascending ranges of one file on one walk: a range resumes where the previous one stopped, so a shared page is read once and no range descends from the root again; `read_ahead_to(until)` lets ranges fetch pages ahead past their own end (the marker scan reads ahead to the end of the file; payload is never read ahead); a range starting before the previous end is refused. A `PageCache` page is the body its provider answered (`Arc<Vec<u8>>`), lent to the walk on a hit | [`mapping/read.rs`](../../../../core/crates/layerfs-content/src/file/mapping/read.rs) |
| `ReadStream` | one forward reader of a chunked file kept between reads by its owner (a mount's stream of kernel windows): each read, into a sink or as shared slices, resumes the walk where the previous one stopped, so each page is acquired and decoded once per stream; between reads it holds the walk's pending entries and one decoded leaf, no page bytes; a read starting before the previous end is refused (layerfs-project#413) | [`mapping/read.rs`](../../../../core/crates/layerfs-content/src/file/mapping/read.rs) |
| `MappingWalk` (crate-private) | the forward walk every mapping reader uses: a stack of one page's pending entries per level, fetched pages held until reached; a `PageSource` one page wide (`ExtentCursor`, the edit aligner) or 32 wide (reads, through the `PageCache`). A read on its own (`read_range`, `ReadStream`) first looks among the decoded pages its provider keeps (`AuthenticatedObjects::decoded_pages`) and leaves those it decodes there; a call for one leaf leaves out those after it that are kept, and a kept page is checked again wherever a walk meets it (layerfs-project#412) | [`mapping/walk.rs`](../../../../core/crates/layerfs-content/src/file/mapping/walk.rs) |
| `ExtentCursor` | extents in order (`next`) or from an offset (`seek`), one page per call, one decoded leaf and one page's pending entries per level, no payload reads | [`mapping/extents.rs`](../../../../core/crates/layerfs-content/src/file/mapping/extents.rs) |

| Read window | Value | Source |
| --- | --- | --- |
| `READ_NAVIGATION_WAVE` | 32 pages of one level per provider call; a walk holds fetched pages only for entries still on its stack | [`mapping/read.rs`](../../../../core/crates/layerfs-content/src/file/mapping/read.rs) |
| `READ_WAVE_OBJECTS`, `READ_WAVE_BYTES` | 32 chunks, 32 × 32 KiB = 1 MiB per payload wave when no lengths are known; demands served per wave at most 128; every call's payload stays within `READ_WAVE_BYTES` | same |
| `ReadBudget::STREAM` | lookahead of 1,024 chunks and 4,096 demands; calls of at most 32 × 32,789 B canonical (one wave of the largest chunks) | [`object/batch.rs`](../../../../core/crates/layerfs-content/src/object/batch.rs) |
| `ReadBudget::SMALL` | lookahead of 256 chunks and 1,024 demands; calls of at most 256 KiB | same |
| `READ_NAVIGATION_CACHE_PAGES` | 64 pages per default `PageCache` (an `ObjectLru`): when full, the least recently used page is evicted, never one the current navigation call uses (#272). | same |

A chunk demanded several times in one call is read once; demanded again
after its call, it is read again by a later call. No bound grows with file
length: a long read is a sequence of bounded lookaheads and calls.

## Invariants

| Rule | Enforced by |
| --- | --- |
| Equal bytes under one policy give one root, whether they came as a slice, a stream or runs | one builder for every route: [`mapping/build.rs`](../../../../core/crates/layerfs-content/src/file/mapping/build.rs), [`chunk_runs.rs`](../../../../core/crates/layerfs-content/src/file/construction/chunk_runs.rs) |
| A chunked edit result keeps the base's untouched extents, so its root depends on edit boundaries | [`edit/tree.rs`](../../../../core/crates/layerfs-content/src/file/edit/tree.rs) |
| Construction memory depends on tree height and page size, not file length | `ExtentBuilder` in [`mapping/build.rs`](../../../../core/crates/layerfs-content/src/file/mapping/build.rs) |
| Chunk and mapping profiles are frozen and recorded in every file state | `profile_id()` in [`cdc.rs`](../../../../core/crates/layerfs-content/src/file/cdc.rs), [`mapping/codec.rs`](../../../../core/crates/layerfs-content/src/file/mapping/codec.rs) |
| An object is emitted only when its bytes can no longer change, children before parents | [`mapping/build.rs`](../../../../core/crates/layerfs-content/src/file/mapping/build.rs), [`edit/finish.rs`](../../../../core/crates/layerfs-content/src/file/edit/finish.rs) |
| Advisory predecessors never change bytes, IDs or partitions | [`object/predecessor.rs`](../../../../core/crates/layerfs-content/src/object/predecessor.rs), [`construction/runs.rs`](../../../../core/crates/layerfs-content/src/file/construction/runs.rs) |
| Reads stay inside declared windows and are served exactly or refused | [`mapping/read.rs`](../../../../core/crates/layerfs-content/src/file/mapping/read.rs) |

## Limits and failures

| Limit or failure | Value or error | Source |
| --- | --- | --- |
| File length | no product cap; `u64`, overflow is `LengthOverflow` | [`mapping/build.rs`](../../../../core/crates/layerfs-content/src/file/mapping/build.rs) |
| Whole-file payload | at most cutoff − 1, else `BoundedCapacityExceeded { what: "construction.whole_file" }` | [`construction/bytes.rs`](../../../../core/crates/layerfs-content/src/file/construction/bytes.rs) |
| Chunk payload | at most 32,768, else `ObjectLimitExceeded` | [`mapping/codec.rs`](../../../../core/crates/layerfs-content/src/file/mapping/codec.rs) |
| Mapping depth and pages | see [Edits: Mapping](edits.md#filemapping) | [`mapping/node.rs`](../../../../core/crates/layerfs-content/src/file/mapping/node.rs) |
| Policy out of range | `UnsupportedPolicy` before any work | [`policy.rs`](../../../../core/crates/layerfs-content/src/policy.rs) |
| Bad read range | `InvalidRange { start, end, length }` | [`read.rs`](../../../../core/crates/layerfs-content/src/file/read.rs) |
| Input stream fails | `Io`, returned once; objects already accepted stay with the consumer | [`cdc.rs`](../../../../core/crates/layerfs-content/src/file/cdc.rs) |
| Run source breaks its contract | `InvalidRecord("file run window")` or `("file run accounting")` | [`construction/runs.rs`](../../../../core/crates/layerfs-content/src/file/construction/runs.rs) |
| Provider returns wrong count or role | `BatchCardinality`, `WrongLogicalRole` | [`mapping/read.rs`](../../../../core/crates/layerfs-content/src/file/mapping/read.rs) |

## Demonstration

In-memory stores from `tests/support` or `examples/support`; no database,
Docker, root, feature or platform gate. Each test command gets a wall timeout
of at most 120 s.

| Test or example | Command | Platform | Shows |
| --- | --- | --- | --- |
| [`complete.rs`](../../../../core/crates/layerfs-content/tests/file/complete.rs) | `cargo +1.85.1 test --locked -p layerfs-content --test file complete` | any | Representation boundaries (0, 1, cutoff − 1, cutoff), the frozen chunk partition, slice and stream agreeing, an `Io` failure after early chunks |
| [`read.rs`](../../../../core/crates/layerfs-content/tests/file/read.rs) | `cargo +1.85.1 test --locked -p layerfs-content --test file read` | any | Ranges across pages, invalid ranges, one provider call per navigation level, wave ceilings, refused non-canonical pages |
| [`walk.rs`](../../../../core/crates/layerfs-content/tests/file/walk.rs) | `cargo +1.85.1 test --locked -p layerfs-content --test file walk` | any | Navigation calls (#272): a leaf call filled from the next branch, a cursor reading ahead, a cursor skipping between ranges on a two-level tree, a page named by many entries read once |
| [`batch.rs`](../../../../core/crates/layerfs-content/tests/file/batch.rs) | `cargo +1.85.1 test --locked -p layerfs-content --test file batch` | any | Without lengths a read's calls equal a wave read's (a model of the wave rule); with lengths, calls cut by bytes within the budget, a wrong length, a failed lookup or an object longer than the budget refused; a lookahead budget below one wave still ends |
| [`cdc_zeros.rs`](../../../../core/crates/layerfs-content/tests/file/cdc_zeros.rs) | `cargo +1.85.1 test --locked -p layerfs-content --test file cdc_zeros` | any | A zero stream is cut into full 32 KiB chunks: the period the zero-run path relies on |
| [`edit_timing_c1.rs`](../../../../core/crates/layerfs-content/examples/edit_timing_c1.rs) | `cargo +1.85.1 run --release --locked -p layerfs-content --example edit_timing_c1 -- --case shrink` | any | One edit on a 3.3 MB chunked base: elapsed time, root and objects demanded and written (diagnostic, not a measurement) |

## Pages

| Page | What it covers |
| --- | --- |
| [Edits](edits.md) | `file/edit` (localized edits, plans, runs, held pages, cost) and `file/mapping` (extent-page layout and the streaming builder). |
