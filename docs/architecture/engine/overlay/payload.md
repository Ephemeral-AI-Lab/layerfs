# Payload

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

How the [Overlay](README.md) stores a Workspace's changed file bytes as cells, dense runs, shrink layers and reference pieces, and how reads compose them.

| | |
| --- | --- |
| Source | [`layerfs-overlay/src/payload`](../../../../engine/crates/layerfs-overlay/src/payload), [`schema.sql`](../../../../engine/crates/layerfs-overlay/sql/schema.sql) |

## Composition

```text
 read of [offset, offset+len)          len <= READ_WINDOW (128 KiB)
   layer: newest local inode row (active gen) ---- fs_data cells
     |                                        \--- fs_data_ref pieces
     |  bytes >= inherited_cutoff not written here: fall through
   layer: next lower local row (captured gen) ---- cells / pieces
     |  ... at most four rows (LAYERS ... LIMIT 4)
     |  beyond a lower layer's own size: zero
   committed base file (immutable) -------------- read by Workspace,
                                                   outside SQL
```

| Result field | Meaning | Source |
| --- | --- | --- |
| local bytes | Bytes a layer decided | [`stream.rs`](../../../../engine/crates/layerfs-overlay/src/payload/stream.rs) `compose_layers` |
| `inherited` mask | Bytes the base must supply | [`types.rs`](../../../../engine/crates/layerfs-overlay/src/contract/types.rs) `LocalRead` |
| `references` | Ranges a reference piece supplies, at most `READ_REFERENCES` (33) | same |

`compose_layers` keeps one bit for each byte of the window that is decided
and works in runs of such bits
([`bits.rs`](../../../../engine/crates/layerfs-overlay/src/payload/bits.rs)):
the run a row holds is copied at once, and the bits still clear at the end are
the `inherited` mask. A window whose bytes one layer decides alone needs no
bits. The base's bytes are placed by the same runs (`mask_runs`), so what a
window costs grows with its runs, not with its bytes.

## Runs and cells

```text
file offset:  0        4096      8192           32768          65536
              | cell 0 | cell 1  | ...          | next slot ...
              |<---------- one slot (RUN_BYTES = 32 KiB) ------>|
fs_data row:  [ one cell: 1..4096 bytes + optional validity mask ]
          or  [ dense run: whole cells, no mask, inside one slot   ]
```

| Rule | Source |
| --- | --- |
| `cell_offset` is a multiple of `CELL_BYTES` (4096); a row is 1 to 32 768 bytes. Both are schema `CHECK`s, so a wider row is a format change | [`schema.sql`](../../../../engine/crates/layerfs-overlay/sql/schema.sql), [`types.rs`](../../../../engine/crates/layerfs-overlay/src/contract/types.rs) |
| A one-cell row is trimmed to its last valid byte; `validity` (one bit per byte, `MASK_BYTES` 512) is absent when every stored byte was written, so a written zero differs from a hole | [`codec.rs`](../../../../engine/crates/layerfs-overlay/src/payload/cells/codec.rs) |
| A wider row is dense, a whole number of cells, and never crosses a slot boundary; rows of one layer never share a cell; a sequential write stores one dense row per slot | [`runs.rs`](../../../../engine/crates/layerfs-overlay/src/payload/cells/runs.rs) |
| Every row that can hold a byte is found by one indexed range of its slot (`CELL_COVER`, `CELL_RANGE`) | [`statements.rs`](../../../../engine/crates/layerfs-overlay/src/backing/statements.rs) |
| Holes cost no rows | [`payload/layers.rs`](../../../../engine/crates/layerfs-overlay/tests/payload/layers.rs) |

## Layers

```text
fs_inode row (serial, gen): size, inherited_cutoff, epoch, height
fs_truncate rows (serial, gen, depth 1..height): (boundary, epoch)

shrink to `to`:  cut the one row holding `to` (and the piece across it)
                 boundary = `to` rounded up to a cell
                 inherited_cutoff = min(cutoff, to)
                 depth d = first live step with boundary' >= boundary
  no row yet (the job inserts the layer):
                 nothing else
  to nothing, no piece or step, one page of cells at most:
                 delete the rows from the second cell on; the first
                 cell's row stays as one zero byte
  no piece, and one page holds every row at or above boundary:
                 delete those rows and the steps from d; height = d - 1
  otherwise:     epoch + 1; put step (d, boundary, epoch); height = d
                 queue STALE cleanup (STEPS, STALE_PIECES if any)
cell stamped e is stale  <=>  e < epoch of the newest step whose
                              boundary <= cell   (binary search)
```

| Rule | Source |
| --- | --- |
| A layer is one live inode row: its EOF, its fall-through cutoff and the live prefix of its staircase. While no capture is open a file has at most one, and a read takes it from the kept inode rows when it is among them | [`layers.rs`](../../../../engine/crates/layerfs-overlay/src/payload/layers.rs) |
| A shrink touches one row of at most `RUN_BYTES`, one page of discarded rows and a binary search, whatever it discards. It deletes that page when nothing lies beyond it; otherwise it writes one step row, and hidden cells and steps go later through maintenance. The rows are looked at first only when the layer has steps or more than a page of cells may lie above | [`layers.rs`](../../../../engine/crates/layerfs-overlay/src/payload/layers.rs), [`garbage.rs`](../../../../engine/crates/layerfs-overlay/src/reclaim/garbage.rs) |
| A small file cut to nothing keeps its first cell's row as one zero byte past its end, the only row that may lie there: the bytes written next replace it in place, so a file that is emptied and written again changes no index. Read after the file grew, it is the zero a hole is | [`layers.rs`](../../../../engine/crates/layerfs-overlay/src/payload/layers.rs) |
| The first row of a serial in a generation starts a fresh layer whose cutoff is the lower view's length | [`inode.rs`](../../../../engine/crates/layerfs-overlay/src/namespace/inode.rs) |

## Pieces

```text
fs_data_ref  (generation, inode, file_offset) -> length, epoch,
                                                source[32], source_offset
file bytes [file_offset, file_offset+length) of this layer
   == committed bytes of content root `source` from source_offset
```

| Rule | Source |
| --- | --- |
| A piece holds no bytes. Pieces of one layer never overlap, live or stale; `file_offset` is cell-aligned | [`schema.sql`](../../../../engine/crates/layerfs-overlay/sql/schema.sql) |
| Pieces come from a write job's `WriteClaims`: whole cells of a claimed range become one piece or extend the piece before it; ragged edges are stored as cells. The engine trusts the claim | [`pieces/rows.rs`](../../../../engine/crates/layerfs-overlay/src/payload/pieces/rows.rs) |
| At most `WRITE_CLAIMS` (`WRITE_WINDOW / 8192 + 2` = 34) ranges per write job | [`types.rs`](../../../../engine/crates/layerfs-overlay/src/contract/types.rs) |
| A layer whose `referenced` flag is 0 issues no piece statement; the `pieces_seen` hint false means no piece row exists in the file | [`layers.rs`](../../../../engine/crates/layerfs-overlay/src/payload/layers.rs), [`connection.rs`](../../../../engine/crates/layerfs-overlay/src/backing/connection.rs) |
| Folds and orphan migration move pieces into the layer above, one bounded step at a time | [`pieces/moves.rs`](../../../../engine/crates/layerfs-overlay/src/payload/pieces/moves.rs) |

## Digests

| Rule | Source |
| --- | --- |
| A regular file that never held a byte (its inode row says so: size 0, nothing inherited, epoch 0) is followed from its first write, while every byte it gains is an append at its end. Below `DIGEST_FLOOR` only its length is kept; the write that reaches it reads the bytes before it back from the file's rows (one read window at most), and the BLAKE3 state (about 2 KiB) is kept in open state from there. A large append through a held descriptor is hashed by the engine's one hashing thread (`hashing.rs`), off the WRITE's path; its queue is bounded at 2 MiB per Workspace, and a finish or a copy of the state waits for the queued windows so a digest covers exactly the followed bytes | [`digest.rs`](../../../../engine/crates/layerfs-overlay/src/generation/captured/digest.rs), [`hashing.rs`](../../../../engine/crates/layerfs-overlay/src/generation/captured/hashing.rs) |
| A write elsewhere, a cell change, a size that differs from the followed length, a second link or a removal ends the following for good | same |
| When the last descriptor closes, `fs_digest` gets `(inode, sequence, length, digest)` if the file holds at least `DIGEST_FLOOR` (128 KiB) bytes; no Store looks a smaller content up, so its followed state is dropped with no statement, and an empty file has none; a metadata-only change at the same size moves the pin; any other row write leaves it stale. A row written by the fold of a failed capture gets none before the next change of the Workspace: the fold publishes no revision, so that change carries the same sequence | same, [`file.rs`](../../../../engine/crates/layerfs-overlay/src/custody/file.rs) |
| Deleting an inode row deletes the digest when no row of that inode keeps its content sequence | [`inode.rs`](../../../../engine/crates/layerfs-overlay/src/namespace/inode.rs) `drop_inode`, [`kept_rows.rs`](../../../../engine/crates/layerfs-overlay/tests/payload/kept_rows.rs) |
| `captured_digests` returns a digest only for a captured row it still describes and a file with no open descriptor; at most `PAGE_ROWS` serials per call | [`digest.rs`](../../../../engine/crates/layerfs-overlay/src/generation/captured/digest.rs) |

## Streams

| Call | One job | Source |
| --- | --- | --- |
| write (inside `apply`) | One `PayloadWrite` of at most `WRITE_WINDOW` (256 KiB): whole cells one slot at a time; one cell, whole or in part, is one point read, which returns the row's bytes only when the write must join them, and one write of its row: in place inside a dense row, else an upsert of the bytes, joined to those the row keeps. Bytes that go on from the last row inside its cell are one `CELL_EXTEND` without a read. Only bytes behind a gap carry a mask, which is joined to the row's own. The row that starts a range of whole cells takes the range's bytes, live or stale, so its index entries stay; only rows that start elsewhere in the range are deleted. The new rows of a window of two slots or more are bound into one `cell_puts` statement, one statement per window. A wide row replaced where it lives, or the single new row of a window, is stored as zeros and then written in place, so its bytes are neither bound nor built into a record. No row is read in a layer the job inserts, nor, in a layer without a shrink step, in a cell that starts at or past the file's end | [`stream.rs`](../../../../engine/crates/layerfs-overlay/src/payload/stream.rs) |
| `source_read` | Current view over an owned `BaseSource`; an orphan reads its own composition | same |
| `read_file` | A descriptor read window (`FileRead`), valid after the descriptor closes | [`orphan.rs`](../../../../engine/crates/layerfs-overlay/src/custody/orphan.rs) |
| `captured_read` | Sealed view of a capture | [`stream.rs`](../../../../engine/crates/layerfs-overlay/src/payload/stream.rs) |
| `captured_written_files` | Whether each of at most `RECORD_ROWS` captured files has content of its own (a data row, live or not, a piece, or bytes past its cutoff), by one statement over their inode rows; nothing when more than one layer can be retained | [`small.rs`](../../../../engine/crates/layerfs-overlay/src/generation/captured/small.rs) |
| `captured_small_files` | The complete bytes of at most `PAGE_ROWS` captured files of together at most one `READ_WINDOW`, by one statement that ends after 64 rows. Only a file of consecutive live dense rows in the one retained layer is given; any other is left to `captured_runs` | [`small.rs`](../../../../engine/crates/layerfs-overlay/src/generation/captured/small.rs) |
| `captured_runs` | The forward units of a captured file from a cursor on: `Continue`, `Gap` (`Inherited` or `Zero`), `Window`, `Local`, `Reference` or `End`. The job starts no further unit after 64 metadata rows (`JOB_ROWS`), or when one `READ_WINDOW` of payload has no room for another row; the cells' metadata is read up to 64 rows per statement | [`runs.rs`](../../../../engine/crates/layerfs-overlay/src/generation/captured/runs.rs), [`cursor.rs`](../../../../engine/crates/layerfs-overlay/src/generation/captured/cursor.rs) |

A larger write or read is several jobs; the windows bound one job, not a
file. A captured `Window` is at most `READ_WINDOW`: while the cursor's bytes
lie in consecutive live dense rows of the newest layer, they are read by one
`CELL_RANGE` statement and copied once (`dense_window`); any other shape is
composed by `compose_layers`. A shapes-only cursor reports such a run as
`Local`, up to 64 rows. `PayloadWork` counts copied and zeroed
bytes per engine ([`payload/work.rs`](../../../../engine/crates/layerfs-overlay/src/payload/work.rs)).

## Related

- [Overlay](README.md): the tables, the job transaction and the Workspace lock.
- [Lifetimes](lifetimes.md): stale cells, steps and pieces, and orphan reads.
- [Workspace: Operations](../workspace/operations.md): base reads and recognition of reference pieces.
- [Commit: Construction](../commit/construction.md): the consumer of captured runs, digests and pieces.
