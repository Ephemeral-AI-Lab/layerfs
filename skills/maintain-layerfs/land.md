# Land a pull request

Fix what review found, then merge, for a contributor's pull request or your
own. [Maintainer review](maintainer-review.md) comes first. Add `--caller <caller>` to every
`layerfs` call. `<pr>` is the pull request's number, `<n>` the issue it
closes, `<dir>` a new empty folder in your scratch folder, and `<skills>`
the folder this skill is installed in.

**Contents:** [Fix on the pull request](#fix-on-the-pull-request) · [Merge](#merge) · [After the merge](#after-the-merge) · [Documentation only](#documentation-only)

## Fix on the pull request

When what review finds is [small enough](decide.md#small-enough-to-fix), fix
it on the pull request before it merges, so `main` never carries the known
bug and the author keeps the merged pull request. Anything larger goes back
to the author with a [reply](decide.md#reply). A small fix that the author
disputes or that cannot be pushed (`maintainerCanModify` false on a fork)
lands after the merge in its own pull request, but only when it does not
[hold the change](classify.md#a-finding).

1. **Set the tag** of the issue it closes: `export LAYERFS_LOGS_TAG=gh:<repo>:<n>`,
   in every Bash tool call ([the tag](../contribute-to-layerfs/SKILL.md#the-tag)).
   No issue yet, on an older pull request? Go on without the tag. Once it has
   one, do steps 2 to 4 again under the tag, on a new `pr-<pr>-2`.
   Did you do steps 2 and 3 already, to
   [run it again](maintainer-review.md#3-run-it-again)? With the same head and
   the same `main`, go on with step 4. When either has moved, start at step 2
   with a new Branch, `pr-<pr>-2`: use that name in every step below.
2. **Sync `main`** (develop-in-layerfs
   [sync](../develop-in-layerfs/references/deliver.md#sync-main-from-upstream))
   and write its head down as `U`: a new shell does not keep it.
3. **Bring the pull request into a Branch** `pr-<pr>`, brought up to
   upstream `main`, so the checks see what the squash will land:

   ```bash
   layerfs branch fork --caller <caller> <project> pr-<pr> main || exit
   mkdir -p <dir>
   layerfs workspace mount --caller <caller> <project> pr-<pr> --host --path <dir> --name pr-<pr> || exit
   git -C <dir> fetch --depth=50 origin +refs/pull/<pr>/head:refs/remotes/origin/pr-<pr> +refs/heads/main:refs/remotes/origin/main || exit
   for _ in 1 2 3 4 5; do      # deepen until the head meets main, never to the whole history
     git -C <dir> merge-base origin/pr-<pr> origin/main >/dev/null && break
     git -C <dir> fetch --deepen=200 origin +refs/pull/<pr>/head:refs/remotes/origin/pr-<pr> +refs/heads/main:refs/remotes/origin/main || exit
   done
   git -C <dir> checkout -B pr-<pr> origin/pr-<pr> || exit
   git -C <dir> merge --no-edit origin/main || exit      # skip when the head already contains it
   layerfs workspace commit --caller <caller> host:pr-<pr> -m 'pull request <pr> at <head>' || exit
   layerfs workspace unmount --caller <caller> host:pr-<pr>
   ```

   **The merge stops on a conflict?** Solve a
   [small one](decide.md#small-enough-to-fix) in this mount, the one place
   where you edit in a mount:

   - List the files first: `git -C <dir> diff --name-only --diff-filter=U`.
     Write the list down.
   - Settle each file on the list, and keep what both sides want. A file that
     one side deleted, or a binary file, has no `<<<<<<<` in it: choose on
     purpose, or git keeps one side without a word.
   - Before you add anything, `git -C <dir> diff --check` has to name no
     `leftover conflict marker`.
   - Then `git -C <dir> add -A`, `git -C <dir> commit --no-edit`, and go on
     with `workspace commit`.
   - Run the tests of both sides again. Give the list to the fresh agent of
     step 7, and put it in the review record.

   A larger one: `git -C <dir> merge --abort`, unmount, and reply.

   The project's `/.git` is shallow when setup imported a `--depth 1` clone, and every
   fetch into it stays in the Store with the Commit. A fetch with no depth
   there takes the whole upstream history: for #1196 it saved an 840 MiB
   pack on `pr-1196`, where this bounded fetch added 29 MB in 8 s. The
   merge needs history only back to where the head meets `main`. A head
   based on a much older `main` still brings that `main`'s tree, large files
   removed since included; if five rounds do not reach the merge base, the
   merge refuses: stop and ask rather than fetching more.

4. **Fix with `file` calls** on `pr-<pr>`, then run the final checks on it
   in a Sandbox. Use the [check tag](../contribute-to-layerfs/contribute/pull-request.md)
   for each final `workspace exec` and the base tag for other calls (develop-in-layerfs
   [work](../develop-in-layerfs/references/work.md)).
5. **Make the evidence** for the contributor's change and the fix together,
   on a host mount of `pr-<pr>`:

   ```bash
   layerfs workspace mount --caller <caller> <project> pr-<pr> --host --path <dir> --name pr-<pr> || exit
   python3 <skills>/contribute-to-layerfs/scripts/evidence.py make --caller <caller> --tag gh:<repo>:<n> \
     --project <project> --branch pr-<pr> --base "$U" --tree <dir> --out <scratch>/evidence || exit
   ```

   When this or the commit below fails, unmount `host:pr-<pr>` before you go back to step 4.

6. **One fix commit, ending in the trailers.** Do not push it yet:

   ```bash
   cat <scratch>/message.txt <(echo) <scratch>/evidence/trailers.txt > <scratch>/commit.txt
   git -C <dir> add -A && git -C <dir> commit -F <scratch>/commit.txt || exit
   layerfs workspace commit --caller <caller> host:pr-<pr> -m 'maintainer fix' || exit
   layerfs workspace unmount --caller <caller> host:pr-<pr>
   ```

7. **Have your fix reviewed, before you push it.** You wrote it, so you cannot
   review it. A fresh agent looks for problems in the fix and in the change it
   belongs to ([start one](agent-review.md#start-one)). Give it the Branch
   `pr-<pr>`, `main`'s commit and the head commit: it forks a review Branch
   from `pr-<pr>` and reads the diff on a host mount of that. A fix to merge,
   Commit or storage gets two agents. For a `fix` or `perf` change,
   [run it again](maintainer-review.md#3-run-it-again) with the fix in. A
   finding that [holds the change](classify.md#a-finding) sends you back to
   step 4, or to a [reply](decide.md#reply) when all the fixes together are no
   longer small.
8. **Push it to the pull request's branch** (a fast-forward: it builds on the
   head you fetched):

   ```bash
   layerfs workspace mount --caller <caller> <project> pr-<pr> --host --path <dir> --name pr-<pr> || exit
   git -C <dir> push <the head repository's URL> HEAD:refs/heads/<headRefName>; rc=$?
   layerfs workspace unmount --caller <caller> host:pr-<pr>
   exit $rc
   ```

   Refused, because the author pushed in the meantime? Never force it: start
   again at step 2 with `pr-<pr>-2`, and make your fix there again.

   A fix for a [security finding](classify.md#a-security-finding) that is on
   `main` too is not pushed here: the owner decides where it lands.

9. **Say so on the pull request:** a comment naming what was fixed and
   why (a security finding only as "one finding, sent privately"); replace the evidence block in the body with the new `evidence.md`
   (`gh pr edit <pr> --body-file`), since the check reads the head commit,
   and list your final checks under Tests.
   The review record names the new head, the fix's evidence and what its
   review found; the
   contributor's agent report need not be refreshed for a maintainer's fix.
   Add one line at the end of the report, `Maintainer fix <full new head>:
   covered by the review record`, so the check finds the head in it.
10. `evidence.py check --pr <pr>` answers `PASS`.

`pr-<pr>` stays as the record.

### Evidence only

For a pull request [opened before these rules](decide.md#first-look) that is
right and only misses its evidence block, or one where all you did was solve a
conflict, take the same steps without a fix:

- step 6 commits with `git commit --allow-empty`, since only the trailers are
  new;
- step 7 is needed only when you solved a conflict; the review record names
  the new head either way;
- step 9 adds the block to a body that has none.

You cannot push to it? Then the author makes the evidence. A missing issue, agent review report or `Proposed labels:` line is the
author's: ask for it in the [reply](decide.md#reply).

## Merge

Merge when the review record names the current head, `evidence.py check`
answers `PASS`, no finding that
[holds the change](classify.md#a-finding) is open, the price is accepted, a `feat` change in the `layerfs` repository patches `HISTORY.md`, and a mount proof the tier asks for has run
([maintainer review](maintainer-review.md)). If `main` moved since the checks,
merge it in (steps 2 and 3 above, on a new `pr-<pr>-2`), build, and rerun the
tests it reaches: a clean git merge can still not compile. Only documents moved?
Then rerun nothing. A test that [fails by chance](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/develop/test-speed.md#what-holds-a-merge)
does not hold the merge. An S1 to S3 problem already on `main` gets its own issue
the same day (a security finding is [sent privately](classify.md#a-security-finding)),
and the merge does not wait for it. A conflict there
makes a new head, so it needs steps 4 to 10 and a new review record.

Squash, with a message the author wrote or you wrote for them: what
changed and why, and the `Production LOC:` line computed against `main`'s
head at merge time (`python3 <main>/tools/production_loc.py --root <merged tree>`, with `<main>` a
checkout of `main`: the pull request's own tools run only in a Sandbox).
No AI `Co-authored-by` lines (`tools/check_product_boundary.py --ai-co-authors`).

```bash
gh pr merge <pr> --repo Ephemeral-AI-Lab/<repo> --squash --match-head-commit <the full head sha> \
  --subject '<title> (#<pr>)' --body-file <scratch>/squash.txt
```

`--match-head-commit` takes the full sha and refuses if someone pushed
since your review record. The squash commit stays credited to the pull
request's author.

## After the merge

1. **Sync `main`** from upstream
   ([how](../develop-in-layerfs/references/deliver.md#sync-main-from-upstream)).
   The Store's `main` then holds the merge and names its upstream commit.
2. **Run the default tests if `main` moved** between their last run and the
   merge: the two changes were never tested together
   ([three tiers](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/develop/test-speed.md#1-three-tiers)).
   A failure there that comes back is fixed before the next merge; one
   [by chance](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/develop/test-speed.md#what-holds-a-merge) holds nothing. Load tests run
   before a release.
3. **Close the work.** Follow the root `AGENTS.md` for a merged pull
   request that closes an issue: check the parent issue, and close it only
   when its own work is done.

**A problem found later** that review should have caught gets an issue of
its own type, a test or a mini benchmark that would have caught it, and one
row in [tests you must run](tests.md#by-what-the-change-touches) if no row
covers it.

## Documentation only

A pull request whose changed files are all documentation needs no
evidence, agent report or review record. Check `PASS documentation only`,
read it, merge it the same way and [sync](#after-the-merge). It conflicts?
Do steps 2 and 3 [above](#fix-on-the-pull-request) without the tag, read the
result, then do step 8. It needs no evidence. Owner-only documents (every
`AGENTS.md`, `docs/policy/`) still need the owner's approval.
