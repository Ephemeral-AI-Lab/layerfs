# Agent review

A fresh agent session tries to break the change before a maintainer reads
it. The
[review policy](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/policy/code-review.md#contributor-agent-review-report)
asks for it at every tier that is code-reviewed. The author's session never
reviews its own work: it already believes the change is right, and it wrote
the description a reviewer must check.

**Contents:** [Start one](#start-one) · [Steps](#steps) · [The report](#the-report)

## Start one

For the author. Open a new session of your harness, not a fork, subagent or
side question of yours, so nothing of your reasoning reaches it. Use a
different model where the harness offers one. An agent cannot do this alone:
ask your person to open it, and wait. Give it this and nothing more:

```text
Use the maintain-layerfs skill: agent review.
Change: git -C <dir> diff <base commit> <head commit>
LayerFS: project <project>, Branch <task>-pub; to run things, fork a new Branch review-<n>, review-<n>-2, …
Caller: <a caller of its own>; tag: gh:<repo>:<n>
Builds, for a benchmark: <scratch>/main and <scratch>/change
Type: <type>
Draft body, to read last: <path>
```

For a pull request by the owner, leave the draft body out: the review policy
wants that review without the author's description.

Merge, Commit and storage changes need two reviewers, each in its own
session. One of them writes the test with random inputs.

## Steps

In this order. Finding problems comes first; paperwork comes last.

1. **Read the change and the rules:** the diff, the review policy, the
   repository's root `AGENTS.md`, the `AGENTS.md` of each top-level folder
   the diff touches, and the page of the change's
   [type](../contribute-to-layerfs/SKILL.md#pick-the-type). You may read
   the whole tree.
2. **[Find problems](find-problems.md):** look for them, run the
   [tests the change asks for](tests.md), and [classify each finding](classify.md#a-finding).
3. **Check the costs.** With a mini benchmark: read how its script measures,
   run a copy of it when you can, then compare `result.json` with
   [costs](costs.md). Is each new buffer, cache
   or queue limited?
4. **Check the rules:** the highest tier of any changed path, the evidence
   rows that tier requires, and the risky lines the policy lists.
5. **Read the draft body last** (you get none for the owner's pull requests),
   and compare it with what you found. A
   number or a claim that differs is a finding. The diagram and the before and
   after table are claims too: follow each arrow in the code. The check only
   sees that they are there.
6. **Write the report** and give it to the author.

The author answers every finding: fixed (name the commit), or not changed
and why. The [class](classify.md#what-happens-to-it) decides whether "not
changed" is possible, and the reviewer keeps the class. After a fix, run the
[checks it reaches](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/develop/test-speed.md#what-holds-a-merge)
again and make the evidence again. The same reviewer then reads only the
difference and names the new head. Collect every reviewer's findings first, and
fix them in one round.

## The report

It goes under `## Agent review report` in the pull request body, in the
[template's](../contribute-to-layerfs/templates/pr-body.md) shape.

- **`Head` names the full head commit.** The check takes that commit as the
  one reviewed, so a report for another commit is stale even if it names
  the head further down.
- **`Touches` names the rows** of [tests](tests.md#by-what-the-change-touches)
  that apply, and `Tried` has a line for each test they ask for: what ran,
  how often, what happened; or `NOT RUN`, why, and what the code showed.
- **`Places` lists, for a fix, every place the same failure can start**
  ([how](find-problems.md#how-to-look)). A place that is not covered is a
  finding.
- **`Findings` is never left out.** Each has its
  [class](classify.md#a-finding); write "none" when there are none.
- **A second reviewer** adds a `### Second review` below the first, with
  the same lines.
- With an older report kept above the current one, the body is read from
  its last `## Agent review report`.
