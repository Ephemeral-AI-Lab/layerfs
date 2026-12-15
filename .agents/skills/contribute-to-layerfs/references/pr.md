# Pull request

From a task delivered with develop-in-layerfs to a pull request with
evidence. Add `--caller <caller>` to every `layerfs` call and begin every
Bash tool call with `export LAYERFS_LOGS_TAG=gh:<repo>:<n>`. `<dir>` is a
new empty folder in your scratch folder; `<skills>` is the folder this
skill is installed in.

A pull request that changes only documentation needs none of this:
[documentation only](../SKILL.md#documentation-only).

**Contents:** [Before the first change](#before-the-first-change) · [Deliver](#deliver) · [Make the evidence](#make-the-evidence) · [Commit, push and open the pull request](#commit-push-and-open-the-pull-request) · [After review](#after-review) · [When it fails](#when-it-fails)

## Before the first change

1. **The issue is open,** a bug confirmed or a feature approved
   ([issue](issue.md)).
2. **`main` follows upstream:** develop-in-layerfs
   [sync main from upstream](../../develop-in-layerfs/references/deliver.md#sync-main-from-upstream).
   Save the head it answers as `U`, the Commit the pull request's GitHub
   base holds: with a git upstream nothing but a sync moves `main`
   ([how main moves](../../develop-in-layerfs/references/deliver.md#how-main-moves)). The evidence hashes the files that differ from `U`, and
   GitHub compares the pull request against the same tree.

   ```bash
   U=$(layerfs branch get --caller <caller> <project> main --json | jq -r .commit); echo "$U"
   ```

   Write `U` into your task notes: a later Bash tool call does not keep it.
3. **Fork the task Branch** `gh-<n>-<slug>` from `main`, under the tag, and
   work on it with develop-in-layerfs
   [work](../../develop-in-layerfs/references/work.md).

## Deliver

Follow develop-in-layerfs
[deliver to main](../../develop-in-layerfs/references/deliver.md#deliver-to-main),
steps 1 to 6, under the tag. Its step 3, the gate on `<task>` after `main`
was merged in, is the **final checks**: the evidence lists every
`workspace exec` on a mount of `<task>` after the last change to
`<task>`. A fix after the gate is a change: gate again.

Stop after step 6. The pull request continues below, with the evidence;
never publish `<task>-pub` to `main`.

## Make the evidence

On the host mount of `<task>-pub` that develop-in-layerfs's
[open the pull request](../../develop-in-layerfs/references/deliver.md#open-the-pull-request)
uses, before its git commit:

```bash
mkdir -p <dir>
layerfs workspace mount --caller <caller> <project> <task>-pub --host --path <dir> --name <task>-pub || exit
python3 <skills>/contribute-to-layerfs/scripts/evidence.py make --caller <caller> --tag gh:<repo>:<n> \
  --project <project> --branch <task> --base "$U" --tree <dir> --out <scratch>/evidence
```

- `--branch <task>`, not `<task>-pub`: the final checks ran on `<task>`.
- `--tree <dir>`: the files are hashed from the tree that becomes the git
  commit.
- It writes `evidence.md` (the block), `evidence.json` and `trailers.txt`,
  and prints the trailers. Its refusals are in [When it fails](#when-it-fails).

Show the person `evidence.md` ([evidence](evidence.md#before-posting)).
Nothing is posted without their yes.

## Commit, push and open the pull request

1. **One git commit** in `<dir>`, its message ending in the trailers, as
   the last paragraph. A LayerFS repository's message also carries the
   `Production LOC:` block its `AGENTS.md` asks for.

   ```bash
   cat <scratch>/message.txt <(echo) <scratch>/evidence/trailers.txt > <scratch>/commit.txt
   git -C <dir> add -A && git -C <dir> commit -F <scratch>/commit.txt
   ```

2. **Push, then keep the commit:** push, `workspace commit` and unmount
   `<task>-pub`, as develop-in-layerfs's
   [open the pull request](../../develop-in-layerfs/references/deliver.md#open-the-pull-request)
   does, but open it with step 4 below, not that page's `gh pr create`.
   Without write access to the repository, push to your fork and name it in
   the pull request:

   ```bash
   git -C <dir> push <your fork's URL> HEAD:refs/heads/gh-<n>-<slug>
   ```

3. **Write the body** from [templates/pr-body.md](../templates/pr-body.md):
   `Closes #<n>`, the summary, `evidence.md` pasted whole where the template
   says, the `Agent review report` (a fresh agent session reviews the diff
   against the [review policy](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/policy/code-review.md#contributor-agent-review-report):
   head commit, model, findings, checks), and a Tests section that names the command of each final check,
   in the table's order. The person approves the whole body.
4. **Open it:**

   ```bash
   gh pr create --repo Ephemeral-AI-Lab/<repo> --base main --head <your login>:gh-<n>-<slug> --title '<topic>: <what>' --body-file <scratch>/body.md
   ```

5. **Check it:** `evidence.py check --pr <number> --repo Ephemeral-AI-Lab/<repo>`
   answers `PASS`. A `NOTE` (a final check that exited non-zero) needs a
   line in the Tests section saying why.

## After review

Review changes go on `<task>` under the same tag. Run the final checks
again (deliver steps 2 to 4), bring `<task>` into `<task>-pub` as
develop-in-layerfs's
[review rounds](../../develop-in-layerfs/references/deliver.md#review-rounds-and-newer-main)
shows, `make` the evidence again with `--base "$U"` (a new `U` if you
synced for a newer `main`), make one more git commit with the new
trailers, push it to the same branch (a fast-forward), and
`gh pr edit <number> --body-file <scratch>/body.md` with the new block. The
check reads the head commit, so the old evidence no longer passes once the
new commit is pushed. Refresh the `Agent review report` for the new head.

## After it merges

A maintainer merges it ([maintainer](maintainer.md)). Then
[sync `main`](../../develop-in-layerfs/references/deliver.md#sync-main-from-upstream):
the Store's `main` takes the merge, and `<task>-pub` is plumbing you may
remove. `<task>` stays as the record.

## When it fails

| What failed | Do |
| --- | --- |
| `make`: no call carries the tag | the tag was not set, or was dropped: [the tag](../SKILL.md#the-tag); work again under it |
| `make`: no tagged call changed the Branch | the edits were made without the tag, or `--project` or `--branch` is wrong |
| `make`: no `workspace exec` after the last change | run the final checks on a mount of `<task>` (deliver step 3) |
| `make`: a path is in the diff but not under the tree | `--tree` is not the mount of `<task>-pub` |
| `check`: a file is changed by the pull request but not in the evidence | the GitHub base is not `U`: sync `main` from upstream, then deliver and make the evidence again |
| `check`: a trailer differs | the head commit is not the one made with this evidence: commit again with `trailers.txt` |
| `check`: the readable part or evidence.json was edited | paste `evidence.md` again, whole and unchanged |
