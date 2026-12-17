---
name: contribute-to-layerfs
description: Use when filing an issue or opening a pull request on a LayerFS repository (layerfs, dsh-layerfs, layerfs-project), or when a maintainer checks one. Requires develop-in-layerfs; the work is done inside LayerFS with that skill, and this skill adds what a contribution needs around it. Covers the issue first, the log tag gh:<repo>:<number> on every call, the evidence block generated from the call log, the commit trailers that bind it to the code, the issue and pull request bodies, and checking the evidence of someone else's pull request.
---

# Contribute to LayerFS

Every LayerFS issue and pull request comes from work done inside LayerFS,
and carries evidence of it that LayerFS wrote, not the author.

**Contents:** [Before you start](#before-you-start) · [Documentation only](#documentation-only) · [Words](#words) · [The tag](#the-tag) · [Rules](#rules) · [A contribution in steps](#a-contribution-in-steps) · [Done when](#done-when) · [Where the details are](#where-the-details-are)

## Before you start

Read [develop-in-layerfs](../develop-in-layerfs/SKILL.md) first. Every
contribution is developed inside LayerFS with it: the project, the task
Branch, `file` edits, builds and tests with `workspace exec`, delivery.
This skill only adds what a contribution needs around that work and never
repeats it. Without develop-in-layerfs, stop and install it: never edit a
host checkout instead.

## Documentation only

A pull request that changes only documentation (Markdown files, such as
`AGENTS.md` and skill pages, and the pictures they show; a skill's script
is code) bypasses the rules below: no issue, no work inside LayerFS, no
tag, no evidence and no trailers. Edit it in a git checkout and open the
pull request with the `Tier:` line first, as every pull request
([review policy](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/policy/code-review.md#recording-the-tier)),
and `Docs only` on the line after it. `evidence.py check` passes it
without a block once every changed path is documentation; one other file
and the whole flow applies. Owner-only documents (every `AGENTS.md`,
`docs/policy/`) still need the owner's approval, as the review policy says.

## Words

| Word | Meaning |
| --- | --- |
| **tag** | the log tag `gh:<repo>:<number>` every call of the task carries, naming the GitHub issue |
| **evidence block** | the part of an issue or pull request body that `scripts/evidence.py` writes from the tagged calls; nobody edits it |
| **trailers** | three `LayerFS-…` lines that end the git commit message and name the evidence |
| **final checks** | the `workspace exec` calls on the task Branch after its last change: the tests the pull request reports |
| `<n>` | the issue number |
| `<repo>` | the GitHub repository's name: `layerfs`, `dsh-layerfs`, `layerfs-project` |

## The tag

Every call made for an issue carries the tag `gh:<repo>:<n>`, for example
`gh:layerfs:1234`. LayerFS writes it into the home's call log with each
call, and `layerfs home log --tag gh:layerfs:1234` reads them back.

- **There is no `--tag` option.** The tag is the setting
  `LAYERFS_LOGS_TAG`. A Bash tool call is a new shell, so begin each one
  with `export LAYERFS_LOGS_TAG=gh:<repo>:<n>`, as you pass `--caller` on
  each call.
- **One tag for the whole task.** Never change it mid-task; never reuse
  it for another issue.
- **A tag LayerFS cannot use is dropped without a word** (over 128 bytes or
  a control character). After the first call, check it landed:
  `layerfs home log --tag gh:<repo>:<n> --limit 1`.
- **Calls made before the tag was set are not evidence.** Make them again
  under the tag (a reproduction, a final check).

## Rules

1. **Issue first.** Every pull request closes exactly one issue, except a
   [documentation only](#documentation-only) one. One issue has at most one
   open pull request.
2. **A feature waits for approval.** A new capability, public call, CLI
   option, backend, platform or dependency is a feature, whatever its title
   says. Open it as an issue and build nothing until a maintainer posts an
   `Implementation approval` on it. A confirmed bug needs no approval.
3. **Work only inside LayerFS,** with develop-in-layerfs, under the tag.
   Nothing done outside it is evidence.
4. **Never edit the evidence block.** `evidence.py check` finds any change
   to it. If it is wrong, fix the work and make it again.
5. **The person approves before anything is posted.** Show them the
   evidence block and the whole body; post only on their yes. Issues and
   pull requests are public.
6. **Security and privacy reports never go in a public issue.** Use the
   repository's private vulnerability report, and never put a Store, a home,
   a password or a key in any report.
7. **Small and focused.** One topic per pull request; split larger work
   into one issue per pull request under a tracking issue.
8. **No pull request without an agent review of its head.** Before it
   opens, and after every push, a fresh agent session that never saw the
   author's work reviews the head commit against the review policy, and
   every finding is fixed or answered
   ([agent review](references/pr.md#agent-review)). A maintainer returns a
   pull request whose report is missing, names another commit, or leaves a
   finding open, before reading its code. Documentation only needs none.

## A contribution in steps

| Step | Done by |
| --- | --- |
| 1. Find or open the issue; for a feature, wait for approval | [issue](references/issue.md) |
| 2. Set the caller and the tag; check the tag landed | [above](#the-tag) |
| 3. Set up the project; fork the task Branch `gh-<n>-<slug>` from `main` | develop-in-layerfs [setup](../develop-in-layerfs/references/setup.md) and [work](../develop-in-layerfs/references/work.md) |
| 4. Reproduce, edit, build and test in a Sandbox | develop-in-layerfs [work](../develop-in-layerfs/references/work.md) |
| 5. Deliver: take `main`, run the final checks, merge into `<task>-pub` | develop-in-layerfs [deliver to main](../develop-in-layerfs/references/deliver.md#deliver-to-main), steps 1 to 6 |
| 6. Make the evidence on the host mount of `<task>-pub`; the person approves it | [pull request](references/pr.md#make-the-evidence) |
| 7. One git commit ending in the trailers | [pull request](references/pr.md#commit-push-and-open-the-pull-request) |
| 8. Agent review of that commit in a fresh session; a fix goes back to step 4 and is reviewed again | [pull request](references/pr.md#agent-review) |
| 9. Push; open the pull request with the report (never publish to `main`) | [pull request](references/pr.md#commit-push-and-open-the-pull-request) |
| 10. After a review change: new final checks, new evidence, one more commit on `<task>-pub`, a new agent review | [pull request](references/pr.md#after-review) |
| 11. After it merges: sync `main` from upstream | [pull request](references/pr.md#after-it-merges) |

A bug report is steps 1, 2 and 4, then [the issue's evidence](references/issue.md#a-bug).

## Done when

- The issue or pull request body holds an evidence block (or the issue is
  a `Cannot run LayerFS` report or a feature request), its
  `Proposed labels:` line names one priority and one type, and
  `python3 skills/contribute-to-layerfs/scripts/evidence.py check --pr <number>`
  (or `--issue <n>`) answers `PASS`. The repository's triage workflow runs
  the same check and labels what fails `needs-evidence`
  ([the triage check](references/issue.md#the-triage-check)).
- A pull request's head commit ends in the trailers `make` printed, and its
  body has an `Agent review report` that names that head commit in full,
  the tier it found from the paths, each evidence row the tier requires,
  and a disposition for every finding; `check` fails a report that is
  missing, names another commit or has no `Findings` line.
- Its Tests section names the command of every final check, in order, with
  its result.
- develop-in-layerfs's own [done when](../develop-in-layerfs/SKILL.md#done-when) holds.

## Where the details are

| Page | Read it when |
| --- | --- |
| [issue](references/issue.md) | reporting a bug, proposing a feature, or LayerFS cannot run at all |
| [pull request](references/pr.md) | turning a delivered task into a pull request, after review, and after it merges |
| [maintainer](references/maintainer.md) | landing a pull request: the check, the review record, fixing a contributor's pull request on the pull request, the squash merge, the sync |
| [evidence](references/evidence.md) | what the block holds and leaves out, the privacy review, checking someone else's evidence |
| [templates](templates/) | the bodies to fill: `pr-body.md`, `bug-report.md`, `feature-request.md` |
| [evidence.py](scripts/evidence.py) | `make` and `check`; `--help` lists every option |
