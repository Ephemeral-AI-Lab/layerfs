# Sync with GitHub and publish to `main`

> **Status:** Current general guide. Part of the
> [`layerfs-recursive-development`](../../SKILL.md) skill. Measured on the
> #887 lab (LayerFS 2.0, a PostgreSQL Store, a macOS host) on 2026-12-02 and
> 2026-12-03; the publish refusals were checked in a throwaway project.

A project's `main` moves only by `branch publish`. Two things move it:

- a **sync**, which brings `main` up to GitHub's `main`;
- a **publish**, which delivers a task Branch.

Each one does its work on a Branch of its own, so `main` never holds a
half-done state.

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

- **`--ff-only`, not a plain `git pull`.** If `main` ever holds a commit
  GitHub lacks, a plain pull makes a merge commit and `main` drifts from
  GitHub without saying so. `--ff-only` refuses instead. When it refuses,
  publish that work to GitHub first (a pull request), then sync.
- **Run git on a host mount**, where git and its credentials live. Use
  `git --no-optional-locks` for reads; a plain `git status` rewrites
  `.git/index`.
- **If git is already level** (the head equals `origin/main`), nothing is
  committed or published; unmount and remove the sync Branch.
- **Cost:** six commits took 3 s to fetch and merge, 0.17 s to commit and
  0.06 s to publish; a sync with nothing new took about 1.5 s in all.
- **After a sync that changed code**, refresh the build bases when a build
  needs them ([rust.md](rust.md#growth-and-reset)). Run `cargo clean -p` on
  the crates whose files changed before trusting a warm build: synced files
  keep old Commit times ([rust.md](rust.md#keep-it-small-and-warm)).

In the #887 lab, `lab/bin/sync-main` runs these steps. With `--docker`, git
runs in a Docker Sandbox instead of on a host mount.

## Publish a Branch to `main`

This applies to a project whose `main` LayerFS owns. When `main` follows
GitHub, deliver through a pull request instead and sync afterwards (see
[Publishing to GitHub](#publishing-to-github)).

`branch publish` refuses to skip anything `main` gained since the Branch
forked. Checked on 2026-12-03 in a throwaway project: Branch `b2`, forked
before `b1` was published, was refused in both cases below, and `main`
kept `b1`'s files.

| Call | Answer |
| --- | --- |
| `branch publish <p> b2` | `Conflict`: "publishing b2 would skip main's publication …; merge main into b2 and publish again, or pass force to overwrite" |
| `branch publish <p> b2 --expected <main's current head>` | the same `Conflict`: `--expected` adds a check and never bypasses this one |
| `branch publish <p> b2 --force` | overwrites what `main` gained: never use it to deliver work |

So, to deliver, put the Branch on top of the latest `main`, check the
result, then publish it.

```text
layerfs project get <store>/<repo>                                   # main's head: <main>
layerfs branch merge <store>/<repo> main <task> --into <task>-pub -m '<task> on main <main>'
# build and test <task>-pub (a Workspace per call, as for any Branch)
layerfs branch publish <store>/<repo> <task>-pub --expected <main>
layerfs branch remove <store>/<repo> <task>-pub
```

- **`--into` writes the merge to a new Branch** and leaves `<task>` as it
  is, which suits a task Branch other agents still work on.
- **When one agent owns the Branch**, merging `main` into the Branch itself
  works the same way: `branch merge <store>/<repo> <task> main`, then
  `branch publish <store>/<repo> <task> --expected <main>`.
- **Build and test the merge result before publishing.** It is a tree
  nobody has built yet. Run `cargo clean -p` on the crates the merge
  touched, because merged files keep old Commit times.
- **`--expected <main>`** makes the publish refuse with `Conflict` if
  another publish landed after you read `main`'s head. Merge again and
  repeat.
- A merge `Conflict` lists the conflicting paths and changes nothing.
  Resolve them on the task Branch with `file` calls, then merge again.

## Publishing to GitHub

A LayerFS publish does not reach GitHub. For a pull request:

1. Mount the task Branch on the host.
2. Commit and push with git there, as usual.
3. Open the pull request.

Once the pull request is merged on GitHub, sync `main` as above. Never
publish a task Branch to the lab's `main` before its pull request is merged.
`main` follows GitHub's `main`, and a publish made first would make the next
`--ff-only` pull refuse.
