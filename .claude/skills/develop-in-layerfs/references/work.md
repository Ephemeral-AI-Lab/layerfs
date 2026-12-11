# Work on a task

> **Status:** Current general guide. LayerFS 2.0, 2026-12-11. A task step
> by step with the `layerfs` command, its rules and its measured costs. Every
> call's options are in [cli](cli.md).

**Contents:** [Start](#start) · [Read and edit](#read-and-edit) · [Run commands](#run-commands) · [Build](#build) · [Freshness](#freshness) · [Test](#test) · [Take newer main](#take-newer-main) · [Deliver](#deliver) · [Several agents](#several-agents) · [What it costs](#what-it-costs) · [Developing LayerFS itself](#developing-layerfs-itself)

| Step | Do | Why |
| --- | --- | --- |
| 1. Start | set the caller, fork a task Branch from `main` | a Branch is the worktree and the record |
| 2. Read and edit | `file` calls on the Branch; one Commit per change | every agent sees each change at once |
| 3. Run | mount in a Sandbox, `exec`, then commit or discard, unmount | a mount sees the Branch only at its next commit |
| 4. Build | per the build profile | build tools reuse work only at stable paths and times |
| 5. Test | a fast tier per task, the full suite once per new `main` | minutes per change |
| 6. Newer `main` | `branch merge`, remount | a mount does not follow its Branch |
| 7. Deliver | [init and export](init-export.md#deliver-to-main) | merge onto the latest `main`, then publish once |

## Start

```bash
layerfs branch fork --caller <caller> <store>/<project> <task> main
```

Pass `--caller <caller>` on every call; it is left out of the shorter
examples below.

- A fork copies nothing: 0.04–0.08 s (#887, 2026-12-02).
- The task Branch is kept after delivery as the record. Never remove another
  agent's task Branch.
- When another agent may write the same Branch, pass `--expected <commit>`:
  the write refuses `Conflict` instead of overwriting.

## Read and edit

Your harness's own file tools and scratch folder are for notes, scripts and
output you throw away. The project's files are read and edited with `file`
calls on your Branch (`SKILL.md` rule 8): no mount, export or local copy,
and each change is a Commit other agents see at once. Never edit in a
mount: the change is invisible until that mount commits, and lost with it.

```text
layerfs file grep <p> <task> 'fn open_store' /engine --include '*.rs'
layerfs file read <p> <task> /engine/src/store.rs --line 120 --limit 60
layerfs file edit <p> <task> /engine/src/store.rs --old-string 'retry(3)' --new-string 'once()' -m 'store: one attempt'
layerfs file apply <p> <task> --patch rename.diff -m 'rename Store::open'   # a unified diff: several files, one Commit
```

- One logical change per Commit; the message is what the next agent and the
  delivery read.
- `file apply` is the call for a change that must land together (a move and
  its import rewrite).
- A diff for `file apply` may be written anywhere (your scratch folder, a
  heredoc); the Branch is what holds the result.

## Run commands

Mount, run and unmount in one Bash tool call, and unmount even when the
command fails:

```bash
layerfs workspace mount --caller <caller> <p> <task> --sandbox <s> --name <n> || exit
layerfs workspace exec --caller <caller> <s>:<n> '<command>' --stream
rc=$?
layerfs workspace commit --caller <caller> <s>:<n> -m '<what it made>'     # only when a later step starts from it
layerfs workspace unmount --caller <caller> <s>:<n> --discard
exit $rc
```

- **The Sandbox is the default place to run.** On `docker` unless the user
  named another machine ([setup](setup.md#2-machines)); a host mount only
  for git, a pull request, or a check that needs this host's platform.
- **`main` cannot be mounted**: fork a Branch.
- **A mount is the whole tree, unfiltered.** `.gitignore` keeps nothing out
  of a `workspace commit`; `--discard` and pruning do.
- **A mount sees its Branch only at its next commit.** After `file` edits,
  `workspace commit <ws> -m sync` (or remount) before the next build.
- **Output:** up to 1 MiB comes back inline. For a long build, redirect to a
  log in the Sandbox (`> $HOME/logs/build.log 2>&1; tail -40 …`) and read
  more of it with another `exec` (`grep`, `sed -n`). Never rerun a build to
  see more output.
- **Long commands** keep running if the client goes away;
  `workspace cancel <ws>` ends them, and unmount is `Busy` until they end.

**One-shot or long-lived.** Mount, exec, commit and unmount together cost
0.15–0.25 s (#887, 2026-12-02), so the default is one mount per step.

| Situation | Workspace |
| --- | --- |
| a check, a format, a quick test | one-shot: mount, exec, `--discard` or commit, unmount |
| a build iterated before its result is worth keeping | mounted for the task, committed once at the end |
| a dev server, a watcher, a daemon under test | mounted while it runs |
| keeping it warm for the next task | never: commit, unmount, and mount again next time |

## Build

| Profile (from the agent guide) | What to do |
| --- | --- |
| committed dependencies | install in the Sandbox once and commit the result; reinstall after a merge that changed the lockfile |
| build output kept | output on a build Branch of `<project>-target`, one writer, fixed names, pruned before each commit ([example](../examples/rust-layerfs.md)) |

- **Fixed names keep a build warm.** A compiler's fingerprints include the
  path. A Workspace's path follows its name, so the same name in the same
  Sandbox lands on the same path; a new name costs a rebuild. Name the
  mounts after the build Branch (`<build>-src`, `<build>-target`), never
  after a task or a session. A second mount of a name in that Sandbox is
  refused `Exists`, which keeps one writer.
- **`--writeback` for build output.** It caches writes in the kernel, which
  speeds a write-heavy build; commit, status and a normal unmount write the
  cache out first. Use it on a build output mount with one writer. Leave it
  off for source, for a mount several processes or agents share, and where
  merged Commits land in files a command holds open. Refused on a macOS
  host mount.
- **Commit output only when a later step starts from it.** Otherwise end the
  mount with `--discard`: the output goes, the source edits stay on the
  Branch.
- **Prune before the Commit.** Ask the build tool which artifacts the next
  build reuses, delete the rest, then commit. One lab freed 46.6 GB of 75
  (#350, 2026-12-08).
- **Same paths, same flags.** A build Branch forked to another path, or
  built with other features, rebuilds and stores almost everything again
  ([costs](#what-it-costs)).

## Freshness

A build is fresh only when the tool sees every difference from what it last
built. A merge stamps the files it changed with the merge time, so a reused
output tree can look newer than it is. A Commit keeps a change to a file's
time alone since layerfs-project#387.

1. Record in the agent guide what the tool compares: file times, content
   hashes, or both.
2. Content hashes: nothing else is needed.
3. File times: before building on a reused output tree, touch every path
   that differs from the tree last fully built, or clean that part.

## Test

| When | Run | How often |
| --- | --- | --- |
| after an edit | a compile or type check of the changed unit (seconds) | many times |
| after a change works | one test target with a filter | a few times |
| before delivery | linters over the changed part, then the targets the change names | once |
| per new `main` | the full suite, batched across landings | once per `main` |

- **Cap memory per run.** Every Sandbox on a machine shares its memory; a
  test run that spawns a job per core can be killed (9 OOM kills in one run,
  Quarry F24). Set the tool's parallelism from free memory
  (`machine stats <m>`): `CARGO_BUILD_JOBS`, `--test-threads`, `-j`,
  `NODE_OPTIONS=--max-old-space-size`, passed with `--env` or in the
  command.
- **Bound every run** with the project's own timeout, and `workspace cancel`
  a run that hangs.
- A failure belongs to your change, to `main` as it was, or to the
  environment (a missing tool, memory, a port). Run the same test on `main`
  before chasing it; report the last two, do not fix them.
- Keep a baseline of `main`'s tests so a red suite is sorted in minutes.
- Never rerun an identical command for a better look: read the saved log.
  In one lab about 45% of compile calls had no edit since the previous one
  (#350, 2026-12-08).

## Take newer `main`

1. `layerfs branch merge <p> <task> main`: a fast-forward when the task
   gained nothing, else one merge Commit.
2. Remount, or `workspace commit` the mount; it does not follow the Branch.
3. Rebuild only what the merge changed, with the freshness step.

## Deliver

Follow [init and export](init-export.md#deliver-to-main): merge onto the
latest `main` as `<task>-pub`, build and test that tree, one git commit on a
host mount, then `branch publish --expected <main's head>`.

## Several agents

One writer per Branch, instructions per piece, and the lead merges:
[several agents](../examples/multi-agent.md). Read the project's own agent
rules (`AGENTS.md` or equivalent) first; they override this skill's
defaults.

## What it costs

| Call | Time (#887, 2026-12-02) |
| --- | --- |
| `branch fork` | 0.04–0.08 s |
| mount, exec, commit, unmount | 0.15–0.25 s |
| `workspace exec true` | 0.02 s |
| `workspace commit`, nothing changed | 0.12 s |
| `workspace commit`, 893 MB new | 4.7 s |
| `workspace status`, a large change | 1.3–2.1 s |
| `branch publish` | 0.06 s |

Storage, from a build Store holding LayerFS's Rust output (2026-12-11):

| What | Store growth |
| --- | --- |
| a fork | nothing: it shares every object |
| rebuilding one crate on a warm build Branch | +65 MB (commit 15 s) |
| rebuilding 10 crates | +0.70 GB (commit 151 s) |
| rebuilding 34 crates | +7.7 GB |
| the whole Store: 75 Branches, 10 distinct heads | 324 GB of content stored in 91 GB |

Content is deduplicated within a Store and compressed about 3.6×. A chain
of builds on one Branch shares nearly everything; independent builds of the
same source share little, because compiled output differs with its path,
flags and time. Keep one warm build Branch per builder rather than many
cold ones. One host and one Store; a different build differs.

## Developing LayerFS itself

When the project *is* LayerFS, the runtime you use is older than the code
you develop.

- Stage a new runtime in its own folder from its own build; never overwrite
  the runtime other agents use.
- Never test a change against the Store you work in: use a scratch home
  (`LAYERFS_ROOT`), a scratch Store and a throwaway project.
- Stay off the user's default root, ports and credentials unless the task is
  about them. Publish only when the user asks for a delivery.
