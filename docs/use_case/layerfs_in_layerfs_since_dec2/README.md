# LayerFS in LayerFS since December 2: ten days of developing LayerFS inside itself

> **Status:** Research; informative and not a product contract. A dated
> record of the LayerFS lab from 2026-12-02 to 2026-12-12, measured on
> 2026-12-12 at 06:09 UTC with read-only queries.
>
> **Superseded on 2026-12-13:** the lab was reset; its Stores, build shape
> and merge model changed. See [the lab after its reset](../layerfs_lab_reset_dec13/README.md).

Since 2026-12-02 the agents working on LayerFS have developed it inside
LayerFS ([layerfs#887](https://github.com/Ephemeral-AI-Lab/layerfs/issues/887)):
recursive development, with no git worktree for the task itself. Each task
forked a Branch of the LayerFS source, read and edited it with `layerfs file`
calls, and built and tested it with `layerfs workspace exec` in a Sandbox,
following the [`develop-in-layerfs` skill](../../../skills/develop-in-layerfs/SKILL.md).
Every Branch was kept as the record of the work (owner, 2026-12-06): nothing
was removed and neither Store was compacted.

The lab keeps source and build output in **two Stores**, two PostgreSQL
databases on one server. This record counts what the two hold after ten
days.

Times are UTC.

## Contents

| Page | What it covers |
| --- | --- |
| [Storage](storage.md) | Both Stores' totals, Commits and bytes by day, every build Branch, what one build costs, and why it is cheap |

## LayerFS in git terms

| LayerFS | Closest git idea | In the lab |
| --- | --- | --- |
| Store | the object database of a repository, here one PostgreSQL database | `lab` (source) and `build` (Cargo build output), databases `lab` and `lab_build` on one PostgreSQL 17 server on the Mac host |
| Project | a repository inside the Store | `lab/layerfs` (the source) and `build/layerfs-target` (Cargo `target/` output) |
| Branch | a branch; forking one copies nothing | 375 source Branches and 15 build Branches with Commits, all kept |
| Commit | a commit; every `file edit`, `file write`, merge or `workspace commit` makes one | 4,802 source Commits and 46 build Commits |
| `main` and publish | the default branch; `branch publish` makes a Branch's tree the new `main` | 107 publications (Layers) on `lab/layerfs` `main`, which tracks GitHub `main` |
| Workspace | a mounted working tree; mounting copies nothing | `<agent>-src` from Store `lab` and `<agent>-target` from Store `build`, side by side in one Sandbox |
| Sandbox | a container whose commands see mounted Workspaces | `work` on the `docker` machine (image `layerfs-lab-dev:1.85.1`), and Lima Sandboxes for some lanes |
| caller | the author recorded on every call and Commit | `claude_code_<session>` and its `_agent_<name>` subagents; recorded on Commits since 2026-12-08 |

## Two Stores: source and build

- **Store `lab` holds the source.** An agent forks a task Branch from
  `main`, every edit and test run lands as a Commit, and a finished change
  is merged onto `main` and published. `main` is kept in step with GitHub
  `main` by a fast-forward on a host mount. This Store is backed up every
  night (a `pg_dump` at 03:30, the newest seven kept).
- **Store `build` holds Cargo build output.** LayerFS's test build is a 30
  to 60 GB `target/` folder. Each builder forks a build Branch once from a
  warm base, mounts it next to its source as `<agent>-target`, sets
  `CARGO_TARGET_DIR` into it, builds, and commits it, so the next task
  starts from a finished build. Build output can always be rebuilt, so this
  Store is not backed up and can be compacted or dropped on its own
  schedule without touching the source history.

This is the "One Store or two" choice of the skill's
[setup](../../../skills/develop-in-layerfs/references/setup.md#1-decide); the
build Branch recipe is its [Rust example](../../../skills/develop-in-layerfs/examples/rust-layerfs.md).
Its cost is one more daemon per Sandbox, and the two Stores share no
storage.

## Headline numbers

| Measure | Source Store (`lab/layerfs`) | Build Store (`build/layerfs-target`) |
| --- | ---: | ---: |
| Commits | **4,802** | **46** |
| Branches with a Commit | 375 | 15 |
| Branches live now | 211 | 82 (including forks with no Commit of their own) |
| First and last Commit | 2026-12-02 03:01 to 2026-12-12 05:31 | 2026-12-03 18:08 to 2026-12-11 23:49 |
| Sum of every Commit's tree (logical) | **1,005 GiB** | **2,039 GiB** |
| New data stored by those Commits | **852 MiB** | **91.1 GiB** |
| Logical / stored | **1,209×** | **22×** |
| Database on disk | 2.68 GiB (all of Store `lab`'s projects) | 97.4 GiB |
| Agent sessions recorded (since 2026-12-08) | 26 | 12 |

Together: about 3 TiB of trees, every Branch kept and nothing compacted,
in about 100 GiB of databases. One LayerFS test-build target folder is
27.7 GB on disk (the `main` baseline build of 2026-12-05), so the whole lab
takes about what three or four worktrees with their own build would take,
and those would hold only their latest state.

What one build costs in Store `build` (new stored bytes of named Commits):

| Build | New stored | Commit |
| --- | ---: | --- |
| First build on a new Branch forked from a warm base | 5.2 to 6.9 GB | `ex378-rust` "cargo test --no-run"; `rtb` "s1-from-base" |
| Rebuild after a small change | 58 to 88 MB | `rtb` "s2-narrow-cli"; `ex378-rust` "warm rebuild after one-line edit" |
| Rebuild after a change deep in `layerfs-store-service` | 629 MB | `rtb` "s3-deep-store-service" |
| The same build committed again as a copy | 1.1 KB to 115 KB | `cprobe-dup`, four Commits of a 54 to 56 GB tree |

See [Storage](storage.md) for the whole breakdown.

## Sources and method

Every number was counted read-only on 2026-12-12 at 06:09 UTC, in the two
databases of the lab's PostgreSQL server (container `lab-pg`):

```sql
select count(*), count(distinct c.branch_id), sum(c.logical), sum(c.new_stored)
from layerfs.commit c join layerfs.layer_stack s using (layer_stack_id)
where s.name = 'layerfs';         -- 'layerfs-target' in lab_build
```

- A Commit's `logical` is the size of its whole tree, every hardlink path
  counted. Cargo hardlinks some outputs, so a build tree's logical size is
  above its `du`: the 2026-12-05 baseline build is 45 GiB logical and
  27.7 GB on disk.
- `new_stored` is the bytes of packs the Commit's save wrote: its new
  objects after delta encoding and compression.
- Database size is `pg_database_size`. Store `lab` also holds other
  projects (`lab/dsh-layerfs` with its `node_modules`, 1.15 GB of legacy
  build output in `lab/layerfs-target`, and three small ones), which are in
  its size but not in the source counts.
- GiB is 2^30 bytes. The posts that quote this record write it as GB.
- Agent sessions count distinct `caller` values; Commits record a caller
  since LayerFS #1104 (first recorded 2026-12-08 18:19 in Store `lab`,
  19:46 in Store `build`).
- The lab's own records (lanes, baselines, runtime builds) are in the lab
  folder `~/Ephemeral-AI-Lab/lab/` (`README.md`, `LANES.md`), not in this
  repository. This record quotes numbers from them, not text.

The numbers move as the lab keeps committing; the query reproduces them.
