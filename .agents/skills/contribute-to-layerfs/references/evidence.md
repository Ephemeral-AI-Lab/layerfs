# Evidence

What `scripts/evidence.py` writes, what it leaves out, and how a
maintainer checks it.

**Contents:** [What it reads](#what-it-reads) · [What the block holds](#what-the-block-holds) · [What it never holds](#what-it-never-holds) · [Before posting](#before-posting) · [Checking](#checking)

## What it reads

- **The call log:** `layerfs home log --tag <tag> --detail`, every page.
  LayerFS writes one line per call when it ends: the call, its outcome or
  refusal code, its duration, its exit code for `workspace exec`, the
  Commit it saved and the Workspace it named. Arguments that could carry
  content (paths, commands, messages, edit text) are logged only as their
  byte counts.
- **The environment:** `layerfs --version`, and `sandbox get`, `machine
  get --with live` and `store get` for the Sandboxes and Stores the tagged
  calls used.
- **The change** (pull requests only): `commit diff <project> <task>
  --from <base>`, and the git blob id of each changed file in the `--tree`
  folder, the same id GitHub reports for the file.

Its own calls run with `LAYERFS_LOGS=0`, so making the evidence adds
nothing to the log it reads.

## What the block holds

| Line | From |
| --- | --- |
| Environment | the LayerFS build and commit, the host system, each Sandbox's machine, backend, CPUs and memory, each Store's engine |
| Work (pull request) | project, task Branch, its head Commit, the Commits the tagged calls made, the number of changed files |
| Time | first call to end of last call; time in `workspace exec`, in `workspace commit`, and in all other calls |
| Calls | how many, by how many callers, refusals by code |
| Final checks (pull request) | each `workspace exec` on the Branch after its last change: Workspace, exit code, duration |
| Refused or failed calls (issue) | each refused call and each command that exited non-zero, with its time |
| LayerFS speed | p50, p90 and p99 per call family, `workspace exec` left out; nearest-rank over whole milliseconds |
| Calls used | the count of each call |
| Changed files (pull request) | each path with its git blob id, or `removed` |
| `evidence.json` | all of the above; the marker carries its sha256 |

The commands of the final checks are not in the log, so the author names
them in the Tests section.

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

A maintainer runs, from a checkout of the repository:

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
  template's placeholders ([agent review](pr.md#agent-review));
- its `Proposed labels:` line names exactly one priority and one type,
  all existing labels.

An issue passes on the routes of [the triage check](issue.md#the-triage-check):
its own issue block, `Cannot run LayerFS`, or a feature request, with a
correct `Proposed labels:` line.

A pull request with no block whose changed files are all documentation
(Markdown and pictures) answers `PASS documentation only` instead, with
no report needed.

`NOTE` lines are not failures: a final check that exited non-zero needs a
reason in the Tests section. `FAIL` returns the pull request to its author.
A pull request fetched locally checks the same way:
`check --body-file <body> --git-dir <checkout> --base <base> --head <head>`.

The check proves that the evidence is unedited and matches the code. It
does not prove that the calls happened as logged: a reviewer who doubts it
runs the final checks again, as the review policy asks at P0 and P1.
