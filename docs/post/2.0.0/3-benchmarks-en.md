# Post 3 (English): the LayerFS 2.0 benchmarks

> **Status:** Release candidate for LayerFS 2.0.0. Draft X post, not yet posted.

An X article (long form) with the benchmark results: storage, small edits to
big files, small files, many Branches and big reads and writes.
[Chinese](3-benchmarks-zh.md).

**Images.** Attach these four, in this order, to the first post of the thread
(X shows at most four):

| # | Image | Shows |
| --- | --- | --- |
| 1 | [overview](assets/3-benchmarks-1-overview-en.png) | Storage, Lifecycle, One-shot and Standard tools on one page, like layerfs.ai/benchmarks |
| 2 | [storage](assets/3-benchmarks-2-storage-en.png) | 166 MB vs 4.98 GB (30.1×), by suite |
| 3 | [big-file edits](assets/3-benchmarks-3-big-file-edits-en.png) | 4 KiB edits to 1 MiB and 100 MiB files |
| 4 | [small files](assets/3-benchmarks-4-small-files-en.png) | 10 files changed in 1k to 100k trees; smallfile and mdtest rates |

Every number in them is from the SQLite runs in the Sources table below
(the Lifecycle card in image 1 is fs-workspace-lifecycle B2: mount 31.0, 49.7,
51.1 ms and full cycle 110.3, 124.9, 135.3 ms at 1, 100, 1,000 Branches).

```text
We also build our benchmark stacks

Here are some of our results for LayerFS (github.com/Ephemeral-AI-Lab/layerfs), to give you a sense of how efficiently it stores your files, and how fast it handles the edits an agent makes all day. Each timing below is one whole round: mount a Workspace, run the command, Commit what changed, unmount.

Storage: every version kept, and always smaller than keeping whole copies of the files. In all 16 storage cases, the Store takes 3.3% of a copy at best and 58% at worst.
- 10 projects' node_modules: 166 MB instead of 4.98 GB, 30.1 times smaller.
- Duplicate files: 381 MB instead of 6.03 GB, 6.3% of a copy.
- Small edits, saved as deltas: 114 MB instead of 1.08 GB, 11%.
- A growing history: 35.1 MB instead of 207 MB, 17%.
- After compaction: 20.0 MB instead of 136 MB, 15%.
- Compression alone: 228 MB instead of 453 MB, 50%.

Small edits to big files: a small edit costs what changed, not the size of the file. A 4 KiB edit in a 100 MiB file takes about as long as in a 1 MiB file.
- Overwrite 4 KiB in the middle of a 100 MiB file: 70.4 ms for the whole round, with an 11.0 ms Commit.
- Append 4 KiB to a 100 MiB file: 67.1 ms, with an 8.8 ms Commit.
- Truncate 4 KiB off a 100 MiB file: 73.5 ms, with an 8.6 ms Commit.

Small files: a Commit follows what changed, not how many files the project has.
- Change 10 files in a 1,000-file tree: 56.8 ms. In a 100,000-file tree: 70.5 ms, with a 21.1 ms Commit. 100 times the files, 1.2 times the time.
- Rename a 10,000-file directory: 60.6 ms for the whole round; the rename itself takes 10.5 ms and its Commit 9.6 ms.
- smallfile creates 6,785 4 KiB files a second and reads 8,740 a second. Committing everything it created takes 48.2 ms.
- mdtest creates 4,490 empty files a second and removes 7,718 a second.

Many Branches: a Workspace mounts in 51.1 ms with 1,000 Branches in the Store. 1,000 times the Branches costs at most 1.6 times the mount time.

Big reads and writes: fio writes 1 MiB blocks at 421 MiB/s and reads 4 KiB at random at 16,000 IOPS.

LayerFS 2.0 pre-release (main at c85cef5569, release build), SQLite Store, one sample per row. All our results: layerfs.ai/benchmarks
```

## Sources

Every number is a SQLite result on [layerfs.ai/benchmarks](https://layerfs.ai/benchmarks/):
`main` at `c85cef5569`, release build, one sample per row, harness
[layerfs-benchmark at adfa4f402](https://github.com/Ephemeral-AI-Lab/layerfs-benchmark/tree/adfa4f402/).

| Claim | Source |
| --- | --- |
| 166 MB vs 4.98 GB, 30.1× | [fs-storage](https://layerfs.ai/benchmarks/fs-storage/), SQLite Store |
| 16 storage cases, 3.3% to 58% of a copy | [fs-storage](https://layerfs.ai/benchmarks/fs-storage/), SQLite |
| 381 MB vs 6.03 GB; 114 MB vs 1.08 GB; 35.1 MB vs 207 MB; 20.0 MB vs 136 MB; 228 MB vs 453 MB | fs-storage suites dedupe, deltas, history-growth, compact, compression: cases summed per suite, SQLite |
| Small edits to a 100 MiB file: 70.4 / 67.1 / 73.5 ms, Commits 11.0 / 8.8 / 8.6 ms | [fs-workspace-one-shot, large-file-edit](https://layerfs.ai/benchmarks/fs-workspace-one-shot/#large-file-edit) E1, E2, E5 at 100 MiB, SQLite; E1 at 1 MiB is 50.8 ms |
| 10 files changed: 56.8 ms at 1k, 70.5 ms at 100k, Commit 21.1 ms | [tiny-files-write](https://layerfs.ai/benchmarks/fs-workspace-one-shot/#tiny-files-write) T4, SQLite |
| Rename a 10,000-file directory: 60.6 ms, Exec 10.5 ms, Commit 9.6 ms | [directory-ops](https://layerfs.ai/benchmarks/fs-workspace-one-shot/#directory-ops) `mv tree tree2`, SQLite |
| smallfile create 6,785 / read 8,740 files/s, Commit 48.2 ms; mdtest create 4,490 / remove 7,718 ops/s; fio 1M write 421 MiB/s, 4k random read 16,000 IOPS | [fs-basic](https://layerfs.ai/benchmarks/fs-basic/), SQLite |
| 51.1 ms mount at 1,000 Branches; at most 1.6× the time | [fs-workspace-lifecycle](https://layerfs.ai/benchmarks/fs-workspace-lifecycle/), SQLite |

Only rows that finished well inside their budget are quoted. Left out: every
row that timed out or came close (git status at 100k files, stat or delete of
a 100k-file tree), the editor-style full-file saves (E3, E4: about 2.5 s on a
100 MiB file, as they rewrite the whole file), the Store-call suite (it has
timeouts) and every PostgreSQL number.
