# Work on a task

Each task, step by step. Add `--caller <caller>` to every call; the short
examples leave it out. Every option is in [cli](cli.md).

**Contents:** [Start](#start) · [Read and edit](#read-and-edit) · [Run commands](#run-commands) · [Build](#build) · [Freshness](#freshness) · [Test](#test) · [Run on this computer](#run-on-this-computer) · [Take newer main](#take-newer-main) · [Resolve a conflict](#resolve-a-conflict) · [Resume a task](#resume-a-task)

## Start

```bash
layerfs branch fork --caller <caller> <project> <task> main
```

- Fork from `setup` instead while the project's `setup` Branch is not yet
  published ([setup](setup.md#2-in-order), step 9).
- A fork copies nothing and takes well under a second.
- Never write to another agent's Branch.

## Read and edit

The project's files are read and edited with `file` calls on your Branch
(rule 8). No mount is needed, and each change is a Commit every agent sees.

```bash
layerfs file grep --caller <caller> <project> <task> 'fn open_store' /engine --include '*.rs'
layerfs file read --caller <caller> <project> <task> /engine/src/store.rs --line 120 --limit 60
layerfs file edit --caller <caller> <project> <task> /engine/src/store.rs --old-string 'retry(3)' --new-string 'once()' -m 'store: one attempt'
layerfs file write --caller <caller> <project> <task> /engine/src/retry.rs --create -m 'store: retry policy' <<'EOF'
pub fn once() {}
EOF
```

A change across several files that must land together, as one diff on
stdin, read and guarded at one Commit:

```bash
H=$(layerfs branch get --caller <caller> <project> <task> --json | jq -r .commit)
layerfs file read --caller <caller> <project> <task> /engine/src/store.rs --at "$H" --limit 40
layerfs file apply --caller <caller> <project> <task> --patch - --unchanged-since "$H" -m 'rename Store::open' <<'EOF'
--- a/engine/src/store.rs
+++ b/engine/src/store.rs
@@ -1,1 +1,1 @@
-pub fn open() {}
+pub fn open_store() {}
--- /dev/null
+++ b/engine/src/open.rs
@@ -0,0 +1,1 @@
+pub use crate::store::open_store;
EOF
```

- **Create** a file with `file write --create` and its content in a quoted
  heredoc (`<<'EOF'`), straight on your Branch, never in scratch first
  (rule 8). It is refused `Conflict` if another agent created it first.
- **Change** a file with `file edit`: the old text must occur exactly once;
  `--replace-all` changes every occurrence. Several
  `--old-string`/`--new-string` pairs in one call are one Commit.
- **Replace** a whole file (`file write` over it, or `file apply`) only with
  `--unchanged-since <commit>`, the Commit you read it at (rule 9;
  `file read --json` answers it as `commit`). For several files, read them
  all `--at` one Commit, as above.
- `file apply --patch -` lands every file in one Commit, or none. A new
  file is `--- /dev/null`; the format is in [cli](cli.md#files-and-history).
- One logical change per Commit, with a message that says why.

**`file read` answers one window**, about 46 KB of text; `next_line` and
`next_offset` mark the rest, and `size` is the whole file's bytes. One
`file read --json | jq -j .text` keeps only that first window, and a write
of it cuts the file. To copy a file or folder from another Branch or Commit,
use `file cp --from` ([resolve a conflict](#resolve-a-conflict)): no bytes
leave the Store, and binary files copy too. Only when you need the text
itself, page with `--line <next_line> --at <commit>` until there is no
`next_line`:

```bash
whole() {  # whole <branch> <path> <commit>: every page of a file's text at <commit>
  local at=1 page
  while [ -n "$at" ]; do
    page=$(layerfs file read --caller <caller> <project> "$1" "$2" --at "$3" --line "$at" --json) || return
    jq -j .text <<<"$page"
    at=$(jq -r '.next_line // empty' <<<"$page")
  done
}
```

## Run commands

Mount, run and unmount in one Bash tool call, and unmount even when the
command fails:

```bash
layerfs workspace mount --caller <caller> <project> <task> --sandbox <sandbox> --name <task> || exit
layerfs workspace exec --caller <caller> <sandbox>:<task> '<command> > $HOME/<task>.log 2>&1; rc=$?; tail -40 $HOME/<task>.log; exit $rc'
rc=$?
layerfs workspace commit --caller <caller> <sandbox>:<task> -m '<what it made>' || rc=$?    # only when a later step starts from it
layerfs workspace unmount --caller <caller> <sandbox>:<task> --discard
exit $rc
```

- **Where:** the Sandbox, on `docker` unless the user named another machine.
  A host mount only for git and a pull request; what must run on this
  computer runs from an export ([below](#run-on-this-computer)).
- **`main` cannot be mounted** ("main is the project's published line, not
  a Branch"). To build or test `main`, fork a check Branch from it
  (`branch fork <project> check-<n>`) and mount that.
- **A mount is committed whole.** `.gitignore` keeps nothing out of a
  `workspace commit`; end with `--discard` to drop build and test output.
- **Logs:** `workspace exec` answers up to 1 MiB of output. Write a long
  log to `$HOME` in the Sandbox and read more of it with another
  `workspace exec` (`grep`, `sed -n`), while the Workspace is still mounted
  or before the Sandbox is recreated. Never rerun a build to see more
  output.
- **`$HOME` is shared.** Every Workspace in a Sandbox has the same `$HOME`
  (`/layerfs/home`). Keep your files there under your own name: the log as
  `$HOME/<task>.log`, test folders and scratch homes under `$HOME/<task>/`.
  Remove them when the task ends. A shared name lets another agent's run
  overwrite yours.
- **A long run:** start the `workspace exec` call itself with your
  harness's background run (for example Bash `run_in_background`), writing
  its log to `$HOME`. Check it with another `workspace exec <ws> 'tail -5
  $HOME/<task>.log'`; stop it with `workspace cancel <ws>`. Never detach it
  inside the command (`nohup … &`): a detached process escapes
  `workspace cancel` and keeps running after the task.
- `workspace exec` has no `--timeout`: bound a long gate inside the
  command, `'timeout 1800 cargo test …'`, and read exit 124 as the
  deadline, not a failure of the code.
- **Wait in a bounded loop:** check, pause, check again, up to a deadline
  set from the run's own timeout; at the deadline, `workspace cancel` and
  report. Never wait on a watcher, a notification or a background job you
  do not poll: it may never fire.
- `workspace unmount` is refused `Busy` while a command runs, and while a
  process it started is left running. Stop everything in the same command.
- **A server smoke test** starts, checks and stops the server in one `exec`:
  `'timeout 30 node server.js & pid=$!; sleep 1; curl -fsS localhost:3000/ >/dev/null; rc=$?; kill $pid; wait; exit $rc'`.
- **The Commit you tested** is the `commit` of `workspace mount --detail`,
  or of `workspace status <ws> --detail` (with `branch_head`).
- **One-shot or kept:** one mount per step is the default. Keep a mount for
  a dev server, a watcher, or a build iterated before its result is worth
  keeping; never keep one from one task to the next.

## Build

| Profile (from the record) | What to do |
| --- | --- |
| committed dependencies | after a merge that changed the lockfile, install again in the Sandbox and commit the install |
| build output kept | mount the main build Branch under fixed mount names, build, and discard; only the main build's writer saves ([Rust example](../examples/rust-layerfs.md)) |

- **Fixed names keep a build warm.** A compiler's records include absolute
  paths. A Workspace's path follows its name alone,
  `/layerfs/workspaces/<name>` in every Sandbox: the same name lands on the
  same path in any Sandbox; a new name rebuilds everything. Name the
  mounts after the build Branch (`<build>-src`, `<build>-target`), never
  after a task or a session.
- **`--writeback` on build output only.** It caches writes in the kernel and
  speeds a write-heavy build; commit, status and unmount write the cache out
  first. Use it on a build output mount with one writer. Leave it off for
  source and for any mount that several processes or agents share.
- **Commit output only when a later step starts from it.** Otherwise unmount
  with `--discard`.
- **Prune before the Commit.** Ask the build tool which artifacts the next
  build reuses, delete the rest, then commit.
- **One main build Branch that tasks mount and discard.** Builds along one
  Branch share almost all their storage; independent builds of the same
  source share little, because compiled output differs by path and flags.

## Freshness

After a merge or fork, files that differ from the last build can look older
than its output (a merge gives them the merge time). A build tool that
compares file times then takes stale output as fresh: a gate once ran 64 of
2031 tests and reported a pass. Any output you did not build yourself is
reused output: one shared by several Branches, or forked from another
Branch's build Branch. Built after your merge, it is newer than every file
you changed: a release build once finished in 0 s and compiled nothing. The merge time is the merge's own clock, so
two merges of the same sides differ only in those times: `commit diff`
between them lists the paths as `mtime`, not `modified`; a saved `touch`
reads `mtime` too, and a file saved through a rename with the same bytes
(a `git checkout` back, an editor) reads `identity`. A `touch` stays on its Branch: publish and merge give a
file with the same bytes, and a folder with the same listing, the
destination's time.

A mount that takes in its Branch's Commits with `workspace commit` needs no
`touch` for them when the output was built from that same mount: each file
whose content the merge changed gets the time of the merge, in the mount and
in the Commit, unless `/.lww` names it. Do it while no build runs there: one
that runs during the commit can read the old source and look newer than the
new one. Build soon after it: a later Commit can give the same bytes an
earlier time (`commit --force`, `touch -d`, `cp -p`). If a `workspace commit`
failed or its answer was lost, output built between it and the next one can
be stale: after the next one, `touch` the files it took in and build again.
A `layerfs` built before `c5a7b464f` (#1416) keeps the old times:
`touch` those files too. Every other reused output still needs the step
below.

The record says what the build tool compares. Content hashes: nothing to do.
File times: every build on reused output starts with this step, not only
the first after a merge.

1. `<built>` is the source Commit the output was last built from (record it
   in the output's Commit message, as the
   [Rust example](../examples/rust-layerfs.md#the-main-build) does).
2. In the source mount, `touch` every path
   `commit diff <project> <source commit> --from <built>` lists. Past 1000
   paths, page with `--cursor`, or clean the output.
3. Never `workspace commit` the source mount after touching it: the Commit
   can record time-only changes. Unmount it `--discard`.
4. Output kept mounted from round to round (a task's build): `<built>` is
   the source of the build that mount came from, not the build Branch's
   current head, and each round also touches every path that differs from
   any earlier round's source. `commit diff` lists time-only changes
   (`mtime`) too, so a file that `file` calls change back to `<built>`'s
   bytes is listed from `<built>` already; the earlier rounds catch a file a
   merge restored to `<built>`'s bytes and time (not reproduced), whose kept
   output was built from the task's version. Every file the task changed
   then rebuilds each round: the cost of staying correct
   ([Rust example](../examples/rust-layerfs.md#a-tasks-build)).

## Test

| When | Run | How often |
| --- | --- | --- |
| after an edit | a compile or type check of the changed unit | many times |
| after a change works | one test target with a filter | a few times |
| before delivery | the linters over the changed files, then the targets the change touches | once |
| after `main` moves | the full suite | once per new `main` |

- **Cap memory.** Every Sandbox on a machine shares its memory; a test run
  that starts a job per core can be killed (exit 137). Set the parallelism
  from free memory (`machine stats <machine>`): `CARGO_BUILD_JOBS`,
  `--test-threads`, `-j`, `NODE_OPTIONS=--max-old-space-size`, passed with
  `--env` or in the command.
- **Bound every run** with the project's own timeout; `workspace cancel` a
  run that hangs.
- **Before chasing a failure, run the same test on `main`.** `main` cannot
  be mounted, so fork a check Branch, run it and unmount; the Branch
  stays:

  ```bash
  layerfs branch fork --caller <caller> <project> check-<n> main
  # mount check-<n>, run the one test, unmount --discard
  ```

  A failure that also happens on `main`, or comes from the environment (a
  missing tool, memory, a port), is reported, not fixed.

### A gate

The checks before a publish, in one `exec` that exits honestly: every step
runs, each prints its exit code, the test step prints its counts, and any
failure exits non-zero.

```bash
layerfs workspace exec --caller <caller> <ws> '
mkdir -p $HOME/<task>; fail=0
run() { n=$1; shift; "$@" > $HOME/<task>/$n.log 2>&1; rc=$?; echo "$n: exit $rc"; [ $rc = 0 ] || fail=1; }
run lint <lint command>
run test <test command>
grep -E "<the runner summary line>" $HOME/<task>/test.log
exit $fail'
```

- Take `rc=$?` straight after the command: `cmd | tail` exits with `tail`'s
  code. `set -e` also exits honestly, but stops at the first failure.
- **Never chain `gate && publish`.** Read the output first: every step
  `exit 0`, and the test total equal to the last full run's (2031/2031). Far
  fewer tests means stale output: run the freshness step and gate again.
- **On a failure, publish nothing.** Fix it on `<task>` with `file` calls
  and gate again, or report it if it also fails on `main`.

## Run on this computer

Some runs cannot happen in a Sandbox: a program on this computer that loads
the build (an app that loads a plugin folder, an editor that loads an
extension, a desktop app), a check that needs this host's platform (a macOS
browser, code signing), a tool that exists only here. Run them from an
export: a copy of a Commit in a folder on this computer, on local disk. A
host mount is for git and a pull request only (on macOS it is NFS).

1. **Commit what the program reads.** Export reads Commits only: build in
   the Sandbox and `workspace commit` the output. A project whose output
   runs here keeps it committed, under `/.lww`; one that never commits
   output builds and commits on a plumbing Branch `run-<task>` forked from
   `<task>`, and exports that.
2. **Export only what it reads** into one fixed folder `<run>` the user
   agrees on: outside the home, never the user's working folder. `--path`
   takes one folder or file; export each into its own place.
3. **Swap, never write over.** The destination must be absent or an empty
   folder, and a file needs an absent one. For a program that is running,
   export beside the old copy and rename, so it never reads a half-written
   folder:

   ```bash
   layerfs project export --caller <caller> <project> <run>/lib.new --branch <task> --path /lib || exit
   rm -rf <run>/lib && mv <run>/lib.new <run>/lib
   rm -f <run>/package.json && layerfs project export --caller <caller> <project> <run>/package.json --branch <task> --path /package.json || exit
   ```

4. **Dependencies with native code belong to one platform.** A
   `node_modules`, `.venv` or Cargo target made in the Linux Sandbox does
   not run on macOS, and the reverse. Install them on this host, in
   `<run>`, from the exported lockfile, once, and again only when the
   lockfile changes. Export only what runs anywhere: bundled JavaScript,
   data, documents.
5. **Run it from `<run>`, and say so.** A run here is not a `workspace
   exec`: the report names what ran on this computer and the Commit it
   read.

- The export is a copy: an edit in `<run>` is not a Commit and is lost at
  the next export. Change the project with `file` calls.
- `--at <commit>` exports exactly the Commit you tested, not the head.
- `--build-against <commit>` gives the files changed since that Commit the
  current time, for a build tool on this host that compares times with
  output it kept ([freshness](#freshness)).
- Measured (2026-12-13, a DeepSeek Harness plugin whose `lib/` the
  harness on macOS loads): `--path /lib`, 5 files, 5.4 MiB, 0.4 s.

## Take newer `main`

1. `layerfs branch merge <project> <task> main`: merges `main` into your
   task Branch. A fast-forward when the task gained nothing, else one merge
   Commit. A `Conflict` changes nothing ([resolve it](#resolve-a-conflict)).
2. Mount again; an old mount does not follow its Branch.
3. Rebuild, with the freshness step.

## Resolve a conflict

A `branch merge` refused `Conflict` changes nothing, and its `conflicts`
lists the paths both sides changed differently. For each path: make your
Branch hold the other side's version, merge, then put your change back.
Run the lines one at a time and read each answer (rule 10).

```bash
H=$(layerfs branch get --caller <caller> <project> <task> --json | jq -r .commit)
layerfs branch merge --caller <caller> <project> <task> main --json      # {"error":"Conflict", "conflicts":["/src/parser.ts"], ...}
layerfs commit diff --caller <caller> <project> <task> --path /src/parser.ts --with patch    # your change since the fork point
layerfs file cp --caller <caller> <project> <task> /src/parser.ts /src/parser.ts --from main --overwrite --unchanged-since "$H" -m 'take main for the merge'
layerfs branch merge --caller <caller> <project> <task> main
layerfs file edit --caller <caller> <project> <task> /src/parser.ts --old-string '<main line>' --new-string '<combined line>' -m 'reapply <task> on main'
```

- `file cp --from main --overwrite` copies the whole file as `main` holds it,
  byte for byte, binary too, read at one Commit of `main`; a folder copies
  with everything under it. Without `--overwrite` an existing path is
  refused `Exists`. Never take the other side through
  `file read | file write`: one read is one window, and the file is cut.
- Your version stays readable at the old head:
  `file read <project> <task> /src/parser.ts --at "$H"`. Reapply your change
  with `file edit`, or several files at once with `file apply --patch -`.
- A path that conflicts on every merge and is generated or installed belongs
  in `/.lww` ([setup](setup.md#5-the-lww-file)).

**A refused `workspace commit`.** A Commit landed since your mount that
changed a path your mount changed too (often `/package.json` and the
lockfile, after another agent's install). Nothing was committed. "Markers"
means the mount now holds an unfinished merge: the new Commits are in its
files, and each path in `conflicts` holds `<<<<<<<`/`>>>>>>>` blocks. Never
build from it or edit the markers out (rule 8): unmount it `--discard`,
mount again (at the new head), redo the step, and commit.

## Resume a task

A new session continues a task on the same Branch; it never forks a second
one for the same work.

1. `layerfs branch get <project> <task>`: the head Commit.
2. `layerfs commit list <project> <task> --limit 20`: what was done, by
   which caller.
3. `layerfs workspace list --project <project>`: a mount left by the old
   session. Unmount it only if it was that session's and its work is
   committed; otherwise ask. A task's `<build>-target` is mounted from
   the build Store: find it with `layerfs workspace list --project
   <build-store>/<name> --by <old caller>`; it holds only build output:
   discard it.
4. Take newer `main`, then go on. The new session has a new caller; the
   Branch keeps one writer at a time.
