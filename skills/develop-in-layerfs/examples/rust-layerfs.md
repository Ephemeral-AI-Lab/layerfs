# Example: expensive build output (a Rust workspace)

Building is the slow part: a cold build takes many minutes and the test
target is tens of GB. The source lives in `<project>`; the build output
lives on a build Branch of a second project, `<project>-target`, in the
same Store, and stays warm from task to task. Add `--caller <caller>` to
every call.

**Contents:** [Setup answers](#setup-answers) · [Build in one tool call](#build-in-one-tool-call) · [Freshness](#freshness) · [Prune](#prune) · [Test tiers](#test-tiers) · [Pitfalls](#pitfalls) · [When the project is LayerFS](#when-the-project-is-layerfs)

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
names give the same paths, so cargo's records stay valid.

```bash
layerfs workspace mount --caller <caller> <project> <task> --sandbox <sandbox> --name <build>-src || exit
TGT=$(layerfs workspace mount --caller <caller> <project>-target <build> --sandbox <sandbox> --name <build>-target --writeback --json | jq -r .path) || exit
layerfs workspace exec --caller <caller> <sandbox>:<build>-src 'cargo test --locked -p <crate> <filter> > $HOME/<build>-src.log 2>&1; rc=$?; tail -40 $HOME/<build>-src.log; exit $rc' --env CARGO_TARGET_DIR="$TGT" --env CARGO_BUILD_JOBS=4
rc=$?
layerfs workspace unmount --caller <caller> <sandbox>:<build>-src --discard
layerfs workspace commit --caller <caller> <sandbox>:<build>-target -m '<task> build'    # after pruning, when the build is kept
layerfs workspace unmount --caller <caller> <sandbox>:<build>-target
exit $rc
```

- `--writeback` on the output mount only: one writer, regenerable bytes.
- A second mount of `<build>-target` in the same Sandbox is refused
  `Exists`: that keeps one writer per build Branch.
- `CARGO_BUILD_JOBS` from free memory: each rustc job takes 0.5–1.2 GB.

## Freshness

Before building on the reused target, touch every source path that differs
from the tree the target was last built from:

```bash
layerfs commit diff --caller <caller> <project> <task> --from <commit last built> --json | jq -r '.items[].path'
```

Pass those paths to `touch` inside the `exec`. Without it, cargo can take a
stale artifact as fresh after a merge.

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
| before delivery | `cargo clippy` over the changed crates, then the targets the change touches |
| after `main` moves | the full suite |

## Pitfalls

- `-p <crate>` can unify features differently from the workspace build and
  produce a cold variant; build and test with the workspace's own feature
  set.
- A new mount name or Sandbox gives a new path and a full rebuild.
- Never build into a target inside a macOS host mount: parallel rustc fails
  there (E0463).

## When the project is LayerFS

The runtime you use is older than the code you change.

- Test a change against a scratch home (`LAYERFS_ROOT=<scratch>`), a
  scratch Store and a throwaway project, never against the Store you work
  in.
- Stage a new runtime in its own folder; never replace the one other agents
  use.
- Read the repository's `AGENTS.md` first: its checks and rules come first.
