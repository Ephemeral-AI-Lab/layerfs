# Issue

Every pull request starts with an issue. Add `--caller <caller>` to every
`layerfs` call, and begin every Bash tool call with
`export LAYERFS_LOGS_TAG=gh:<repo>:<n>` once the issue has a number.

**Contents:** [Which kind](#which-kind) · [A bug](#a-bug) · [A feature](#a-feature) · [LayerFS cannot run](#layerfs-cannot-run) · [Labels](#labels)

## Which kind

| You have | Do |
| --- | --- |
| a vulnerability, or a leak of credentials or personal data | the repository's private vulnerability report, never an issue |
| a question or an early idea | ask on the Discord in the README's Community section |
| LayerFS doing something wrong | [a bug](#a-bug) |
| something LayerFS should be able to do | [a feature](#a-feature) |
| LayerFS will not install or start | [LayerFS cannot run](#layerfs-cannot-run) |

Search the open and closed issues first; add to an existing one rather
than opening a second.

## A bug

The number comes first, so the reproduction can carry its tag.

1. **Open the issue** with the summary, expected and actual behaviour
   ([templates/bug-report.md](../templates/bug-report.md), evidence left
   empty), after the person approves the text:

   ```bash
   gh issue create --repo Ephemeral-AI-Lab/<repo> --title '<what goes wrong>' --body-file <scratch>/issue.md
   ```

2. **Reproduce it under the tag,** inside LayerFS with develop-in-layerfs:
   the smallest sequence of `layerfs` calls that shows it. Run it again
   from the start even if you saw the bug before setting the tag: calls
   without the tag are not evidence. Keep the commands; they go in the
   Reproduction section. Run the doctor of what failed
   (`workspace doctor`, `sandbox doctor`, `store doctor`) under the tag too.
3. **Make the evidence:**

   ```bash
   python3 <skills>/contribute-to-layerfs/scripts/evidence.py make --tag gh:<repo>:<n> --kind issue --out <scratch>/evidence
   ```

   Its block lists the environment, every refused call and every command
   that exited non-zero, and how long each kind of call took.
4. **Show the person** the block and the Reproduction section
   ([evidence](evidence.md#before-posting)), then, on their yes, put the
   block into the body:

   ```bash
   gh issue edit <n> --repo Ephemeral-AI-Lab/<repo> --body-file <scratch>/issue.md
   ```

5. **Check it:** `evidence.py check --issue <n> --repo Ephemeral-AI-Lab/<repo>`
   answers `PASS`.

## A feature

A feature needs a maintainer's approval before any code
([rule 2](../SKILL.md#rules)). Open it with
[templates/feature-request.md](../templates/feature-request.md):

- the user problem, and why it belongs in LayerFS;
- the proposed behaviour, with an example;
- public call, CLI, Node or MCP changes;
- affected modules, platforms and Store kinds;
- compatibility and migration;
- alternatives considered;
- scope and verification plan;
- new dependencies, security or performance risks;
- material AI use.

The LayerFS usage behind it is welcome as evidence: work under the tag
that ran into the limit, then `evidence.py make --kind issue` and
`check --issue` as for a bug.

Then wait. A maintainer answers on the issue with an
`Implementation approval` comment: approved, changes requested or
declined, with the approved scope. Only after an approval, start the
[pull request](pr.md), within that scope.

## LayerFS cannot run

When `layerfs` will not install, start or reach a machine, there is no call
log to read. Open the issue without an evidence block, write
`Cannot run LayerFS` as its first line, and include:

- `layerfs --version --json`, or the install command and its full output;
- the operating system, its version and the CPU kind;
- `layerfs home doctor` and `layerfs machine doctor <machine>` output, if
  they run.

The output goes in a code block. This route is only for LayerFS that will
not install, start or reach a machine: a bug found while LayerFS runs, or
by reading the source, is [a bug](#a-bug) with evidence. The issue form
*LayerFS cannot run* writes the first line for you.

## Labels

Authors cannot set labels; the triage workflow applies the ones you
propose. Propose them in the body as one line, `Proposed labels: <priority>, <type>, <topics>`, with the
names from the [label table](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/policy/code-review.md#labels):
exactly one priority (`P0` to `P3`), exactly one type, then topics. Every
name must be a label of the repository, not a retired one (`enhancement`)
and not one triage sets (`needs-evidence`, `cannot-run`,
`awaiting-approval`).

## The triage check

`evidence.py check --issue <n>` passes an issue on one of three routes,
and also checks its `Proposed labels:` line:

| Route | Passes when |
| --- | --- |
| bug | the body holds an unedited issue block tagged `gh:<repo>:<n>` with this issue's own number |
| LayerFS cannot run | the first line is `Cannot run LayerFS` and the body shows output in a code block |
| feature | the proposed type is `new feature`; no evidence is needed |

The repository's triage workflow runs the same check on every new or
edited issue, and on every opened, edited, reopened or pushed pull request
(within the hour when GitHub holds the run for a first-time contributor's
approval), and labels it: `needs-evidence` with one
comment saying what fails while it fails, `cannot-run` or
`awaiting-approval` for those routes (until a maintainer's
`Implementation approval` comment), and the proposed labels that exist:
the priority, the type and the topics, each only while the item has none of
that kind, so a maintainer's correction stays. `P0` on an issue is the
owner's alone: a proposed `P0` is not applied, and the workflow removes a
`P0` that anyone else adds. An issue
still failing after 7 days is closed as not planned.
