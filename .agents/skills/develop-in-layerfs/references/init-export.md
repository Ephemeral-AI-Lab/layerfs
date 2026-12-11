# Bring a project in; take work out

> **Status:** Current general guide. LayerFS 2.0, 2026-12-11. Import copies
> the project into the Store; from then on git is the bridge to upstream,
> never the working copy.

**Contents:** [Before the import](#before-the-import) · [Import](#import-project-init) · [After import](#after-import-main-is-read-only) · [The `/.lww` file](#the-lww-file) · [Dependencies](#dependencies-commit-them-or-install-per-mount) · [Keep main](#keep-main-mirroring-upstream) · [Deliver to main](#deliver-to-main) · [Export a folder](#export-a-folder)

## Before the import

`project init` never makes a Store, and it needs the Store's machine running
and the Store reachable from where Sandboxes mount it. Check first, in one
Bash tool call; every line is a read:

```bash
layerfs machine list --caller <caller> --with live              # the Store's machine is running
layerfs store get --caller <caller> <store> --with live          # ready, on (or attached to) the Sandbox's machine
layerfs store doctor --caller <caller> <store>                   # no errors
layerfs project get --caller <caller> <store>/<project>          # NotFound: the name is free
layerfs machine stats --caller <caller> <m> --with space         # free space for the import
git -C <folder> status --porcelain; du -sh <folder>              # a clean folder, and its size
```

- A stopped machine: `layerfs machine start <m>`. A PostgreSQL Store not
  attached to the Sandbox's machine: `store attach <store> --machine <m>
  --dry-run`, then without `--dry-run`.
- The folder is absolute, clean (no build output, no caches) and already
  holds `/.lww`, `.gitignore` and the agent guide's LayerFS section.
- Any check failing: fix it first; do not start the import to see what
  happens.

## Import: `project init`

1. **Start from a clean folder.** A fresh clone, with no build output, no
   cache and no local artifacts. If the profile commits dependencies, the
   installed dependency tree is part of the source and comes along. The
   folder must be absolute. Init reads it
   as it is: `.gitignore` filters nothing, and hidden files, `.git`,
   symlinks and permission bits come across.
2. **Name it `<store>/<project>`** and import:
   `layerfs project init <store>/<project> /abs/folder --progress`.
   The Store must exist; Init never makes one. A folder holding a socket,
   FIFO or device is refused before anything is sent.
3. **Check what landed:** `project get`, `project stats`, `file list`,
   `file read <project> main /README.md`.
4. **Remove what should not be there.** `file rm` commits a deletion;
   `project hide-path` hides one path from the project's whole history and
   frees no bytes, so use it only for what must not be listed at all.
5. **Add `/.lww` and `.gitignore` before parallel work:** in the source
   folder before `project init`, or on a `setup` Branch (below).
6. **Decide the dependencies** (below) and make the first build per the
   build profile ([setup](setup.md#3-the-build-profile)), on
   that `setup` Branch. Commit build output only when the profile keeps it.

A mid-sized repository took 1.9 s to import (#887, 2026-12-02). An
already-installed dependency tree made a 968 MB, 70,732-file import and
grew the Store by 363 MB (lab, 2026-12-03).

## After import: `main` is read-only

After `project init`, `main` is the imported tree and is read-only: a write
to it is refused and it cannot be mounted. Record the setup files — `/.lww`,
`.gitignore` and the agent guide's LayerFS section — in one of two ways:

1. **In the clean source folder, before `project init`** (the simplest):
   write them there, then import.
2. **On a `setup` Branch:** `layerfs branch fork <project> setup main`, add
   them there, build and test there, and publish that Branch only when the
   user asks: `branch publish` is what moves `main`.

Never write or mount `main`.

## The `/.lww` file

A project's `/.lww` holds newer-write-wins rules for paths both sides
changed. `%include .gitignore` takes the ignore file's patterns. It is not
a Commit filter: `.gitignore` and `/.lww` decide nothing about what a
Commit records.

| Path | Committed | Merge rule | Why |
| --- | --- | --- | --- |
| source, manifests, lockfile | yes | normal, conflicts visible | a person decides |
| dependencies (an installed or vendored tree) | yes, by the install step only | newer-write-wins via `/.lww` | cannot be merged by hand; rebuilt from the lockfile |
| generated and build output | only when it is expensive to recreate | newer-write-wins via `/.lww` | deterministic output, not hand-merged |
| `/.lww` | yes | normal, one line | it is small and deliberate |

```text
# <project>/.lww
%include .gitignore
/.git/index            # only when git runs inside a mount
```

- Write it before the first import (in the source folder) or on a `setup`
  Branch ([above](#after-import-main-is-read-only)), and list `.lww` in the
  clone's `.git/info/exclude` so git does not show it as untracked.
- Add the lockfile to `/.lww` only if it keeps conflicting, and only after a
  person decided which side wins: hiding a real dependency conflict is worse
  than resolving it once.
- When a path keeps conflicting and is safe to take from one side, add its
  pattern in a Commit of its own. A rule applies from the next merge on, not
  to merges already made.
- A merge answers `overwritten`: the paths a rule decided (the first 20, then
  `overwritten_count`; `commit get --detail` shows them later). Check the
  list is what you expected. A source file changed on both sides still
  answers `Conflict`.
- Never put hand-written files under a rule: the older side's edits are lost.
- The patterns are the syntax `file grep --include/--exclude` take.

## Dependencies: commit them or install per mount

| | Commit them | Install per mount |
| --- | --- | --- |
| Choose when | installing is slower than building, and a lockfile change is rare | the dependency set is cheap to install, or it is platform-specific |
| What it costs | a large Commit when the lockfile changes; a Store grown by the install | an install in every mount; a cache kept on the Sandbox's own disk |
| After a merge that changed the lockfile | reinstall before the next build | reinstall, as every mount does |

Whichever is chosen goes in the agent guide; a change of mind is a reviewed
Commit that changes the layout, not a background habit.

## Keep `main` mirroring upstream

LayerFS `main` is where tasks integrate. Upstream follows it by
fast-forward, so `main` is never rewritten and never force-pushed.

Sync inward:

1. `layerfs branch fork <project> sync-<stamp> main`
2. Mount it on the host where git and its credentials live:
   `layerfs workspace mount <project> sync-<stamp> --host --path /abs/empty --name sync-<stamp>`
3. `git -C /abs/empty pull --ff-only origin main` — `--ff-only`, never a
   plain pull, which can make a merge commit on its own.
4. If it pulled something: `layerfs workspace commit host:sync-<stamp> -m ...`,
   then `layerfs branch publish <project> sync-<stamp> --expected <main's head before the fork>`.
5. `layerfs workspace unmount host:sync-<stamp> --discard` and remove the
   sync Branch you made.

If git is already level, nothing is committed or published; a no-op sync
costs about 1.5 s (#887, 2026-12-02). If both sides gained work, treat it as
a task: merge `origin/main` with git on a host mount of a fork, build and
test the result, then publish it. After a sync that changed code, refresh the build
bases ([work](work.md#freshness)).

## Deliver to main

1. **Merge the latest `main` onto a delivery Branch.** The task Branch stays
   as it is: `layerfs branch merge <project> main <task> --into <task>-pub -m '<task> on main <head>'`.
2. **Build and test the merge result.** It is a tree nobody has built yet.
3. **Check what will be delivered:**
   `layerfs commit diff <project> <task>-pub --from main` must list only the
   paths the task meant to change. A stray test cache reached a lab's
   `main` this way (#887, 2026-12-04).
4. **One git commit, only here.**

   ```text
   layerfs workspace mount <project> <task>-pub --host --path /abs/empty --name <task>-pub
   git -C /abs/empty add -A
   git -C /abs/empty commit -m '<the message the upstream expects>'
   layerfs workspace commit host:<task>-pub -m '<task>: git commit'
   layerfs workspace unmount host:<task>-pub
   ```

   The git commit then sits on `main`'s git head, so upstream history stays
   linear: one commit per published task.
5. **Publish:**
   `layerfs branch publish <project> <task>-pub --expected <main's head>`.
   `--force` is for the owner only, never for delivery.
6. **On `Conflict`, start again from step 1 under a new name**
   (`<task>-pub-2`). Another task published meanwhile, so the git commit
   must be remade on `main`'s new git head: merging the new `main` into the
   old delivery Branch would merge two `.git` histories. A removed Branch's
   name stays taken until compaction, so the old name cannot be reused;
   remove the abandoned delivery Branch, which is plumbing.
7. **Upstream.** A publication does not reach the git remote. Push from a
   host mount of a `push-` Branch, where git and its credentials live:

   ```text
   layerfs branch fork <project> push-<stamp> main
   layerfs workspace mount <project> push-<stamp> --host --path /abs/empty --name push-<stamp>
   git -C /abs/empty push origin <commit>:refs/heads/<task>   # the review branch; open the pull request from it
   layerfs workspace unmount host:push-<stamp> --discard
   layerfs branch remove <project> push-<stamp>
   ```

   After review, the same five lines with a new stamp land it:
   `git -C /abs/empty push origin <commit>:main`, a fast-forward, which
   shows the request merged. Nothing stays mounted while the review waits.
   A push changes no tracked file but writes `.git` refs and logs in the
   mount, hence `--discard`. Never use the remote's squash or rebase merge:
   the histories diverge and the next sync refuses. Land in publish order: a
   later commit pushed first carries every earlier one with it.

| Refusal | Meaning | Next |
| --- | --- | --- |
| `Conflict` on publish | `main` gained a publication since the fork | start again from step 1 on a new delivery Branch (step 6) |
| `Conflict` on merge | conflicting paths, nothing changed | resolve them on a Branch with `file` calls, then merge again |
| `InvalidInput` on merge into `main` | `main` takes changes only by publish | use `--into <delivery>-pub`, then publish |
| `Exists` on `--into` | the delivery Branch name is taken | use another name |

**Check:** `branch get` on `main` shows the publication; the git commit is
the one pushed; `commit diff` lists the intended paths only.

## Export a folder

To hand the tree to another tool or a container:
`layerfs project export <project> /abs/destination --branch <task>`. The
destination must be absent or an empty real directory, outside the home.

- The folder is a copy, not a Workspace: an edit made in it is no Commit.
  Keep a change by making it with `file` calls on a Branch.
- `--build-against <commit>` refreshes changed files' times against that
  Commit when the exported tree is built incrementally; leave it off for a
  plain snapshot.
- `InvalidInput` with `detail.code` `NotEmpty`: choose an empty directory.
