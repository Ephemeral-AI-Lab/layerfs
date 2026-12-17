# Maintainer: land a pull request

How a maintainer lands a pull request on a LayerFS repository, the
contributor's or their own: check it, review it, fix it on the pull request
when review finds something, merge it, and bring the Store's `main` in step.
The [review policy](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/policy/code-review.md)
decides tiers, reading depth and approvals; this page is the steps. Add
`--caller <caller>` to every `layerfs` call. `<pr>` is the pull request's
number, `<n>` the issue it closes, `<dir>` a new empty folder in your
scratch folder.

**Contents:** [Check](#1-check) · [Review](#2-review) · [Fix on the pull request](#3-fix-on-the-pull-request) · [Merge](#4-merge) · [Sync](#5-sync) · [Documentation only](#documentation-only)

## 1. Check

```bash
python3 skills/contribute-to-layerfs/scripts/evidence.py check --pr <pr> --repo Ephemeral-AI-Lab/<repo>
gh pr view <pr> --repo Ephemeral-AI-Lab/<repo> --json headRefOid,headRefName,headRepositoryOwner,maintainerCanModify,mergeable
```

- `FAIL` returns the pull request to its author ([evidence](evidence.md#checking)).
- The body has an `Agent review report` whose head is the pull request's
  head commit, with the tier, the evidence rows and a disposition for
  every finding ([agent review](pr.md#agent-review),
  [policy](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/policy/code-review.md#contributor-agent-review-report)).
  A missing report, one for another commit, or a finding left open: return
  it before reading the code, with a comment that names what is missing.
  `check` fails a report that is missing, names another head, has no
  `Findings` line or keeps the template's placeholders; whether each
  finding's disposition holds is yours to read.
- The `Tier:` line names the highest tier of any changed path; only D1
  lowers a tier. When it is wrong, the label and the review record carry
  the right one.
- A feature needs an `Implementation approval` on its issue; a gate risk
  needs the owner.

## 2. Review

Read at the tier's depth and run again what the tier asks, on a LayerFS
Branch of the pull request's head (step 3 shows how to get it there). Then
post the **review record**: a comment that starts `Review record` and gives
the head commit, the tier, what was read, what was run again with its
result, and what was not checked. A push after the record needs a new one.

## 3. Fix on the pull request

When review finds something mechanical, fix it on the pull request before
it merges, so `main` never carries the known bug and the author keeps the
merged pull request. A fix that changes the design, that the author
disputes, or that cannot be pushed (`maintainerCanModify` false on a fork)
lands after the merge in its own pull request instead.

1. **Set the tag** of the issue it closes: `export LAYERFS_LOGS_TAG=gh:<repo>:<n>`,
   in every Bash tool call ([the tag](../SKILL.md#the-tag)).
2. **Sync `main`** (develop-in-layerfs
   [sync](../../develop-in-layerfs/references/deliver.md#sync-main-from-upstream))
   and save its head as `U`.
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

   The project's `/.git` is shallow when setup imported a `--depth 1` clone, and every
   fetch into it stays in the Store with the Commit. A fetch with no depth
   there takes the whole upstream history: for #1196 it saved an 840 MiB
   pack on `pr-1196`, where this bounded fetch added 29 MB in 8 s. The
   merge needs history only back to where the head meets `main`. A head
   based on a much older `main` still brings that `main`'s tree, large files
   removed since included; if five rounds do not reach the merge base, the
   merge refuses: stop and ask rather than fetching more.

4. **Fix with `file` calls** on `pr-<pr>`, then run the final checks on it
   in a Sandbox, under the tag (develop-in-layerfs
   [work](../../develop-in-layerfs/references/work.md)).
5. **Make the evidence** for the contributor's change and the fix together,
   on a host mount of `pr-<pr>`:

   ```bash
   layerfs workspace mount --caller <caller> <project> pr-<pr> --host --path <dir> --name pr-<pr> || exit
   python3 <skills>/contribute-to-layerfs/scripts/evidence.py make --caller <caller> --tag gh:<repo>:<n> \
     --project <project> --branch pr-<pr> --base "$U" --tree <dir> --out <scratch>/evidence
   ```

6. **One fix commit, ending in the trailers, pushed to the pull request's
   branch** (a fast-forward: it builds on the head you fetched):

   ```bash
   cat <scratch>/message.txt <(echo) <scratch>/evidence/trailers.txt > <scratch>/commit.txt
   git -C <dir> add -A && git -C <dir> commit -F <scratch>/commit.txt || exit
   git -C <dir> push <the head repository's URL> HEAD:refs/heads/<headRefName> || exit
   layerfs workspace commit --caller <caller> host:pr-<pr> -m 'maintainer fix' || exit
   layerfs workspace unmount --caller <caller> host:pr-<pr>
   ```

7. **Say so on the pull request:** a comment naming what was fixed and
   why; replace the evidence block in the body with the new `evidence.md`
   (`gh pr edit <pr> --body-file`), since the check reads the head commit.
   The review record names the new head and the fix's evidence; the
   contributor's agent report need not be refreshed for a maintainer's fix.
   Add one line at the end of the report, `Maintainer fix <full new head>:
   covered by the review record`, so the check finds the head in it.
8. `evidence.py check --pr <pr>` answers `PASS`.

`pr-<pr>` stays as the record.

## 4. Merge

Squash, with a message the author wrote or you wrote for them: what
changed and why, and the `Production LOC:` line computed against `main`'s
head at merge time (`python3 tools/production_loc.py` on the merged tree).
No AI `Co-authored-by` lines (`tools/check_product_boundary.py --ai-co-authors`).

```bash
gh pr merge <pr> --repo Ephemeral-AI-Lab/<repo> --squash --match-head-commit <the full head sha> \
  --subject '<title> (#<pr>)' --body-file <scratch>/squash.txt
```

`--match-head-commit` takes the full sha and refuses if someone pushed
since your review record. The squash commit stays credited to the pull
request's author.

## 5. Sync

[Sync `main`](../../develop-in-layerfs/references/deliver.md#sync-main-from-upstream)
from upstream. The Store's `main` then holds the merge and names its
upstream commit.

## Documentation only

A pull request whose changed files are all documentation needs no
evidence, agent report or review record. Check `PASS documentation only`,
read it, merge it the same way and sync. Owner-only documents (every
`AGENTS.md`, `docs/policy/`) still need the owner's approval.
