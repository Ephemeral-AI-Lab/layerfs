# Post 2 (English): LayerFS in LayerFS

> **Status:** Release candidate for LayerFS 2.0.0. Draft X post, not yet posted.

An X article (long form), a reply to [post 1](1-release-en.md) or a post a day
later: the lab's numbers since December 2, with a short storage benchmark
section. [Chinese](2-layerfs-in-layerfs-zh.md).

```text
We built LayerFS in LayerFS

This is our past week of trying to develop LayerFS inside LayerFS: github.com/Ephemeral-AI-Lab/layerfs

Why we tried it

LayerFS is a filesystem for coding agents: every agent gets its own Workspace, a complete copy of the project that costs almost nothing to make, and every change it makes can be saved as a Commit. The best test of that is to use it on ourselves. So for the past week, the agents working on LayerFS did all of their work inside LayerFS.

How we worked

No git worktrees. Each agent forked its own Branch from main, read and edited files through LayerFS, and built and tested in a Sandbox. Every step was saved as a Commit. When a change was done, it was published back to main. We kept every Branch, finished or not, as the record of the work.

Two Stores: source and build

We ran the lab with two Stores, two databases on one server.

The source Store holds the code. An agent forks a Branch from main, every edit and test run lands as a Commit, and a finished change is published back to main.

The build Store holds Cargo build output. LayerFS's test build is a 30 to 60 GB target folder, the thing that makes worktrees so expensive for a Rust project. Each agent mounts a warm target next to its source, builds into it and commits it, so the next task starts from a finished build instead of from zero.

Keeping them apart pays off twice. The source history stays small and is backed up every night. The build output, which can always be rebuilt, can be compacted or dropped on its own schedule without touching the code's history.

The numbers, since December 2

Source: 4,802 Commits on 375 Branches. Added up, those Commits hold 1,005 GB of file trees. LayerFS stored 852 MB of new data for them, 1,209 times less.

Builds: 46 Commits on 15 build Branches. 2,039 GB of build trees, stored in 91 GB, 22 times less.

What a build costs:
- The first build on a new Branch, forked from a warm base, adds 5 to 7 GB.
- A rebuild after a small change adds 58 to 88 MB.
- A change deep in the Store service adds 629 MB.

Together that is about 3 TB of file trees, with nothing compacted and every Branch kept, in 2.7 GB for the source Store and 97 GB for the build Store. That is about what three or four worktrees with their own LayerFS build take on disk, and those would hold only their latest state.

We also build our benchmark stacks

Here are some of our results, to give you a sense of how efficiently LayerFS stores your files. The Store keeps every version, and in all 16 storage cases it is smaller than keeping whole copies of the files: 3.3% of a copy at best, 58% at worst.

- 10 projects' node_modules: 166 MB instead of 4.98 GB, 30.1 times smaller.
- Duplicate files: 381 MB instead of 6.03 GB, 6.3% of a copy.
- Small edits, saved as deltas: 114 MB instead of 1.08 GB, 11%.
- A growing history: 35.1 MB instead of 207 MB, 17%.
- After compaction: 20.0 MB instead of 136 MB, 15%.
- Compression alone: 228 MB instead of 453 MB, 50%.

LayerFS 2.0 (main at c85cef5569, release build), SQLite Store. All our results: layerfs.ai/benchmarks

Try it

LayerFS 2.0 is out, open source under MIT. Install it by handing your coding agent one prompt: github.com/Ephemeral-AI-Lab/layerfs
```

## Sources

The full record is the use case [LayerFS in LayerFS since December 2](../../use_case/layerfs_in_layerfs_since_dec2/README.md).

The lab is the recursive development of LayerFS
([layerfs#887](https://github.com/Ephemeral-AI-Lab/layerfs/issues/887)),
started 2026-12-02. Its two Stores are PostgreSQL databases on one server: Store
`lab` (database `lab`) holds the source, project `lab/layerfs`; Store `build`
(database `lab_build`) holds the Cargo build output, project
`build/layerfs-target`. The build Store is not in the nightly backup, because
build output is rebuildable. The setup is the "One Store or two" choice of
[the develop-in-layerfs skill](../../../skills/develop-in-layerfs/references/setup.md#1-decide)
and its [Rust example](../../../skills/develop-in-layerfs/examples/rust-layerfs.md).

| Claim | Source |
| --- | --- |
| Source: 4,802 Commits on 375 Branches; 1,005 GB stored as 852 MB, 1,209× | Store `lab`, project `layerfs`, every Commit from 2026-12-02 03:01 to 2026-12-12 05:31 UTC (counted 2026-12-12 06:09 UTC) |
| Builds: 46 Commits on 15 build Branches; 2,039 GB stored as 91 GB, 22× | Store `build`, project `layerfs-target`, every Commit from 2026-12-03 18:08 to 2026-12-11 23:49 UTC |
| Test build is a 30 to 60 GB target | Each build Commit's tree is 33 to 61 GB (logical size) |
| First build from a warm base 5 to 7 GB | Commits `rtb` "s1-from-base" (6.9 GB) and `ex378-rust` "cargo test --no-run" (5.2 GB) |
| Rebuild after a small change 58 to 88 MB | `ex378-rust` "warm rebuild after one-line edit" (88 MB), `rtb` "s2-narrow-cli" (58 MB) |
| Deep change 629 MB | `rtb` "s3-deep-store-service" |
| 2.7 GB and 97 GB | `pg_database_size` of `lab` (2.74 GB, all its projects) and `lab_build` (97 GB), 2026-12-12 |
| Three or four worktrees | One LayerFS test-build target is 27.7 GB on disk (the `main` baseline build of 2026-12-05); 100 GB / 27.7 GB = 3.6 |
| 166 MB vs 4.98 GB, 30.1× | [fs-storage](https://layerfs.ai/benchmarks/fs-storage/), SQLite Store |
| 16 storage cases, 3.3% to 58% of a copy | [fs-storage](https://layerfs.ai/benchmarks/fs-storage/), SQLite |
| 381 MB vs 6.03 GB; 114 MB vs 1.08 GB; 35.1 MB vs 207 MB; 20.0 MB vs 136 MB; 228 MB vs 453 MB | fs-storage suites dedupe, deltas, history-growth, compact, compression: cases summed per suite, SQLite |

How the lab numbers were counted, read-only, in each database:

```sql
select count(*), count(distinct c.branch_id), sum(c.logical), sum(c.new_stored)
from layerfs.commit c join layerfs.layer_stack s using (layer_stack_id)
where s.name = 'layerfs';         -- 'layerfs-target' in lab_build
```

- A Commit's `logical` size is its whole tree, with every hardlink path counted
  (Cargo hardlinks some outputs, so a target's logical size is above its
  `du`); stored is each Commit's `new_stored` bytes, the new data it added.
- Branches counted are those with at least one Commit. Store `lab` also
  holds other projects (`lab/dsh-layerfs`, 1.15 GB of legacy build output in
  `lab/layerfs-target`), which are in its 2.74 GB but not in the counts.
- GB here is 2^30 bytes (PostgreSQL's `pg_size_pretty`): 1,005 GB is 1.08 × 10^12
  bytes, 2,039 GB is 2.19 × 10^12. The ratios do not depend on the unit.
- In the last 7 days alone: source 2,762 Commits on 228 Branches, 556 GB stored
  as 617 MB; builds 33 Commits on 10 Branches, 1,488 GB stored as 74 GB.
- Since 2026-12-08 18:19 UTC, the first Commit that recorded its caller, 26 agent
  sessions have committed source and 12 have committed builds.
- The numbers move as the lab keeps committing; rerun the query before posting.
- The 2.0 release film's "186 Branches, 2,600 commits, two gigabytes" left the
  build Store out; these counts supersede it.

The benchmark figures were measured on a release build of `main` at
`c85cef5569`, before the `v2.0.0` tag (one sample per row; see the benchmarks page's "How we measure").
Keep PostgreSQL out of this post's benchmark numbers.

The benchmark section shows storage only; the speed results are in [post 3](3-benchmarks-en.md).
