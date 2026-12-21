# Example: expensive build output (a Rust workspace)

Building is the slow part: a cold build takes many minutes and the test
target is tens of GB. The source lives in `<project>`. The build output
lives in a second Store, `<build-store>`, as one build Branch `<build>` of
the project `<build-store>/<name>` (the source project's name: the Store
tells them apart): a build of `main`, saved after `main` moves (at most
once a day on a busy project), that every task mounts warm, keeps mounted
from its first build to its last, and discards. Add
`--caller <caller>` to every call. Why this shape, with the measurements:
[Rust build shape](../experiments/rust-build-shape.md).

> **This is the decided shape for Rust: two Stores, and one stripped build
> of `main` with its test executables kept.** Propose it at setup without
> measuring the alternatives again. Measured on a 23-crate workspace
> (2026-12-13): a check with no change takes 5 s on a fresh mount (466 s
> with the test executables pruned, as long as a cold build); a Save stored
> 136 MB after a one-crate change (2026-12-13) and 0.47–0.97 GB after 11
> hours to four days of `main` (2026-12-17). The other shapes are under
> [Options](#options).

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
| Build env | the `--env` lines the project's build needs on every build against `<build-store>` (`<the project's build env>` below): none for most projects; LayerFS: [below](#when-the-project-is-layerfs) |
| Never committed | `incremental/`; test executables of another variant; output of another profile or feature set |

The stripped profile drops debug info, most of every test executable
(193 MB → 82 MB for one), and keeps symbol names: a backtrace shows
functions, not file:line; a panic message still shows its own. When a full
backtrace is needed, build that one test with debug on in a throwaway mount.
Put the profile in the manifest when you can: every builder then makes the
same variant, and a forgotten `--env` cannot add a second copy of every
crate.

## The main build

After `main` moves (a publish, or a sync from upstream), by one writer, at
most once a day: on a busy project, build and save the latest `main` once a
day, not after every merge. Most merges reach a low crate, and a low crate
relinks nearly every test executable: 29 of 55 merges, over half, would
each have rewritten at least 75% of them, and a day of merges about 97%
(estimated from the crate graph); one measured 11-hour `main` move rewrote
96%. A Save after every merge would repeat most of that work each time
([Save cadence](../experiments/build-save-reuse.md)). Mount `main`'s head
through a plumbing Branch, under fixed names, and build exactly the
commands the checks will run:


```bash
set -o pipefail
D='if .next_cursor then error("over 1000 paths: page or clean") else .items[].path | ltrimstr("/") end'
H=$(layerfs branch get --caller <caller> <project> main --json | jq -er .commit) || exit
M=<build>-main-${H:0:12}-$(date +%s)
MS= MT=
give_up() {
  [ -n "$MS" ] && layerfs workspace unmount --caller <caller> <sandbox>:<build>-src --discard
  [ -n "$MT" ] && layerfs workspace unmount --caller <caller> <sandbox>:<build>-target --discard
  layerfs branch remove --caller <caller> <project> "$M"
  exit "${1:-1}"
}
layerfs branch fork --caller <caller> <project> "$M" main --at "$H" || exit
SRC=$(layerfs workspace mount --caller <caller> <project> "$M" --sandbox <sandbox> --name <build>-src --json --detail | jq -er .commit) || give_up
MS=1
TGT=$(layerfs workspace mount --caller <caller> <build-store>/<name> <build> --sandbox <sandbox> --name <build>-target --writeback --json | jq -er .path) || give_up
MT=1
layerfs commit diff --caller <caller> <project> "$SRC" --from <built> --limit 1000 --json | jq -r "$D" \
  | layerfs workspace exec --caller <caller> <sandbox>:<build>-src 'xargs -r -d "\n" touch -c --' --stdin || give_up
layerfs workspace exec --caller <caller> <sandbox>:<build>-src '
  cargo test --locked --workspace --tests --no-run &&
  cargo clippy --locked --keep-going --workspace --all-targets -- -D warnings
  rc=$?; rm -rf $CARGO_TARGET_DIR/debug/incremental; exit $rc' --env CARGO_TARGET_DIR="$TGT" <the build profile> <the project's build env> --env CARGO_BUILD_JOBS=<jobs>
rc=$?
layerfs workspace unmount --caller <caller> <sandbox>:<build>-src --discard
MS=
[ $rc -eq 0 ] || give_up $rc
# prune old variants (below), then:
layerfs workspace commit --caller <caller> <sandbox>:<build>-target -m "main build, source $SRC" || give_up
layerfs workspace unmount --caller <caller> <sandbox>:<build>-target --discard
layerfs branch remove --caller <caller> <project> "$M"
```

- `<built>` is the `source` in `<build>`'s last Commit message; skip the
  freshness step only on a new target.
- `set -o pipefail` and `jq -e`: a failed call, or a diff of more than 1000
  paths, stops the block before it builds. Past 1000 paths, page with
  `--cursor` or clean the target.
- `give_up` unmounts only what this block mounted (`MS`, `MT`: a mount
  refused `Exists` belongs to someone else) and removes the plumbing
  Branch. After a failed build or clippy it exits with the build's code and
  saves nothing: never save a build you did not see pass, and `<build>`
  keeps the last good build. A refused `workspace commit` also gives up.
- The plumbing Branch is named after `main`'s head and the time: a removed
  name stays taken until the Store is compacted, so a retry after a failed
  build needs a new name.
- Clippy's flags are the gate's: a different flag rechecks every crate.
- **Prune old variants before the commit:** keep the executables
  `cargo test --locked --workspace --tests --no-run --message-format=json`
  lists, and the program binaries; remove other executables under
  `target/debug/deps`. This removed 8.8 GB once (2026-12-13).
- The first save of a large workspace stores GBs (1.7 GB for a 5.9 GB
  target, 2026-12-13); later saves deduplicate against it (136 MB for a
  one-crate change, 2026-12-13). After `main` moved, a Save stored 465 MB
  (11 hours of merges) and 972 MB (four days), and took 659 s and 522 s
  (2026-12-17): Save time did not follow the bytes stored.
- A Save writes only changed files, and about 95% of what it writes is test
  executables: they are 84% of the build (278 of them, 4.49 GB, 16.2 MB
  each on average, 2026-12-17), and a change in a low crate relinks nearly
  all. Third-party output and build scripts were not rewritten.
- 10 of 55 merges would rewrite no saved test executable (estimated): when
  nothing a build reads changed since `<built>` (documentation only, say),
  skip the Save.
- Each test executable carries its own copy of the shared dependency code:
  fewer, larger test binaries would make every Save smaller (an estimate,
  not measured).
- `<jobs>`: `CARGO_BUILD_JOBS` from free memory, each rustc job taking
  0.5–1.2 GB.

## A task's build

A task mounts the main build at its first build, keeps that one mount
through every round, and unmounts it `--discard` once, when the task is
done. A task never saves build output, not even between rounds: no other
task mounts it.

What the kept mount saves: output already read from the Store stays in the
Sandbox, and rustc's `incremental/` carries into the next round (an edit in
the top crate: 55 s warm, 38 s with `incremental/` kept, 2026-12-13). It
does not save rebuilds: every round touches the task's changed files again,
so a task that changed a low crate rebuilds those crates and relinks their
test executables every round.

What it costs: the target pins its Sandbox and, for a task that reaches low
crates, up to about 8–11 GB of the machine's disk for the task's life
(estimated): the files the task rewrote, up to about 4.7 GB for LayerFS
(estimated from Save rewrite bytes; the overlay after several rounds was
not measured), and `incremental/` (3.5–6.4 GB measured, 2026-12-13). Check
`disk_free_bytes` in `machine stats <machine>` before keeping several; a
task idle for a long time may discard its target and pay one first round
later.

```bash
# first round, and whenever a round says so: mount the main build, record the task's state in it
set -o pipefail
T=$(layerfs workspace mount --caller <caller> <build-store>/<name> <build> --sandbox <sandbox> --name <build>-target --writeback --json --detail | jq -er .commit) || exit
BUILT=$(layerfs commit get --caller <caller> <build-store>/<name> "$T" --json | jq -er '.message | capture("source (?<s>[0-9a-f]+)").s') \
  || { layerfs workspace unmount --caller <caller> <sandbox>:<build>-target --discard; exit 1; }
layerfs workspace exec --caller <caller> <sandbox>:<build>-target "mkdir -p .layerfs-task \$HOME/tmp && echo <task> > .layerfs-task/task && echo $BUILT > .layerfs-task/built && : > .layerfs-task/rounds" \
  || { layerfs workspace unmount --caller <caller> <sandbox>:<build>-target --discard; exit 1; }
```

```bash
# every round: mount the source, touch what the kept output may hold stale, build, unmount the source
set -o pipefail
D='if .next_cursor then error("over 1000 paths: page or clean") else .items[].path | ltrimstr("/") end'
TGT=/layerfs/workspaces/<build>-target
FROMS=$(layerfs workspace exec --caller <caller> <sandbox>:<build>-target '[ "$(cat .layerfs-task/task 2>/dev/null)" = <task> ] && cat .layerfs-task/built .layerfs-task/rounds') \
  || { echo 'no state of <task> in <build>-target: run the first-round block'; exit 97; }
SRC=$(layerfs workspace mount --caller <caller> <project> <task> --sandbox <sandbox> --name <build>-src --json --detail | jq -er .commit) || exit
L=$(printf '%s\n' "$FROMS" | sort -u | while read -r F; do
      layerfs commit diff --caller <caller> <project> "$SRC" --from "$F" --limit 1000 --json | jq -r "$D" || exit
    done | sort -u) &&
printf '%s' "$L" | layerfs workspace exec --caller <caller> <sandbox>:<build>-src 'xargs -r -d "\n" touch -c --' --stdin &&
layerfs workspace exec --caller <caller> <sandbox>:<build>-target "echo $SRC >> .layerfs-task/rounds" &&
layerfs workspace exec --caller <caller> <sandbox>:<build>-src '[ "$(cat "$CARGO_TARGET_DIR/.layerfs-task/task" 2>/dev/null)" = <task> ] || { echo "no state of <task> in the target: run the first-round block"; exit 97; }
  <a test tier> > $HOME/<task>.log 2>&1; rc=$?; tail -40 $HOME/<task>.log; exit $rc' --env CARGO_TARGET_DIR="$TGT" <the build profile> <the project's build env> --env CARGO_BUILD_JOBS=<jobs>
rc=$?
layerfs workspace unmount --caller <caller> <sandbox>:<build>-src --discard
exit $rc
```

```bash
# once, when the task is done (delivered or given up): your files in $HOME, then the mount and the state in it
if layerfs workspace exec --caller <caller> <sandbox>:<build>-target '[ "$(cat .layerfs-task/task 2>/dev/null)" = <task> ] && rm -rf $HOME/<task> $HOME/<task>.log'; then
  layerfs workspace unmount --caller <caller> <sandbox>:<build>-target --discard
else
  echo 'no state of <task> in <build>-target: not your mount, or gone; leave it'
  exit 1
fi
```

- `TGT` is the target's path: a Workspace's path follows its name alone.
- The done block exits 1 when it leaves the mount. If the target mount is
  gone (a machine restart), remove `$HOME/<task>` and `$HOME/<task>.log`
  with an `exec` in any Workspace of yours in that Sandbox.
- The task state lives in the mount, in `.layerfs-task/`: `task`, the
  task's name; `built`, the source of the build this mount came from, read
  from the mounted Commit's message, not `<build>`'s current head (a newer
  main build saved during the task does not change what this mount holds);
  and `rounds`, each round's source. It never reaches a Save: tasks never
  save, and the main build mounts `<build>` fresh.
- The round and the done block act only when `task` names your task. A
  fresh mount, another task's mount, or a lost one (a machine restart
  closes every mount) stops the round with exit 97: run the first-round
  block again; that round is as slow as the first. If the first-round
  block is refused `Exists`, the Sandbox already holds a `<build>-target`:
  another task's (build in another Sandbox), or one left by your task's
  ended session, which holds only build output: discard it
  ([resume a task](../references/work.md#resume-a-task)).
- Each round touches every path that differs from `<built>` or from any
  earlier round's source. The diff lists time-only changes too
  (`"change": "mtime"`), and the filter keeps them: a file that `file`
  calls change back to `<built>`'s bytes still has a new time, so the diff
  from `<built>` already lists it. The diffs from earlier rounds catch a
  file a merge restored to `<built>`'s bytes and time (not reproduced; after
  [taking newer main](#take-newer-main), a merge gives a same-bytes file the
  destination's time), whose output in the kept target was built from the
  task's version ([freshness](../references/work.md#freshness)).
- Every file the task ever changed is touched, so its crates rebuild every
  round, even a round with no edit: a one-line change in `layerfs-cli` cost
  87 s in the round that made it and 88 s again in a later round with no
  edit (end-to-end test, 2026-12-21, one sample each). That is the accepted
  cost of correctness: touching only what changed since the last round
  would need to track which commands of which round succeeded; without
  that, a failed round or output only some rounds build (clippy) would go
  stale.
- The source mount is new every round: a mount sees the task's new Commits
  only when mounted again, and a touched source is never committed. An
  interrupted round (a cancelled call, a closed tool call) can leave
  `<build>-src` mounted: unmount it `--discard` before the next round.
- `set -o pipefail`, `jq -e` and the `&&` chain: a failed call, or a diff of
  more than 1000 paths, stops the round before it builds, and the source
  is still unmounted.
- Run each block as one script or tool call (`bash -c`, a file, an agent's
  Bash tool). In an interactive zsh, run `setopt interactive_comments`
  first; `exit` in a block ends an interactive shell.
- After [taking newer main](#take-newer-main), the round block mounts
  `<task>-tN` in place of `<task>` in its `workspace mount` line only;
  `<task>` stays the name in the state, the log and `$HOME/<task>/`. The
  state stays valid, and the union touches what newer `main` changed. If a
  main build that covers the `main` you took has since been saved to
  `<build>` (its last Commit message names that `main` head or a later
  one), unmount `<build>-target --discard` (its state names your task),
  then run the first-round block: that build has newer `main` built.
- One Sandbox holds one `<build>-target` at a time (a second mount is
  refused `Exists`), and a Sandbox holding a task's `<build>-target` is
  that task's until it discards it. The main-build writer and each task
  that builds at the same time use their own Sandbox, with the same mount
  names; all stay warm
  ([several agents](multi-agent.md#the-leads-instructions-to-each-piece)).
- Same mount names as the main build: the same paths keep cargo's records
  valid. A Workspace's path follows its name alone, the same in every
  Sandbox.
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
| after `main` moves | the full suite, as a gate; its total is the count later gates must reach; then the main build, when one is due (at most once a day) |

`cargo test --workspace --tests -- <filter>` starts every test executable;
on a fresh mount each one is read from the Store the first time: 274
executables took 163 s with a filter that matched nothing, 10 s once they
were local.

## Save or discard

| Mount | At unmount | Why |
| --- | --- | --- |
| a task's source mount | discard, every round | edits are already Commits (`file` calls); the rest is touched times |
| a task's build mount (`<build>-target`) | discard, once, after the last round | kept mounted between rounds instead of saved: no other task mounts it, and a Save of a task that reached a low crate rewrites GBs of test executables each round |
| the main build's target | save, after pruning, at most once a day | every task mounts it; one writer, the source named in the message |
| a failed or interrupted build | discard | never save a build you did not see succeed |
| a build with other settings (debug on, `--release`, other features) | discard | it would add a second variant of every crate |
| a formatter or generator whose output belongs in the source | save the source, from a fresh mount with no freshness step | its output is a real change; touched times are not |

A task never saves its build, not even a long task whose changes reach low
crates: it keeps `<build>-target` mounted from its first round to its last
([A task's build](#a-tasks-build)). Four task-build Saves once stored
2.7 GB that no other task mounted (2026-12-14 and 15).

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
| Main build saved after every merge | one Save per merge; a `main` Save after 11 hours to four days of merges took 8.7–11 min and stored 0.47–0.97 GB (2026-12-17) | not used on a busy project: over half the merges (29 of 55) would each rewrite at least 75% of the saved test executables (estimated) |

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
- `<the project's build env>` for LayerFS: `--env
  CARGO_HOME=/layerfs/home/.cargo --env LAYERFS_BUILD_COMMIT=<commit>
  --env LAYERFS_BUILD_DIRTY=false --env TMPDIR=/layerfs/home/tmp` (the
  Sandbox's `$HOME` is `/layerfs/home`; the first-round block makes
  `tmp`). Write the Sandbox's paths out: `--env TMPDIR=$HOME/tmp` typed on
  this computer expands this computer's `$HOME`. `<commit>` is the
  upstream git commit `main` was synced from, 40 hex: the same value the
  main build used. Another value reruns the `layerfs-cli` build script.
  Without the two `LAYERFS_BUILD_*` variables that script watches `.git`
  and every tracked file by absolute path, and the path includes the mount
  name: under another name every watched path looks missing, so
  `layerfs-cli` and every test that runs it recompile (74–98 s with no
  change, 2026-12-13). The fixed mount names prevent it (5 s); the
  variables keep it from happening when a name slips. The binary reports
  the commit you passed: never install or ship it.
- `<jobs>` for LayerFS, by the rule above on its `docker` machine: 6, or 8
  when nothing else builds (owner, 2026-12-17).
- A source before upstream 7d910ecd (#1344) keeps debug info in its
  manifest: pass the four `CARGO_PROFILE_*` flags (`<the build profile>`,
  [Setup answers](#setup-answers)). Without them a round on such a source
  recompiled every third-party crate (end-to-end test, 2026-12-21).
- Stage a new runtime in its own folder; never replace the one other agents
  use. Replacing the installed one is an [update](../references/update.md).
- Read the repository's `AGENTS.md` first: its checks and rules come first.
