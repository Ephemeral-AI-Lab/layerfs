# Issue

Every pull request starts with an issue. Add `--caller <caller>` to every
`layerfs` call, and begin every Bash tool call with
`export LAYERFS_LOGS_TAG=gh:<repo>:<n>` once the issue has a number.

**Contents:** [Which kind](#which-kind) · [Open an issue](#open-an-issue) · [A feature](#a-feature) · [A change](#a-change) · [LayerFS cannot run](#layerfs-cannot-run) · [Labels](#labels) · [The triage check](#the-triage-check)

## Which kind

| You have | Do |
| --- | --- |
| a vulnerability, or a leak of credentials or personal data | the repository's private vulnerability report, never an issue |
| a request to extend a feature [planned for removal](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/README.md#planned-removals) | stop before opening an issue or pull request. Explain the removal plan and point to the replacement |
| a question or an early idea | ask on the Discord in the README's Community section |
| LayerFS will not install or start | [LayerFS cannot run](#layerfs-cannot-run) |
| a document to correct | a pull request straight away: [docs](../types/docs.md) |
| something LayerFS cannot do yet | [a feature](#a-feature) |
| something that works, and should work differently | [a change](#a-change) |
| anything else | [open an issue](#open-an-issue) of its [type](../SKILL.md#pick-the-type) |

Search the open and closed issues first; add to an existing one rather
than opening a second. Search the open pull requests for its number too, and
before coding, say on the issue that you are working on it. If someone
already is, offer to test or review theirs.

**A security problem includes** reading or writing outside a folder scope, an
export or a Sandbox. Report it privately.

## Open an issue

For `fix`, `perf`, `refactor` and `setting`. The number
comes first, so the proof can carry its tag.

1. **Open it** from the type's template, evidence left empty, after the
   person approves the text:

   | Type | Template |
   | --- | --- |
   | `fix` | [templates/issue/fix.md](../templates/issue/fix.md) |
   | `perf` | [templates/issue/perf.md](../templates/issue/perf.md) |
   | `refactor`, `setting` | [templates/issue/other.md](../templates/issue/other.md) |

   ```bash
   gh issue create --repo Ephemeral-AI-Lab/<repo> --title '<type>(<area>): <what is wrong>' --body-file <scratch>/issue.md
   ```

2. **Show it under the tag,** inside LayerFS with develop-in-layerfs: the
   smallest sequence of `layerfs` calls that shows the problem on `main`.
   Run it again from the start even if you saw the problem before setting
   the tag: calls without the tag are not evidence. Keep the commands; they
   go in the body. For a failure, run the doctor of what failed
   (`workspace doctor`, `sandbox doctor`, `store doctor`) under the tag
   too. For `perf`, run the slow step once by hand at both sizes: the script
   uses a throwaway home, so its calls are not in the log.
3. **Make the evidence:**

   ```bash
   python3 <skills>/contribute-to-layerfs/scripts/evidence.py make --tag gh:<repo>:<n> --kind issue --out <scratch>/evidence
   ```

   Its block lists the environment, every refused call and every command
   that exited non-zero, and how long each kind of call took.
4. **Show the person** the block and the commands
   ([evidence](evidence.md#before-posting)), then, on their yes, put the
   block into the body:

   ```bash
   gh issue edit <n> --repo Ephemeral-AI-Lab/<repo> --body-file <scratch>/issue.md
   ```

5. **Check it:** `evidence.py check --issue <n> --repo Ephemeral-AI-Lab/<repo>`
   answers `PASS`.

## A feature

A `feat` needs a maintainer's approval before any code, and the owner's
when it adds something [public](../guides/public-changes.md#the-class), such
as a command or an option ([rule 2](../SKILL.md#rules)). Open it with
[templates/issue/feat.md](../templates/issue/feat.md) and a title that
starts with `feat`, and fill in every heading.

The LayerFS usage behind it is welcome as evidence: work under the tag
that ran into the limit, then `evidence.py make --kind issue` and
`check --issue` as for [any issue](#open-an-issue).

Then wait. A maintainer, or the owner, answers on the issue with an
`Implementation approval` comment: approved, changes requested or
declined, with the approved scope. Only after an approval, start the
[pull request](pull-request.md), within that scope.

## A change

A `change` needs the owner's approval before any code
([rule 2](../SKILL.md#rules)). Open it with
[templates/issue/change.md](../templates/issue/change.md) and a title that
starts with `change`, and fill in every heading. It needs no evidence.

Then wait for the owner's `Implementation approval`, as for
[a feature](#a-feature). A maintainer's yes is not enough here.

A fix or a feature that [adds or breaks something public](../guides/public-changes.md#the-class)
asks for the owner's approval on its own issue in the same way.

## LayerFS cannot run

When `layerfs` will not install, start or reach a machine, there is no call
log to read. Open the issue without an evidence block, write
`Cannot run LayerFS` as its first line, and include:

- `layerfs --version --json`, or the install command and its full output;
- the operating system, its version and the CPU kind;
- `layerfs home doctor` and `layerfs machine doctor <machine>` output, if
  they run.

The output goes in a code block. This route is only for LayerFS that will
not install, start or reach a machine: a problem found while LayerFS runs,
or by reading the source, is [an issue with evidence](#open-an-issue). The
issue form *LayerFS cannot run* writes the first line for you.

## Labels

Authors cannot set labels; the triage workflow applies the ones you
propose. Propose them in the body as one line, `Proposed labels: <priority>, <type>, <topics>`, with the
names from the [label table](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/policy/code-review.md#labels):
exactly one priority (`P0` to `P3`), exactly one type, then topics. The
type is the first word of the title, before its area. Every name
must be a label of the repository, not a retired one (`enhancement`) and
not one triage sets (`needs-evidence`, `cannot-run`, `awaiting-approval`).

The earlier type names still pass: `correctness` and `bug` are read as `fix`,
`new feature` as `feat` and `optimization` as `perf`.

## The triage check

`evidence.py check --issue <n>` passes an issue on one of three routes,
and also checks its `Proposed labels:` line:

| Route | Passes when |
| --- | --- |
| evidence | the body holds an unedited issue block tagged `gh:<repo>:<n>` with this issue's own number |
| LayerFS cannot run | the first line is `Cannot run LayerFS` and the body shows output in a code block |
| feature or change | the proposed type is `feat` or `change`; no evidence is needed |

The repository's triage workflow runs the same check on every new or
edited issue, and on every opened, edited, reopened or pushed pull request
(within the hour when GitHub holds the run for a first-time contributor's
approval), and labels it: `needs-evidence` with one
comment saying what fails while it fails, `cannot-run` or
`awaiting-approval` for those routes (until a maintainer's
`Implementation approval` comment, for a `change` the owner's), and the proposed labels that exist:
the priority, the type and the topics, each only while the item has none of
that kind, so a maintainer's correction stays. `P0` on an issue is the
owner's alone: a proposed `P0` is not applied, and the workflow removes a
`P0` that anyone else adds. An issue
still failing after 7 days is closed as not planned.
