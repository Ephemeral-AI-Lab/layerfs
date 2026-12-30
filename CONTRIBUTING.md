# Contributing to LayerFS

Every LayerFS issue and pull request comes from work done inside LayerFS,
and carries evidence of it that LayerFS wrote from its own call log. This
page is the route; the rules it points to are the authority
([layerfs-project#382](https://github.com/Ephemeral-AI-Lab/layerfs-project/issues/382)).

## Features planned for removal

We no longer accept requests or pull requests to extend features
[scheduled for removal in #528](https://github.com/Ephemeral-AI-Lab/layerfs-project/issues/528).
These include machine management, Lima, Apple container and built-in SQLite
backups to S3 and R2. Please report migration blockers in #528. We welcome
work on migration, replacements and the removal itself.

## Where to start

| You have | Go to |
| --- | --- |
| a vulnerability, or a leak of credentials or personal data | the repository's [Security page](https://github.com/Ephemeral-AI-Lab/layerfs/security), never a public issue |
| a question or an early idea | the Discord in the [README](README.md)'s Community section |
| a bug, a feature to propose, or something that should work differently | an issue, made as [contribute-to-layerfs › issue](skills/contribute-to-layerfs/contribute/issue.md) describes |
| a change to make | an issue first, then one pull request, below |
| a documentation-only change | a pull request straight away: [documentation only](#documentation-only) |

## Set up: develop inside LayerFS

Contributions are developed inside LayerFS with three skills, installed
together into your checkout for Claude Code (`.claude/skills`) and the
agents convention (`.agents/skills`):

```bash
node api/skills/bin/layerfs-skills install
```

- [develop-in-layerfs](skills/develop-in-layerfs/SKILL.md): the project,
  the task Branch, `layerfs file` edits, builds and tests with
  `layerfs workspace exec` in a Sandbox, delivery.
- [contribute-to-layerfs](skills/contribute-to-layerfs/SKILL.md): the issue,
  the log tag `gh:<repo>:<number>` on every call, the evidence block, the
  commit trailers and the pull request.
- [maintain-layerfs](skills/maintain-layerfs/SKILL.md): the agent review every
  change gets before its pull request opens, and the maintainer's review.

People and agents follow the same rules, including for documentation.
Fork a LayerFS Branch for each task and run checks in a Sandbox Workspace.
Never create or use Git worktrees, separate development clones or editable
source copies. Their edits bypass the Branch history used for review.
Use Git only for upstream synchronization and delivery.

## Issues

- Search open and closed issues first.
- A bug is reproduced inside LayerFS under the issue's tag; its evidence
  block lists the environment and every refused or failed call.
- A feature (a new capability, backend or platform) waits for a maintainer's
  `Implementation approval` on the issue before any code.
- These wait for the owner's, whatever the issue's type:
  - a change to something that works as intended;
  - anything that adds or breaks a command, option, call, answer field, error
    code or setting ([public changes](skills/contribute-to-layerfs/guides/public-changes.md));
  - a new dependency;
  - a change to a stored format or to the concurrency model.
- Any other confirmed bug needs no approval.
- Every issue ends with `Proposed labels: <priority>, <type>, <topics>`
  (one priority, one type); the triage workflow applies them.
- A triage workflow checks every issue and pull request with
  `evidence.py check` and labels what fails `needs-evidence`, with a
  comment saying why. An issue still failing after 7 days is closed as not
  planned; a pull request that fails is not reviewed, unless it was opened on
  2026-12-27 or earlier. `P0` on an issue is
  set by the owner only.
- LayerFS will not install or start: say `Cannot run LayerFS` and give the
  version, install output and system instead of evidence.

## Pull requests

- **One issue, one focused pull request.** It closes exactly one issue;
  larger work is split into one issue per pull request under a tracking
  issue.
- **Evidence.** The body carries the block that
  `skills/contribute-to-layerfs/scripts/evidence.py make` writes, unedited,
  and the head commit ends in the `LayerFS-…` trailers it prints. A
  maintainer runs `evidence.py check --pr <number>`; a pull request that
  does not pass goes back to its author.
- **Review.** The [code review policy](docs/policy/code-review.md) sets the
  `Tier:` line, the evidence for each tier, the contributor agent review
  report and who approves. Every commit records Production LOC as
  [`AGENTS.md`](AGENTS.md) describes, and credits no AI tool as an author.
- **Tests.** Build with `--no-run` first, then run each selection under a
  wall timeout of at most 120 seconds. Name every final check's command in
  the Tests section; mark anything omitted `NOT_RUN (<reason>)`.
- **AI use.** Any tool may help. The person who submits understands the
  change, can explain it in review, and states material AI use in the body.

## Documentation only

A pull request that changes only documentation (Markdown files, such as
`AGENTS.md` and skill pages, and the pictures they show) bypasses the
issue, tag, evidence and trailer requirements. Edit on a LayerFS Branch
and open the pull request with the `Tier:` line first and
`Docs only` on the line after it; `evidence.py check` passes it.
It is also exempt from code review, the agent review report and the review
record. Changes to owner-only documents (every `AGENTS.md`, `docs/policy/`)
still need the owner's approval.
