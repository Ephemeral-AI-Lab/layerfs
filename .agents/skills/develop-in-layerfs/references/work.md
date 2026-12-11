# Work on a task

> **Status:** Current general guide. LayerFS 2.0, 2026-12-11. The per-task
> loop, its rules and the measured costs of a Workspace per call.

**Contents:** [Start](#start) · [Read and edit](#read-and-edit) · [Run commands](#run-commands) · [Build](#build) · [Freshness](#freshness) · [Test](#test) · [Take newer main](#take-newer-main) · [Deliver](#deliver) · [Several agents](#several-agents-on-one-project) · [What it costs](#what-it-costs)

## The task, in order

| Step | Do | Why |
| --- | --- | --- |
| 1. Start | set the caller, fork a task Branch from `main` | a Branch is the worktree and the record |
| 2. Read | `file read`, `grep`, `glob`, `list` | reads see committed state only |
| 3. Edit | `file edit`, `write`, `apply`, `rm`; one Commit per call | every change is recorded at once |
| 4. Run | mount, `exec`, `commit`, `unmount` | commands see the tree only at its next commit |
| 5. Build | per the build profile: committed dependencies, or output kept warm in a project of its own | build tools reuse work only at stable paths and times |
| 6. Test | a fast tier per task, the full suite once per new `main` | minutes per change; not someone else's failures |
| 7. Newer `main` | commit, `branch merge`, remount | a mount does not follow its Branch |
| 8. Deliver | [init and export](init-export.md#deliver-to-main) | merge onto the latest `main`, then publish |
| 9. Several agents | one writer per Branch, briefs, merge through Commits | no lock waits, no lost work |

## Start

```text
export LAYERFS_CALLER=<agent>_<session>          # once per task; every call names it
layerfs branch fork <store>/<project> <task> main
```

- The Branch is the worktree: nothing is copied, so a fork takes 0.04–0.08 s
  (#887, 2026-12-02).
- A task Branch is kept after delivery as the record. Delivery happens on
  `<task>-pub`, which is plumbing: the one who made it may remove it once
  the publication is on `main` or it was abandoned after a `Conflict`.
  Never remove another agent's task Branch.
- When a call must not land on a head that moved, pass `--expected <commit>`:
  the write, merge or publish then refuses `Conflict` instead of overwriting.

## Read and edit

Your harness's own file tools and a local scratch folder are yours for notes,
scripts and output you will throw away. For the project's files, prefer the
calls below (`SKILL.md` rule 11): they work on the Branch directly, need no
mount, export or local copy, and each change is a Commit other agents see at
once. Do not edit through a mount, in a Sandbox or on the host, when a `file`
call does the job: the mount sees the change only at its next commit, and
nobody else sees it before then. After `file` changes, commit the mount
(`workspace commit <ws> -m sync`) before the next build so it sees them.

| Call | Note |
| --- | --- |
| `file read <p> <b> <path> [--at C] [--line N] [--limit N]` | a window of text, not the whole file; a binary file answers `binary: true` and its `size`, with no `text` |
| `file grep <p> <b> <pattern> [path ...] [--include G] [--exclude G] [--fixed]` | a regular expression by default; `--fixed` for literal text; `--exclude <folder>` skips a whole tree |
| `file glob`, `file list` | paths under a folder, paged |
| `file edit <p> <b> <path> --old-string S --new-string T -m M` | the text must occur exactly once; `--replace-all` for every occurrence |
| `file write <p> <b> <path> -m M` | content from stdin or `--from`; one Commit |
| `file apply <p> <b> -m M` | a list of changes or a patch; one Commit, all or none; `--patch -` reads a unified diff from stdin, the easiest form for a multi-line change |
| `file rm`, `file mkdir`, `file mv`, `file cp` | each one Commit |

- A write to `main` is refused; fork a Branch.
- `file apply` is the one call for a change that must land together (a move
  and its import rewrite, a rename and the files that mention it).
- One logical change per Commit: a message naming the change is what the
  next agent and the delivery read.
- `--json` gives a script one line; `--detail` gives every field.

## Run commands

| Call | Note |
| --- | --- |
| `layerfs sandbox create <name> [--machine M] [--workspaces K]` | an environment on a machine; bound to no project; share it |
| `layerfs workspace mount <project> <branch> --sandbox <name> [--name N]` | answers a handle `<sandbox>:<name>`; starts the Store's daemon there if none runs |
| `layerfs workspace mount <project> <branch> --host [--path <empty folder>] [--name N]` | a host mount, handle `host:<name>`; refused on Windows and as root |
| `layerfs workspace exec <ws> '<command>' [--cwd D] [--env K=V] [--stream]` | one `bash -c`; output arrives after it ends unless `--stream` |
| `layerfs workspace commit <ws> -m M` | saves the mount's changes; merges first if the Branch moved |
| `layerfs workspace status <ws>`; `workspace changes <ws>` | `status` answers the first 20 uncommitted entries; `changes` pages every path |
| `layerfs workspace unmount <ws> [--discard] [--force]` | `--discard` drops uncommitted changes |

- `main` cannot be mounted: fork a Branch.
- **A mount is the whole tree, unfiltered.** `.gitignore` does not keep a
  build product out of a `workspace commit`; only how you work does.
- **A mount sees its Branch only at its next commit.** Your `file` writes and
  other agents' Commits arrive then, not before. After a merge by another
  process, remount, or `workspace commit` from the mount to sync it.
- **Output:** up to 1 MiB comes back inline; a longer stream is kept to a
  file whose name the answer gives, and `--stream` passes all of it. Save a
  long build's output to a file in the Workspace and read it with `file`
  calls. Never rerun a build to see more output.
- **Long commands:** start one, wait for that run, and read its log. A run
  that outlives a client keeps going; `workspace cancel <ws> [--exec <id>]`
  ends it deliberately.
- **Unmount is `Busy` while a command runs**; end the command or use
  `--force`, which cancels it.
- **One-shot or long-lived:** mount, exec, commit and unmount together cost
  0.15–0.25 s (#887, 2026-12-02), so the default is one Workspace per step.
  Keep one mounted only for work that needs it between steps
  ([example](../examples/workspace-lifetime.md)).

## Build

Apply the profile chosen in `PROJECT.md`:

| Profile | What to do |
| --- | --- |
| committed dependencies | install once, commit the result; after a merge that changed the lockfile, install again before building |
| build output kept | output in its own project, one writer per build Branch, fixed Workspace names, prune before committing |

- **Fixed names keep a build warm.** A compiler's fingerprints include the
  path and the flags. A Workspace's path follows its name: mounted again
  under the same name, in the same Sandbox, it lands on the same path; a new
  name costs a rebuild. Without `--name` the name is the Branch's, so a task
  Branch gives a new path every task. Name the source and output Workspaces
  after the build Branch (`<build>-src`, `<build>-target`), never after a
  task or a session; the build Branch's one writer is the one using the
  names, and a second mount of a name in that Sandbox is refused `Exists`.
- **One writer per build Branch.** Two builds appending to one output tree
  produce a tree neither of them tested.
- **Commit output only when a later step starts from it** (a handoff, a
  continuation, a refreshed base). Otherwise end the mount with `--discard`:
  the output goes, the source edits stay on the Branch.
- **Prune before the Commit.** Ask the build tool to list the artifacts the
  next build will reuse, delete the rest (stale variants and old test
  executables), then commit. In one lab this freed 46.6 GB of 75 (#350,
  2026-12-08).
- A Commit of 893 MB took 4.7 s and 3.9 GB already stored took 3.25 s
  (#887, 2026-12-02); a commit with no change took 0.12 s.

## Freshness

A build is fresh only when the tool sees every difference from what it last
built. A merge stamps the files it changed with the merge time, so a reused
output tree can look newer than it is. A Commit saves a change to a file's
time alone (a bare touch, an identical rewrite) since layerfs-project#387;
an older `layerfs` dropped it.

1. In `PROJECT.md`, record what the build tool uses: file times, a content
   hash, or both.
2. If it hashes content, nothing else is needed.
3. If it compares times, before building on a reused output tree, touch every
   path that differs from the tree last fully built — or clean that part.
4. With a `layerfs` older than layerfs-project#387, if the tool's own record
   of the last build is a file's time (a dep-info file, a manifest), save
   those times before the Commit and restore them at the next mount. A lab
   went from 4 min 11 s to 1.2 s per task this way (#350, 2026-12-08).

## Test

| When | Run | How often |
| --- | --- | --- |
| after an edit | a compile or type check of the changed unit (seconds) | many times |
| after a change works | one test target with a filter, not every target | a few times |
| before delivery | linters over the changed part, then the targets the change names | once |
| per new `main` | the full suite, batched across landings | once per `main` |

- A failure belongs to one of three: your change, `main` as it was, or the
  environment (a missing tool, a memory limit, a port). Check the same test
  on `main` before chasing it; report the last two, do not fix them.
- Keep a baseline of `main`'s tests, so a red suite is sorted in minutes.
- Never rerun an identical command for a better look: save the output and read
  it. In one lab about 45% of compile calls had no edit since the previous
  one (#350, 2026-12-08).

## Take newer `main`

1. Commit what is on your Branch (the merge needs a clean head).
2. `layerfs branch merge <project> <task> main` — a fast-forward when the task
   gained nothing, otherwise one merge Commit.
3. Remount the Workspace; it does not follow the Branch by itself.
4. Rebuild only what the merge changed, with the freshness step above.

## Deliver

Follow [init and export](init-export.md#deliver-to-main): merge onto the
latest `main` as `<task>-pub`, build and test that tree, one git commit, then
`branch publish --expected <main's head>`.

## Several agents on one project

| Step | Lead | Piece agent |
| --- | --- | --- |
| 0 | read the project's own agent rules first (`AGENTS.md` or equivalent): their checks and ownership override this skill's defaults | read the same rules before its first edit |
| 1 | fork the task Branch; write a brief per piece ([template](../assets/BRIEF.md)): goal, files owned, its Branch, its caller name | — |
| 2 | — | fork its own Branch from the task Branch; set the caller from the brief on every call |
| 3 | — | edit only the files it owns; commit; report its head Commit |
| 4 | merge each piece's Branch into the task Branch, one at a time; resolve conflicts with `file` calls; build and test once | — |
| 5 | deliver | — |

- **Never two writers on one Branch.** Each piece gets its own; a merge is a
  Commit, not a lock.
- **Never two builds on one build Branch.** Share the source Branch and give
  each build its own output tree, or take turns.
- **A piece never reads another piece's uncommitted work.** If it needs it,
  the other piece commits first.
- **Check:** `commit list` shows each piece's Commits under its own caller;
  `branch get` on the task Branch shows the merge heads.

## What it costs

| Call | Time |
| --- | --- |
| `branch fork` | 0.04–0.08 s |
| `workspace mount`, host | 0.05–0.12 s |
| `workspace unmount` | 0.14 s |
| mount, exec, commit, unmount | 0.15–0.25 s |
| `workspace commit`, nothing changed | 0.12 s |
| `workspace commit`, 893 MB new | 4.7 s |
| `workspace exec true` | 0.02 s |
| `branch publish` | 0.06 s |
| `workspace status`, large change | 1.3–2.1 s |

Single observations on one macOS host and a Docker machine (#887,
2026-12-02); a different host, filesystem or build differs.
