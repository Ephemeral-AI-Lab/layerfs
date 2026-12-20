# Example: expensive build output (a Rust workspace)

Building is the slow part: a cold build takes many minutes and the test
target is tens of GB. The source lives in `<project>`. The build output
lives in a second Store, `<build-store>`, as one build Branch `<build>` of
the project `<build-store>/<name>` (the source project's name: the Store
tells them apart): a build of `main`, saved once per
new `main`, that every task mounts warm and discards. Add
`--caller <caller>` to every call. Why this shape, with the measurements:
[Rust build shape](../experiments/rust-build-shape.md).

> **This is the decided shape for Rust: two Stores, and one stripped build
> of `main` with its test executables kept.** Propose it at setup without
> measuring the alternatives again. Measured on a 23-crate workspace
> (2026-12-13): a check with no change takes 5 s on a fresh mount (466 s
> with the test executables pruned, as long as a cold build), and each new
> `main` stores about 136 MB. The other shapes are under [Options](#options).

**Contents:** [Setup answers](#setup-answers) · [The main build](#the-main-build) · [A task's build](#a-tasks-build) · [Test tiers](#test-tiers) · [Save or discard](#save-or-discard) · [Take newer main](#take-newer-main) · [Options](#options) · [Pitfalls](#pitfalls) · [When the project is LayerFS](#when-the-project-is-layerfs)

## Setup answers

| Question | Answer |
| --- | --- |
| Slow part | building |
| Stores | two: `<store>` for the source, `<build-store>` for build output ([setup](../references/setup.md#1-decide)) |
| Dependencies | the package cache in the Sandbox's `$HOME` (`cargo fetch --locked`); rebuilt when the Sandbox is recreated; nothing committed |
| Build output | `<build-store>/<name>`, Branch `<build>`: one build of `main`, one writer |
| Build profile | stripped, in the project's `Cargo.toml`: `debug = false` and `strip = "debuginfo"` under `[profile.dev]` and `[profile.test]` (LayerFS's own since #1344). A project that keeps debug info in its manifest: pass `--env CARGO_PROFILE_DEV_DEBUG=0 --env CARGO_PROFILE_TEST_DEBUG=0 --env CARGO_PROFILE_DEV_STRIP=debuginfo --env CARGO_PROFILE_TEST_STRIP=debuginfo` on every build against `<build-store>` (`<the build profile>` below) |
| Staleness | cargo compares file times, absolute paths, flags and features: fixed mount names, the freshness step, and the same commands every time |
| Machine and image | `docker`, image `rust:1-bookworm`; add `clippy` and `rustfmt` to the Sandbox's home when the image lacks them |
| Never committed | `incremental/`; test executables of another variant; output of another profile or feature set |

The stripped profile drops debug info, most of every test executable
(193 MB → 82 MB for one), and keeps symbol names: a backtrace shows
functions, not file:line; a panic message still shows its own. When a full
backtrace is needed, build that one test with debug on in a throwaway mount.
Put the profile in the manifest when you can: every builder then makes the
same variant, and a forgotten `--env` cannot add a second copy of every
crate.

## The main build

Once each time `main` moves (a publish, or a sync from upstream), by one writer. Mount `main`'s head through a
plumbing Branch, under fixed names, and build exactly the commands the
checks will run:

```bash
H=$(layerfs branch get --caller <caller> <project> main --json | jq -r .commit)
M=<build>-main-${H:0:12}      # a removed Branch name stays taken: one name per main head
layerfs branch fork --caller <caller> <project> "$M" main --at "$H" || exit
SRC=$(layerfs workspace mount --caller <caller> <project> "$M" --sandbox <sandbox> --name <build>-src --json --detail | jq -r .commit) || exit
TGT=$(layerfs workspace mount --caller <caller> <build-store>/<name> <build> --sandbox <sandbox> --name <build>-target --writeback --json | jq -r .path) || exit
layerfs commit diff --caller <caller> <project> "$SRC" --from <built> --limit 1000 --json | jq -r '.items[].path | ltrimstr("/")' \
  | layerfs workspace exec --caller <caller> <sandbox>:<build>-src 'xargs -r -d "\n" touch -c --' --stdin
layerfs workspace exec --caller <caller> <sandbox>:<build>-src '
  cargo test --locked --workspace --tests --no-run &&
  cargo clippy --locked --keep-going --workspace --all-targets -- -D warnings
  rc=$?; rm -rf $CARGO_TARGET_DIR/debug/incremental; exit $rc' --env CARGO_TARGET_DIR="$TGT" <the build profile> --env CARGO_BUILD_JOBS=4
rc=$?
layerfs workspace unmount --caller <caller> <sandbox>:<build>-src --discard
if [ $rc -ne 0 ]; then     # never save a build you did not see pass
  layerfs workspace unmount --caller <caller> <sandbox>:<build>-target --discard
  layerfs branch remove --caller <caller> <project> "$M"
  exit $rc
fi
# prune old variants (below), then:
layerfs workspace commit --caller <caller> <sandbox>:<build>-target -m "main build, source $SRC" || exit
layerfs workspace unmount --caller <caller> <sandbox>:<build>-target --discard
layerfs branch remove --caller <caller> <project> "$M"
```

- `<built>` is the `source` in `<build>`'s last Commit message; skip the
  freshness step only on a new target.
- The exit code is the build's, not the cleanup's: a failed build or a
  failed clippy saves nothing, and `<build>` keeps the last good build.
- The plumbing Branch is named after `main`'s head because a removed name
  stays taken until the Store is compacted: a fixed `<build>-main` works
  once.
- Clippy's flags are the gate's: a different flag rechecks every crate.
- **Prune old variants before the commit:** keep the executables
  `cargo test --locked --workspace --tests --no-run --message-format=json`
  lists, and the program binaries; remove other executables under
  `target/debug/deps`. This removed 8.8 GB once (2026-12-13).
- The first save of a large workspace stores GBs (1.7 GB for a 5.9 GB
  target); later saves deduplicate against it (136 MB for a one-crate
  change).
- `CARGO_BUILD_JOBS` from free memory: each rustc job takes 0.5–1.2 GB.

## A task's build

Every check mounts the main build warm and discards it: a task never saves
build output.

```bash
SRC=$(layerfs workspace mount --caller <caller> <project> <task> --sandbox <sandbox> --name <build>-src --json --detail | jq -r .commit) || exit
TGT=$(layerfs workspace mount --caller <caller> <build-store>/<name> <build> --sandbox <sandbox> --name <build>-target --writeback --json | jq -r .path) || exit
layerfs commit diff --caller <caller> <project> "$SRC" --from <built> --limit 1000 --json | jq -r '.items[].path | ltrimstr("/")' \
  | layerfs workspace exec --caller <caller> <sandbox>:<build>-src 'xargs -r -d "\n" touch -c --' --stdin
layerfs workspace exec --caller <caller> <sandbox>:<build>-src '<a test tier> > $HOME/<task>.log 2>&1; rc=$?; tail -40 $HOME/<task>.log; exit $rc' --env CARGO_TARGET_DIR="$TGT" <the build profile> --env CARGO_BUILD_JOBS=4
rc=$?
layerfs workspace unmount --caller <caller> <sandbox>:<build>-src --discard
layerfs workspace unmount --caller <caller> <sandbox>:<build>-target --discard
exit $rc
```

- Same mount names as the main build: the same paths keep cargo's records
  valid. A Workspace's path follows its name alone, the same in every
  Sandbox, so one Sandbox holds one `<build>-target` at a time: a second
  mount is refused `Exists`. Two agents that build at the same time each
  use their own Sandbox, with the same names, and both stay warm
  ([several agents](multi-agent.md#the-leads-instructions-to-each-piece)).
- With no change since the main build, the test build compiles nothing
  (5 s on a fresh mount, 2026-12-13).

## Test tiers

Never narrow the build: build the way the main build did and narrow what
runs.

| When | Run |
| --- | --- |
| after an edit | `cargo test --locked --workspace --tests --no-run` |
| after a change works | the one test executable, directly: `$CARGO_TARGET_DIR/debug/deps/<target>-<hash> <filter>` (the `--no-run` output names it) |
| before delivery | clippy with the gate's flags, then the targets the change touches, as a [gate](../references/work.md#a-gate) |
| after `main` moves | the full suite, as a gate; its total is the count later gates must reach; then the main build |

`cargo test --workspace --tests -- <filter>` starts every test executable;
on a fresh mount each one is read from the Store the first time: 274
executables took 163 s with a filter that matched nothing, 10 s once they
were local.

## Save or discard

| Mount | At unmount | Why |
| --- | --- | --- |
| a task's source and build mounts | discard | edits are already Commits (`file` calls); the rest is build side effects and touched times |
| the main build's target | save, after pruning | every task mounts it; one writer, the source named in the message |
| a failed or interrupted build | discard | never save a build you did not see succeed |
| a build with other settings (debug on, `--release`, other features) | discard | it would add a second variant of every crate |
| a formatter or generator whose output belongs in the source | save the source, from a fresh mount with no freshness step | its output is a real change; touched times are not |

A long task whose changes reach low crates may fork its own build Branch
from `<build>`, save to it between rounds as its only writer, and remove it
when the task is delivered.

## Take newer main

Taking `main` into a task stamps every file `main` changed, so the task's
build recompiles them. Merging the task onto `main` instead keeps `main`'s
times: `branch merge <project> main <task> --into <task>-tN --expected "$H"`,
then work on `<task>-tN` over the main build, with the freshness step
([Share main's build](../experiments/share-main-build.md)).

## Options

| Option | Keeps | When |
| --- | --- | --- |
| **Main build, stripped, test executables kept** (above) | 5.9 GB per build; warm checks | the default |
| Test executables pruned too | 1.4 GB per build | storage matters more than check speed: every fresh check recompiles every test crate (466 s, as long as a cold build) |
| Unstripped | 22 GB of test executables | not used: three quarters is debug info no check reads |

## Pitfalls

- **Anything that narrows or changes the build makes a different build**
  and recompiles: `-p <crate>` (131 crates), `--test <target>` (127),
  `cargo build --tests` against `cargo test --no-run` (5 s against 435 s
  on the same mount), clippy with other flags. Use the main build's
  commands only.
- **`cargo build` and `cargo test` overwrite each other's program
  binaries** in one target: after a `cargo test` build, a plain
  `cargo build --workspace` recompiled two crates (54 s). Checks use
  `cargo test` only.
- **A change in a low crate is slow with any shape:** recompiling the crates
  above it dominates (412 s for one in a 23-crate workspace).
- A new mount name gives a new path and a full rebuild. The same name in
  another Sandbox keeps the path, and the build stays warm.
- Never build into a target inside a macOS host mount: parallel rustc fails
  there (E0463).

## When the project is LayerFS

The runtime you use is older than the code you change.

- Test a change against a scratch home (`LAYERFS_ROOT=$HOME/<task>/home`
  in the Sandbox), a scratch Store and a throwaway project, never against
  the Store you work in. Remove `$HOME/<task>` when done: `$HOME` is shared.
- Run tests with `TMPDIR=$HOME/tmp` (make it first): a Sandbox's `/tmp` is
  tmpfs, and a test that creates a SQLite Store there is refused
  (`Unsupported`).
- Stage a new runtime in its own folder; never replace the one other agents
  use. Replacing the installed one is an [update](../references/update.md).
- On every build against a kept target, pass
  `--env LAYERFS_BUILD_COMMIT=<the source's git commit, 40 hex> --env
  LAYERFS_BUILD_DIRTY=false`. Without them the `layerfs-cli` build script
  watches `.git` and every tracked file by absolute path, and the path
  includes the mount name: under another name every watched path looks
  missing, so `layerfs-cli` and every test that runs it recompile (74–98 s
  with no change, 2026-12-13). The fixed mount names prevent it (5 s); the
  variables keep it from happening when a name slips, since the script then
  reruns only when their values change. The binary reports the commit you
  passed: never install or ship it.
- Read the repository's `AGENTS.md` first: its checks and rules come first.
