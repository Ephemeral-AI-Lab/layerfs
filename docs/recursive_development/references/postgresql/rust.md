# Rust: source and build output in two Stores

> **Status:** Current general guide. Part of the
> [`layerfs-recursive-development`](../../SKILL.md) skill. Measured while
> developing LayerFS inside LayerFS 2.0 (#887, 2026-12-02 to 2026-12-04) with
> Cargo 1.85.1 on one macOS host with Docker Desktop (a 7.75 GiB, 8-CPU VM).
> Observations, not benchmarks: one sample per row.

## Why `target/` gets its own project and its own Store

Cargo writes all build state into one folder, and `CARGO_TARGET_DIR` puts
that folder anywhere. Nothing looks for `target/` beside the source at run
time, and for workspace crates Cargo records source paths relative to the
workspace, so a build stays valid when the same paths are mounted again.
`CARGO_HOME` moves Cargo's registry and download cache the same way.

So a Rust repository gets two projects, and the build output goes to a Store
(database) of its own:

| Store | Project | Holds | Commits |
| --- | --- | --- | --- |
| `<store>` | `<store>/<repo>` | the source tree (and `.git`) | as often as you like |
| `<build>` | `<build>/<repo>-target` | build output; Branches `base` (Linux) and `mac-base` (macOS) = debug builds of `main` | for a handoff or a refreshed base |

Why a separate Store:

- **Compaction.** `store compact` runs only while nothing of that Store is
  mounted. Build Workspaces are mounted most of the time; in their own Store
  they never hold up compaction of the source Store, and the build Store can
  be compacted whenever its builds are done.
- **Disposable.** Build output can always be rebuilt: the build Store needs
  no backup, and recreating it drops every old build at once.
- **Cost:** a Sandbox runs one daemon per Store it mounts from (90–270 MB
  each).

Each task forks `base`, builds, and discards its build Workspace; `base` is
refreshed from a fresh build. The source history never carries build churn.
Build output can also merge: when two agents co-develop one Branch, see
[Two agents on one Branch](#two-agents-on-one-branch).

## Build settings

Build `base`, `mac-base` and every fork of them with:

```text
CARGO_INCREMENTAL=1 CARGO_PROFILE_TEST_LTO=off
```

Both values are part of Cargo's fingerprints, so a build with other values
rebuilds what the base holds: an incremental-off build on an incremental-on
base recompiled 23 crates (135 s).

- **Test LTO off.** At `opt-level=1` rustc otherwise writes an LLVM bitcode
  file beside every object file for local ThinLTO. Measured on the Linux base
  (incremental on):

  | | Default LTO | Test LTO off |
  | --- | --- | --- |
  | Cold test-profile workspace libraries | 178 s | 146 s |
  | First test build on the base (22 crates) | 89 s | 76 s |
  | Rebuild after a core-crate edit (20 crates) | 124 s | 94 s |
  | `base` stored / logical | 1.40 / 4.99 GB | 0.88 / 4.59 GB |

- **Incremental on.** On LayerFS it still beats incremental off (default LTO:
  core-crate edit 124 vs 130 s, one-crate edit 19 vs 29 s). Its cost is
  churn: a 20-crate rebuild changed 5,728 incremental files, and committing it
  stored 318 MB. So commit build output rarely (below).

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
layerfs branch fork <build>/<repo>-target <task> base
layerfs workspace mount <store>/<repo> <task> --sandbox <sandbox> --name <agent>-src
layerfs workspace mount <build>/<repo>-target <task> --sandbox <sandbox> --name <agent>-target --writeback

layerfs workspace exec <sandbox>:<agent>-src 'cargo test --locked -p <crate> --no-run -j 4' \
  --env CARGO_TARGET_DIR=/layerfs/workspaces/<agent>-target/cargo \
  --env CARGO_INCREMENTAL=1 --env CARGO_PROFILE_TEST_LTO=off
layerfs workspace unmount <sandbox>:<agent>-target --discard   # after the build
layerfs workspace commit <sandbox>:<agent>-target -m 'build'   # instead, only when a later step starts from it
```

**Mount a build Workspace per build, then discard it.** A mounted Workspace
does not follow newer Commits on its Branch made elsewhere (it sees them only
through its own next commit, which merges them in), and it cannot switch to
another Branch. So a long-lived build Workspace drifts from the Branch it
tracks.

Commit build output only when a later step starts from it: a handoff,
continuing on the Branch, a refreshed base. Avoid committing between edit
rebuilds, for two reasons:

- each commit stores the churned incremental cache (above);
- the next incremental rebuild ran 3–8× slower than local disk, against
  1.5–2× with no commit before it (table below).

In S1 (#896), a first commit with test binaries at new paths stored
114–637 MB. Test programs are rebuilt whenever their crate or a crate it uses
changes, so committing them rarely saves later work; the dependencies'
compiled libraries are the part a later build reuses. A build folder that
keeps being committed also keeps Cargo's outdated copies, which Cargo never
deletes (one S1 piece held four builds of most crates: build, check, clippy,
test).

A Commit does not save a change to a file's time alone (STORAGE_BATCH_SPEC
§4.8). A Cargo file rewritten with the same bytes and a new time, such as a
build script's empty `invoked.timestamp`, comes back with its older time
after a remount. Cargo may then redo that unit; it never takes a stale
artifact as fresh.

Cargo reads source from one mount and writes build output to the other as
ordinary folders. `--writeback` lets the kernel cache writes, which build
output tolerates. If the Sandbox does not apply the image's `Env` (Sandboxes
made before #892), pass `PATH`, `RUSTUP_HOME`, `CARGO_HOME` and `TMPDIR` with
`--env` too.

### Measured against Sandbox-local disk

Same Sandbox, `-j 4`, `CARGO_INCREMENTAL=1`, `CARGO_PROFILE_TEST_LTO=off`
(2026-12-04, #887). The edit rows append one function to one file and
rebuild; the LayerFS arm committed the build Workspace before each of them.

| Step | LayerFS | Local disk | Ratio |
| --- | --- | --- | --- |
| Cold: dev CLI, 145 crates | 67.1 s | 60.9 s | 1.10× |
| Cold: test-profile workspace libraries, 174 crates | 146.5 s | 139.8 s | 1.05× |
| A fork of `base`, no change | 1.2–2.1 s, 0 crates | | |
| First test build on the base, 22 crates | 75.6 s | 70.4 s | 1.07× |
| Leaf-crate edit, after a commit | 27.7 s | 9.0 s | 3.1× |
| Mid-crate edit, after a commit | 15.4 s | 4.1 s | 3.7× |
| Core-crate edit (20 crates), after a commit | 94.4 s | 11.9 s | 7.9× |
| Mid-crate edit, no commit before | 6.2–8.1 s | 4.1 s | 1.5–2.0× |
| Storage, 5 parallel tasks on one `base` | about 2.5–4.7 GB in the Store | about 28.6 GB | |

Cold builds are CPU-bound, so LayerFS costs 5–10% there. Incremental
rebuilds are mostly file work, so the file-system cost shows. Its cause is
not settled yet: per-call FUSE cost is
[#982](https://github.com/Ephemeral-AI-Lab/layerfs/issues/982), and reading
committed build output back from the Store is the other candidate (#887).

An earlier trial (trial 3, incremental off, one Sandbox per agent) measured
+2.6% build time, 9.6 s for a first commit of the build (538 MB stored), and
451.5 MB in the Store for five task builds forked from `base` against
8.55 GB in separate plain folders.

## On a macOS host mount

A host Workspace takes `--path`, so pick fixed folders. One task at a time
uses the same two folders and stays warm; a parallel task at its own folders
pays a small rebuild.

Name the toolchain on the host. The repository has no `rust-toolchain` file,
so a plain `cargo` there is the host's default, which may be newer than the
pinned 1.85.1 (`TOOLCHAIN` in `tools/worktree_resources.py`) that the
Sandbox image ships and `mac-base` was built with; another toolchain
reuses none of `mac-base` and rebuilds every crate. With rustup, `cargo +1.85.1`
selects the pinned one (`rustup toolchain install 1.85.1` once).

```text
layerfs branch fork <build>/<repo>-target <task>-mac mac-base
layerfs workspace mount <store>/<repo> <task> --host --path <dir>/mac-src --name <task>
layerfs workspace mount <build>/<repo>-target <task>-mac --host --path <dir>/mac-target --name <task>-mac
(cd <dir>/mac-src && CARGO_TARGET_DIR=$PWD/../mac-target/cargo \
   CARGO_INCREMENTAL=1 CARGO_PROFILE_TEST_LTO=off cargo +1.85.1 test --locked -p <crate> --no-run)
layerfs workspace unmount host:<task>-mac --discard             # or commit, only for a handoff
```

**Do not run several builds at once on a host mount.** In S1, parallel
`cargo check` runs on host-mounted forks failed with `E0463 can't find crate`
for files that exist and `failed to link or copy … build-script-build`, and a
rerun failed on other crates (#887; not yet reduced; seen again on
2026-12-04). Single builds usually work. When one fails this way, build in a
plain folder outside every mount and copy the result into the mounted target
with `cp -Rp`, which keeps file times, so the copy stays Fresh. `mac-base`
was made this way on 2026-12-04: dev CLI and daemon 28 s, test-profile
workspace libraries 46 s, the 4.1 GB copy 52 s, then a no-change build in the
mount compiled 0 crates; its commit stored 1.17 GB (4.35 GB logical).

Measured with build output on the NFS host mount against local disk
(2026-12-02, incremental off, `cargo build --locked -p layerfs-cli`; the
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

- Use the [build settings](#build-settings) everywhere, and build `base`
  with the same settings agents use.
- Optional: `[profile.dev] debug = 0` and `[profile.dev.package."*"] debug =
  false`, as quarry-v2 set, shrink every build further when no debugger is
  needed.
- Keep mount paths out of `RUSTFLAGS`: a flag that changes rebuilds everything
  (quarry-v2 finding F17).
- Build only the platforms a change touches. Linux-only code (FUSE,
  namespaces, overlay) compiles only on Linux; macOS-only code only on macOS.
- Memory: rustc takes 0.5–1.2 GB per crate; a `-j 4` build peaked near
  2.6 GiB. Four parallel builds in a 7.75 GiB VM were OOM-killed. Admit
  builds by the VM's free memory instead of a fixed count, and give `-j`
  about CPUs divided by the builds at once. In the #887 lab (2026-12-04),
  7.75 GiB and 8 CPUs with two `-j 4` builds at a time cost about 170 s of
  waiting per build (about 75 minutes for two agents in 2.5 hours); 16 GiB
  and 12 CPUs with four `-j 3` builds, each admitted while 2.7 GiB was free
  (an allowance, not a measured peak), waited about 1 s, and test-profile
  builds took 1.7–4.4 min as before.
- Build the targets agents use into `base` (the test-profile workspace
  libraries, or `cargo test --no-run` for the crates being worked on), so a
  task's first build adds only what its change touches.
- After a `branch merge`, commit an already mounted Workspace to see the
  new head, then build with the same warm target. New and content-changed
  files get the merge Commit's time. Unchanged files in that Commit keep their
  time so Cargo can reuse their outputs. A metadata-only fast-forward keeps
  the incoming snapshot's metadata.
- Publication also stamps content changes against the previous `main`, including
  a delayed Git-import Workspace Commit. With a runtime that predates either
  stamping rule, run `cargo clean -p` for the affected crates after that transition.
- For a warm target used with exports, pass `project export --build-against C`
  with the stored Commit or Layer that fed the target. Use the same source
  path and an absent or empty destination. A faithful export keeps its stored
  times and may require cleaning the affected crates.
- Throwaway verification output can go to Sandbox-local disk outside the
  mount (`CARGO_TARGET_DIR=/layerfs/home/<agent>-verify`): never committed,
  kept while the Sandbox lives, but not warm from `base`.

## Growth and reset

Per-task build Branches cost only until they are removed: content no other
Branch holds is reclaimed by `store compact <build>` after `branch remove`.
In their own Store that compaction needs only the build Workspaces
unmounted. When pieces' build Branches are not merged (S1 rebuilt once on
the task Branch), their builds stay reclaimable; merging them is possible too
([below](#two-agents-on-one-branch)) and keeps their bytes as history.

A refreshed `base` keeps every earlier build as Branch history, which
`store compact` cannot reclaim (it reclaims removed Branches only). To drop
old builds, rebuild into a new Branch name and remove the old one, or
recreate the build Store.

### Recurring builds

A build that runs again and again on the same paths (`main`'s test
baseline, a nightly) keeps its target warm in the Store, not in a mounted
Workspace:

1. Mount the job's target Branch (`--writeback`) at the same name every run.
2. Build, then commit the target once the build and lints are done, before
   the tests write into it.
3. Unmount with `--discard`: after the commit it drops only what the tests
   wrote; in a run that failed before its commit it drops the whole build,
   so the Branch keeps the last good one.
4. Every few runs (about ten), fork a new target Branch from `base`, remove
   the old one, and run `store compact` in a quiet window: each run's commit
   otherwise stays as history.

Measured on LayerFS's full test build (`cargo build --workspace --tests`,
2026-12-05): the target held 27.7 GB on the Sandbox's disk while it stayed
mounted between runs. Its first commit took 545 s and stored 5.2 GB in the
build Store, about 5× smaller. Unmounting freed the 27.7 GB.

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
The two-Store layout suits a repository kept in step with GitHub, where
build output should never enter the source history. The older
[Cargo rule](../../../../.agents/skills/layerfs-js-sdk/references/rules/cargo.md)
(1.1.0 era) describes the one-project layout.
