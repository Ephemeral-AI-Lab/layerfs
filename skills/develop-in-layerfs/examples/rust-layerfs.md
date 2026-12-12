# Example: expensive build output (a Rust workspace)

Building is the slow part: a cold build takes many minutes and the test
target is tens of GB. The source lives in `<project>`; the build output
lives on a build Branch of a second project, `<project>-target`, in the
same Store, and stays warm from task to task. Add `--caller <caller>` to
every call.

**Contents:** [Setup answers](#setup-answers) · [Build in one tool call](#build-in-one-tool-call) · [Prune](#prune) · [Test tiers](#test-tiers) · [Share main's build](#share-mains-build) · [Pitfalls](#pitfalls) · [When the project is LayerFS](#when-the-project-is-layerfs)

## Setup answers

| Question | Answer |
| --- | --- |
| Slow part | building |
| Dependencies | the package cache in the Sandbox's `$HOME` (`cargo fetch --locked`); rebuilt when the Sandbox is recreated; nothing committed |
| Build output | `<project>-target`, one build Branch per builder (`<build>`), committed after pruning |
| Staleness | cargo compares file times, absolute paths, flags and features: fixed mount names and the freshness step |
| Machine and image | `docker`, image `rust:1-bookworm` |
| Never committed | test executables the next build will not reuse; output of another feature set |

Make the output project once: import a folder holding only a README as
`<project>-target`, then `layerfs branch fork <project>-target <build>
main`. Two builders at once each fork their own build Branch (from the
other's head to start warm).

## Build in one tool call

Two mounts named after the build Branch, never after the task: the same
names give the same paths, so cargo's records stay valid. The third call is
the [freshness step](../references/work.md#freshness), on every build:
`<built>` is the `source` in the build Branch's last Commit message
(`commit list <project>-target <build> --limit 1`); skip it only on a new
target.

```bash
SRC=$(layerfs workspace mount --caller <caller> <project> <task> --sandbox <sandbox> --name <build>-src --json --detail | jq -r .commit) || exit
TGT=$(layerfs workspace mount --caller <caller> <project>-target <build> --sandbox <sandbox> --name <build>-target --writeback --json | jq -r .path) || exit
layerfs commit diff --caller <caller> <project> "$SRC" --from <built> --limit 1000 --json | jq -r '.items[].path | ltrimstr("/")' \
  | layerfs workspace exec --caller <caller> <sandbox>:<build>-src 'xargs -r -d "\n" touch -c --' --stdin
layerfs workspace exec --caller <caller> <sandbox>:<build>-src 'cargo test --locked -p <crate> <filter> > $HOME/<build>-src.log 2>&1; rc=$?; tail -40 $HOME/<build>-src.log; exit $rc' --env CARGO_TARGET_DIR="$TGT" --env CARGO_BUILD_JOBS=4
rc=$?
layerfs workspace unmount --caller <caller> <sandbox>:<build>-src --discard    # never commit the touched source
layerfs workspace commit --caller <caller> <sandbox>:<build>-target -m "<task> build, source $SRC" || rc=$?    # after pruning, when the build is kept
layerfs workspace unmount --caller <caller> <sandbox>:<build>-target --discard
exit $rc
```

- `--writeback` on the output mount only: one writer, regenerable bytes.
- A second mount of `<build>-target` in the same Sandbox is refused
  `Exists`: that keeps one writer per build Branch.
- `CARGO_BUILD_JOBS` from free memory: each rustc job takes 0.5–1.2 GB.

## Prune

Before committing the target, keep what the next build reuses and delete
the rest: list the test executables cargo will run
(`cargo test --no-run --message-format=json`) and remove other executables
under `target/debug/deps` (stale variants of another feature set or crate).
Pruning this way once freed 46.6 GB of 75 GB (2026-12-08).

## Test tiers

| When | Run |
| --- | --- |
| after an edit | `cargo check -p <crate>` (`--tests` when test code changed), with the build's own feature set |
| after a change works | `cargo test --test <target> <filter>` |
| before delivery | `cargo clippy` over the changed crates, then the targets the change touches, as a [gate](../references/work.md#a-gate) |
| after `main` moves | the full suite, as a gate; its total (`2031/2031`) is the count later gates must reach |

## Share main's build

Optional, for several pieces on a large workspace. Taking `main` into a
task stamps every file `main` changed, so the task's own build recompiles
them. Merging the task onto `main` instead keeps `main`'s times, and only
the task's own changes recompile over a build of `main`.

1. After each publish, build `main`'s exact head under fixed names
   (`<project>-src`, `<project>-target`) and commit the target to one
   shared build Branch, with `--expected` (one writer); the message names
   the source Commit.
2. To take `main`, a piece merges its task onto it into a new Branch,
   `branch merge <project> main <task> --into <task>-tN --expected "$H"`,
   and works on there. It forks its build Branch from the shared one and
   mounts both under the same fixed names, in a Sandbox of its own.
3. The [freshness step](../references/work.md#freshness), with the shared
   build's source Commit as `<built>`, before every build: without it a
   release build once compiled nothing.

Measured on a 12-crate workspace (Quarry v4, 2026-12-12): 5 crates
recompiled instead of 12, debug build 51 s instead of 89 s, release no
gain; tests, corpus count and the release binary's hash matched a clean
build. It pays when the task's changes reach few crates and builds are
long; it costs a Sandbox per piece and a Branch per take.

## Pitfalls

- `-p <crate>` can unify features differently from the workspace build and
  produce a cold variant; build and test with the workspace's own feature
  set.
- A new mount name or Sandbox gives a new path and a full rebuild.
- Never build into a target inside a macOS host mount: parallel rustc fails
  there (E0463).

## When the project is LayerFS

The runtime you use is older than the code you change.

- Test a change against a scratch home (`LAYERFS_ROOT=$HOME/<task>/home`
  in the Sandbox), a scratch Store and a throwaway project, never against
  the Store you work in. Remove `$HOME/<task>` when done: `$HOME` is shared.
- Stage a new runtime in its own folder; never replace the one other agents
  use. Replacing the installed one is an [update](../references/update.md).
- On every build against a kept target, pass
  `--env LAYERFS_BUILD_COMMIT=<the source's git commit, 40 hex> --env
  LAYERFS_BUILD_DIRTY=false`. Without them the `layerfs-cli` build script
  watches `.git` and every tracked file; a fresh mount gives them new times,
  so `layerfs-cli` and every test that runs it recompile (74 s with no
  change, 2026-12-13). With them it reruns only when the values change. The
  binary then reports the commit you passed: never install or ship it.
- Read the repository's `AGENTS.md` first: its checks and rules come first.
