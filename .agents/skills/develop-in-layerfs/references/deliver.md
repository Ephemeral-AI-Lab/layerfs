# Deliver

Publishing a task to `main`, pushing it upstream, keeping `main` in step
with upstream, and exporting a folder. Add `--caller <caller>` to every
call. git runs only on a host mount, where git and its credentials live;
`<dir>` is a new empty folder in your scratch folder. A host mount needs
the project's Store on this host, or a PostgreSQL Store attached to it
([setup](setup.md#1-decide)).

**Contents:** [Deliver to main](#deliver-to-main) · [When delivery fails](#when-delivery-fails) · [Push upstream and open the pull request](#push-upstream-and-open-the-pull-request) · [Sync main from upstream](#sync-main-from-upstream) · [Export a folder](#export-a-folder)

## Deliver to main

The gate runs on `<task>` with `main` already merged in, so its counts
are known before the merge message is written, and the publish that
follows takes seconds, not a gate's length.

1. **Save `main`'s head.** Everything below is checked against it.

   ```bash
   H=$(layerfs branch get --caller <caller> <project> main --json | jq -r .commit); echo "$H"
   ```

2. **Take `main` into `<task>`:** `layerfs branch merge <project> <task>
   main -m 'take main'` (it answers `unchanged` when `<task>` already holds
   it; a `Conflict`: [resolve it](work.md#resolve-a-conflict)).
3. **Gate `<task>`** ([work](work.md#a-gate)), with the freshness step.
   Read the output; go on only when every step passed with the full count.
   Fixes (a `cargo fmt`, a lint) go on `<task>` and are gated here too.
4. **Did `main` move during the gate?** Read its head again. If it is not
   `$H`, set `H` to it and go back to step 2: only the new work merges in,
   and the gate's second run is incremental. Overtaken twice running, ask
   your lead for a publish turn rather than racing again.
5. **Merge `<task>` onto `main`, into a new Branch** `<task>-pub`, with
   the counts you just read:

   ```bash
   layerfs branch merge --caller <caller> <project> main <task> --into <task>-pub --expected "$H" -m '<task> on main; gate <passed>/<total>'
   ```

   `<task>` holds `$H`, so this is the tree you gated: `layerfs commit diff
   <project> <task>-pub --from <task>` lists only `mtime` rows (the merge
   stamps times). Any other row: go back to step 2.
6. **Check what will land:** `layerfs commit diff <project> <task>-pub
   --from "$H"` lists only the paths the task meant to change. Diff from
   the saved head, never `--from main`: once `main` moves, that lists
   other agents' new work as removed or modified, which looks like a
   revert.
7. **One git commit**, on a host mount of `<task>-pub` (skip when the
   project has no git upstream). `main` shows the published Commit's
   message, so this last Commit carries the delivery message:

   ```bash
   mkdir -p <dir>
   layerfs workspace mount --caller <caller> <project> <task>-pub --host --path <dir> --name <task>-pub || exit
   git -C <dir> add -A && git -C <dir> commit -m '<the message upstream expects>'
   layerfs workspace commit --caller <caller> host:<task>-pub -m '<task> on main; gate <passed>/<total>' || exit
   layerfs workspace unmount --caller <caller> host:<task>-pub
   ```

   Make no other Commit on `<task>-pub`: a later one replaces the
   delivery message on `main`.
8. **Publish** at once, by hand after reading the gate (never `gate &&
   publish`), refusing if `main` moved since step 4:

   ```bash
   layerfs branch publish --caller <caller> <project> <task>-pub --expected "$H"
   ```

9. **Push upstream** ([below](#push-upstream-and-open-the-pull-request)).
   `<task>` stays as the record; `<task>-pub` is plumbing, which you may
   remove unless the project keeps every Branch.

## When delivery fails

| What failed | Do |
| --- | --- |
| step 2, `Conflict` with `conflicts` | [resolve it on `<task>`](work.md#resolve-a-conflict), then go on from step 2 |
| step 3, the gate fails or counts short | publish nothing; fix on `<task>` with `file` calls (a short count: the freshness step), then gate again |
| step 5 or 8, `Conflict` with `commit` (main moved) | leave `<task>-pub` unpublished (never reuse it); set `H` to `main`'s new head and go back to step 2; deliver as `<task>-pub-2`, then `-3`. A name stays taken even after a removal, and the git commit must be remade there |
| step 5, the diff from `<task>` has rows other than `mtime` | `main` moved between steps 4 and 5: as above |
| step 6, unexpected paths | remove them on `<task>` (`file rm`), then go back to step 3 |
| step 7, `git commit` says nothing to commit | the task changed nothing upstream tracks; stop and tell the user |
| step 7, `git commit` needs an identity | ask the user; do not invent a name or email |
| step 8, exit 3 | `layerfs branch get <project> main`: if its head is `<task>-pub`'s head, it landed |
| step 9, push rejected as not a fast-forward | upstream gained commits: [sync `main`](#sync-main-from-upstream), deliver again, push again. Never force-push |
| step 9, push needs credentials | ask the user; never put a token on a command line |

## Push upstream and open the pull request

A publication does not reach the git remote. Push from a host mount of a
plumbing Branch forked from the new `main`; `HEAD` there is the git commit
made in step 7.

An issue or pull request on a LayerFS repository (layerfs, dsh-layerfs,
layerfs-project) also needs its log tag, evidence and commit trailers:
follow [contribute-to-layerfs](../../contribute-to-layerfs/references/pr.md)
from step 7 on.

```bash
layerfs branch fork --caller <caller> <project> push-<task> main
mkdir -p <dir>
layerfs workspace mount --caller <caller> <project> push-<task> --host --path <dir> --name push-<task> || exit
git -C <dir> push origin HEAD:refs/heads/<task>
(cd <dir> && gh pr create --head <task> --base main --title '<title>' --body '<body>')
layerfs workspace unmount --caller <caller> host:push-<task> --discard
layerfs branch remove --caller <caller> <project> push-<task>
```

- `--discard`: a push writes git's own refs and logs in the mount, nothing
  the project tracks.
- **Landing after review:** the same steps with a new Branch name and
  `git -C <dir> push origin HEAD:main`, a fast-forward that shows the pull
  request merged. Never use the remote's squash or rebase merge: the
  histories split and the next sync is refused. Land in publish order.

## Sync main from upstream

`main` follows upstream by fast-forward only.

```bash
H=$(layerfs branch get --caller <caller> <project> main --json | jq -r .commit)
layerfs branch fork --caller <caller> <project> sync-<date> main
mkdir -p <dir>
layerfs workspace mount --caller <caller> <project> sync-<date> --host --path <dir> --name sync-<date> || exit
git -C <dir> pull --ff-only origin main
layerfs workspace commit --caller <caller> host:sync-<date> -m "sync from upstream $(git -C <dir> rev-parse HEAD)" || exit
layerfs workspace unmount --caller <caller> host:sync-<date> --discard
layerfs branch publish --caller <caller> <project> sync-<date> --expected "$H" || exit
layerfs branch remove --caller <caller> <project> sync-<date>
```

- `--ff-only`: a plain pull can make a merge commit by itself.
- The message names the upstream commit: the [build check](update.md#the-target-commit)
  reads it to learn which git commit `main` holds.
- If the pull changed nothing, the commit answers `unchanged`; skip the
  publish.
- If both sides gained work, the pull refuses: treat the merge of
  `origin/main` as a task of its own, built and tested before publishing.

## Export a folder

To hand a tree to a tool outside LayerFS:

```bash
layerfs project export --caller <caller> <project> <absolute empty folder> --branch <task>
```

- The folder is a copy: an edit made in it is not a Commit.
- The destination must be missing or an empty directory, outside the home.
