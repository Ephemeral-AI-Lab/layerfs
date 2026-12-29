# Edits

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

Changing part of a stored file without rewriting all of it, and the extent-page
mapping those edits split and join, within [Files](README.md).

| | |
| --- | --- |
| Source | [`file/edit/`](../../../../core/crates/layerfs-content/src/file/edit), [`file/mapping/`](../../../../core/crates/layerfs-content/src/file/mapping) |

## file/edit

### Edit model

An edit request is an immutable base root plus an ordered list of
replacements. Each `Edit` replaces `start..end` with `replacement_len` bytes in
**current-result coordinates**: it addresses the result of every earlier edit.

```text
 base (len 100)    0          30   40                      100
                   |-----------|####|-----------------------|
 edit 0            Edit::new(30, 40, 5)     replace 10 bytes by 5
 after edit 0      0          30  35                       95
 edit 1            Edit::insert(60, 8)      60 is in the 95-byte result
 after edit 1      0          30  35        60      68      103
                   |-----------|++|---------|+++++++|-------|
```

| Type | Role | Source |
| --- | --- | --- |
| `Edit` | one replacement: `new`, `overwrite`, `insert`, `delete` | [`input.rs`](../../../../core/crates/layerfs-content/src/file/edit/input.rs) |
| `EditSequence` | replayable ordered list: `base_len`, `final_len`, `len`, `edit_at(i)` | same |
| `EditSource`, `IndexedEditSource` | replacement bytes by index and offset; `read_run_at` may return `FileRun::Zero`, defaulting to `read_at` | same |
| `EditRequest`, `IndexedEditRequest` | base root (or an open `FileView`), edits and source | [`apply.rs`](../../../../core/crates/layerfs-content/src/file/edit/apply.rs) |

| Rule | Refusal |
| --- | --- |
| Edits are never reordered or merged; their boundaries decide the chunk layout | — |
| An edit may not start inside bytes an earlier edit introduced | `InvalidEdit { what: "coordinate before current result" }` |
| An edit may not reach past the base | `InvalidEdit { what: "range beyond base length" }` |
| The base length must equal `EditSequence::base_len` | `InvalidEdit { what: "declared base length" }` |
| A replacement must deliver exactly its declared length | `InvalidEdit { what: "replacement length" }` ([`runs.rs`](../../../../core/crates/layerfs-content/src/file/edit/runs.rs)) |

A whole-file or empty result has the root complete construction would give.
A chunked result keeps the base's untouched extents and chunks only the
replacement, so in general its root differs from fresh construction of the
same bytes ([`model.rs`](../../../../core/crates/layerfs-content/tests/edit/model.rs)).

### Plans

`apply_edits` and `apply_indexed_edits_view` run one driver, `apply_view`; the
result length picks the route.

```text
 open base view (one root read)
 no edits ------------------------------------------------> base root
 compare pass: every replacement equals its base range? ---> base root
   (64 KiB windows, stops at the first difference)
 representation(final_len)
   Empty     --> empty leaf + FileState
   WholeFile --> kept ranges + replacements into one pre-sized object,
                 base hinted as OriginalBase
   Chunked   --> base chunked? yes: stored-node split/concatenate
                               no:  rescan the whole result
```

`Plan` walks the edit list lazily, yielding `Retain { base }` and
`Replace { index, base, len }`; its base cursor only moves forward and a
replaced base range is never read.

```text
 base extents      | e1 | e2 | e3 | e4 | e5 | e6 | e7 |
 edit                        |<-- replaced -->|
 1 split(start)    left  = | e1 | e2 |e3a|
 2 split(removed)  gone  =               |e3b| e4 |e5a|   discarded, unread
                   right =                           |e5b| e6 | e7 |
 3 scan replacement        | n1 | n2 |                   new chunks
 4 concat          | e1 | e2 |e3a| n1 | n2 |e5b| e6 | e7 |
 e1, e2, e6, e7 keep their IDs; e3a, e5b are slices of stored chunks
 pages off the two join paths keep their IDs and are never read
```

| Step | Source |
| --- | --- |
| Split cuts one stored extent; the payload ID stays, offset and length move | [`tree.rs`](../../../../core/crates/layerfs-content/src/file/edit/tree.rs) |
| The removed middle is freed before it is encoded | [`apply.rs`](../../../../core/crates/layerfs-content/src/file/edit/apply.rs) |
| The replacement goes through the construction scanner and builder; each new chunk takes an `Aligner` hint | [`chunk_runs.rs`](../../../../core/crates/layerfs-content/src/file/construction/chunk_runs.rs) |
| Concatenation rebuilds pages on the join boundaries only; contiguous slices of one payload coalesce | [`tree.rs`](../../../../core/crates/layerfs-content/src/file/edit/tree.rs), [`coalesce.rs`](../../../../core/crates/layerfs-content/src/file/edit/coalesce.rs) |
| A page an edit drops is freed at once; only pages the final root reaches are emitted, children first | [`pages.rs`](../../../../core/crates/layerfs-content/src/file/edit/pages.rs), [`finish.rs`](../../../../core/crates/layerfs-content/src/file/edit/finish.rs) |

### Runs

A zero run in a replacement goes through the repeated-chunk path, and the
compare pass checks it against stored ranges without reading payloads where it
can ([`zero.rs`](../../../../core/crates/layerfs-content/src/file/edit/zero.rs)).
One request applies any number of edits in one pass, in order: the partition of
the result follows from the base tree and the order of the edits, so a file
edited in one Commit and in two may have two roots for the same bytes, as above.

### Held pages

A page an edit builds is **held**: decoded, in process memory, and owned by the
page above it. A split or a join opens a held page by taking its entries, and
one the edit drops is freed with its owner, so an edit costs the pages on its
own paths however many edits came before it. A held page is encoded, named and
handed to the consumer once
([`pages.rs`](../../../../core/crates/layerfs-content/src/file/edit/pages.rs)).

```text
 mapping, held   B0 --+-- L0  stored      an ID: read only when opened
                      +-- L1  held        final: published by the next pass
                      +-- L2  held   \
                      +-- L3  held    > a later split or join may open these
                      +-- L4  held   /
                      `-- L5  stored      ^ the next edit starts here or later
```

| Rule | Detail |
| --- | --- |
| Final pages | Edits come in order, so nothing before the last replacement's end is removed. A split or a join opens a page there only when the tree after it is no taller. The page is final once more than twice as many extents start between its end and that position as a tree of its level can hold (`2 * MAX_ENTRIES`^(level + 1)): the margin covers a later `append` that merges two contiguous slices of one chunk and shortens the tree that follows (#439 F4). A replacement's own inner pages are published from both ends with one capacity (`replacement.rs`): a long replacement must publish while it is scanned (pinned by `edit/partition.rs`) |
| Bound | Whenever another MiB of pages is held (`SEAL_BYTES`), `Pages::seal` publishes the final ones. What stays is a few pages per level, whatever the number of edits or the length of the file |
| One replacement | Its own builder's pages follow the same rule from both ends, so a replacement of any length holds a few pages per level too ([`replacement.rs`](../../../../core/crates/layerfs-content/src/file/edit/replacement.rs)) |
| Repeated pages | A run of zeroes names one page many times: these references share one held page, which is published once |
| Failure | The first error ends the edit. Accepted pages stay accepted; no file state follows |

[`partition.rs`](../../../../core/crates/layerfs-content/tests/edit/partition.rs)
compares every page of random edits with the partition rule on plain vectors,
and the peak of held bytes at two sizes.

### Cost

| Work | Grows with | Source |
| --- | --- | --- |
| Mapping pages read | paths from the root to each edit boundary, and the page before and after on each level | [`tree.rs`](../../../../core/crates/layerfs-content/src/file/edit/tree.rs) |
| Demands for them | the leaf pages of the edits to come are read together: up to 32 pages or 4,096 edits (`EDITS_AHEAD`) in one call, into the operation's `PageCache` | [`ahead.rs`](../../../../core/crates/layerfs-content/src/file/edit/ahead.rs) |
| Pages the alignment reads | every leaf page of a replaced range, once and in order: one, then twice as many with each call, up to 32 | [`pages.rs`](../../../../core/crates/layerfs-content/src/file/edit/pages.rs), [`align.rs`](../../../../core/crates/layerfs-content/src/file/mapping/align.rs) |
| Payloads read | same-length replaced ranges, read by the compare pass up to the first difference; a split reads none | [`noop.rs`](../../../../core/crates/layerfs-content/src/file/edit/noop.rs) |
| Payloads written | replacement bytes | [`chunk_runs.rs`](../../../../core/crates/layerfs-content/src/file/construction/chunk_runs.rs) |
| Pages emitted | changed pages on the join paths | [`finish.rs`](../../../../core/crates/layerfs-content/src/file/edit/finish.rs) |
| A page two passes need | one read (shared `PageCache`) | [`apply.rs`](../../../../core/crates/layerfs-content/src/file/edit/apply.rs) |
| Memory | one MiB of held pages and a few pages per level; neither the edits nor the length | [`pages.rs`](../../../../core/crates/layerfs-content/src/file/edit/pages.rs) |

[`localized.rs`](../../../../core/crates/layerfs-content/tests/edit/localized.rs)
records one overwrite of three extents: 3 pages read on an 8 MB file, 4 on a
24 MB file, and the same 3 payloads in both. Routes whose cost follows the
result instead: a whole-file result reads every kept byte (at most the
cutoff); a whole-file base with a chunked result rescans the whole result.

## file/mapping

A chunked file is a B+tree of extent pages over chunk objects, opened by one
file state. All integers are big-endian.

```text
 FileState value (93 B)   "LFS4MAP\0" | u16 ver=3 | role 0x0a | flags=0
                          | u64 logical_len | u64 extent_count
                          | u8 tree_level | profile_id 32 | mapping_root 32
 Extent page value        "LFS4MAP\0" | u16 ver=3 | role | level | flags=0
                          | u16 count | u64 bytes | u64 extents  (header 31)
   leaf entry (40 B)      chunk ID 32 | u32 source_offset | u32 length
   branch entry (48 B)    u64 cumulative_logical_end
                          | u64 cumulative_extent_end | child ID 32
 Chunk value              "LFS4CHK\0" | payload (1 .. 32,768)
```

| Rule | Value | Source |
| --- | --- | --- |
| Entries per non-root page | `MIN_ENTRIES` 64 to `MAX_ENTRIES` 128 | [`node.rs`](../../../../core/crates/layerfs-content/src/file/mapping/node.rs) |
| Root leaf / root branch | 0 to 128 entries / at least 2 children | same |
| Levels | at most `MAX_LEVEL` 31, else `MappingDepthExceeded` | same |
| Page size | at most 8,192 canonical bytes, else `ObjectLimitExceeded` | same |
| Partition | a short non-root page is `NonCanonicalPagePartition`; a page is checked in its own context | `ExtentNode::validate`, `decode_node_with_context` |
| Slices | nonempty, `source_offset + length ≤ 32,768`; contiguous slices of one payload are merged | `ExtentSlice::new`, `ExtentNode::validate` |
| Branch summaries | strictly increasing cumulative ends adding up to page totals | `ExtentNode::validate` |
| Profile | `profile_id()` hashes page bounds, grammar and the CDC profile | [`codec.rs`](../../../../core/crates/layerfs-content/src/file/mapping/codec.rs) |

**Streaming builder.** `ExtentBuilder` keeps one list of unfinished entries
per level. When a level holds more than `stream_flush_entries` (192) it emits
a full page of 128 and pushes that page's summary up; `finish` emits the
rest, splitting an over-full level in half, and returns the root summary.
Complete construction and edits share it, so equal extent sequences give
equal partitions
([`build.rs`](../../../../core/crates/layerfs-content/src/file/mapping/build.rs)).
`push_repeated_chunk` accepts a zero chunk once and emits complete identical
pages once, referenced repeatedly
([`repeated.rs`](../../../../core/crates/layerfs-content/src/file/mapping/repeated.rs)).

## Related

- [Files](README.md): representations, chunking, construction and reads.
- [Objects](../objects/README.md): envelope, roles and advisory predecessors.
- [Physical storage: Encoding](../physical-storage/encoding.md): extent pages
  stored as COPY/INSERT programs against their predecessor page.
- [Engine: Commit](../../engine/commit/README.md): the caller that turns
  captured Workspace changes into edits.
