# Deliver

Getting a task onto `main`, keeping `main` in step with upstream, and
exporting a folder. Add `--caller <caller>` to every call. git runs only on
a host mount, where git and its credentials live; `<dir>` is a new empty
folder in your scratch folder. A host mount needs the project's Store on
this host, or a PostgreSQL Store attached to it ([setup](setup.md#1-decide)).

**Contents:** [How main moves](#how-main-moves) · [Deliver](#deliver-to-main) · [When delivery fails](#when-delivery-fails) · [Open the pull request](#open-the-pull-request) · [Review rounds and newer main](#review-rounds-and-newer-main) · [Sync main from upstream](#sync-main-from-upstream) · [Without a host mount](#without-a-host-mount) · [Export a folder](#export-a-folder)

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

`<task>` stays as the record, and so do `<task>-pub` and a review round's
`<task>-pub-N`: never remove a Branch.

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
| pull request, push needs credentials | ask the user; never put a token on a command line |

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
  [contribute-to-layerfs](../../contribute-to-layerfs/contribute/pull-request.md#make-the-evidence)
  from "Make the evidence", before the git commit. A documentation-only
  change needs neither.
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
layerfs workspace unmount --caller <caller> host:sync-<date>
layerfs branch publish --caller <caller> <project> sync-<date> --expected "$H" || exit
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

**Sync `main`:** `layerfs file apply --patch` caps unified diffs at 1 MiB
(`api/crates/layerfs-cli/src/parse.rs`, `const MAX_PATCH: u64 = 1024 * 1024;`),
and the store engine also caps each patched file before and after applying at
1 MiB UTF-8 without NUL (`engine/crates/layerfs-store-service/src/filesystem/change/patch.rs`,
`MAXIMUM_TEXT_BYTES`). The long-term CLI cap change is tracked in
`Ephemeral-AI-Lab/layerfs#1986`. Even ~10 upstream commits can exceed the
1 MiB cap (for example, `172098711656..59a99a4863b2` is 1,490,185 bytes and
fails with `layerfs: patch exceeds 1 MiB`). Use
[`examples/sync_main.py`](../examples/sync_main.py) (stdlib-only Python 3):

```bash
git -C <git> fetch origin main
python3 skills/develop-in-layerfs/examples/sync_main.py \
  --git <git> --project <project> --caller <caller> \
  --old <S> --new origin/main --branch sync-<date> --publish
```

- It runs `git diff --no-renames --raw -z` and `--numstat -z` (with unquoted
  NUL-terminated paths and hardened diff config overrides) to classify text
  diffs, binary adds/edits/deletes (`-` in `--numstat`), mode changes,
  typechanges, symlinks, and submodules. Adding/modifying symlinks (`120000`)
  or changing submodules (`160000`) is refused before touching LayerFS.
- It splits text patches cleanly at `diff --git ` boundaries into chunks
  `<= 750 KiB` (safely below the 1 MiB cap). Any single text file whose diff
  exceeds 750 KiB, whose before/after blob exceeds 1 MiB, or that cannot go
  through `file apply --patch` (non-UTF-8/NUL in the old blob or diff, empty
  file adds/deletes, mode+content changes, quoted/backslash/tab/newline paths,
  file/directory replacements, or symlink-to-regular typechanges) falls back
  to `file rm` (applied before writes) and `file write --from` (streamed via
  `git show <S_new>:<path>` with `--mode`).
- Binary adds/edits go in with `file write --from` (preserving `--mode`),
  binary deletes with `file rm`, and mode-only changes with JSON `chmod` ops
  in `file apply` using 4-digit octal text (`"0755"`, `"0644"` — numeric modes
  are rejected by `control/crates/layerfs-store/src/data/file/apply.rs`).
- Before publishing, it exports `<branch>` with `layerfs project export`,
  extracts `git archive <S_new>` with `tar -xp`, and checks entry kinds,
  symlink targets, regular-file executable bits (`0o111`), and `diff -rq`
  (with `--no-dereference` when supported), skipping only root `.git`. Any
  difference aborts without calling `branch publish`. Note: `git archive`
  honors `.gitattributes` `export-ignore` and `export-subst`. Omit `--publish`
  to verify only (pass `--dry-run` to inspect the JSON plan without touching
  LayerFS).
- `--publish` requires `--base main`, checks fast-forward ancestry
  (`git merge-base --is-ancestor`), and runs `branch publish --expected <H>`
  against the `main` head read before forking. Keep `sync-<date>` as the
  record (never remove a Branch unless the user asks).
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
