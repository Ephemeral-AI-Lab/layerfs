# Sync with GitHub and publish to `main`

> **Status:** Current general guide. Part of the
> [`layerfs-recursive-development`](../../SKILL.md) skill. Measured on the
> #887 lab (LayerFS 2.0, a PostgreSQL Store, a macOS host) on 2026-12-02 and
> 2026-12-03; the publish refusals were checked in a throwaway project.

A project's `main` moves only by `branch publish`. Two things move it:

- a **publish**, which delivers a task Branch;
- a **sync**, which brings in what GitHub's `main` gained from elsewhere.

LayerFS `main` is where parallel tasks integrate, and GitHub's `main`
follows it by fast-forward (owner, 2026-12-03). Each publish or sync does its
work on a Branch of its own, so `main` never holds a half-done state.

## Sync from GitHub

This is an import: git pulls into a LayerFS Workspace, and LayerFS publishes
the result. Nothing is exported through git. The git part is one
`git pull --ff-only`.

```text
layerfs branch fork <store>/<repo> sync-<stamp> main
layerfs workspace mount <store>/<repo> sync-<stamp> --host --path <empty folder> --name sync-<stamp>
git -C <folder> pull --ff-only origin main
layerfs workspace commit host:sync-<stamp> -m 'sync main to GitHub main <sha>'
layerfs branch publish <store>/<repo> sync-<stamp> --expected <main's head before the fork>
layerfs workspace unmount host:sync-<stamp>
layerfs branch remove <store>/<repo> sync-<stamp>
```

- **`--ff-only`, not a plain `git pull`.** A plain pull can make a merge
  commit on its own. With `--ff-only`, a LayerFS `main` that is only ahead of
  GitHub (published tasks not yet pushed) pulls nothing, and one that is only
  behind fast-forwards. When both sides gained commits it refuses: treat
  that as a task (merge `origin/main` with git on a host mount of a fork,
  build, test, then publish as below).
- **Run git on a host mount**, where git and its credentials live. Use
  `git --no-optional-locks` for reads; a plain `git status` rewrites
  `.git/index`.
- **If git is already level** (the head equals `origin/main`), nothing is
  committed or published; unmount and remove the sync Branch.
- **Cost:** six commits took 3 s to fetch and merge, 0.17 s to commit and
  0.06 s to publish; a sync with nothing new took about 1.5 s in all.
- **After a sync that changed code**, refresh the build bases when a build
  needs them ([rust.md](rust.md#growth-and-reset)). The published Layer stamps
  changed files relative to the previous `main`. Runtimes predating publication
  stamping require a clean of the affected crates when timestamps precede an
  existing build ([rust.md](rust.md#keep-it-small-and-warm)).

In the #887 lab, `lab/bin/sync-main` runs these steps. With `--docker`, git
runs in a Docker Sandbox instead of on a host mount.

## Publish a Branch to `main`

`branch publish` refuses to skip anything `main` gained since the Branch
forked, so two tasks racing for `main` cannot overwrite each other. Checked
on 2026-12-03 in a throwaway project: Branch `b2`, forked before `b1` was
published, was refused in both cases below, and `main` kept `b1`'s files.

| Call | Answer |
| --- | --- |
| `branch publish <p> b2` | `Conflict`: "publishing b2 would skip main's publication …; merge main into b2 and publish again, or pass force to overwrite" |
| `branch publish <p> b2 --expected <main's current head>` | the same `Conflict`: `--expected` adds a check and never bypasses this one |
| `branch publish <p> b2 --force` | overwrites what `main` gained: never use it to deliver work |

So each task delivers by putting its work on the latest `main`, checking
the result, giving it one git commit, and publishing it:

```text
layerfs project get <store>/<repo>                                   # main's head: <main>
layerfs branch merge <store>/<repo> main <task> --into <task>-pub -m '<task> on main <main>'
# sync an already mounted Workspace, then build and test <task>-pub
layerfs workspace mount <store>/<repo> <task>-pub --host --path <empty folder> --name <task>-pub
git -C <folder> add -A && git -C <folder> commit -F <message with the LOC block>
layerfs workspace commit host:<task>-pub -m '<task>: git commit'
layerfs workspace unmount host:<task>-pub
layerfs branch publish <store>/<repo> <task>-pub --expected <main>
layerfs branch remove <store>/<repo> <task>-pub
```

- **Git commits happen only here, on `<task>-pub`, never during the task.**
  Until then a task Branch's `.git` is the `.git` it forked with, so the
  LayerFS merge is clean (only `main`'s side changed `.git`; the project has
  no `/.lww`, and `.git`'s own files such as `index` and refs would conflict
  if both sides changed them). The git commit then sits on `main`'s git
  head, so `main`'s git history stays linear: one commit per published task.
- **Build and test the merge result before the git commit.** It is a tree
  nobody has built yet. A current runtime stamps changed files with the merge
  time. When delivering with an older runtime, clean the affected crates before
  reusing the target ([rust.md](rust.md#keep-it-small-and-warm)).
- **Check what you publish.** Before the git commit,
  `layerfs commit diff <store>/<repo> <task>-pub --from main` must list only
  paths the task meant to change. Anything a mount wrote is otherwise
  published: a `/.pytest_cache` reached `main` this way (#887 lab,
  2026-12-04).
- **Count the LOC block on the merge result, against the `main` it merged
  onto.** Against an older `main`, another task's lines show up as yours: a
  task once counted −22 lines in a file it never touched.
- **If the publish answers `Conflict`**, another task published after you
  read `main`'s head: remove `<task>-pub` and start again from the merge.
- **`--into` leaves `<task>` as it is**, so other agents can keep working on
  it; the task Branch never carries the git commit.
- A merge `Conflict` lists the conflicting paths and changes nothing.
  Resolve them on the task Branch with `file` calls, then merge again.

## GitHub follows by fast-forward

A LayerFS publish does not reach GitHub. Each published task's git commit
goes to GitHub as a pull request for review, then lands by a fast-forward
push of that same commit (owner, 2026-12-03):

```text
layerfs branch fork <store>/<repo> push-<stamp> main
layerfs workspace mount <store>/<repo> push-<stamp> --host --path <empty folder> --name push-<stamp>
git -C <folder> push origin <commit>:refs/heads/<task>      # the review branch; open the PR from it
# after review:
git -C <folder> push origin <commit>:main                   # fast-forward; GitHub marks the PR merged
layerfs workspace unmount host:push-<stamp> --discard
layerfs branch remove <store>/<repo> push-<stamp>
```

- **Fast-forward only, never GitHub's squash or rebase merge.** Those make
  new commits, the two histories diverge, and the next sync refuses. A push
  that is not a fast-forward is refused by git; fetch, sync and look before
  doing anything else.
- **Push the review branch once the work is final.** Pull requests are not
  force-pushed, so each fix after a review needs a new review branch and
  pull request, and the old one is closed: one task went through four.
- **Land in publish order.** While an earlier task's commit is not on
  GitHub, a later task's pull request shows both commits (a stacked pull
  request); pushing the later commit lands both.
- **Pushing changes no tracked file**, but `git push` writes
  `.git/refs/remotes/…` and logs in the Workspace: unmount with `--discard`.
  The next sync brings those refs in from GitHub.
- Each git commit carries the repository's commit rules (the production LOC
  block, the review record when one is required) as for any commit.

## Contributor pull requests: merge, then fix

A pull request from a contributor lands as it is, with its own commits, and
review fixes follow as a task of their own (owner, 2026-12-04). GitHub then
shows the pull request as merged, and `main`'s history keeps the
contributor's commits under their name. Never fold a contributor's pull
request and your fixes into one new commit and close the original: a
`Co-authored-by` line is all the credit that leaves them, and their pull
request shows as closed (#997 and #999, landed as #1007).

```text
layerfs branch fork <store>/<repo> pr-<n> main
layerfs workspace mount <store>/<repo> pr-<n> --host --path <empty folder> --name pr-<n>
git -C <folder> fetch origin pull/<n>/head
git -C <folder> merge --no-ff FETCH_HEAD -F <message with the LOC block>
# build and test the merge result as for any delivery
layerfs workspace commit host:pr-<n> -m 'merge #<n>'
layerfs workspace unmount host:pr-<n>
layerfs branch publish <store>/<repo> pr-<n> --expected <main's head before the fork>
layerfs branch remove <store>/<repo> pr-<n>
# with the owner's approval, from a push mount as above:
git -C <folder> push origin <merge commit>:main             # GitHub marks #<n> merged
```

- **The merge commit is this delivery's one git commit.** It carries the
  production LOC block, counted against the `main` it merges onto, and the
  review record when one is required, like any commit. The contributor's
  commits keep their own authors.
- **Do not fix inside the merge.** If the merge does not build or a test
  fails, stop and ask the owner: land it and fix at once in the next task,
  or ask the contributor to update the pull request.
- **Fixes are an ordinary task**, forked from `main` after the merge is
  published, with their own commit and pull request that links the
  contributor's one.
