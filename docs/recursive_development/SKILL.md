---
name: layerfs-recursive-development
description: Use when developing a code project inside LayerFS (recursive development, including LayerFS itself): a host agent that works through the `layerfs` command, Branches as worktrees, file calls for source, Sandboxes for builds and tests, and build output, dependencies and caches kept in the Store. Activates on choosing a project layout for Rust or Node, work on LayerFS, dsh-layerfs or both, splitting a task between several agents, where `target/`, `node_modules` and caches go, keeping forks warm, syncing a project with GitHub, running builds in a Sandbox or on a host mount, and keeping Store growth and memory in check.
---

# Recursive development: building projects inside LayerFS

> **Status:** Current general guide. Distilled from developing LayerFS inside
> LayerFS 2.0 ([#887](https://github.com/Ephemeral-AI-Lab/layerfs/issues/887),
> 2026-12-02: three trials and the merged fixes #888–#892) and from the
> quarry-v2 run in the dsh-layerfs repository (2026-11, nine agents, one
> Rust project). Measurements are observations on one macOS host with Docker
> Desktop, not benchmarks or product contracts. Every call is in the
> [2.0.0 call table](../versioned/2.0.0/calls.md).

An agent lives on the host and works through the `layerfs` command; no MCP
server or wrapper script is needed. LayerFS keeps the source, its history and
(by choice) the build output, dependencies and caches. A Sandbox runs the
commands.

| Need | LayerFS piece | Note |
| --- | --- | --- |
| A worktree per task | `branch fork <project> <task> main` | 0.04–0.08 s; copies nothing |
| Read and edit source | `file read`, `grep`, `glob`, `edit`, `write`, `apply` | Each change is one Commit; reads see committed state only |
| Build, test, any shell command | `workspace mount … --sandbox`, `workspace exec` | A Workspace is the whole tree, with no `.gitignore` filtering |
| Save what a command produced | `workspace commit` | Merges with what the Branch gained since the mount |
| Deliver | `branch publish`, or git on a host mount for a pull request | Publishing refuses a stale base unless `--expected` matches |

## Choose the layout

| Stack | Layout | Why | Reference |
| --- | --- | --- | --- |
| **Rust** | One Store, **two projects**: source, and build output (`target/`) | Cargo writes everything to one folder that `CARGO_TARGET_DIR` can move anywhere; build output grows fast and only grows in history, so it gets its own history that can be reset without touching source | [rust.md](references/postgresql/rust.md) |
| **Node** | One Store, **one project**: source, `node_modules` and build output together, with `/.lww` = `%include .gitignore` | Node finds `node_modules` by walking up from the importing file, so it must sit in the tree; it changes only when dependencies do, and it deduplicates across Branches | [node.md](references/postgresql/node.md) |
| A new Rust project built from scratch inside LayerFS, merged often between Branches | One project, as quarry-v2 did, is also proven | Merges and publishes carry the warm build; costs source history size | [rust.md](references/postgresql/rust.md#one-project-instead) |

Use **one Store** for a team's projects unless a cache must be reset as a
whole: content is deduplicated only within a Store,
and each Store runs its own daemon (90–270 MB) in every Sandbox that mounts
it.

## Rules

1. **Sandboxes are shared, not per agent.** A Sandbox, from an image that
   has the toolchain, holds Workspaces of any projects in its Stores: 16 per
   daemon by default (`sandbox create --workspaces`, 1 to 256). Several
   agents and several projects can share one; each Store runs one daemon per
   Sandbox, so sharing also saves memory. Creating one takes about 0.2 s once
   its image is unpacked.
2. **Stable Workspace names.** A Sandbox Workspace mounts at
   `/layerfs/workspaces/<name>`; the name is the only path you choose, and it
   must be unique in its Sandbox. Give each agent names it keeps from task to
   task (`<agent>-src`, `<agent>-target`): the same paths keep compiler
   caches valid across forks, and a new path costs only a rebuild of the
   repository's own crates ([rust.md](references/postgresql/rust.md#in-a-sandbox)).
3. **Sync before you build.** A mounted Workspace does not follow later
   `file` writes. `workspace commit` (with or without local changes) brings it
   to the Branch head.
4. **Commit before you read.** `file read` and `file grep` see committed
   state only.
5. **Build output and caches live in LayerFS, committed when useful**,
   as often as after every command: unchanged files deduplicate, so a commit
   costs only what changed. quarry-v2 committed after every bash call
   (4,330 Commits, `target/` included) and its Store stayed at 4.93 GB for a
   tree of at least 11.4 GB. An unmount without a commit discards them.
6. **Turn off churn the Store cannot share**: Cargo incremental compilation
   (`CARGO_INCREMENTAL=0`, as quarry-v2 did); keep mount paths out of
   compiler flags. Dropping debug info (`debug = 0`) shrinks every build
   further when no debugger is needed.
7. **Memory is the shared limit, not disk.** Sandboxes isolate files,
   processes and network, but every Sandbox on a machine shares its memory.
   Run one heavy build at a time per small VM.
8. **git only on a host mount**, and `git --no-optional-locks` for reads:
   plain `git status` rewrites `.git/index`, which changes the tree.
9. **Tests that need root, FUSE or namespaces** cannot run as a Sandbox
   command (non-root, no capabilities): use a privileged container on an
   exported tree.
10. **Clean up**: unmount, remove your Sandbox and task Branches, then
    `store compact`. A removed Branch's name stays taken until compaction.

## References

These assume a PostgreSQL Store shared by the host and a Docker machine.

| Page | What it covers |
| --- | --- |
| [setup.md](references/postgresql/setup.md) | PostgreSQL (yours, local or remote; a light local example), machines, the Store, projects, a development image |
| [rust.md](references/postgresql/rust.md) | Source and build output in two projects; the Sandbox and macOS loops; measured costs |
| [node.md](references/postgresql/node.md) | One project with `node_modules`; `/.lww`; when to split |
| [workflow.md](references/postgresql/workflow.md) | Where work runs, syncing with GitHub, delivering, privileged tests, Store health, measured times |
| [multi-repo.md](references/postgresql/multi-repo.md) | LayerFS only, dsh-layerfs only, or both; splitting a task between several agents (a Branch and a Sandbox each, contract first, merging on the task Branch); delivery order |
