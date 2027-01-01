# Pull request

From a task delivered with develop-in-layerfs to a pull request with
evidence. Add `--caller <caller>` to every `layerfs` call and begin every
Bash tool call with `export LAYERFS_LOGS_TAG=gh:<repo>:<n>`. `<dir>` is a
new empty folder in your scratch folder; `<skills>` is the folder this
skill is installed in.

A pull request that changes only documentation needs none of this:
[docs](../types/docs.md).

**Contents:** [Before the first change](#before-the-first-change) · [Deliver](#deliver) · [Make the evidence](#make-the-evidence) · [Commit and write the body](#commit-and-write-the-body) · [Push and open](#push-and-open) · [After review](#after-review) · [After it merges](#after-it-merges) · [When it fails](#when-it-fails)

## Before the first change

1. **The issue is open,** with the problem shown on `main`, or the
   approval there that it [waits for](../SKILL.md#rules) ([issue](issue.md)), and you have read its
   [type](../SKILL.md#pick-the-type) page.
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
steps 1 to 6, under the tag. Before it, run the
[mini benchmark](../guides/mini-bench.md#when-to-run-one) if the change needs
one: its script and `result.json` are part of the change. Its step 3, the gate on `<task>` after `main`
was merged in, is the **final checks** step. Mount the latest `<task>` or sync the existing
mount with `workspace commit`. The log records start times to the second. When a check
could overlap a sync, remount the Branch and run the check again. Mark each check for just that command.

```bash
LAYERFS_LOGS_TAG="$LAYERFS_LOGS_TAG:check" layerfs workspace exec <ws> '<command>'
```

For the Rust helper, leave the base tag exported. It marks builds, lint and tests.
Use `rb run $B <task> '<command>' --check` for other checks. Repeat after any further change.

When the change adds a new feature (`feat`) to the `layerfs` repository,
include a concise patch entry in `HISTORY.md` under `New feature log`.

When `skills/`, `.agents/skills/` or `.claude/skills/` changes, run
`python3 tools/sync_skill_formats.py --check` by hand in the task Workspace
so both mirrors ship the same instructions. Also run the checks your tier asks for
([review policy](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/policy/code-review.md#evidence-the-author-reports)),
including formatting, the product boundary guard, the tests of a changed
tool, and the Linux mount proof: always at P0 to P2, at P3 when Rust changed
(write `NOT_RUN` with the reason if you cannot run it). For a Rust change it is also the repository's one build shape
over the warm build of `main`
([Rust example](../../develop-in-layerfs/examples/rust-layerfs.md#a-task)):
run Clippy on the whole workspace, then run
`python3 tools/run_tests.py default`, once, without and with `--mount` (with Docker,
`python3 tools/test_container.py default` does both, adds the fault switches when the
change reaches them, and sets up what they need): every test but the load tests
([three tiers](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/develop/test-speed.md#1-three-tiers)).
One plain run is enough for every change, also one to merge, Commit or storage.
The run must end in PASS. INCOMPLETE is no pass: run what it names where it can run, or
say in the pull request why it did not. While you work, `run_tests.py quick` after each
edit is enough. Say in the pull request which tests did not run; the command lists them.

Reuse the warm build of `main` across comparisons so only changed inputs
rebuild. Keep the workspace flags intact. Narrowing with `-p` or starting a
fresh target per commit loses that reuse. Run final checks on `<task>` and
hash the mounted `<task>-pub` tree so the evidence covers what ships.
People and agents must never create or use Git worktrees or develop in
separate clones or source copies. Those edits bypass the task Branch.

Stop after step 6. The pull request continues below, with the evidence;
never publish `<task>-pub` to `main`. Only a sync of the upstream merge
advances `main`.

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

## Commit and write the body

1. **One git commit** in `<dir>`, its message ending in the trailers, as
   the last paragraph. A `refactor` may put its moves in a commit before it. A LayerFS repository's message also carries the
   `Production LOC:` block its `AGENTS.md` asks for.

   ```bash
   cat <scratch>/message.txt <(echo) <scratch>/evidence/trailers.txt > <scratch>/commit.txt
   git -C <dir> add -A && git -C <dir> commit -F <scratch>/commit.txt
   ```

2. **Write the body** from [templates/pr-body.md](../templates/pr-body.md):
   - the `Tier:` line and `Closes #<n>`;
   - what goes wrong, then before and after with a
     [diagram](../guides/diagrams.md#which-ones) and a table, taken from the issue. Write
     them for someone who never saw the code;
   - the lines of your type; for `perf` also
     [its block](../templates/pr-block/perf.md), and for a
     [public change](../guides/public-changes.md), at any type,
     [that one](../templates/pr-block/public.md);
   - `evidence.md` pasted whole where the template says;
   - a Tests section that names the command of each final check, in the
     table's order, with a reason for each one that exited non-zero.
3. **Agent review of that commit** in a fresh session, before anything is
   pushed ([start one](../../maintain-layerfs/agent-review.md#start-one)); its report goes into
   the body. A finding you fix is a change: back to [deliver](#deliver),
   then a new commit, a new body and a new review. The person approves the
   whole body.

## Push and open

1. **Push, then keep the commit:** push, `workspace commit` and unmount
   `<task>-pub`, as develop-in-layerfs's
   [open the pull request](../../develop-in-layerfs/references/deliver.md#open-the-pull-request)
   does, but open it with step 2 below, not that page's `gh pr create`.
   Without write access to the repository, push to your fork and name it in
   the pull request:

   ```bash
   git -C <dir> push <your fork's URL> HEAD:refs/heads/gh-<n>-<slug>
   ```

2. **Open it:**

   ```bash
   # from the repository itself: --head gh-<n>-<slug>
   gh pr create --repo Ephemeral-AI-Lab/<repo> --base main --head <your login>:gh-<n>-<slug> --title '<type>(<area>): <what>' --body-file <scratch>/body.md
   ```

3. **Check it:** `evidence.py check --pr <number> --repo Ephemeral-AI-Lab/<repo>`
   answers `PASS`. A `NOTE` (a final check that exited non-zero) needs a
   line in the Tests section saying why.

## After review

A round is a new delivery. Every number and trailer is made again, because the
check reads only the head commit. A small conflict with a newer `main` needs
no round of yours when maintainers may push to your branch: they solve it when
landing the change.

1. **Fix it on `<task>`** under the same tag, and run the
   [checks the fix reaches](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/develop/test-speed.md#what-holds-a-merge) again.
   Name the earlier full round, and the commit it ran on, under Tests.
2. **Deliver to `<task>-pub-2`** (then `-3`, never the old one), as
   develop-in-layerfs [review rounds](../../develop-in-layerfs/references/deliver.md#review-rounds-and-newer-main)
   steps 1 and 2 show. Take a new `U` if you synced `main`.
3. **Join it to the pull request.** The merge commit becomes the head, so the
   trailers go on it. `<head repository>` is your fork's URL, or `origin`:

   ```bash
   mkdir -p <dir>
   layerfs workspace mount --caller <caller> <project> <task>-pub-2 --host --path <dir> --name <task>-pub-2 || exit
   python3 <skills>/contribute-to-layerfs/scripts/evidence.py make --caller <caller> --tag gh:<repo>:<n> \
     --project <project> --branch <task> --base "$U" --tree <dir> --out <scratch>/evidence || exit
   cat <scratch>/message.txt <(echo) <scratch>/evidence/trailers.txt > <scratch>/commit.txt
   git -C <dir> fetch <head repository> refs/heads/gh-<n>-<slug> || exit
   git -C <dir> add -A && git -C <dir> commit -m '<what the round changed>' || exit
   git -C <dir> merge -s ours -F <scratch>/commit.txt FETCH_HEAD || exit
   ```

4. **[Agent review](../../maintain-layerfs/agent-review.md#start-one) of the new head:** the
   same reviewer reads what changed. Replace the report and the evidence block in the
   body, and show both to the person.
5. **On their yes,** push `HEAD` to the same branch, `workspace commit` and
   unmount `<task>-pub-2`, and update the body with
   `gh pr edit <number> --body-file <scratch>/body.md`.

## After it merges

A maintainer merges it ([land](../../maintain-layerfs/land.md)). Then
[sync `main`](../../develop-in-layerfs/references/deliver.md#sync-main-from-upstream):
the Store's `main` takes the merge. `<task>` and `<task>-pub` stay as the
record.

## When it fails

| What failed | Do |
| --- | --- |
| `make`: no call carries the tag | the tag was not set, or was dropped: [the tag](../SKILL.md#the-tag); work again under it |
| `make`: no tagged call changed the Branch | the edits were made without the tag, or `--project` or `--branch` is wrong |
| `make`: no `workspace exec` after the last change | mark the checks with `:check` on a fresh mount of `<task>` (deliver step 3) |
| `make`: a path is in the diff but not under the tree | `--tree` is not the mount of `<task>-pub` |
| `check`: a file is changed by the pull request but not in the evidence | the GitHub base is not `U`: sync `main` from upstream, then deliver and make the evidence again |
| `check`: a trailer differs | the head commit is not the one made with this evidence: commit again with `trailers.txt` |
| `check`: the readable part or evidence.json was edited | paste `evidence.md` again, whole and unchanged |
| `check`: no `## Agent review report` section | run the [agent review](../../maintain-layerfs/agent-review.md#start-one) and add its report under that heading |
| `check`: the report is for another commit, or names no full head | a push moved the head: review the new head and replace the report |
| `check`: no `What goes wrong` or `Before and after`, no diagram, no table | open the body as the [template](../templates/pr-body.md) does |
| `check`: no `Findings` line, or the template's placeholders | fill in the report; write `none` when it found nothing |
