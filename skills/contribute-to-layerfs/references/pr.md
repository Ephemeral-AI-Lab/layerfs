# Pull request

From a task delivered with develop-in-layerfs to a pull request with
evidence. Add `--caller <caller>` to every `layerfs` call and begin every
Bash tool call with `export LAYERFS_LOGS_TAG=gh:<repo>:<n>`. `<dir>` is a
new empty folder in your scratch folder; `<skills>` is the folder this
skill is installed in.

A pull request that changes only documentation needs none of this:
[documentation only](../SKILL.md#documentation-only).

**Contents:** [Before the first change](#before-the-first-change) · [Deliver](#deliver) · [Make the evidence](#make-the-evidence) · [Commit, push and open the pull request](#commit-push-and-open-the-pull-request) · [Agent review](#agent-review) · [After review](#after-review) · [When it fails](#when-it-fails)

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

What the final checks run is the evidence your tier asks for
([review policy](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/policy/code-review.md#evidence-the-author-reports)),
nothing more. For a Rust change that is the repository's one build shape
over the warm build of `main`
([Rust example](../../develop-in-layerfs/examples/rust-layerfs.md#a-task)):
the clippy line on the whole workspace, never narrowed, then the test
executables the change reaches, built with `cargo +1.85.1 test --locked
--workspace --test <name> --no-run` (or `--lib`, `--bin <name>`), never with
`-p`, each run under 120 s. Say in the pull request which tests you did not
run. A small fix costs the files it rebuilds, not a fresh target: no git
worktree, no new target per commit compared, no source copy next to the
evidence.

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

2. **Write the body** from [templates/pr-body.md](../templates/pr-body.md):
   the `Tier:` line, `Closes #<n>`, the summary, `evidence.md` pasted whole
   where the template says, and a Tests section that names the command of
   each final check, in the table's order, with a reason for each one that
   exited non-zero.
3. **Agent review of that commit** in a fresh session, before anything is
   pushed ([agent review](#agent-review)); its report goes into the body.
   A finding you fix is a change: back to [deliver](#deliver), then a new
   commit, a new body and a new review. The person approves the whole body.
4. **Push, then keep the commit:** push, `workspace commit` and unmount
   `<task>-pub`, as develop-in-layerfs's
   [open the pull request](../../develop-in-layerfs/references/deliver.md#open-the-pull-request)
   does, but open it with step 5 below, not that page's `gh pr create`.
   Without write access to the repository, push to your fork and name it in
   the pull request:

   ```bash
   git -C <dir> push <your fork's URL> HEAD:refs/heads/gh-<n>-<slug>
   ```

5. **Open it:**

   ```bash
   gh pr create --repo Ephemeral-AI-Lab/<repo> --base main --head <your login>:gh-<n>-<slug> --title '<topic>: <what>' --body-file <scratch>/body.md
   ```

6. **Check it:** `evidence.py check --pr <number> --repo Ephemeral-AI-Lab/<repo>`
   answers `PASS`. A `NOTE` (a final check that exited non-zero) needs a
   line in the Tests section saying why.

## Agent review

The [review policy](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/policy/code-review.md#contributor-agent-review-report)
asks for it at every tier that is code-reviewed; a maintainer returns a
pull request without a current one before reading the code. The author's
session never reviews its own work: it already believes the change is
right, and it wrote the description a reviewer must check.

- **A fresh session:** a new session of your harness, not a fork, subagent
  or side question of the author's, so nothing of the author's reasoning
  reaches it. A different model from the author's where the harness
  offers one.
- **Its input is the change and the rules, never the description:** the
  diff `git -C <dir> diff "$U" HEAD`, the review policy, the repository's
  root `AGENTS.md` and the `AGENTS.md` of each top-level folder the diff
  touches, and read access to the tree. It reads the draft body only for
  check 2, after it has found the tier from the paths: the body is what it
  checks, not where it starts.
- **What it checks, in this order:**
  1. **The tier:** the highest tier of any changed path. A de-escalation
     code lowers the evidence; only D1 lowers the tier. The `Tier:` line
     must say the same.
  2. **The evidence the tier requires:** each row of the policy's evidence
     table that applies, present in the body or missing.
  3. **The risky lines** the policy lists, by searching the added and
     removed lines.
  4. **The change:** correctness, assertions removed or weakened, and the
     rules of the `AGENTS.md` files it read.
- **Every finding gets a disposition:** fixed (name the commit), or not
  changed and why. A finding left without one keeps the pull request from
  review. A fix is a change: run the final checks again, make the
  evidence again, commit, and review the new commit, at least what
  changed.
- **The report** goes under `## Agent review report` in the body, in the
  [template's](../templates/pr-body.md) shape. Its `Head` line names the
  full head commit: the check takes that commit as the one reviewed, so a
  report for another commit is stale even if it names the head further
  down. A body with an older report kept above the current one is read
  from its last `## Agent review report`. Write "none" for no
  findings; never leave it implied.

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
new commit is pushed. Run the [agent review](#agent-review) again on the
new head, at least of what changed, and replace the report.

## After it merges

A maintainer merges it ([maintainer](maintainer.md)). Then
[sync `main`](../../develop-in-layerfs/references/deliver.md#sync-main-from-upstream):
the Store's `main` takes the merge. `<task>` and `<task>-pub` stay as the
record.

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
| `check`: no `## Agent review report` section | run the [agent review](#agent-review) and add its report under that heading |
| `check`: the report is for another commit, or names no full head | a push moved the head: review the new head and replace the report |
| `check`: no `Findings` line, or the template's placeholders | fill in the report; write `none` when it found nothing |
