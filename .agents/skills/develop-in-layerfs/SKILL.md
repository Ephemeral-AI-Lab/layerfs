---
name: develop-in-layerfs
description: Use when a coding agent develops a project inside LayerFS with the `layerfs` command, or the user asks to work in LayerFS ("work on this in LayerFS", "import this repo", "build it in a Sandbox", "deliver this Branch"). Covers choosing the machine and Store, importing a project and setting it up once, then per task forking a Branch, reading and editing with `layerfs file` calls, building and testing with `layerfs workspace exec` in a Sandbox, committing, merging, delivering and cleaning up; several agents on one project, expensive dependencies or build output, and diagnosing refusals, lost Sandboxes and stale builds.
---

# Develop a project inside LayerFS

> **Status:** Current general guide. LayerFS 2.0, 2026-12-11. The only
> interface this skill uses is the `layerfs` command; `layerfs help
> <family> <call>` is authoritative for the build in front of you. Numbers
> carry the date and source they were measured from.

**Contents:** [Model](#the-model) · [Caller](#name-the-caller-first) · [Defaults](#defaults-the-user-decides) · [Rules](#rules) · [Each tool call](#each-tool-call) · [Calls](#the-calls-you-will-use-most) · [Safety](#safety-the-only-must) · [Tell that it worked](#tell-that-it-worked) · [Where the details are](#where-the-details-are)

An agent develops a project whose source, history and, by the user's choice,
dependencies and build output live in a LayerFS Store. It edits with `file`
calls and runs commands in a Workspace mounted in a Sandbox.

Not for: LayerFS operator work (Stores for other people, backups, moving
machines) beyond what the project needs; a local checkout the user already
works in.

## The model

| Piece | What it is | What it means for you |
| --- | --- | --- |
| **Store** | the database of projects and history: SQLite on one machine, or PostgreSQL several machines reach | the only durable copy; never remove it |
| **Project** | `<store>/<name>`: a folder tree with history; `main` is its published version | every call names it; import once |
| **Branch** | a line of Commits; `main` moves only by `branch publish` | your worktree: one task, one Branch |
| **Commit** | a saved tree; every `file` write and every Workspace commit makes one | the record and the deliverable |
| **Machine** | where Stores and Sandboxes live: `docker`, `apple-container`, `lima`, or this host | `docker` unless the user names another |
| **Sandbox** | an isolated place to run commands, on a machine; bound to no project | shared between agents, disposable |
| **Workspace** | a Branch mounted in a Sandbox, written `<sandbox>:<name>` | sees its Branch only at its next commit |

## Name the caller first

Every call names who makes it: pass `--caller <caller>` on each call
(`LAYERFS_CALLER` works too, but a tool call is a new shell and an export
does not outlive it). If your harness already sets a caller, keep it.
Otherwise the caller is `<agent>_<session id>`; an in-session fork adds `_fork_<name>`, a subagent `_agent_<name>`, a side
question `_btw`, and a person is `user_<login>`. A call without one is
refused before it does anything. The caller is recorded with every Commit;
it grants nothing.

## Defaults: the user decides

Propose the default with its cost, ask, and record the answer in a
"LayerFS" section of the project's agent guide (`AGENTS.md`, `CLAUDE.md` or
its equivalent), where the next agent reads it. A default is never a
decision the agent makes alone.

| Choice | Default | Other option |
| --- | --- | --- |
| Machine | the one the user names; else on macOS `docker`, then `apple-container` or `lima`; on Linux `docker` | this host (`host`) only for what needs its platform or tools: git, a pull request, a macOS-only check |
| Store | **SQLite**, unless the user asks for PostgreSQL: local work, one machine | PostgreSQL for distributed work: the same Branches mounted from several machines |
| One Store or two | one | a second Store for build output: one more daemon per Sandbox (90–270 MB) and no deduplication across Stores |
| Dependencies | commit them when installing is the slow part | install per mount from a warm cache |
| What stays warm | nothing; a mount rebuilds | build output on a build Branch of its own project, fixed Workspace names |

Upgrades, Branch removal, compaction and backups are always the user's.
The details and measured costs are in [setup](references/setup.md).

## Rules

1. **Commit what must be kept; mounts and Sandboxes are disposable.** Their
   uncommitted work and disk end with them. Nothing stays mounted between
   tasks: an overlay keeps its peak size until unmount, and a mount costs
   under a second. Prune what the next build will not reuse *before* the
   Commit; a Commit keeps what it recorded.
2. **A `file` call sees Commits; a mount sees its Branch only at its next
   commit.** A mount's uncommitted changes are invisible to `file read`,
   `grep` and `glob`; your `file` writes and other agents' Commits reach a
   mount when it commits (`workspace commit <ws> -m sync`) or is remounted.
3. **One writer per Branch.** Two agents committing to one Branch overwrite
   each other's head. Give each piece its own Branch and merge.
4. **A build is fresh only when the tool sees what changed.** A merge stamps
   the files it changed with the merge time; a Commit keeps a change to a
   file's time alone (since layerfs-project#387).
5. **A fast tier per task; the full suite once per new `main`.**
6. **Deliver by merging onto the latest `main` and publishing once, never
   with `--force`.** Publish refuses to skip what `main` gained.
7. **The user decides what is removed, compacted or upgraded.** These are
   irreversible or shared.
8. **Work on the project through `layerfs`; keep your own tools for
   scratch.** Your harness may have file tools and a local scratch folder:
   use them for notes, throwaway scripts and copies of logs. Read and edit
   the project with `file` calls on your Branch, and run builds and tests
   with `workspace exec` in a Sandbox. Never edit in a mount or on a host
   folder: a `file` call is a Commit every agent, merge and doctor sees at
   once, while an edit in a mount is invisible until that mount commits and
   is lost with it. A host mount (`--host`) is for git, a pull request, or
   a check that needs this host's platform.

## Each tool call

One Bash tool call can hold several `layerfs` calls. Put together what
belongs together, and pass `--caller` on every one: a tool call is a new
shell, and nothing survives from the last one.

**Start a task** (once):

```bash
layerfs branch fork --caller <caller> <store>/<repo> <task> main
```

**Read, then edit:** as many `file` calls as the change needs; each edit is
a Commit.

```bash
layerfs file grep --caller <caller> <store>/<repo> <task> '<pattern>' --include '*.rs'
layerfs file edit --caller <caller> <store>/<repo> <task> /src/lib.rs --old-string '<old>' --new-string '<new>' -m '<why>'
```

**Build and test:** mount, run and unmount in one tool call, and unmount
even when the build fails, so no mount is left behind.

```bash
ws=<sandbox>:<task>
layerfs workspace mount --caller <caller> <store>/<repo> <task> --sandbox <sandbox> --name <task> || exit
layerfs workspace exec --caller <caller> "$ws" '<build and test> > $HOME/build.log 2>&1; rc=$?; tail -40 $HOME/build.log; exit $rc'
rc=$?
layerfs workspace unmount --caller <caller> "$ws" --discard    # commit before it when the output is kept
exit $rc
```

Repeat the last two for each round. Deliver with
[init and export](references/init-export.md#deliver-to-main); end with
[clean up](references/cleanup.md).

## The calls you will use most

Every call, its options and the CLI's sharp edges are in
[cli](references/cli.md). Add `--caller <caller>` to each; the table leaves
it out.

| Job | Call |
| --- | --- |
| see the home and machines | `layerfs home get --with platforms` · `layerfs machine list --with live` · `layerfs machine start <m>` |
| make a Store | `layerfs store create <store> --machine <m>` (SQLite) · `layerfs store connect <store> <url> --user U --password-stdin` then `store attach <store> --machine <m>` (PostgreSQL) |
| import, export | `layerfs project init <store>/<p> <absolute folder> --progress` · `layerfs project export <store>/<p> <absolute empty folder> --branch B` |
| fork | `layerfs branch fork <p> <task> main` (`--at C` for an older Commit) |
| read, search | `layerfs file read <p> <b> <path> [--line N --limit N] [--at C]` · `file grep <p> <b> <regex> [path] [--include G] [--fixed]` · `file glob <p> <b> '<glob>'` · `file list <p> <b> <dir>` |
| edit | `layerfs file edit <p> <b> <path> --old-string S --new-string T -m M` · `file write <p> <b> <path> --from <file> -m M` · `file apply <p> <b> --patch - -m M` (a unified diff, one Commit) · `file rm`, `mv`, `cp` |
| run | `layerfs sandbox create <name> --machine <m>` · `layerfs workspace mount <p> <b> --sandbox <s> --name <n> [--writeback]` · `layerfs workspace exec <s>:<n> '<cmd>' --stream [--cwd D] [--env K=V]` · `workspace cancel <s>:<n>` |
| save, end | `layerfs workspace commit <s>:<n> -m M` · `layerfs workspace unmount <s>:<n> [--discard]` |
| merge, deliver | `layerfs branch merge <p> <task> main` · `branch merge <p> main <task> --into <task>-pub` · `branch publish <p> <task>-pub --expected C` |
| check | `layerfs workspace status <ws>` · `branch get <p> <b>` · `commit list <p> <b>` · `commit diff <p> <b> --from main` · `home doctor` |

Output is text; add `--json` for a script and `--detail` for every field.
Exit 125 is a refusal (reason on stderr), 130 a call stopped by a signal,
2 a wrong command line; `workspace exec` exits with the command's own code.

## Safety: the only "must"

- **Never remove a Store, its database or its volume.** `store remove`
  deletes every project in it; the database and volume are the user's.
- **Never unmount another agent's Workspace or remove a Sandbox you did not
  create.** The one exception: a Sandbox `sandbox doctor` says has no record
  is recreated by whoever finds it, under the same name and image
  ([diagnose](references/diagnose.md#common-failures)).
- **Never `workspace mount --force` in a shared Sandbox.** It ends the
  Store's daemon there and closes every Workspace it serves.
- **Never `branch publish --force`.** It overwrites what `main` gained.
- **Never remove Branches, compact or upgrade a Store without the owner.**
  The only Branch you may remove is a delivery, sync or push Branch you made
  ([clean up](references/cleanup.md#keep-the-record)).
- **Never put a password on a command line.** Use `--password-stdin`.

## Tell that it worked

- `branch get` shows your Commit as the Branch's head.
- `commit diff <p> <task> --from main` lists only the paths the task meant to
  change.
- `workspace list --by <your caller>` is empty at the end of the task.
- `home doctor` reports no error you caused.
- The tree that was published is the tree you built and tested.

## Where the details are

| File | Read it when |
| --- | --- |
| [setup](references/setup.md) | first time on a project: machine, Store, Sandbox and its environment, build profile, budgets, the record |
| [cli](references/cli.md) | every call and option, output and exit codes, the sharp edges |
| [work](references/work.md) | a task step by step: read, edit, run, build, freshness, test, newer `main`, costs |
| [init and export](references/init-export.md) | importing, `/.lww` merge rules, dependencies, syncing `main`, delivering, exporting |
| [diagnose](references/diagnose.md) | a doctor, a refusal, a lost Sandbox, a stale build; reading what a run did |
| [clean up](references/cleanup.md) | end of a task, disk, Branches, verify and compaction |
| [Rust example](examples/rust-layerfs.md) | building is the slow part: output on a build Branch, fixed names, pruned |
| [TypeScript example](examples/node-typescript.md) | installing is the slow part: `node_modules` committed |
| [several agents](examples/multi-agent.md) | a task split into pieces, one Branch each |
