# Maintainer review

Check the paperwork, look for problems, weigh the costs, and write the
review record. [Land](land.md) comes after. The
[review policy](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/policy/code-review.md)
decides tiers, reading depth and approvals; this page is the steps.
`<pr>` is the pull request's number.

**Contents:** [Paperwork](#1-paperwork) · [Read and run](#2-read-and-run) · [Costs](#3-costs) · [Who approves](#4-who-approves) · [The review record](#5-the-review-record)

## 1. Paperwork

From a checkout of the repository:

```bash
python3 skills/contribute-to-layerfs/scripts/evidence.py check --pr <pr> --repo Ephemeral-AI-Lab/<repo>
gh pr view <pr> --repo Ephemeral-AI-Lab/<repo> --json headRefOid,headRefName,headRepositoryOwner,maintainerCanModify,mergeable
```

Return the pull request when any of these holds, in **one comment that
names everything missing**, so the author fixes it in one round:

- the check answers `FAIL`
  ([evidence](../contribute-to-layerfs/contribute/evidence.md#checking));
- the `Agent review report` is for another commit, leaves a finding open that
  [holds the change](classify.md#a-finding), has a finding without a class, or
  misses a [test the change asks for](tests.md);
- something its [type page](../contribute-to-layerfs/SKILL.md#pick-the-type)
  lists under **Bring** is missing;
- a `{feat}` has no `Implementation approval` on its issue; a `{change}`, or
  a [public change](../contribute-to-layerfs/guides/public-changes.md) that
  breaks or adds something, has none from the owner.

The `Tier:` line names the highest tier of any changed path; only D1 lowers
a tier. When it is wrong, the label and the review record carry the right
one.

Documentation only needs none of this:
[land](land.md#documentation-only).

## 2. Read and run

Read at the tier's depth and run again what the tier asks, on a LayerFS
Branch of the pull request's head
([how to get it there](land.md#fix-on-the-pull-request)).

- [Classify the change](classify.md#the-change) and
  [find problems](find-problems.md) yourself before reading the agent's
  report.
- Then compare: a row it missed, or a class it made too mild, is a finding.
- **Run yourself** what the policy asks for the tier, one test for each row
  the change touches, and everything the report lists as `NOT RUN`.

## 3. Costs

Read how the script measures, then
[run a copy of it](../contribute-to-layerfs/guides/mini-bench.md#where-it-runs)
yourself, so the author's `result.json` stays: every contributor writes their own. Compare every row of its table
with [costs](costs.md), then [judge the trade](costs.md#judging-a-trade):

```text
all costs within a maintainer's limits ------------> go on
within the owner's limits, goal at least 10% better -> ask the owner
anything else -------------------------------------> refuse, unless the
                                                     owner records an exception
the pairs disagree --------------------------------> your one run, on a quiet
                                                     machine, decides
```

A change without a benchmark can still cost something. If you suspect it
does, ask for one.

## 4. Who approves

The policy decides ([who approves](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/policy/code-review.md#who-approves)).
Read its list of what needs the owner; it is longer than most people
remember.

Bring the owner one short question: what the change gains, what it costs,
what you found, and what you recommend.

## 5. The review record

Post [templates/review-record.md](templates/review-record.md), filled in,
as a comment. It starts with `Review record` and names the head commit. A
push after it needs a new one, at least for what changed.
