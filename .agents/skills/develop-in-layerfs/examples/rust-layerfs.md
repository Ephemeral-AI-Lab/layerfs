# Example: expensive build output (LayerFS in the lab)

> **Status:** Current general guide. Measured in the #887 lab and the
> build-lane work (#350, 2026-12-08/09): LayerFS itself, a Rust workspace,
> 2.0, a PostgreSQL Store, a macOS host and a Linux Sandbox. The numbers are
> observations, not limits.

**Contents:** [When](#when) · [The setup checklist](#the-setup-checklist-answered) · [A lane](#a-lane-a-slot-with-fixed-names) · [Freshness](#freshness) · [Prune by listing](#prune-by-listing) · [The inner loop](#the-inner-loop) · [Measured](#measured-one-narrow-task) · [Check](#check) · [Pitfalls](#pitfalls)

## When

Building is the slow part: a test target of about 28 GB and a cold build over
7 minutes. Dependencies are rebuildable; the output is what a task cannot
afford to lose.

## The setup checklist, answered

| Question | Answer |
| --- | --- |
| Slow part | build output: the test target is about 28 GB; a cold build takes over 7 minutes |
| Dependencies | a rebuildable cache, not project state: the package cache in the Sandbox's home (`cargo fetch --locked`: 373 MB, 13 s), rebuilt when a Sandbox is recreated; nothing is committed for dependencies |
| Build output | its own Branch, `<lane>-target`, continued from task to task; one Store by default, a separate build Store in the lab (`build/<repo>-target`) |
| Freshness | the tool compares file times, absolute paths and features |
| Platform | Linux in a Sandbox; macOS on a host mount |
| Never committed | test executables the next build will not reuse, caches of a different feature set |

The package cache in the Sandbox's home is rebuildable, not project state:
a recreated Sandbox fetches it again, and the profile commits nothing for
dependencies; only the target Branch is kept. The commands run in the
Sandbox (Linux); a host mount (macOS) runs the same commands when a check
needs that platform, under the same lane names.

## A lane: a slot with fixed names

A lane is a pool slot (`l1`…`l4`) that one task uses at a time:

| Piece | Name | Why |
| --- | --- | --- |
| source Workspace | `<lane>-src`, the task's Branch | one writer |
| output Workspace | `<lane>-target`, the target Branch | the same path and flags for every task keep the fingerprints valid |
| target Branch | continues from task to task | the build is kept, the test output is not |

```text
layerfs branch fork <store>/<repo> <task> main
layerfs workspace mount <store>/<repo> <task> --sandbox <sandbox> --name l1-src
layerfs workspace mount <build>/<repo>-target <lane-target> --sandbox <sandbox> --name l1-target
# build with the output path pointing into the target mount
layerfs workspace unmount <sandbox>:l1-src
layerfs workspace unmount <sandbox>:l1-target      # commit first when the build is kept
```

## Freshness

Before a build on the reused target, every path that differs from the tree
last fully built (`built_from`) is touched. A control run showed that without
it the tool took a stale artifact as fresh.

The tool's own decision of "last build" is a file's time, and a LayerFS
Commit does not keep an mtime-only change, so a manifest of those times is
written before the commit and restored at mount: **4 min 11 s became 1.2 s**
(#350, 2026-12-08).

## Prune by listing

The tool can list the executables the next run will use; delete the others
(the stale variants of a different feature set or crate). The first lane
freed 46.6 GB of 75, and keeping the current executables avoided relinking
every test binary on the next task (#350, 2026-12-08).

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

- **Save the output to a file** in the Workspace and read it with `file read`
  or `file grep`; never rerun a build to see more output.
- **Do not rerun an identical command** unless something changed (an edit, a
  merge, a remount) or you are taking a sample.
- **Start a long build once in the background** and wait for that run.

## Measured, one narrow task

| | Lane | Before (forked from the base) |
| --- | --- | --- |
| build | 1 min 06 s, one crate | — |
| tests | 158 s | — |
| commit | 9 s, +0.01 GB of Store | — |
| overlay | 6 GB | 25–30 GB |
| total | 4.6 min + 45 s lane end | about 10 min (19 with a commit) |

A deep change still took about 7.6 min (#350, 2026-12-08).

## Check

- `commit list` on the target Branch shows one commit per task, under the
  task's caller.
- A rebuild after a one-line edit touches only the changed crate.
- The task's source Branch has no target files in its diff.

## Pitfalls

- `-p <crate>` unifies features differently from the workspace build and
  makes a cold variant: use it only for a quick check whose feature set
  matches the build; build and test with the workspace's own feature set.
- A commit drops an mtime-only change, so the manifest step is needed until
  the Store keeps it.
- A new mount path or Workspace name invalidates fingerprints: keep the
  names fixed.
