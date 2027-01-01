# Maintainer review

Take a first look, check the paperwork, run it again, look for problems,
weigh the costs, and [decide](decide.md). [Land](land.md) comes after. The
[review policy](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/policy/code-review.md)
decides tiers, reading depth and approvals; this page is the steps.
`<pr>` is the pull request's number.

**Contents:** [First look](#1-first-look) · [Paperwork](#2-paperwork) · [Run it again](#3-run-it-again) · [Look for problems](#4-look-for-problems) · [Costs](#5-costs) · [Decide](#6-decide) · [Who approves](#7-who-approves) · [The review record](#8-the-review-record)

## 1. First look

Ten minutes, nothing run: [first look](decide.md#first-look). It gives you the
type, which the next steps need. Many pull requests get their answer here,
before anyone fills in a form.

**Claim before you run.** Before starting a review, check who holds the pull
request so two maintainers do not run the same Sandbox checks:

```bash
gh pr view <pr> --repo Ephemeral-AI-Lab/<repo> --json state,assignees,comments
```

- If another maintainer is already assigned and their claim is recent, skip
  this pull request and pick another.
- Otherwise claim it before starting a Sandbox run:
  `gh pr edit <pr> --repo Ephemeral-AI-Lab/<repo> --add-assignee @me`.
- **Timeout:** if an assignee has posted no `Review record` or progress
  comment within 2 days (48 hours), treat the claim as stale; another maintainer may
  take over and replace the assignee.
- **Release or hand off:** after posting a `REPLY` that waits on the author,
  remove yourself (`--remove-assignee @me`). When waiting on the owner to
  decide, hand the assignee to the owner (or add the owner and an
  `awaiting-owner` label).

## 2. Paperwork

From a checkout of `main` or the installed skill, never of the pull request:
its own copy of the check is code you have not read.

```bash
python3 skills/contribute-to-layerfs/scripts/evidence.py check --pr <pr> --repo Ephemeral-AI-Lab/<repo>
gh pr view <pr> --repo Ephemeral-AI-Lab/<repo> --json headRefOid,headRefName,headRepositoryOwner,maintainerCanModify,mergeable
```

Return the pull request when any of these holds, in **one comment that
names everything missing**, so the author fixes it in one round. One
[opened before these rules](decide.md#first-look) goes on to the review
instead, except when it misses an approval, and hears about it together with
what you found:

- the check answers `FAIL`
  ([evidence](../contribute-to-layerfs/contribute/evidence.md#checking));
- the `Agent review report` is for another commit, leaves a finding open that
  [holds the change](classify.md#a-finding), has a finding without a class, or
  misses a [test the change asks for](tests.md);
- a `feat` change in the `layerfs` repository lacks a patch entry in `HISTORY.md` under `New feature log`;
- its opening does not explain the change to someone who never saw the code,
  or its [diagram](../contribute-to-layerfs/guides/diagrams.md) does not match the code;
- a `perf` change has no `perf/` script;
- something its [type page](../contribute-to-layerfs/SKILL.md#pick-the-type)
  lists under **Bring** is missing;
- a `feat` has no `Implementation approval` on its issue; or one of these
  has none from the owner, at any type: a `change`, a
  [public change](../contribute-to-layerfs/guides/public-changes.md) that
  breaks or adds something, a new dependency, a change to a stored format or
  to the concurrency model.

The `Tier:` line names the highest tier of any changed path; only D1 lowers
a tier. When it is wrong, the label and the review record carry the right
one.

Documentation only needs none of this:
[land](land.md#documentation-only).

## 3. Run it again

Every `fix` and every `perf` change, at every tier, is run again
by the maintainer. The author's result is a claim until then.

**Read first.** Read every changed line you are about to run, the tests and
the scripts before all. Then run it
[in a Sandbox, or the container without a network](SKILL.md#rules).

Bring the pull request's head, on the newest `main`, into the Branch `pr-<pr>`
([steps 1 to 3](land.md#fix-on-the-pull-request)). Then fork a new
`review-<pr>` from it ([one for each round](SKILL.md#rules)) and work there: your own tests and undone changes never reach `pr-<pr>`,
where a fix would go.

| Type | Run | It holds up when |
| --- | --- | --- |
| `fix` | the author's steps on the newest `main`, then on the change; then its new tests on both | it fails on `main` and works on the change |
| `perf` | a copy of the author's [`perf/` script](../contribute-to-layerfs/guides/mini-bench.md#where-it-runs), once, yourself, on the author's kind of mount; and the tests of the code it makes faster | your run shows the gain too, every answer is still right, and the [costs](#5-costs) are the ones the author named |
| both | both rows | both hold |
| `feat`, `change` | the example from the issue, and one wrong input | it does what was approved, and no more |
| `refactor`, `setting` | the tests it reaches | nothing changed for a user |

- **It does not fail on `main`?** Try the author's exact steps, version and
  Store. Still nothing: [ask](decide.md#reply).
- **A `perf` change without a script?** It is not run, so it does not merge.
  Do not guess from the code.
- **Your numbers differ from the author's?** Your run checks theirs and never
  replaces them (root `AGENTS.md`). Show both, and [ask](decide.md#reply) why
  they differ. It does not merge until that is explained. A new version of the change
  gets one new run.
- **It conflicts with `main`?** Solve a
  [small conflict](decide.md#small-enough-to-fix) yourself and go on.
  Otherwise reply with what reading found, and say that the run comes after.

## 4. Look for problems

Read at the tier's depth and run again what the tier asks.

- [Classify the change](classify.md#the-change) and
  [find problems](find-problems.md) yourself before reading the agent's
  report.
- Then compare: a row it missed, or a class it made too mild, is a finding.
- **Run yourself** what the policy asks for the tier, one test for each row
  the change touches, and everything the report lists as `NOT RUN`.

## 5. Costs

Read how the script measures, then
[run a copy of it](../contribute-to-layerfs/guides/mini-bench.md#where-it-runs)
yourself, so the author's `result.json` stays: every contributor writes their own. Compare every row of its table
with [costs](costs.md), then [judge the trade](costs.md#judging-a-trade):

```text
all costs within a maintainer's limits ------------> go on
within the owner's limits, goal at least 10% better -> ask the owner
anything else -------------------------------------> reply: ask for a smaller
                                                     price, unless the owner
                                                     records an exception
the author's pairs disagree with each other -------> your one run, on a quiet
                                                     machine, breaks the tie
```

A change without a benchmark can still cost something. If you suspect it
does, ask for one.

## 6. Decide

[Merge, fix, reply or reject](decide.md#the-four-answers).

## 7. Who approves

The policy decides ([who approves](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/policy/code-review.md#who-approves)).
Read its list of what needs the owner; it is longer than most people
remember.

Bring the owner one short question: what the change gains, what it costs,
what you found, and what you recommend.

## 8. The review record

Post [templates/review-record.md](templates/review-record.md), filled in,
as a comment, also when you fixed something yourself. A reply or a rejection
uses its own template instead, which also says what was not checked. The record starts with `Review record` and names the head commit. A
push after it needs a new one, at least for what changed.

**Re-check before posting or merging.** Right before running `gh pr comment`
or `gh pr merge`, read the pull request one more time:

```bash
gh pr view <pr> --repo Ephemeral-AI-Lab/<repo> --json state,headRefOid,assignees,comments
```

Stop without posting if `state` is no longer `OPEN`, if `headRefOid` moved
since your Sandbox run, or if a `Review record` for that head is already
present.
