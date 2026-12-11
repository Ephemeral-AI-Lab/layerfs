# Deliver

Publishing a task to `main`, pushing it upstream, keeping `main` in step
with upstream, and exporting a folder. Add `--caller <caller>` to every
call. git runs only on a host mount, where git and its credentials live;
`<dir>` is a new empty folder in your scratch folder.

**Contents:** [Deliver to main](#deliver-to-main) · [When delivery fails](#when-delivery-fails) · [Push upstream and open the pull request](#push-upstream-and-open-the-pull-request) · [Sync main from upstream](#sync-main-from-upstream) · [Export a folder](#export-a-folder)

## Deliver to main

1. **Save `main`'s head.** Everything below is checked against it.

   ```bash
   H=$(layerfs branch get --caller <caller> <project> main --json | jq -r .commit); echo "$H"
   ```

2. **Merge the task onto `main`, into a new Branch** `<task>-pub`; neither
   `main` nor `<task>` changes:

   ```bash
   layerfs branch merge --caller <caller> <project> main <task> --into <task>-pub --expected "$H" -m '<task> on main; gate <passed>/<total>'
   ```

   Write the counts of the gate you ran on `<task>` in the message now. A
   wrong message is not worth a new merge Branch: note the correction in
   your report or ledger. The merge stays `<task>-pub`'s last Commit:
   `main` shows the published Commit's message, so a later Commit there
   (a `cargo fmt`, a fix) would replace it. Make fixes on `<task>`, gated,
   before step 1.

3. **Gate `<task>-pub`** ([work](work.md#a-gate)), with the freshness
   step: it is a tree nobody has built yet. Read the output; go on only
   when every step passed with the full count.
4. **Check what will land:** `layerfs commit diff <project> <task>-pub
   --from "$H"` lists only the paths the task meant to change. Diff from
   the saved head, never `--from main`: once `main` moves, that lists
   other agents' new work as removed or modified, which looks like a
   revert.
5. **One git commit**, on a host mount of `<task>-pub` (skip when the
   project has no git upstream):

   ```bash
   mkdir -p <dir>
   layerfs workspace mount --caller <caller> <project> <task>-pub --host --path <dir> --name <task>-pub || exit
   git -C <dir> add -A && git -C <dir> commit -m '<the message upstream expects>'
   layerfs workspace commit --caller <caller> host:<task>-pub -m '<task>: git commit' || exit
   layerfs workspace unmount --caller <caller> host:<task>-pub
   ```

6. **Publish**, by hand after reading the gate (never `gate && publish`),
   refusing if `main` moved since step 1:

   ```bash
   layerfs branch publish --caller <caller> <project> <task>-pub --expected "$H"
   ```

7. **Push upstream** ([below](#push-upstream-and-open-the-pull-request)).
   `<task>` stays as the record; `<task>-pub` is plumbing, which you may
   remove unless the project keeps every Branch.

## When delivery fails

| What failed | Do |
| --- | --- |
| step 2, `Conflict` with `conflicts` | [resolve it on `<task>`](work.md#resolve-a-conflict), then start again at step 1 |
| step 2 or 6, `Conflict` with `commit` (main moved) | leave `<task>-pub` unpublished (never reuse it); start again at step 1 as `<task>-pub-2`, then `-3`, on `main`'s new head. A name stays taken even after a removal, and the git commit must be remade there |
| step 3, the gate fails or counts short | publish nothing; fix on `<task>` with `file` calls (a short count: the freshness step); leave `<task>-pub` unpublished and start again at step 1 as `<task>-pub-2` |
| step 4, unexpected paths | remove them on `<task>` (`file rm`), then start again at step 1 |
| step 5, `git commit` says nothing to commit | the task changed nothing upstream tracks; stop and tell the user |
| step 5, `git commit` needs an identity | ask the user; do not invent a name or email |
| step 6, exit 3 | `layerfs branch get <project> main`: if its head is `<task>-pub`'s head, it landed |
| step 7, push rejected as not a fast-forward | upstream gained commits: [sync `main`](#sync-main-from-upstream), deliver again, push again. Never force-push |
| step 7, push needs credentials | ask the user; never put a token on a command line |

## Push upstream and open the pull request

A publication does not reach the git remote. Push from a host mount of a
plumbing Branch forked from the new `main`; `HEAD` there is the git commit
made in step 5.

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
layerfs workspace commit --caller <caller> host:sync-<date> -m 'sync from upstream' || exit
layerfs workspace unmount --caller <caller> host:sync-<date> --discard
layerfs branch publish --caller <caller> <project> sync-<date> --expected "$H" || exit
layerfs branch remove --caller <caller> <project> sync-<date>
```

- `--ff-only`: a plain pull can make a merge commit by itself.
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
