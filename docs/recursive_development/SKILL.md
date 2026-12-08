---
name: layerfs-recursive-development
description: Use when developing a code project inside LayerFS (recursive development, including LayerFS itself): a host agent that works through the `layerfs` command, Branches as worktrees, file calls for source, Sandboxes for builds and tests, and build output, dependencies and caches kept in the Store. Activates on choosing a project layout for Rust or Node, work on LayerFS, dsh-layerfs or both, splitting a task between several agents, where `target/`, `node_modules` and caches go, keeping forks warm, syncing a project with GitHub, running builds in a Sandbox or on a host mount, keeping Store growth and memory in check, and recreating a Sandbox lost to a Docker restart.
---

# Recursive development: building projects inside LayerFS

> **Status:** Current general guide. Distilled from developing LayerFS inside
> LayerFS 2.0 ([#887](https://github.com/Ephemeral-AI-Lab/layerfs/issues/887),
> 2026-12-02: three trials and the merged fixes #888–#892) and from the
> quarry-v2 run in the dsh-layerfs repository (2026-11, nine agents, one
> Rust project). Measurements are observations on one macOS host with Docker
> Desktop, not benchmarks or product contracts. Revised after S1
> (#896, 2026-12-03: eight agents in one shared Sandbox) and after the lab's
> Docker resize (2026-12-04: lost Sandboxes, build concurrency). Every call is in the
> [2.0.0 call table](../versioned/2.0.0/calls.md).

An agent lives on the host and works through the `layerfs` command; no MCP
server or wrapper script is needed. LayerFS keeps the source, its history and
(by choice) the build output, dependencies and caches. A Sandbox runs the
commands.

| Need | LayerFS piece | Note |
| --- | --- | --- |
| A worktree per task | `branch fork <project> <task> main` | 0.04–0.08 s; copies nothing |
| Read and edit source | `file read`, `grep`, `glob`, `edit`, `write`, `apply` ([cheat sheet](#file-calls)) | Each change is one Commit; reads see committed state only |
| Build, test, any shell command | `workspace mount … --sandbox`, `workspace exec` | A Workspace is the whole tree, with no `.gitignore` filtering |
| Save what a command produced | `workspace commit`, or `workspace unmount --discard` to drop it | A commit merges with what the Branch gained since the mount |
| Deliver | `branch publish`, or git on a host mount for a pull request | Publishing refuses to skip what `main` gained since the fork ([sync-and-publish.md](references/postgresql/sync-and-publish.md)) |

## Choose the layout

| Stack | Layout | Why | Reference |
| --- | --- | --- | --- |
| **Rust** | One Store, **two projects**: source, and build output (`target/`) | Cargo writes everything to one folder that `CARGO_TARGET_DIR` can move anywhere; build output grows fast and only grows in history, so it gets its own history that can be reset without touching source | [rust.md](references/postgresql/rust.md) |
| **Node** | One Store, **one project**: source and `node_modules` together, with `/.lww` = `%include .gitignore`; build output is rebuilt in each mount and never committed | Node finds `node_modules` by walking up from the importing file, so it must sit in the tree; it changes only when dependencies do, and it deduplicates across Branches | [node.md](references/postgresql/node.md) |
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
   caches valid across forks, and a new path costs a rebuild of the
   repository's own crates (about 18 s,
   [rust.md](references/postgresql/rust.md#in-a-sandbox)). One call at a time
   per name.
3. **Source only through `file` calls.** Read, search and edit the task
   Branch with `file read`, `grep`, `glob`, `edit`, `write` and `apply`
   ([cheat sheet](#file-calls)). No local copies pushed back, and no host
   mount just to edit. Format in a Sandbox (`workspace exec … 'cargo fmt'`,
   then `workspace commit`). Where a `file` call is awkward, note it for
   [#899](https://github.com/Ephemeral-AI-Lab/layerfs/issues/899) instead of
   working around it.
4. **Mount per call by default.** Fork, mount, exec, commit and unmount take
   0.15–0.25 s together, and `exec` and `commit` times do not grow with the
   overlay or the number of Commits. Keep a Workspace mounted only for
   [what needs it](#workspaces-that-stay-mounted), and unmount it when that
   is done.
5. **A mount does not follow the Branch until it commits.** `file` writes
   and other agents' Commits reach a mounted Workspace only at its next
   `workspace commit` (with or without local changes). Commit, or check
   `workspace status` (`branch_moved`), before any step that needs the
   current Branch. `file read` and `file grep` see committed state only.
6. **Commit source always; build output only when a later step starts from
   it** (a handoff, continuing on the Branch, a refreshed base, the next run
   of a recurring build such as `main`'s test baseline). Never keep a build
   Workspace mounted between runs to keep it warm: its whole overlay stays on
   the Sandbox's local disk and blocks `store compact`, while a commit stores
   it compressed and the next run mounts it warm
   ([rust.md](references/postgresql/rust.md#recurring-builds)). Commit the
   build worth keeping first, then run tests and lints, then end the build
   Workspace with `workspace unmount --discard`: the verification output goes
   and the committed build stays. `--discard` drops every uncommitted change
   of that Workspace and never changes the Branch; never `rm` a file the
   Branch already has just to keep it out of a commit (the commit records
   the deletion). Throwaway output can also go to Sandbox-local disk outside
   the mount (`/layerfs/home/<agent>-*`).
7. **Build with the base's settings, and keep churn out of commits**:
   `CARGO_INCREMENTAL=1` and `CARGO_PROFILE_TEST_LTO=off` for the base and
   every fork of it ([rust.md](references/postgresql/rust.md#build-settings)).
   The incremental cache churns, so do not commit build output between edit
   rebuilds. Keep mount paths out of compiler flags. Dropping debug info
   (`debug = 0`) shrinks every build further when no debugger is needed.
8. **Sync the Workspace after a Branch merge and reuse its warm target.**
   A merge Commit gives new and content-changed files the merge time.
   Unchanged files keep their time. With an older LayerFS runtime, or when
   reusing a target after publishing, syncing from GitHub, or exporting a
   snapshot, see [Rust build timestamps](references/postgresql/rust.md#keep-it-small-and-warm).
9. **Memory is the shared limit, not disk.** Sandboxes isolate files,
   processes and network, but every Sandbox on a machine shares its memory.
   Admit heavy builds by the VM's free memory, for compiles and for
   measurements, and wait for a turn in the background. Size the VM to the
   builds that run at once: on 7.75 GiB and 8 CPUs, two `-j 4` builds at a
   time left agents waiting about 170 s per build; on 16 GiB and 12 CPUs,
   four `-j 3` builds admitted by free memory waited about 1 s, and each
   compiled as fast as before ([rust.md](references/postgresql/rust.md#keep-it-small-and-warm)).
10. **git only on a host mount, and git commits only at delivery.** A task
    Branch never gets a git commit: delivery merges it onto the latest
    `main` as `<task>-pub`, makes one git commit there, publishes with
    `--expected`, and GitHub follows by fast-forward
    ([sync-and-publish.md](references/postgresql/sync-and-publish.md)). Use
    `git --no-optional-locks` for reads: plain `git status` rewrites
    `.git/index`, which changes the tree. Run git as `git -C <folder>` from
    outside the mount: a shell left inside it makes unmount answer `Busy`
    ([workflow.md](references/postgresql/workflow.md#keep-host-mounts-unmountable)).
11. **Tests that need root, FUSE or namespaces** cannot run as a Sandbox
    command (non-root, no capabilities): use a privileged container on an
    exported tree.
12. **Shell helpers** use their caller's home: the default one, with
    `LAYERFS_ROOT` unset; a private home's `LAYERFS_ROOT` is exported, or a
    call does not find its Store
    ([setup.md](references/postgresql/setup.md#1-the-default-cli-and-home)).
    They run under bash with arrays and `printf`: zsh does not split `$VAR`
    into words, and its `echo` rewrites `\n` escapes.
13. **Keep Branches as the record; discard throwaway output.** Finished
    task, probe, measurement and build Branches stay (owner, 2026-12-06):
    no `branch remove` and no `store compact` unless the owner asks.
    `--discard` throwaway build output and unmount what is done. A removed
    Branch is soft-removed until the next compaction and comes back by
    forking a new Branch from its head Commit (its old name stays taken);
    compaction makes the removal permanent, so it runs only when the owner
    asks, and only when no Workspace of the Store is mounted anywhere (it is
    refused `InUse` otherwise). `project hide-path` frees no bytes; old
    Commits of a kept Branch are never reclaimed
    ([compaction.md](references/postgresql/compaction.md)), so a Branch that
    takes a build Commit on every run is replaced by a fresh fork of `base`
    every few runs, and the old one is kept. Remove a working
    Sandbox only when nobody else uses it; a lost one is recreated at once
    (rule 14).
14. **A lost Sandbox is recreated at once, by whoever finds it.** A restart
    of the Docker VM or of its worker (a resize, an update, a crash) ends
    every Sandbox on that machine. `sandbox get` still answers `ready`, but
    `sandbox doctor <sandbox>` answers "it has no record", and mounts and
    `exec` into it fail. Its Workspaces and their uncommitted changes are
    gone; committed Branches are safe. Do not wait for its other users or
    for a supervisor: run `sandbox remove`, then `sandbox create` with the
    same machine and image, tell the others it is back, and mount again
    ([workflow.md](references/postgresql/workflow.md#when-a-sandbox-is-lost)).
    Restart or resize a VM only at a quiet point, with every Workspace on it
    committed or discarded, and recreate its Sandboxes as part of that step.
15. **Test what you change; compare with main's own results.** A task runs
    the test targets its change touches and any its issue names, not whole
    crates or the workspace. The whole suite runs once per `main` Commit, in
    the same Sandbox, and its results are kept, so a failing test is first
    looked up there: one that fails on `main` too is not the task's to
    explain, and nobody builds `main` again to find out. Split those results
    into failures of `main` and failures of the place (a tmpfs `/tmp`, a FUSE
    scratch folder, no daemon bundle) so neither is investigated twice.
    Start the test PostgreSQL the way CI does (`postgres:17`, trust auth,
    `max_connections=400`, amcheck and pgstattuple, the keyword form
    `host=… port=5432 user=postgres dbname=postgres sslmode=disable`): other
    setups fail fixtures that `main` passes. Run long fault sweeps only when
    the change touches what they sweep; they flake beside other builds.
    After delivery's merge onto `main`, retest only when `main` brought in
    changes to the task's crates or to `Cargo.toml`/`Cargo.lock`.

## File calls

The `layerfs` command's own help (`layerfs help file <call>`) is the
reference; these are the mistakes S1's agents made most.

| Call | Shape | Watch for |
| --- | --- | --- |
| Call | Shape | Watch for |
| --- | --- | --- |
| `file read` | `file read <project> <branch> <path> [--line N] [--limit N]` | Paths start with `/`. Numbered output reaches EOF or a 48 KiB page. Copy the `more:` command from stderr for the next page at the same Commit |
| `file grep` | `file grep <project> <branch> <regex> [path ...] [--fixed] [-A N] [-B N] [-C N] [--files-only] [--count]` | Matches print `path:line:text`. Use `--fixed` for literal patterns and put `--` immediately before a pattern starting with `-` |
| `file glob` | `file glob <project> <branch> <pattern> [folder] [--exclude G]` | One path per line |
| `file edit` | `file edit <project> <branch> <path> --old-string S --new-string S [--replace-all] [--expected C] -m msg` | Repeat the old/new pair for an ordered batch. Every pair must match. The answer includes the full head and a numbered preview |
| `file write` | `file write <project> <branch> <path> --from <file> -m msg` (or stdin) | Missing parents are created in the same Commit |
| `file apply` | `file apply <project> <branch> --patch <file> -m msg` (or `--patch -` for stdin) | Unified diff or a JSON list with `--from`. All changes go into one Commit. New files get missing parents |

Text is the default in terminals and pipes. Add `--json` when a script
parses the answer. `workspace exec` prints the command's stdout and stderr
on their respective streams. With `--json` both fields are present, even
when empty.


## Where the code is (LayerFS)

Crates live under `/<layer>/crates/<crate>`; the root
[AGENTS.md](../../AGENTS.md#layers) lists every crate by layer, and each
layer has its own guide.

| Layer | Crates |
| --- | --- |
| `/core` | `layerfs-content`, `layerfs-history`, `layerfs-storage`, `layerfs-telemetry` |
| `/engine` | `layerfs-daemon`, `-fuse`, `-nfs`, `-os`, `-overlay`, `-persistence`, `-project`, `-protocol`, `-store-service`, `-vfs` |
| `/control` | `layerfs-home`, `-inspect`, `-machine`, `-sandbox`, `-store`, `-workspace` |
| `/api` | `layerfs-api`, `-cli`, `-node`; JavaScript packages under `/api` |

Find a file with `file glob` before guessing a path.

## Workspaces that stay mounted

| Case | Why per call does not fit |
| --- | --- |
| A build iterated before its result is worth committing | Unmount would lose the uncommitted build; per-call commits would keep every intermediate build in history (114–637 MB for a first test build) |
| Repeated builds on a macOS host mount | The first build after a fresh mount took 9.6 s against 2.7 s warm (cold page cache) |
| Processes that outlive one command | Dev servers and browser tests, watchers, daemons under test |

A Workspace that stays mounted keeps its overlay file at the largest size it
reached until unmount, and does not see the Branch move until it commits
(rule 5). Staying warm for the next run of the same job is not one of these
cases: commit and unmount (rule 6).

## References

These assume a PostgreSQL Store shared by the host and a Docker machine.

| Page | What it covers |
| --- | --- |
| [setup.md](references/postgresql/setup.md) | PostgreSQL (yours, local or remote; a light local example), machines, the Store, projects, a development image |
| [rust.md](references/postgresql/rust.md) | Source and build output in two projects; the Sandbox and macOS loops; measured costs |
| [node.md](references/postgresql/node.md) | One project with `node_modules`; measured costs; keeping build output out of Commits; `/.lww`; when to split |
| [workflow.md](references/postgresql/workflow.md) | Where work runs, privileged tests, Store health, recreating a lost Sandbox, measured times |
| [compaction.md](references/postgresql/compaction.md) | What each removal frees, keeping Branches as the record, `store compact` only when the owner asks, what compaction cannot reclaim |
| [sync-and-publish.md](references/postgresql/sync-and-publish.md) | Syncing `main` from GitHub (`git pull --ff-only`), publishing a Branch to `main` without skipping what it gained, pull requests, contributor pull requests (merge, then fix) |
| [multi-repo.md](references/postgresql/multi-repo.md) | LayerFS only, dsh-layerfs only, or both; splitting a task between several agents (a Branch and a Sandbox each, contract first, merging on the task Branch); delivery order |
