# Evidence

What `scripts/evidence.py` writes, what it leaves out, and how a
maintainer checks it.

**Contents:** [What it reads](#what-it-reads) · [What it never holds](#what-it-never-holds) · [Before posting](#before-posting) · [Checking](#checking)

## What it reads

`make` reads the calls LayerFS logged under the tag, the build and machine they
ran on and, for a pull request, the change itself. Paths, commands and
messages are not in the log, only their length. So the author names the
commands of the final checks in the Tests section.

Both issue and pull request summaries include ordinary calls and executions tagged
`gh:<repo>:<n>:check`. Only those marked executions on the current task mount after
the last change count as final checks. A failed command keeps its exit code.
A refusal or a missing exit gives no proof that a check ran. Rerun older unmarked
checks when generating new evidence. Previously generated blocks remain readable.

## What it never holds

- Command lines, paths, file contents, Commit messages or refusal
  messages: the call log never has them.
- The Store's address, user or password, bucket keys, or the home's
  location.
- Caller names: only how many callers there were.

## Before posting

Show the person the whole block. It names the project, Branch, Sandbox,
machine and Store names, the Sandbox image and the host's system version.
If any of those must stay private, do not post: ask a maintainer how to
proceed. Never edit the block to hide something; the check refuses it.

## Checking

A maintainer runs, from a checkout of `main` or the installed skill, never of
the pull request:

```bash
python3 skills/contribute-to-layerfs/scripts/evidence.py check --pr <number> --repo Ephemeral-AI-Lab/<repo>
python3 skills/contribute-to-layerfs/scripts/evidence.py check --issue <n> --repo Ephemeral-AI-Lab/<repo>
```

For a pull request it answers `PASS` only when:

- the block is present and its `evidence.json` matches the sha256 in its
  marker;
- the readable part is exactly what `evidence.json` renders;
- the body references `#<n>`, the issue in the tag;
- the head commit's trailers name the same Branch, Commit and evidence;
- every file the pull request changes is in the evidence with the same git
  blob id, and nothing else is;
- at least one final check ran after the last change;
- its `## Agent review report` (the last one, if the body has several)
  names the pull request's full head commit on its `Head` line or on a
  `Maintainer fix` line, has a `Findings` line (`none` when there are none) and keeps none of the
  template's placeholders ([agent review](../../maintain-layerfs/agent-review.md#the-report));
- its body explains the change: a `## What goes wrong` section, and a
  `## Before and after` section with a [diagram](../guides/diagrams.md) that shows
  both sides and a Before | After table. This is asked of pull requests opened
  from 2027-01-01 on;
- its `Proposed labels:` line names exactly one priority and one type,
  all existing labels.

An issue passes on the routes of [the triage check](issue.md#the-triage-check):
its own issue block, `Cannot run LayerFS`, a `feat` or a `change`, with a
correct `Proposed labels:` line.

A pull request with no block whose changed files are all documentation
(Markdown and pictures) answers `PASS documentation only` instead, with
no report needed.

`NOTE` lines are not failures: a final check that exited non-zero needs a
reason in the Tests section. `FAIL` returns the pull request to its author.
A pull request fetched locally checks the same way:
`check --body-file <body> --git-dir <checkout> --base <base> --head <head>`.

The check proves that the evidence is unedited and matches the code. It sees
that a diagram is there, not that it is true. It
does not prove that the calls happened as logged: a reviewer who doubts it
runs the final checks again, as the review policy asks at P0 and P1.
