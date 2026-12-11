---
name: develop-in-layerfs
description: Use when a coding agent develops a project inside LayerFS, or the user asks to work in LayerFS ("work on this in LayerFS", "import this repo", "build it in a Sandbox", "deliver this Branch") — importing a project and setting it up once, then per task forking a Branch, reading and editing with file calls, building and testing in a mounted Workspace (a Sandbox or this host), committing, merging, delivering and cleaning up. Also covers several agents on one project, expensive dependencies or build output, two Stores, newer-write-wins paths, and diagnosing refusals, lost Sandboxes and stale builds.
---

# Develop a project inside LayerFS

> **Status:** Current general guide. LayerFS 2.0, 2026-12-11. The interface
> this skill uses is the `layerfs` command; `layerfs help <family> <call>`
> is authoritative. Numbers carry the date and source they were measured
> from.

**Contents:** [When to use it](#when-to-use-it) · [The model](#the-model) · [Name the caller first](#name-the-caller-first) · [First time, then every task](#first-time-then-every-task) · [The four choices](#the-four-choices-belong-to-the-user) · [Rules, with their reasons](#rules-with-their-reasons) · [The calls you will use most](#the-calls-you-will-use-most) · [Safety](#safety-the-only-must) · [Tell that it worked](#tell-that-it-worked) · [Where the details are](#where-the-details-are)

An agent develops a project whose source, history and — by the user's
choice — dependencies and build output live in a LayerFS Store. Commands run
in a mounted Workspace: in a Sandbox, or on this host.

## When to use it

- The user asks to work on, import or take work out of a project in a Store.
- A task needs its own history, or several agents work on one project.
- A dependency install or a build is expensive enough to keep.
- A build or test needs a Sandbox (on `docker` by default), or a host mount for the host's own platform.

Not for: LayerFS operator work (making Stores for other people, backups,
moving machines) beyond the minimum the project needs; a local checkout the
user already works in.

## The model

| Piece | What it is | What it means for you |
| --- | --- | --- |
| **Store** | the durable database of projects and history: one SQLite file on one machine, or a PostgreSQL database several machines reach | the only durable copy; never remove it |
| **Project** | `<store>/<name>`: one folder tree with history; `main` is its published version | every call names it; import once |
| **Branch** | a line of Commits; `main` moves only by `branch publish` | your worktree: one task, one Branch |
| **Commit** | a saved tree; every file write and every Workspace commit is one | the record and the deliverable |
| **Sandbox** | an environment on a machine where commands run; bound to no project | where a Workspace mounts; shared, disposable |
| **Workspace** | a Branch mounted in a Sandbox, or on this host (`--host`); commands run in its tree | sees its Branch only at its next commit |
| **Host** | this computer, built in as the Sandbox `host` | host mounts for host-only tools and platforms |

The loop is: **edit committed files, mount, run, commit, unmount.** A mount
and a Sandbox are disposable; the Commit on the Branch is what lasts.

## Name the caller first

Every call names who makes it: `--caller <name>`, or `LAYERFS_CALLER` set
once per shell or task. If your harness already sets a caller, keep it and
do not override it; otherwise set `LAYERFS_CALLER`. Use
`<agent>_<session id>`. In-session forks, subagents and side questions add
their own suffix (`_fork_<name>`, `_agent_<name>`, `_btw`); the parent puts
the name in the brief. A call with no caller is refused before it has any
effect. The caller is a label: it is recorded with every Commit, never
checked, and grants nothing. See [extra](references/extra.md#callers).

## First time, then every task

First time on a project: the four choices, the Store, its machines, a
Sandbox, the build profile and `PROJECT.md`. Machine: the one the user
names, else on macOS `docker` (then `apple-container` or `lima`); the native
host only for what needs it (setup's
[Where commands run](references/setup.md#2-where-commands-run)). Setup files go in before
import, or on a `setup` Branch: `main` is read-only. Every task: caller,
fork, edit, build, test, commit, deliver. Something refused or broken: doctors
first, then the refusal. End of a task: prune, commit or discard,
unmount, report. Delivery: publish, a git commit, a pull request.
[Where the details are](#where-the-details-are) links each page.

## The four choices belong to the user

| Question | Suggested default | Other option | Cost (measured) |
| --- | --- | --- | --- |
| Where the Store lives | SQLite, unless the user asks for PostgreSQL: local work, one machine | PostgreSQL for distributed work with local work: Branches mounted from different machines | PostgreSQL: a server, a login, and a URL every attached machine reaches |
| One Store or two | one | a second Store for build output | a second Store: one more daemon in each Sandbox (90–270 MB; #887, 2026-12-02), and no deduplication between Stores |
| Dependencies | commit them when installing is the slow part | install per mount from a warm cache | committing them: 968 MB in 70,732 files, a Store grown 363 MB (lab, 2026-12-03) |
| What stays warm | nothing; rebuild in the mount | build output in a project of its own, one writer, fixed Workspace names | output kept warm: a 28 GB test target and a 7+ minute cold build (lab, 2026-12-08) |

Who decides is not a choice: upgrades, removals, compaction and backups are
the user's, always (rule 10).

At a choice: **propose with the reason and the measured numbers, ask the
user, then record the answer in `PROJECT.md` and follow it.** A default is
never a decision the agent makes alone.

## Rules, with their reasons

1. **Commit what must be kept; a mount and a Sandbox are disposable.** Their
   uncommitted work and their disk end with them.
2. **File calls see committed state only.** A mount's uncommitted changes are
   invisible to `file read`, `grep` and `glob`.
3. **A mount sees its Branch only at its next commit.** Your own `file`
   writes and other agents' Commits reach it then; commit before any step that
   needs the current tree.
4. **One writer per Branch.** Two agents committing to one Branch overwrite
   each other's head; give each piece its own Branch and merge through
   Commits.
5. **Nothing stays mounted between tasks.** An overlay keeps its peak size
   until unmount and blocks compaction; remounting costs under a second.
6. **Prune before you commit.** A Commit keeps what it recorded until the
   Branch is removed, so delete what the next build will not reuse first.
7. **A build is fresh only when the tool sees what changed.** A merge stamps
   the files it changed with the merge time. A Commit keeps a change to a
   file's time alone (a bare touch, an identical rewrite) since
   layerfs-project#387; an older `layerfs` dropped it.
8. **A fast tier per task; the full suite once per new `main`.** Minutes per
   change, and nobody chases a failure that is not theirs.
9. **Deliver by merging onto the latest `main` and publishing once, never with
   `--force`.** Publish refuses to skip what `main` gained; `--force`
   overwrites other people's work.
10. **The user decides what is removed, compacted or upgraded.** These are
    irreversible or shared.
11. **Prefer LayerFS's calls to your own tools for the project.** Your
    harness may give you file tools (read, edit, search on local paths) and a
    local scratch folder. Use them for notes, throwaway scripts and copies of
    logs. For the project itself, read and edit with `file` calls on your
    Branch, run commands with `workspace exec` in a mount, and keep a host
    mount for what needs the host (its toolchains, git, a pull request), not
    as a folder to edit in. A `file` call is a Commit that every agent, merge
    and doctor sees at once. An edit made in a mount stays invisible until
    that mount commits and is lost with it (rules 1 and 3), and a local copy
    drifts from the Branch while others commit.

## The calls you will use most

These are the tools for the project's files and commands (rule 11); your
harness's own tools and scratch folder are for everything else.

| Job | Call |
| --- | --- |
| see the home | `layerfs home get` |
| make or connect a Store | `layerfs store create <store> [--machine M]`; `layerfs store connect <store> <url> --user U --password-stdin`; `layerfs store attach <store> --machine M` (PostgreSQL only) |
| import a project | `layerfs project init <store>/<project> <absolute folder>` |
| export a Branch | `layerfs project export <store>/<project> <absolute empty folder> --branch B` |
| fork a task | `layerfs branch fork <project> <task> main` |
| read and search | `layerfs file read <project> <branch> <path> [--at C]`; `file grep`; `file glob`; `file list` |
| edit | `layerfs file edit <project> <branch> <path> --old-string S --new-string T -m M`; `file write`; `file apply` |
| run commands | `layerfs sandbox create <name> [--machine M]`; `layerfs workspace mount <project> <branch> --sandbox <name>`; `layerfs workspace exec <ws> '<command>' --stream` |
| commit a mount | `layerfs workspace commit <ws> -m M`; `layerfs workspace unmount <ws>` |
| take newer `main` | `layerfs branch merge <project> <task> main` |
| deliver | `layerfs branch merge <project> main <task> --into <task>-pub`; `layerfs branch publish <project> <task>-pub --expected C` |
| check state | `layerfs workspace status <ws>`; `layerfs branch get <project> <branch>`; `layerfs commit diff` |
| look after | `layerfs machine stats <machine>` (`--with space` for disk); `layerfs home doctor` |
| scripts | add `--json`; `--detail` for every field; `--caller` or `LAYERFS_CALLER` |

Output is readable text by default; `--json` is one line for a script. A
refusal is on stderr with exit 125, a call stopped by a signal exits 130
(`Stopped`), a wrong command line exits 2.

## Safety: the only "must"

- **Never remove a Store, its database or its volume.** `store remove` deletes
  every project in it; `store disconnect` forgets a PostgreSQL Store; the
  database and volume belong to the user.
- **Never unmount another agent's Workspace or remove a Sandbox you did not
  create.** Its uncommitted changes are lost with it, and it is another
  agent's work. The one exception is a lost Sandbox (`sandbox doctor` says it
  has no record): whoever finds it recreates it under the same name and image
  ([diagnose](references/diagnose.md#common-failures)).
- **Never `workspace mount --force` in a shared Sandbox.** It ends the
  project's Store daemon there and closes every Workspace it serves, other
  agents' included, losing their uncommitted changes.
- **Never `branch publish --force`.** It overwrites what `main` gained.
- **Never remove Branches, compact a Store or upgrade a Store without the
  owner.** Removal and compaction are irreversible and shared (rule 10); the
  only Branch you may remove is a delivery, sync or push Branch you made,
  once it is done or abandoned ([clean up](references/cleanup.md#keep-the-record)).
- **Never put a password or secret on a command line.** `--password-stdin`
  exists.

## Tell that it worked

- `branch get` shows your Commit as the Branch's head.
- `workspace status` is empty after the commit or discard.
- `commit diff <project> <branch> --from main` lists only the paths the task
  meant to change.
- `sandbox list` shows nothing of yours still running, unless the task needs
  it to.
- `home doctor` reports no errors you made.
- The tree that was published is the tree you built and tested.

## Where the details are

| File | Read it when |
| --- | --- |
| [setup](references/setup.md) | choosing the Store, machines, Sandboxes, build profile and budgets; writing `PROJECT.md` |
| [init and export](references/init-export.md) | importing a project, `/.lww`, dependencies, syncing `main`, delivering to `main`, exporting a folder |
| [work](references/work.md) | the per-task loop: read, edit, build, test, merge, deliver, several agents |
| [diagnose](references/diagnose.md) | a doctor, a refusal code, a lost Sandbox, a stale build, a busy unmount |
| [clean up](references/cleanup.md) | end of task, disk, Branches, Sandboxes, compaction |
| [extra](references/extra.md) | caller names, the CLI's sharp edges, the Node and Python front ends, developing LayerFS itself |

The examples, with their measured numbers:

| Example | Read it when |
| --- | --- |
| [expensive dependencies](examples/node-typescript.md) | installing is the slow part: a TypeScript repository, its `node_modules` committed |
| [expensive build output](examples/rust-layerfs.md) | building is the slow part: an output project kept warm, pruned by listing |
| [newer-write-wins paths](examples/lww.md) | a dependency or generated path keeps conflicting on a merge |
| [several agents](examples/multi-agent.md) | a task splits into pieces and more than one agent works at once |
| [Workspace lifetime](examples/workspace-lifetime.md) | one-shot or long-lived mounts, dev servers and repeated builds |
| [two Stores](examples/two-stores.md) | source and build output need separate removal, compaction or backup |
