# Brief: `<piece>`

> **Status:** Current general guide. Template: a lead writes one of these
> per piece of a split task and puts the caller name in it. A piece that
> has no brief asks the lead for one.

## From

| | |
| --- | --- |
| Lead | `<name>`, caller `<lead>_<session>` |
| Project | `<store>/<project>` |
| Task Branch | `<task>` at `<commit>`; fork your Branch from this head |
| Delivered by | the lead, after merging every piece |

## Goal

`<one paragraph: what the piece must achieve, and what "done" means for it>`

## You own

| Path or area | What changes |
| --- | --- |
| `<path>` | `<the change>` |

**Do not touch:** `<paths, and why>` — another piece owns them.

## Your Branch and caller

- Branch: `layerfs branch fork <store>/<project> <piece> <task>`
- Caller, on every call: `--caller <lead>_agent_<piece>` or
  `LAYERFS_CALLER=<lead>_agent_<piece>`; if your harness already sets a
  caller, keep it and do not override it
- Sandbox: `<name>` on `<machine>`; mount names `<piece>-src` (and
  `<build>-src`/`<build>-target`, named after your build Branch, when the
  build output is kept)
- Build profile: `<dependencies committed>` / `<output on Branch <branch> of <store>/<project>-target>`;
  freshness step: `<none>` / `<the steps in PROJECT.md>`

## Checks to run

```text
<exact commands, with the timeout the lead expects>
```

## Report

Send the lead:

1. Your head Commit id and the Branch name.
2. The checks, with their results.
3. Anything you changed that the brief did not name, and why.
4. Anything you could not do, with the refusal or the log line.

## Rules

- Read [`SKILL.md`](../SKILL.md) first; its safety rules hold.
- Read and edit the project with `file` calls on your Branch and run
  commands with `workspace exec` in a Sandbox (`SKILL.md` rule 8). Your own
  tools and a local scratch folder are for notes and throwaway output; a
  host mount is for git and a pull request, not for editing.
- One writer per Branch: never commit to `<task>` or another piece's Branch.
- Commit every change you want the lead to see; uncommitted work is invisible
  to a merge.
- End with nothing mounted and no Sandbox of yours still running unless the
  lead asked for it.
