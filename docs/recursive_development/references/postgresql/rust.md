# Rust: source and build output in two projects

> **Status:** Current general guide. Part of the
> [`layerfs-recursive-development`](../../SKILL.md) skill. Measured while
> developing LayerFS inside LayerFS 2.0 (#887, 2026-12-02) with Cargo
> 1.85.1, `cargo build --locked -p layerfs-cli`, on one macOS host with
> Docker Desktop (a 7.75 GiB, 8-CPU VM). Observations, not benchmarks.

## Why `target/` can live in its own project

Cargo writes all build state into one folder, and `CARGO_TARGET_DIR` puts
that folder anywhere. Nothing looks for `target/` beside the source at run
time, and for workspace crates Cargo records source paths relative to the
workspace, so a build stays valid when the same paths are mounted again.
`CARGO_HOME` moves Cargo's registry and download cache the same way.

So a Rust repository gets two projects in one Store:

| Project | Holds | Commits |
| --- | --- | --- |
| `<store>/<repo>` | the source tree (and `.git`) | as often as you like |
| `<store>/<repo>-target` | build output; a Branch `base` = the debug build of `main` | whenever useful |

Build output never merges: each task forks `base`, builds, and is removed;
`base` is refreshed from a fresh build. No `/.lww` rule is needed for
`target/`, and the source history never carries build churn.

## In a Sandbox

A Sandbox Workspace mounts at `/layerfs/workspaces/<name>`; the name is the
only part you choose, and it is enough. Fixed names give every Sandbox the
same absolute paths, so a fork of `base` is warm in any Sandbox.

```text
layerfs sandbox create <agent> --machine docker --image <image with the toolchain>
layerfs branch fork <store>/<repo> <task> main
layerfs branch fork <store>/<repo>-target <task> base
layerfs workspace mount <store>/<repo> <task> --sandbox <agent> --name src
layerfs workspace mount <store>/<repo>-target <task> --sandbox <agent> --name target --writeback

layerfs workspace exec <agent>:src 'cargo test --locked -p <crate> --no-run -j 4' \
  --env CARGO_TARGET_DIR=/layerfs/workspaces/target/cargo --env CARGO_INCREMENTAL=0
layerfs workspace commit <agent>:target -m 'build'           # whenever useful
```

Cargo reads source from one mount and writes build output to the other as
ordinary folders. `--writeback` lets the kernel cache writes, which build
output tolerates. If the Sandbox does not apply the image's `Env` (Sandboxes
made before #892), pass `PATH`, `RUSTUP_HOME`, `CARGO_HOME` and `TMPDIR` with
`--env` too.

Measured (trial 3):

| | Build output in LayerFS | Separate plain folders |
| --- | --- | --- |
| Build time | +2.6% | baseline |
| First commit of the build (538 MB in the Store) | 9.6 s | |
| Five task builds forked from `base` | 451.5 MB in the Store | 8.55 GB |
| A fork of `base`, no change | 140 of 141 crates Fresh | |
| Refreshing `base` after six merged PRs (19 crates) | 86 s; commit 3.9 s, +96 MB | |

## On a macOS host mount

A host Workspace takes `--path`, so pick fixed folders. One task at a time
uses the same two folders and stays warm; a parallel task at its own folders
pays a small rebuild.

```text
layerfs branch fork <store>/<repo>-target <task>-mac mac-base
layerfs workspace mount <store>/<repo> <task> --host --path <dir>/mac-src --name <task>
layerfs workspace mount <store>/<repo>-target <task>-mac --host --path <dir>/mac-target --name <task>-mac
(cd <dir>/mac-src && CARGO_TARGET_DIR=$PWD/../mac-target/cargo CARGO_INCREMENTAL=0 \
   cargo test --locked -p <crate> --no-run)
layerfs workspace commit host:<task>-mac -m 'build'
```

Measured with build output on the NFS host mount against local disk (the
source on the host mount in both):

| | LayerFS | Local disk |
| --- | --- | --- |
| Cold build, 143 crates | 31.1 s | 26.3 s |
| No-change build | 0.9 s | 0.4 s |
| Fork of `mac-base`, same folders, no change | 1.5 s, 0 crates | |
| One-line change, first build after a fresh mount | 9.6 s (cold page cache) | 2.4 s |
| One-line change, repeated | 2.65 / 2.82 / 2.66 s | 2.16 / 2.13 / 2.13 s |
| Both folders moved to new paths | 7 workspace crates, 18.4 s, +6 MB | |
| Storage | 893 MB build → +165 MB; a task after a one-line change +1 MB | 0.9 GB per folder |

## Keep it small and warm

- `CARGO_INCREMENTAL=0`. Incremental files churn on every build, deduplicate
  poorly, and were half of every plain build folder (1.8 of 3.7 GB). With it
  off, frequent commits of build output stay cheap: quarry-v2 (below) ran
  this way and committed after every bash call. Turning it on during work
  is untested; if you do, delete `debug/incremental` before each commit.
- Optional: `[profile.dev] debug = 0` and `[profile.dev.package."*"] debug =
  false`, as quarry-v2 set, shrink every build further when no debugger is
  needed.
- Keep mount paths out of `RUSTFLAGS`: a flag that changes rebuilds everything
  (quarry-v2 finding F17).
- Build only the platforms a change touches. Linux-only code (FUSE,
  namespaces, overlay) compiles only on Linux; macOS-only code only on macOS.
- Memory: rustc takes 0.5–1.2 GB per crate; a `-j 4` build peaked near
  2.6 GiB. Four parallel builds in a 7.75 GiB VM were OOM-killed.
- After an export (`project export`) onto a warm target, touch the changed
  files: an export keeps each file's Commit time, which can be older than the
  build, and Cargo then reuses a stale build silently.

## Growth and reset

A refreshed `base` keeps every earlier build as Branch history, which
`store compact` cannot reclaim (it reclaims removed Branches only). To drop
old builds, rebuild into a new Branch name and remove the old one, or keep
the build-output project in its own Store (database) and recreate that Store;
a second Store costs one more daemon in every Sandbox that mounts it.

## One project instead

The quarry-v2 run (nine agents, 13 h 22 min, 93 Branches, 4,330 Commits)
kept `target/`, `.cargo-home/` and `.tools/` inside its single project and
committed them with the source:

- `.gitignore` listed exactly those folders, and `/.lww` was
  `%include .gitignore`, so generated paths merged newer-write-wins (see
  [merge rules](../../../../.agents/skills/layerfs-js-sdk/references/rules/lww.md)).
- Each Workspace built into its own `target/<ws>`, seeded server-side from the
  integration build with `file cp` (about 1 minute per copy, finding F11), so
  workers on one Branch never overwrote each other.
- Integration Branches were published with their build, so `main` stayed warm.
- Result: a 4.93 GB Store file for a final tree of at least 11.4 GB logical,
  nearly all of it build output, all of it live history.

It suits a project built from scratch inside LayerFS with frequent merges.
The two-project layout suits a repository kept in step with GitHub, where
build output should never enter the source history. The older
[Cargo rule](../../../../.agents/skills/layerfs-js-sdk/references/rules/cargo.md)
(1.1.0 era) describes the one-project layout.
