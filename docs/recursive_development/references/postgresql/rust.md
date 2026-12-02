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

Usually each task forks `base`, builds, and is removed, and `base` is
refreshed from a fresh build, so the source history never carries build
churn. Build output can also merge: when two agents co-develop one Branch,
see [Two agents on one Branch](#two-agents-on-one-branch).

## In a Sandbox

A Sandbox Workspace mounts at `/layerfs/workspaces/<name>`; the name is the
only part you choose, and it is enough. Several agents can share one Sandbox
(16 Workspaces per daemon by default), each with its own stable names, here
`<agent>-src` and `<agent>-target`. The same names give the same absolute
paths, so a fork of a base built at those paths is warm. A base built at
other paths still works: the first build rebuilds only the repository's own
crates (7 crates and 18 s when both paths moved, measured on macOS), and the
dependencies stay Fresh.

```text
layerfs sandbox create <sandbox> --machine docker --image <image with the toolchain>   # once, shared
layerfs branch fork <store>/<repo> <task> main
layerfs branch fork <store>/<repo>-target <task> base
layerfs workspace mount <store>/<repo> <task> --sandbox <sandbox> --name <agent>-src
layerfs workspace mount <store>/<repo>-target <task> --sandbox <sandbox> --name <agent>-target --writeback

layerfs workspace exec <sandbox>:<agent>-src 'cargo test --locked -p <crate> --no-run -j 4' \
  --env CARGO_TARGET_DIR=/layerfs/workspaces/<agent>-target/cargo --env CARGO_INCREMENTAL=0
layerfs workspace commit <sandbox>:<agent>-target -m 'build'   # whenever useful
```

Cargo reads source from one mount and writes build output to the other as
ordinary folders. `--writeback` lets the kernel cache writes, which build
output tolerates. If the Sandbox does not apply the image's `Env` (Sandboxes
made before #892), pass `PATH`, `RUSTUP_HOME`, `CARGO_HOME` and `TMPDIR` with
`--env` too.

Measured (trial 3, one Sandbox per agent with the names `src` and `target`):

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

## Two agents on one Branch

Two agents can co-develop one Rust Branch, build output included, when they
use `/.lww` deliberately:

- **Source merges normally.** A Commit or `file` write merges with what the
  other agent committed; overlapping source changes surface as a `Conflict`
  to read and resolve. Never list source files in `/.lww`.
- **Build into separate folders.** Each agent mounts the shared target
  Branch as its own Workspace and builds into its own folder
  (`CARGO_TARGET_DIR=/layerfs/workspaces/<agent>-target/cargo-<agent>`).
  Their Commits then touch different paths and merge without deciding
  anything. Seed a new agent's folder from a warm one with `file cp` (server
  side; about 1 minute for a large target in quarry-v2).
- **Let `/.lww` decide the overlaps.** In the target project, a root `/.lww`
  such as `cargo*/` makes any path both agents changed take the newer
  version whole instead of conflicting. In a one-project layout the same
  comes from `%include .gitignore` with `target/` in `.gitignore`.
- **Know what newer-write-wins does to one shared folder.** Two builds merged
  into the same folder can leave files from both; Cargo's fingerprints
  usually catch the mix and rebuild what is stale. Separate folders avoid the
  question, so prefer them and keep a shared folder for a single writer.

quarry-v2 ran this way with nine agents: one Workspace build folder each
(`target/<ws>`), `/.lww` = `%include .gitignore`, and merges and publishes
carrying the build.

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
