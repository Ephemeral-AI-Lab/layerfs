# Deliver

Getting a task onto `main`, keeping `main` in step with upstream, and
exporting a folder. Add `--caller <caller>` to every call. git and `gh` run
where the tree and the user's credentials meet
([where git runs](#where-git-and-gh-run)), most often a host mount; `<dir>`
is a new empty folder in your scratch folder. A host mount needs the
project's Store on this host, or a PostgreSQL Store attached to it
([setup](setup.md#1-decide)).

**Contents:** [How main moves](#how-main-moves) · [Deliver](#deliver-to-main) · [When delivery fails](#when-delivery-fails) · [Where git runs](#where-git-and-gh-run) · [Open the pull request](#open-the-pull-request) · [Review rounds and newer main](#review-rounds-and-newer-main) · [Sync main from upstream](#sync-main-from-upstream) · [Without a host mount](#without-a-host-mount) · [Export a folder](#export-a-folder)

## How main moves

| The project | `main` moves by | A task is delivered by |
| --- | --- | --- |
| has no git upstream | `branch publish` of a delivered task | publishing it ([Deliver](#deliver-to-main), step 7) |
| has a git upstream (GitHub, GitLab, …) | only a [sync from upstream](#sync-main-from-upstream), after upstream merges | a pull request ([Open the pull request](#open-the-pull-request)); never a publish |

With a git upstream the merge happens upstream, by the repository's own
rule (squash, rebase or a merge commit), and `main` takes it by a sync.
Nothing else moves `main`, so the sync is always a fast-forward. Never
publish a task to such a `main`: upstream does not have it, and the next
sync is refused.

## Deliver to main

The gate runs on `<task>` with `main` already merged in, so its counts
are known before the delivery message is written.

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
7. **Hand it over:**
   - **No git upstream: publish** at once, by hand after reading the gate
     (never `gate && publish`), refusing if `main` moved since step 4:

     ```bash
     layerfs branch publish --caller <caller> <project> <task>-pub --expected "$H"
     ```

   - **A git upstream: [open the pull request](#open-the-pull-request)**
     from `<task>-pub`. Publish nothing.

`<task>` stays as the record. `<task>-pub` (and a review round's
`<task>-pub-N`) is plumbing: once published, or once its pull request is
merged and `main` is synced, you may remove it unless the project keeps
every Branch.

## When delivery fails

| What failed | Do |
| --- | --- |
| step 2, `Conflict` with `conflicts` | [resolve it on `<task>`](work.md#resolve-a-conflict), then go on from step 2 |
| step 3, the gate fails or counts short | deliver nothing; fix on `<task>` with `file` calls (a short count: the freshness step), then gate again |
| step 5 or 7, `Conflict` with `commit` (main moved) | leave `<task>-pub` unpublished (never reuse it); set `H` to `main`'s new head and go back to step 2; deliver as `<task>-pub-2`, then `-3`. A name stays taken even after a removal |
| step 5, the diff from `<task>` has rows other than `mtime` | `main` moved between steps 4 and 5: as above |
| step 6, unexpected paths | remove them on `<task>` (`file rm`), then go back to step 3 |
| step 7, publish exit 3 | `layerfs branch get <project> main`: if its head is `<task>-pub`'s head, it landed |
| pull request, `git commit` says nothing to commit | the task changed nothing upstream tracks; stop and tell the user |
| pull request, `git commit` needs an identity | ask the user; do not invent a name or email |
| pull request, push rejected as not a fast-forward | someone else pushed to the pull request's branch: stop and ask. Never force-push |
| pull request, push refused for credentials | take the next place in [where git runs](#where-git-and-gh-run); never put credentials anywhere to make a place work; with no place left, ask the user |

## Where git and gh run

A push needs two things in one place: the tree with its `/.git`, and the
user's credentials for upstream. Run it where both already are. Never put
credentials anywhere to make a place work: no token on a command line,
nothing copied into a Sandbox, no `gh auth login` for the user. If no place
has them, ask the user.

- **The tree:** a mount of `<task>-pub` in that place, a Sandbox or this
  host (the project carries its `/.git`); where it cannot be mounted, an
  export into a git clone there ([without a host mount](#without-a-host-mount)).
  A mount is better: `workspace commit` keeps the pushed git commit on
  `<task>-pub` as the record.
- **The credentials:** the user's own login on this computer, or a Sandbox
  or machine the user set up for pushing.
- **`gh` needs no tree:** `gh pr create --repo <owner>/<repo> --head <task>`
  runs wherever `gh` is logged in, which can be another place than the push.

Choose in this order, and say in your report where the push ran:

| Place | Use it when | Check |
| --- | --- | --- |
| the place the user named | always first | the dry run below |
| a Sandbox the user set up for pushing | the dry run succeeds there | `GIT_TERMINAL_PROMPT=0 git push --dry-run origin HEAD:refs/heads/<task>` |
| a host mount of `<task>-pub` | the Store mounts on this host (SQLite here, or PostgreSQL attached here) | the dry run; `gh auth status` for the pull request |
| an export into a git clone on this host | the Store cannot mount here (SQLite on `docker`) | the same |
| none of these | | ask the user |

- `git ls-remote` and `git fetch` prove nothing about writing: a public
  repository answers them with no credentials at all. Only the dry run (it
  authenticates and writes nothing) shows the push will work.
- In a Sandbox, mount with `--sandbox <sandbox>` instead of
  `--host --path <dir>`, and run each git line below with `workspace exec`.

## Open the pull request

`<task>-pub` holds the delivered tree, and its `.git` holds the upstream
commit `main` was last synced to. One git commit on top of it is the pull
request:

```bash
mkdir -p <dir>
layerfs workspace mount --caller <caller> <project> <task>-pub --host --path <dir> --name <task>-pub || exit
git -C <dir> add -A && git -C <dir> commit -m '<the message upstream expects>' || exit
git -C <dir> push origin HEAD:refs/heads/<task> || exit
layerfs workspace commit --caller <caller> host:<task>-pub -m '<task>: pull request commit' || exit
layerfs workspace unmount --caller <caller> host:<task>-pub
gh pr create --repo <owner>/<repo> --head <task> --base main --title '<title>' --body-file <scratch>/body.md
```

- The `workspace commit` keeps the git commit on `<task>-pub`: the record
  of what was pushed.
- **A LayerFS repository** (layerfs, dsh-layerfs, layerfs-project) needs
  evidence and trailers in this commit: follow
  [contribute-to-layerfs](../../contribute-to-layerfs/references/pr.md#make-the-evidence)
  from "Make the evidence", before the git commit. A documentation-only
  change needs neither.
- **A task forked from another task's Branch** ([work](work.md#start))
  goes up after that one: once its pull request merges and `main` is
  synced, merge `main` into your task, check that
  `commit diff <task> --from main` lists only your paths, then deliver.
  Never open a pull request that carries another task's unmerged work.
- Without write access, push to your fork and pass
  `--head <your login>:<task>`.
- Upstream merges it, by its own rule. Never push to upstream's `main`
  yourself. Then [sync `main`](#sync-main-from-upstream).

## Review rounds and newer main

A review change, or upstream asking for a newer `main` (a conflict, or a
rule that the branch be up to date), is handled the same way: deliver
again, then join the new tree to the pull request's branch with git so the
push stays a fast-forward.

1. **The change on `<task>`:** fix it with `file` calls; for a newer
   `main`, [sync `main`](#sync-main-from-upstream) first.
2. **Deliver again, to `<task>-pub-2`** (then `-3`; never reuse a `-pub`
   name): [Deliver to main](#deliver-to-main), steps 1 to 6. It takes the
   current `main` and gates the result.
3. **Join it to the pull request and push:**

   ```bash
   mkdir -p <dir>
   layerfs workspace mount --caller <caller> <project> <task>-pub-2 --host --path <dir> --name <task>-pub-2 || exit
   git -C <dir> fetch origin refs/heads/<task> || exit
   git -C <dir> add -A && git -C <dir> commit -m '<what the round changed>' || exit
   git -C <dir> merge -s ours --no-edit FETCH_HEAD || exit     # keeps the gated tree; the pull request's head becomes a parent
   git -C <dir> push origin HEAD:refs/heads/<task> || exit
   layerfs workspace commit --caller <caller> host:<task>-pub-2 -m '<task>: review round' || exit
   layerfs workspace unmount --caller <caller> host:<task>-pub-2
   ```

- `-s ours` records the pull request's head as a parent and keeps exactly
  the tree you gated; the squash merge flattens both commits.
- Never merge `<task>` into an older `<task>-pub`: after a sync both sides
  changed `/.git`, and the merge conflicts there.

## Sync main from upstream

`main` follows upstream by fast-forward only, and every sync names the
upstream commit it took. Sync after each upstream merge, and before a
task forks when upstream has moved.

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
- If the pull changed nothing, the commit answers `unchanged`; skip the
  publish. The last sync Commit already names that upstream commit.
- If the pull refuses because both sides gained work, something was
  published to `main` that upstream does not have: stop and tell the user.
  Never merge it away.
- The message names the upstream commit: the [build check](update.md#the-target-commit)
  reads it to learn which git commit `main` holds.

## Without a host mount

A SQLite Store on `docker` (or any machine but this host) cannot be
host-mounted ([setup](setup.md#1-decide)). git then runs in a plain clone
in your scratch folder, `<git>`, and trees cross by export and by `file`
calls. Everything else above holds: deliver steps 1 to 6, review rounds,
and `main` moving only by a sync. `<S>` is the upstream commit `main`
holds: the last `sync from upstream <sha>` message, else the commit the
project was imported from.

**Open the pull request** from `<task>-pub`:

```bash
git clone <upstream url> <git> && git -C <git> switch -c <task> <S> || exit
layerfs project export --caller <caller> <project> <scratch>/<task>-tree --branch <task>-pub || exit
rsync -a --delete --exclude /.git <scratch>/<task>-tree/ <git>/     # the imported /.git is stale: never copy it
git -C <git> add -A && git -C <git> commit -m '<the message upstream expects>' || exit
git -C <git> push origin HEAD:refs/heads/<task> || exit
```

then `gh pr create` as above. A review round exports the new
`<task>-pub-N` the same way into the same `<git>`, commits and pushes: a
fast-forward. When upstream asks for a newer `main`, sync first, deliver
again and export that; after the commit, `git -C <git> fetch origin main`
and `git -C <git> merge -s ours --no-edit origin/main`, so the pull
request contains `main` and the push stays a fast-forward.

**Sync `main`:** bring upstream's change in as one Commit on a plumbing
Branch, then publish it as above:

```bash
git -C <git> fetch origin main
git -C <git> diff --no-renames --summary --numstat <S> origin/main     # what changed: binary files show -, mode changes show mode
git -C <git> diff --no-renames <S> origin/main > <scratch>/sync.patch
layerfs branch fork --caller <caller> <project> sync-<date> main || exit
layerfs file apply --caller <caller> <project> sync-<date> --patch <scratch>/sync.patch -m "sync from upstream $(git -C <git> rev-parse origin/main)" || exit
```

- `file apply --patch` takes git's text diff, added and deleted files
  included (`--no-renames`: a rename is a delete and an add). A binary
  file (`-` in `--numstat`) goes in with `file write --from <git>/<path>`
  on `sync-<date>` before the publish; a mode change with a `chmod` op in
  a JSON `file apply`.
- Check it: `layerfs project export` `sync-<date>` and `diff -r --exclude
  .git` it against `git -C <git> worktree add <scratch>/up origin/main`:
  no differences. Then `branch publish --expected` and remove `sync-<date>`.
- The Store's `/.git` stays at the import: git state lives in `<git>`.

## Export a folder

To hand a tree to a tool outside LayerFS:

```bash
layerfs project export --caller <caller> <project> <absolute empty folder> --branch <task>
```

- The folder is a copy: an edit made in it is not a Commit.
- The destination must be missing or an empty directory, outside the home.
- `--path` exports one folder or file, `--at` a named Commit. To run a
  program or a check on this computer from an export, and to swap a new
  one in under a running program: [work](work.md#run-on-this-computer).
