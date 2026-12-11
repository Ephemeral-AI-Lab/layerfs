# Example: expensive build output (LayerFS in the lab)

> **Status:** Current general guide. Measured in the #887 lab and the
> build-lane work (#350, 2026-12-08/09): LayerFS itself, a Rust workspace,
> 2.0, a PostgreSQL Store, a macOS host and a Linux Sandbox. The numbers are
> observations, not limits. The lab ran this through a pool of four "lanes"
> with a script; the script was retired on 2026-12-10, and what follows is
> the pattern without the pool.

**Contents:** [When](#when) · [The setup checklist](#the-setup-checklist-answered) · [Fixed names](#a-build-branch-with-fixed-names) · [Freshness](#freshness) · [Prune by listing](#prune-by-listing) · [The inner loop](#the-inner-loop) · [Measured](#measured-one-narrow-task) · [Check](#check) · [Pitfalls](#pitfalls)

## When

Building is the slow part: a test target of about 28 GB and a cold build over
7 minutes. Dependencies are rebuildable; the output is what a task cannot
afford to lose.

## The setup checklist, answered

| Question | Answer |
| --- | --- |
| Slow part | build output: the test target is about 28 GB; a cold build takes over 7 minutes |
| Dependencies | a rebuildable cache, not project state: the package cache in the Sandbox's home (`cargo fetch --locked`: 373 MB, 13 s), rebuilt when a Sandbox is recreated; nothing is committed for dependencies |
| Build output | a project of its own, `<repo>-target`, with one build Branch per concurrent builder, continued from task to task; in the same Store by default, a separate build Store in the lab (`build/<repo>-target`) |
| Freshness | the tool compares file times, absolute paths and features |
| Platform | Linux in a Docker Sandbox; a macOS host mount only for a check that needs macOS |
| Never committed | test executables the next build will not reuse, caches of a different feature set |

The package cache in the Sandbox's home is rebuildable, not project state:
a recreated Sandbox fetches it again, and the profile commits nothing for
dependencies; only the build Branch is kept. The commands run in the
Sandbox (Linux). When a check needs macOS, a host mount of the source runs
it, but the lab kept that target in a local folder outside the mount: a
target inside a macOS host mount failed with E0463 under parallel rustc
(2026-12-09).

## A build Branch with fixed names

A build Branch of `<repo>-target` belongs to one builder at a time, and its
two Workspaces are named after it, never after the task or the session:

| Piece | Name | Why |
| --- | --- | --- |
| source Workspace | `<build>-src`, the task's Branch | the same source path for every task |
| output Workspace | `<build>-target`, the build Branch | the same output path and flags keep the fingerprints valid |
| build Branch | continues from task to task | the build is kept, the test output is not |

```text
layerfs branch fork <store>/<repo> <task> main
layerfs workspace mount <store>/<repo> <task> --sandbox <sandbox> --name <build>-src
layerfs workspace mount <store>/<repo>-target <build> --sandbox <sandbox> --name <build>-target --writeback
# build with the output path pointing into the target mount
layerfs workspace unmount <sandbox>:<build>-src --discard
layerfs workspace commit <sandbox>:<build>-target -m '<task> build'    # only when the build is kept
layerfs workspace unmount <sandbox>:<build>-target
```

`--writeback` on the output mount only: it has one writer and its bytes are
regenerable; the source mount stays without it.

Several agents building at once each take their own build Branch (fork one
from another's head to start warm); a name already mounted in the Sandbox
is refused `Exists`, which is what keeps one writer per build Branch.
How many build at once is the agents' call from the free memory
([setup budgets](../references/setup.md#6-budgets)), not a
fixed pool.

## Freshness

Before a build on the reused target, every path that differs from the tree
last fully built (`built_from`) is touched. A control run showed that without
it the tool took a stale artifact as fresh.

The tool's own decision of "last build" is a file's time. Before
layerfs-project#387 a LayerFS Commit did not keep an mtime-only change, so a
manifest of those times was written before the commit and restored at mount:
**4 min 11 s became 1.2 s** (#350, 2026-12-08). A Commit now keeps those
times and no manifest is needed.

## Prune by listing

The tool can list the executables the next run will use; delete the others
(the stale variants of a different feature set or crate). The first build
Branch pruned this way freed 46.6 GB of 75, and keeping the current
executables avoided relinking every test binary on the next task (#350,
2026-12-08).

## The inner loop

| When | Run | How often |
| --- | --- | --- |
| after an edit | `cargo check -p <crate>` (`--tests` when test code changed), only when its feature set matches the build | many times, seconds each |
| after a change works | `cargo test --test <target> <filter>` with the workspace's own feature set | a few times |
| before delivery | `cargo clippy` once over the changed crates, then the targets the change names | once |
| per landing | the full suite, batched | once per new `main` |

Measured over 36 sessions in four days to 2026-12-05 (#350): 28 checks
against 225 test-binary builds; 6–15% of test builds failed to compile at
200–480 s when cold; about 45% of compile calls had no edit since the
previous one (an upper bound); roughly 17 h of compiler time in total.

Rules:

- **Save the output to a log** in the Sandbox (outside the source tree) and
  read it with another `workspace exec`; never rerun a build to see more
  output.
- **Do not rerun an identical command** unless something changed (an edit, a
  merge, a remount) or you are taking a sample.
- **Start a long build once in the background** and wait for that run.

## Measured, one narrow task

| | Warm build Branch | Before (forked from the base) |
| --- | --- | --- |
| build | 1 min 06 s, one crate | — |
| tests | 158 s | — |
| commit | 9 s, +0.01 GB of Store | — |
| overlay | 6 GB | 25–30 GB |
| total | 4.6 min + 45 s to prune and commit | about 10 min (19 with a commit) |

A deep change still took about 7.6 min (#350, 2026-12-08).

## Check

- `commit list` on the build Branch shows one commit per task, under the
  task's caller.
- A rebuild after a one-line edit touches only the changed crate.
- The task's source Branch has no target files in its diff.

## Pitfalls

- `-p <crate>` unifies features differently from the workspace build and
  makes a cold variant: use it only for a quick check whose feature set
  matches the build; build and test with the workspace's own feature set.
- With a `layerfs` older than layerfs-project#387 a commit drops an
  mtime-only change, so the manifest step is needed there.
- A new mount path or Workspace name invalidates fingerprints: keep the
  names fixed.
