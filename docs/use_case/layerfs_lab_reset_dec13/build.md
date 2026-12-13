# The lab after its reset: the kept Rust build

> **Status:** Research; informative and not a product contract. Part of
> [the lab after its reset](README.md). One sample per number.

LayerFS is a 23-crate Rust workspace with about 280 test executables. A
cold build with its tests takes about six minutes in the lab's Sandbox, so
the lab keeps one build and every check starts from it. The full
comparison of the three shapes tried, with every measurement, is the
experiment note [Rust build shape](../../../skills/develop-in-layerfs/experiments/rust-build-shape.md);
this page is how the lab came to use it and what it cost on the day.

## The shape

- **Two Stores.** Source in `project`, build output in `build`, two
  databases in one PostgreSQL container. Build output can be dropped or
  compacted without touching the record.
- **One build of `main`, `build/layerfs` Branch `b2`.** Stripped of debug
  info (`CARGO_PROFILE_{DEV,TEST}_DEBUG=0`, `…_STRIP=debuginfo`), test
  executables kept, `incremental/` deleted before each save, saved once per
  new `main` by one writer.
- **Every check mounts it warm and discards it,** under fixed mount names
  (`build-b2-src`, `build-b2-target`), with the same commands every time:
  `cargo test --workspace --tests --no-run`, then the test executables it
  needs, and clippy with the gate's flags. Never `-p` or `--test`.
- **A fixed CLI identity** on every build (`LAYERFS_BUILD_COMMIT`,
  `LAYERFS_BUILD_DIRTY=false`), so the `layerfs-cli` build script does not
  rerun.

The recipe is the skill's [Rust example](../../../skills/develop-in-layerfs/examples/rust-layerfs.md).

## What it cost

The first stripped baseline (23:35 to 23:45):

| Step | Time |
| --- | --- |
| cold `cargo build --workspace` | 71 s |
| the test build on top | 299 s |
| clippy, workspace, all targets | 107 s |
| first save, 10 GB before pruning old variants | 449 s; the `build` database grew by about 2.9 GB |

Pruning executables the checks never run removed 8.8 GB; the build saved
since is 6.3 GB (8,461 files).

| Later | Measured |
| --- | --- |
| a save after a one-crate change | 120 s, 136 MB stored |
| a fresh mount, no change, test build | 5 s, nothing compiled |
| the same with test executables pruned (the shape before) | 466 s: every test crate recompiles |
| a fresh mount, #1212's change built on top | 17 crates in 316 s (324 s over the old copy) |

## Moving and compacting

Two compactions left the lab with only what it uses:

| Store | Before | After | How |
| --- | --- | --- | --- |
| `project` | 3,229 MB | 64 MB | the first build project, which had been created in the source Store, deleted; compaction took 10 s |
| `build` | 5,376 MB | 2,262 MB | the current build copied into a new project `build/layerfs` (378 s to read, 257 s to save, 1 MB stored: every chunk was already there), the old project deleted, compaction 51 s |

The copy was checked twice: no difference in path, size, times or modes,
and a fresh mount under the fixed names compiled nothing in 4 s.

Deleting a project is refused while any Sandbox runs a daemon for its
Store, so Sandbox `work` was removed and recreated each time, and its home
(clippy, rustfmt, the crate cache) rebuilt in about a minute. The
deletion also waited for the other sessions to release `work`.

## What went wrong

| Problem | Cost | Cause and fix |
| --- | --- | --- |
| a no-change check took 74 to 98 s, not seconds | a wrong cause, written into the skill and corrected later (#1218) | the probe mounted the source as `scen-src`, not the build's own name; the `layerfs-cli` build script watches 4,278 paths by absolute path, so all looked missing. Fixed mount names, and the identity variables as a guard |
| the first baseline held only some of the checks' commands | cold variants on the first checks (435 s for `cargo test --no-run` over a `cargo build --tests` baseline) | build the baseline with exactly the commands the checks run |
| narrowing a check | `-p <crate>` rebuilt 131 crates in 162 s | checks build `--workspace` and narrow what runs |
| the main-build commands kept a fixed plumbing Branch name | would have failed from the second build: a removed name stays taken until compaction | one name per `main` head (#1220) |
| the main-build commands saved after a failed build | a failed build could replace the last good one: the exit code was the cleanup's | keep the build's exit code; save nothing on failure (#1220) |
| two sessions needed the build at once | one waited for the other's gate | a Workspace's path follows its name, so one Sandbox holds the fixed names once; a second builder needs its own Sandbox (#1220) |

The last three were found by fresh agents reviewing the skill, not by
running it.

Still open: clippy with `-D warnings` fails on `main` in three test files
no change of the day touched, so every gate reads clippy for the changed
files only.
