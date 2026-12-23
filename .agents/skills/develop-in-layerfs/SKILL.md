---
name: develop-in-layerfs
description: Use when a coding agent develops a project inside LayerFS with the `layerfs` command, or the user asks to work in LayerFS ("work on this in LayerFS", "import this repo", "build it in a Sandbox", "deliver this Branch"). Covers choosing the machine and Store, importing a project and setting it up once, then per task forking a Branch, reading and editing with `layerfs file` calls, building and testing with `layerfs workspace exec` in a Sandbox, resolving merge conflicts, delivering to main and upstream, and cleaning up; several agents on one project, expensive dependencies or build output, and diagnosing refusals, lost Sandboxes and stale builds.
---

# Develop a project inside LayerFS

The only interface is the `layerfs` command. The commands here also use
`jq` (to read `--json` answers), and delivery uses `git` and `gh` on this
computer: check `command -v layerfs jq git gh` once, and ask the user for
what is missing.

**Contents:** [Your build](#your-build) · [Words](#words) · [Placeholders](#placeholders) · [Caller](#the-caller) · [Defaults](#defaults) · [Rules](#rules) · [A task in tool calls](#a-task-in-tool-calls) · [Safety](#safety) · [Done when](#done-when) · [Where the details are](#where-the-details-are)

## Your build

This skill describes the LayerFS source it ships with, at the same
repository commit. The installed `layerfs` can be another build; an older
one lacks options the skill names and fixes the work may need.

**Before every task, check the installed build against its target**
([step 0](#a-task-in-tool-calls)):

- **Installed:** `layerfs --version --json` answers `.commit`, `.dirty`
  and `.features` (`tls` reaches `https://` buckets, such as Cloudflare R2).
- **Target:** the head of the LayerFS Branch the work depends on, as a git
  commit: upstream `main` unless the task names another Branch. Where it
  comes from: [update](references/update.md#the-target-commit).
- **Behind or ahead:** two `git log` ranges in the clone the installed
  build came from (`<clone>`: `command -v layerfs` runs from its
  `target/`), as step 0 shows.

| The installed build | Then |
| --- | --- |
| is the target | go on |
| is behind, and the task needs nothing it lacks | go on; name both commits in your first report |
| is behind, and the task needs a newer call, option or fix | stop; ask the user to [update](references/update.md) |
| lacks a feature the task needs (not in `.features`, or a refusal says it "needs a build with the `<name>` feature") | ask the user to [add it at the same commit](references/update.md#c-add-a-feature-at-the-same-commit): no update, no machine restart |
| is ahead of the target, or `dirty` | built from unpublished source: say so, and never report its results as the target's |

The user decides when to update: a `machine start` with the new build
closes every Sandbox and mount on that machine, other agents' too.

- **`layerfs help <family> <call>` wins** over this skill for the options
  and answers of the build in front of you.
- **An option refused as unknown** (exit 2, `unknown option`, nothing was
  called): read `layerfs help <family> <call>`, or the accepted options the
  refusal lists, and use the older form the build has, for example
  `--expected <head>` where `--unchanged-since` is missing. Never retry the
  same line, and never just drop a guard. With no older form, stop and
  report.

## Words

| Word | Meaning |
| --- | --- |
| **home** | this computer's LayerFS records (`~/.layerfs/home`): machines, Stores, the call log |
| **machine** | where Stores and Sandboxes live: `docker`, `apple-container`, `lima`, or this host (`macos-host`, `linux-host`) |
| **Store** | the database of projects and history: SQLite on one machine, or PostgreSQL several machines reach. The only durable copy |
| **project** | a folder tree with history in a Store, written `<store>/<name>` |
| **Branch** | a line of Commits. `main` is the published one; it is read-only and moves only by `branch publish`, and in a project with a git upstream only a sync from upstream publishes to it ([deliver](references/deliver.md#how-main-moves)) |
| **Commit** | a saved tree. Every `file` write and every `workspace commit` makes one |
| **Sandbox** | an isolated place on a machine that runs commands, as an ordinary user. Shared between agents and projects; disposable |
| **Workspace** | a Branch mounted in a Sandbox, written `<sandbox>:<name>`. Commands run in its tree |
| **daemon** | the process in a Sandbox that serves one Store's Workspaces; started by the first mount |
| **overlay** | a Workspace's uncommitted changes, kept on the Sandbox's disk until unmount |
| **doctor** | a read-only health check: `home doctor`, `store doctor <store>`, `sandbox doctor <sandbox>` |
| **task Branch** | the Branch one task works on; kept after delivery as the record |
| **build Branch** | a Branch of the project `<build-store>/<name>` in a separate build Store, named like the source project, that holds build output, kept warm from task to task |
| **plumbing Branch** | a Branch for one step (`<task>-pub`, `sync-…`, `push-…`, `check-…`); kept after its step, as every Branch is |
| **export** | a copy of a Branch's committed tree, or of one folder of it, in a folder on this computer (`project export`): what a program or a check that must run here reads. Never edited; made again after each Commit |

## Placeholders

| Placeholder | Means | Example |
| --- | --- | --- |
| `<caller>` | who makes the call ([below](#the-caller)) | `claude_code_9f2c…` |
| `<project>` | `<store>/<name>` | `lab/web` |
| `<task>` | your task Branch | `fix-parser` |
| `<sandbox>` | a Sandbox name | `work` |
| `<ws>` | a Workspace, `<sandbox>:<name>` | `work:fix-parser` |
| `<machine>` | a machine name | `docker` |
| `<commit>` | a Commit id, or a prefix of 8 or more characters | `3290782a` |
| `<build>` | the build Branch of `main` that tasks mount and discard, never named after a task | `b1` |
| `<scratch>` | your own scratch folder on this computer (absolute) | `/tmp/agent-1` |

## The caller

Pass `--caller <caller>` on every call. A call without a caller is refused
before it does anything; only `layerfs help` and `layerfs --version` take
none. `LAYERFS_CALLER` works too, but a Bash tool call is a new shell and an
export does not reach the next one. If your harness sets a caller, use that
one. A `LAYERFS_CALLER` already in your shell may be the user's own
(`user_<login>`, from their profile): pass `--caller` anyway; it wins over
the variable.

| Who | `<caller>` |
| --- | --- |
| an agent | `<agent>_<session id>`: `claude_code_<id>`, `codex_<id>` |
| a fork, subagent or side question of that agent | add `_fork_<name>`, `_agent_<name>`, `_btw` |
| a person | `user_<login>` |

The caller is recorded with every Commit; it grants nothing.

## Defaults

The user decides. Propose these with their cost, and record the answers
([setup](references/setup.md#1-decide)).

- **Machine:** the one the user names; else on macOS `docker`, then
  `apple-container` or `lima`; on Linux `docker`. This host: a mount only
  for git and a pull request; what must run here (a host program that loads
  the build, a check that needs this platform) runs from an export
  ([work](references/work.md#run-on-this-computer)).
- **Store:** SQLite, unless the user asks for PostgreSQL (several machines).
  Git delivery needs a host mount, which a SQLite Store allows only on this
  host: settle how the project reaches git before the import
  ([setup](references/setup.md#1-decide)).
- **Dependencies:** committed when installing is slow. **Build output:**
  rebuilt per mount, unless building is slow; then kept in a second Store,
  one build of `main` that every task mounts warm and discards
  ([Rust example](examples/rust-layerfs.md)).
- **Rust (cargo): already decided.** Two Stores, one for the source and one
  for build output, and one stripped build of `main` with its test
  executables kept, saved after `main` moves, at most once a day on a busy
  project. Every task mounts it warm, keeps that mount from its first build
  to its last, and discards it: a task never saves its build. Propose it as
  the default; do not measure the alternatives again. On LayerFS's own
  23-crate workspace a check with no change took 5 s on a fresh mount (466 s
  with the test executables pruned, 2026-12-13); a Save stored 136 MB after
  a one-crate change (2026-12-13), and 0.47–0.97 GB after 11 hours to four
  days of merges (2026-12-17). Most merges reach a low crate, which relinks
  nearly every test executable: over half of 55 merges would each rewrite
  at least 75% of them, and a day of merges about 97% (estimated), so a
  Save after every merge repeats most of a Save's work many times a day.
  Time your own first build and record it
  ([Rust example](examples/rust-layerfs.md),
  [measurements](experiments/rust-build-shape.md),
  [Save cadence](experiments/build-save-reuse.md)).

## Rules

1. **Commit what must be kept.** Mounts and Sandboxes are disposable: their
   uncommitted work ends with them, and a machine restart closes every mount
   in the Sandbox. Commit often; unmount at the end of every step (a task's
   build mount ends with the task:
   [Rust example](examples/rust-layerfs.md#a-tasks-build)); a mount costs
   under a second. Delete what the next build will not reuse
   *before* committing; a Commit keeps what it recorded.
2. **A `file` call sees Commits only; a mount sees its Branch only at its
   next commit.** After `file` edits, run `workspace commit <ws> -m sync` or
   mount again before building. `workspace status` answers `branch_moved`
   when a mount is behind its Branch. A sync gives every file whose content
   it changed the time of the merge, so a mount with no edits of its own can
   still make a small Commit of those times: take the new head from its
   answer. Never sync a mount while a build runs in it.
3. **One writer per Branch.** Each agent works on its own Branch; work meets
   only through `branch merge`. On a shared Branch a broken file stops every
   agent at once, and nothing can check it before it lands: one bad
   `file apply` once left a head no test could import for 105 s. If the lead
   shares a Branch anyway, change shared files with `file edit` in small
   steps, and run the suite from a fresh mount right after each.
4. **Every build on reused output starts with the freshness step.** After a
   merge or fork, changed files can look older than the build output, and a
   build tool that compares file times takes stale output as fresh. Touch
   what changed since the last build (and, on output kept mounted from
   round to round, since any earlier round's source), in the source mount;
   never `workspace commit` that mount afterwards
   ([work](references/work.md#freshness)).
5. **Test a little per change, everything once per new `main`.** Per change:
   a compile check and one filtered test target. The full suite: once after
   `main` moves.
6. **Deliver by merging onto the latest `main`,** after reading the
   [gate](references/work.md#a-gate)'s output: publish once when the
   project has no git upstream; open a pull request when it has one, and
   let `main` take the upstream merge by a sync. Never `--force`.
7. **The user decides what is removed, compacted or upgraded.**
8. **Work on the project through `layerfs`, never through copies.** Read,
   create and change the project's files with `file` calls straight on your
   Branch: a new file with `file write --create` and its content in a
   heredoc, a change with `file edit`, a change across files with
   `file apply --patch -` and the diff in a heredoc. Never draft a project
   file in your scratch folder or with your harness's file tools and push it
   back: the copy is stale as soon as another agent commits. Scratch is for
   notes and copies of logs. Run every check, a syntax check included, with
   `workspace exec` in a Sandbox. What must run on this computer runs from
   an export of a Commit, never from a mount or the user's folder
   ([work](references/work.md#run-on-this-computer)). Never edit inside
   a mount or in the user's folder: a `file` call is a Commit every agent
   sees at once, and an edit in a mount is lost with it.
9. **Guard every write that creates or replaces a file.** `file write` over
   an existing file and `file apply` replace what is there without a
   warning, even work committed a second before.
   - Create a file with `file write --create`: refused `Conflict` if the path
     already exists.
   - Replace or patch a file with `--unchanged-since <commit>`, the Commit
     you read it at (`file read --json` answers it as `commit`): refused
     `Conflict` if the file changed between that Commit and the head the
     call starts from. A Commit that lands while the call runs is merged
     with it, a text file line by line, and the answer says `merged: true`:
     only a change to the same lines (or to a binary or oversized file) is
     refused. `--expected <head>` only on a build without
     `--unchanged-since` ([your build](#your-build)): on a busy Branch it
     refuses for every unrelated Commit, and a file call checks it only
     when it starts, as it does `--unchanged-since`.
   - On `Conflict`, read the file again and redo the change. A new file time
     alone counts as a change, and a `workspace commit` that took the file in
     may have given it one (rule 2).
   - `file edit` needs no guard: its old text must still be there.
10. **Check that every write landed before the next step.** A refused write
    changes nothing, and inside a chain its refusal is one line of output
    that scrolls past: a worker once went on as if a refused write had
    landed. Run each `layerfs` write (`file`, `branch`, `workspace commit`)
    as its own command, or end it with `|| exit` or read `$?` right after
    it; never chain writes with `;`. Then read its answer
    ([cli](references/cli.md#files-and-history)): `commit` is the new head,
    `unchanged: true` means nothing changed, exit 3 means unknown
    ([safety](#safety)).

## A task in tool calls

One Bash tool call can hold several `layerfs` calls; each write in it ends
with `|| exit`, so a refusal stops the call (rule 10). Each block below is
one tool call.

```bash
# 0. once per task: the installed build <I> against its target <T> (Your build)
layerfs --version --json | jq -r '.commit + (if .dirty then " dirty" else "" end) + " [" + (.features | join(",")) + "]"'    # <I> [features]
git ls-remote https://github.com/Ephemeral-AI-Lab/layerfs refs/heads/main             # <T>; developing LayerFS: the Store's sync Commit (update)
git -C <clone> fetch -q origin
git -C <clone> log --oneline <I>..<T>     # what the build lacks: empty means current
git -C <clone> log --oneline <T>..<I>     # what it has beyond the target: lines mean ahead
```

```bash
# 1. once per task: fork
layerfs branch fork --caller <caller> <project> <task> main
```

```bash
# 2. read, then edit or create; each change is a Commit
layerfs file grep --caller <caller> <project> <task> 'parseHeader' /src --include '*.ts'
layerfs file read --caller <caller> <project> <task> /src/parser.ts --line 40 --limit 60
layerfs file edit --caller <caller> <project> <task> /src/parser.ts --old-string '<old>' --new-string '<new>' -m 'parser: <why>' || exit
layerfs file write --caller <caller> <project> <task> /src/lexer.ts --create -m 'lexer: <why>' <<'EOF' || exit
<the new file's content>
EOF
```

```bash
# 3. build and test: mount, run, always unmount, keep the build's exit code
layerfs workspace mount --caller <caller> <project> <task> --sandbox <sandbox> --name <task> || exit
layerfs workspace exec --caller <caller> <sandbox>:<task> '<build and test> > $HOME/<task>.log 2>&1; rc=$?; tail -40 $HOME/<task>.log; exit $rc'
rc=$?
layerfs workspace unmount --caller <caller> <sandbox>:<task> --discard
exit $rc
```

Repeat 2 and 3 until it passes, then [deliver](references/deliver.md) and
[clean up](references/cleanup.md). Every call and option:
[cli](references/cli.md).

## Safety

- **Never remove a Store, its database or its volume.**
- **Never unmount another agent's Workspace or remove a Sandbox you did not
  make.** Exceptions: a Sandbox whose `sandbox doctor` says it has no record
  is recreated by whoever finds it ([diagnose](references/diagnose.md#common-failures));
  a lead unmounts the Workspaces of a subagent it has stopped
  ([several agents](examples/multi-agent.md#watch-the-pieces)).
- **Never pass `--force`** to `branch publish`, `workspace commit`,
  `sandbox remove`, or to `workspace mount` in a shared Sandbox: each one
  discards someone's work.
- **Never remove a Branch, compact or upgrade a Store** unless the user asks,
  plumbing Branches you made included: every Branch is the record. A taken
  name needs a fresh one (`-2`, the date, the head).
- **Never put a password on a command line.** Use `--password-stdin`.
- **Exit 3 means the outcome is unknown.** Read the state (`branch get`,
  `workspace status`) before running the call again.

## Done when

- `branch get <project> <task>` answers the Commit you tested: the `commit`
  of `workspace mount --detail` (or `workspace status <ws> --detail`).
- `commit diff <project> <task> --from main` lists only the paths the task
  meant to change.
- `workspace list --by <caller>` is empty.
- `home doctor` reports no error you caused.
- Your report names the LayerFS build you worked with (`layerfs --version`).

## Where the details are

| Page | Read it when |
| --- | --- |
| [setup](references/setup.md) | first time on a project: decide, machine, Store, Sandbox, import, the `setup` Branch, the record |
| [work](references/work.md) | each task: edit, run, build, test, run on this computer from an export, take newer `main`, resolve a conflict, resume a task |
| [deliver](references/deliver.md) | delivering a task: publishing to `main`, or a pull request when the project has a git upstream; review rounds; syncing `main`; exporting |
| [cli](references/cli.md) | every call and option, output and exit codes, sharp edges |
| [diagnose](references/diagnose.md) | a refusal, a doctor finding, a lost Sandbox, a stale build, a full disk; reading what a run did |
| [clean up](references/cleanup.md) | the end of a task |
| [update](references/update.md) | the installed build is behind its target: update from upstream, or build from the Store when you develop LayerFS; or it lacks a feature (`tls`): add it at the same commit |
| [Rust example](examples/rust-layerfs.md) | a Rust (cargo) project, or any project whose build takes minutes: two Stores and one kept build of `main`, the decided shape |
| [TypeScript example](examples/node-typescript.md) | installing dependencies is the slow part |
| [several agents](examples/multi-agent.md) | a task split between a lead and subagents |
| [experiments](experiments/README.md) | before changing a default: what was measured, why it was chosen, and the lessons that shaped the skill |
| [contribute-to-layerfs](../contribute-to-layerfs/SKILL.md) | filing an issue or opening a pull request on a LayerFS repository |
