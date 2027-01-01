# Updates

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

Building or updating a tree from sorted final rows, deriving reference counts
and logical size, within [Filesystem trees](README.md).

| | |
| --- | --- |
| Source | [`operation.rs`](../../../../core/crates/layerfs-content/src/filesystem/construction/operation.rs), [`resident.rs`](../../../../core/crates/layerfs-content/src/filesystem/construction/input/resident.rs), [`input/`](../../../../core/crates/layerfs-content/src/filesystem/construction/input), [`serial_state/`](../../../../core/crates/layerfs-content/src/filesystem/construction/serial_state), [`construction/`](../../../../core/crates/layerfs-content/src/filesystem/construction), [`statistics.rs`](../../../../core/crates/layerfs-content/src/filesystem/construction/statistics.rs) |

## update.rs

```text
 input: base root (or none), sorted DirectoryUpdates, InodeUpdates,
        new serials, FilesystemResources
 [validate]     check base root, scope, root serial; new serials absent
   |            from base; topology, no cycle            (validation.md)
 [directories]  per changed parent, in parent order:
   |              apply_bindings --> new directory tree root
   |              observe(before, after) --> reducer (add before remove)
 [references]   reducer.finish: derived counts + final values, base
   |            records read in bounded waves; zero-count dirs released
 [inodes]       apply_inode_values: sorted merge of final rows into table
 [cleanup]      ordering backing released once (a failure fails the op)
 [root.encode]  base.with_inode_table(new table) or a new FilesystemRoot
   v
 FilesystemResult { root, value, counters }
```

| Entry point | Base | Input |
| --- | --- | --- |
| `build_filesystem[_timed]` | none | resident `PreparedRows` |
| `update_filesystem[_timed]` | required | resident `PreparedRows` |
| `update_filesystem_backed` | required | resident `PreparedRows` plus a caller `IndexedEditBacking` for serial state: few rows that may release many entries |
| `build_filesystem_streamed[_timed]`, `update_filesystem_streamed[_timed]` | none / required | `PreparedDirectoryStreams` |
| `build_filesystem_streamed_backed[_timed]`, `update_filesystem_streamed_backed[_timed]` | none / required | streams plus a caller `IndexedEditBacking` for serial state |

The driver borrows either source through one private input view. Each
directory pass owns the source cursor directly. Streamed inputs keep their
batch methods and validate point lookups against the header and change rows.

A build with a base, or an update without one, is `InvalidRecord`. The
bracketed phases are the scopes recorded through `FilesystemPhases`
([`objects.rs`](../../../../core/crates/layerfs-content/src/filesystem/objects.rs))
when timing is on; disabled timing runs the same code.

| Caller | Entry | Source |
| --- | --- | --- |
| Workspace Commit construction | `update_filesystem_streamed_backed` | [`construction/driver.rs`](../../../../engine/crates/layerfs-vfs/src/construction/driver.rs) |
| Hidden paths taken out of a tree (`derive_root`, `materialize_commit`) | `update_filesystem_backed` | [`whiteout.rs`](../../../../engine/crates/layerfs-store-service/src/history/whiteout.rs) |
| Branch merge | `update_filesystem_streamed_backed` | [`plan/build.rs`](../../../../core/crates/layerfs-content/src/merge/plan/build.rs) |
| Project Init | the primitives `build_directory`, `build_table`, `FilesystemRoot::new` | [`import/namespace.rs`](../../../../engine/crates/layerfs-project/src/import/namespace.rs) |

A directory with no changes keeps its stored root. A content-only file change
touches only the inode table. Restating a binding keeps the root ID. A
directory the operation allocates but never binds is dropped (no page is
built; its bindings are still counted, `unreachable_parents`).

`FilesystemUpdateCounters` counts object reads and emits, sorted work
(`pages_read`, `pages_created`, `pages_reused`, `untouched_subtrees`,
`peak_scratch_bytes`), reference and release work, bindings and validation.
They count work; they are not a persistence claim.

## input.rs and rows/

```text
 PreparedRows (resident)              PreparedDirectoryStreams (streamed)
 directories: [DirectoryUpdate]       directory_headers(): parent order
   parent, [(name, Some/None)]        directory_changes(parent): cursor
 inodes: [InodeUpdate]                inodes, new serials: cursors
 new_inodes: [serial]                 base, scope, root serial, resources
 base, scope, root serial, resources  every cursor replays from the start
```

| Field | Meaning | Source |
| --- | --- | --- |
| `DirectoryUpdate.changes` | final binding of each changed name, strictly sorted and unique; `None` = absent | [`resident.rs`](../../../../core/crates/layerfs-content/src/filesystem/construction/input/resident.rs) |
| `InodeUpdate.value` | typed final value; its count is replaced by the derived count | same |
| `new_inodes` | serials the caller's allocator just created; checked absent from the base | same, [`checked.rs`](../../../../core/crates/layerfs-content/src/filesystem/construction/validate/checked.rs) |
| `scratch_bytes` | sorted-engine scratch; default 4 MiB, at least 1,024 | [`resident.rs`](../../../../core/crates/layerfs-content/src/filesystem/construction/input/resident.rs) |
| `maximum_pending_records`, `merge_buffer_bytes`, `ordering_bytes` | reducer memory (default 4,096 rows), merge buffer (16 KiB), the one ordering ceiling (64 MiB) | [`reference_count/reduce.rs`](../../../../core/crates/layerfs-content/src/filesystem/construction/reference_count/reduce.rs), [`reference_count/runs.rs`](../../../../core/crates/layerfs-content/src/filesystem/construction/reference_count/runs.rs) |
| `base_read_batch` | base records per read wave, capped at 4,096 | [`resident.rs`](../../../../core/crates/layerfs-content/src/filesystem/construction/input/resident.rs), [`objects.rs`](../../../../core/crates/layerfs-content/src/filesystem/objects.rs) |

Declared row totals are checked against what the cursors return; an
under-declared source is refused
([`input/check.rs`](../../../../core/crates/layerfs-content/src/filesystem/construction/input/check.rs)).
A receive path can hold rows in a charged file spool of fixed 32-byte slots
([`input/spool.rs`](../../../../core/crates/layerfs-content/src/filesystem/construction/input/spool.rs)).
Each spool cursor tracks its own slot index. One binary search returns both the
slot and its position in the run, including the rank of a fresh serial.
On the resident route more than `ordering_bytes / 16` rows is
`ObjectLimitExceeded`.

## Record lifetime

For a one-shot record, `take` reads and removes a sealed value. The
default uses a guarded deletion. An exclusive owner can consume the slot
in place. An absent value stays absent and a failed guard is terminal.

The caller can retire an inclusive range of its private record kinds with
[`release_kinds`](../../../../core/crates/layerfs-content/src/records.rs)
after all cursors and point reads over those kinds have finished. Providers
can reclaim those records at once. Correctness never depends on immediate
reclamation. No subsequent pass may read or reuse those kinds in that scope.

Construction retires topology evidence once validation succeeds. After the final
inode reader closes, cleanup retires dropped parents, rebuilt roots, counts and
reference rows. A single gain or loss fits in one byte (tags 2 and 3).
Other tallies keep both full counters under tag 1. Full length windows with
unit positive weights hold just the ordered digests. Other windows retain
the signed weights. A tag and exact byte length distinguish the two shapes.
The scope guard stays live, as do logical lengths and binding
rows needed by the caller after construction.

## state/

With backed serial state the operation keeps counts, dropped parents and
rebuilt directory roots in the caller's records instead of memory
([`serial_state/points.rs`](../../../../core/crates/layerfs-content/src/filesystem/construction/serial_state/points.rs),
[`serial_state/roots.rs`](../../../../core/crates/layerfs-content/src/filesystem/construction/serial_state/roots.rs)).
No resident container grows with the change, and no total is refused against
the ordering budget. Rebuilt roots are written 64 to a job. Validation counts the names that bind a new directory; only
when they are fewer than the new directories do records say which one is left
out.

## references/

"Reference" here means a name binding counted against an inode; object
references belong to [Objects](../objects/README.md).

```text
 directory merge --observe(before, after)--> reducer
                                               | pending rows (bounded)
                                               v
                             spill: sorted run --> tiered runs
                                               |
                                               v
                  final rows (serial, count, value) --> inode table merge
```

| Part | What it holds | Source |
| --- | --- | --- |
| Ordering record | fixed 96 bytes: serial, version, tag (1 new-inode count, 2 effect total), length, value flag, tally, optional 73-byte value, reserved zeros | [`record.rs`](../../../../core/crates/layerfs-content/src/filesystem/construction/reference_count/record.rs) |
| Pending map | at most `maximum_pending_records` rows in memory | [`runs.rs`](../../../../core/crates/layerfs-content/src/filesystem/construction/reference_count/runs.rs) |
| Runs | sorted spilled batches merged into tiers; the newer row wins on equal keys; at most 32 tiers | [`runs.rs`](../../../../core/crates/layerfs-content/src/filesystem/construction/reference_count/runs.rs), [`merge.rs`](../../../../core/crates/layerfs-content/src/filesystem/construction/reference_count/merge.rs) |
| Release | inodes left without a name and, below a directory, what only it held. With backed serial state the records are searched for them only when the operation removed a binding, and the base's count is read only for an inode that lost more bindings than it gained. Only a directory is queued to be walked, and one whose last page is empty is not opened | [`reference_count_index/release.rs`](../../../../core/crates/layerfs-content/src/filesystem/construction/reference_count_index/release.rs) |
| Ordering backing | caller-supplied run storage with one byte account, released exactly once; `FileBacking` is the local implementation | [`backing.rs`](../../../../core/crates/layerfs-content/src/filesystem/construction/reference_count/backing.rs) |
| Indexed state | with backed serial state, the binding effects in caller records instead of runs: one record for each inode whose bindings change, with how many it gained and lost, written 64 to a job in serial order and read back in pages of 64. A pass must meet exactly as many as were written. The final rows join these records with the values of the input and the rebuilt directory roots, each read once in serial order, and ask the input which of the inodes are new ([`rows.rs`](../../../../core/crates/layerfs-content/src/filesystem/construction/reference_count_index/rows.rs)) | [`reduce.rs`](../../../../core/crates/layerfs-content/src/filesystem/construction/reference_count_index/reduce.rs), [`operation.rs`](../../../../core/crates/layerfs-content/src/filesystem/construction/reference_count/operation.rs) |

## statistics.rs

```text
 logical_size(root) = sum over inode rows of
                      file length x namespace_ref_count  (regular files)
 logical_size_and_directories(before, after, known, lengths, directories)
   = known + sum over changed inode rows of
     (+ after length x count) (- before length x count)
     lengths asked in windows of LENGTH_WINDOW = 1024 roots
   and notes in directories each directory whose listing changed
```

| Function | Reads | Used by |
| --- | --- | --- |
| `logical_size` | every inode leaf, one window at a time, and each file's state | tests, as the oracle for Project Init's logical bytes, which Init sums from its scan instead ([`import/files.rs`](../../../../engine/crates/layerfs-project/src/import/files.rs), #818 I1) |
| `logical_size_and_directories` | only inode pages that differ between the two tables | a Branch merge, and a Commit that merged or whose tree was rewritten, through [`store/changes.rs`](../../../../engine/crates/layerfs-store-service/src/store/changes.rs); the usual Commit counts from its construction (`LogicalChanges`) |

A hard-linked file counts once per binding; directories and symlinks count
zero. These are logical bytes, independent of encoding and storage.

## Related

- [Filesystem trees](README.md): pages, attributes and links.
- [Validation](validation.md): the first phase and every limit.
- [Compare and merge: Merge](../compare-and-merge/merge.md): a merge builds
  its result through this backed update.
- [Engine: Commit](../../engine/commit/README.md),
  [Engine: Project Init](../../engine/project-init/README.md): the callers.
