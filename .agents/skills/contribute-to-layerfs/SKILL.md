---
name: contribute-to-layerfs
description: Use when filing an issue or opening a pull request on a LayerFS repository (layerfs, dsh-layerfs, layerfs-project). Requires develop-in-layerfs; the work is done inside LayerFS with that skill, and this skill adds what a contribution needs around it. Covers choosing the type of a change, what each type must bring, the issue, the log tag gh:<repo>:<number> on every call, the evidence block and commit trailers, and the pull request. Reviewing or landing one is maintain-layerfs.
---

# Contribute to LayerFS

Every LayerFS issue and pull request comes from work done inside LayerFS,
and carries evidence of it that LayerFS wrote, not the author.

**Contents:** [Where to go](#where-to-go) · [The workflow](#the-workflow) · [Pick the type](#pick-the-type) · [Before you start](#before-you-start) · [Words](#words) · [The tag](#the-tag) · [Rules](#rules) · [A contribution in steps](#a-contribution-in-steps) · [Done when](#done-when) · [Every page](#every-page)

Before proposing work, check the
[features planned for removal](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/README.md#planned-removals).
Do not open issues or pull requests to extend them. Direct migration
questions to [LayerFS Discussions](https://github.com/Ephemeral-AI-Lab/layerfs/discussions).
Work on replacements, migration and removal follows the usual process.

## Where to go

| You are | Read |
| --- | --- |
| contributing a change | [pick the type](#pick-the-type), that type's page, then [the steps](#a-contribution-in-steps) |
| reporting a problem or an idea | [pick the type](#pick-the-type), then [issue](contribute/issue.md) |
| reviewing or landing a change | the [maintain-layerfs](../maintain-layerfs/SKILL.md) skill, not this one |

Read only the pages your task names.

## The workflow

**1. From a problem to an issue you can work on**

```text
 What do you have?
   |
   +-- a security or privacy problem --> private report, never an issue
   +-- a question or an early idea ----> ask on Discord
   +-- LayerFS will not start ---------> issue: "Cannot run LayerFS"
   +-- only a document to correct -----> docs: open the pull request. Done
   |
   v
 Pick the type: the first one that fits
   |
   +-- wrong, lost, crash or hang -----> fix
   +-- LayerFS cannot do it yet -------> feat
   +-- works, but should differ -------> change
   +-- right, but slow or heavy -------> perf
   +-- cleaner code, same behaviour ---> refactor
   +-- build, tests or tools ----------> setting
   |
   v
 Open the issue, set the tag
   |
   v
 Does it need a yes first?
   |
   +-- feat ---------------------------> wait for a maintainer
   +-- change -------------------------> wait for the owner
   +-- adds or breaks a command, ------> wait for the owner, at any type
   |   option, field or error code
   +-- a new dependency ---------------> wait for the owner too
   +-- stored format or concurrency ---> wait for the owner
   |
   v
 fix or perf: does it show on main?
   |
   +-- no -----------------------------> stop: nothing to fix yet
   |
   v
 Start the work
```

**2. From the fix to the merge**

```text
 Fork a task Branch, change it, test it <----------------------------+
   |                                                                 |
   v                                                                 |
 What does the change touch?                                         |
   |                                                                 |
   +-- merge, Commit, publish, ---> random-input tests               |
   |   storage, upgrade, removal                                     |
   +-- what users see or call ---> public change block, and the      |
   |                                command table before and after   |
   +-- perf, or a path where -----> mini benchmark                   |
   |   speed matters                  different results? ----------->+
   |                                  over a maintainer's limit? --->+
   |                                  (or open it, name the price,   |
   |                                  and the owner decides)         |
   v                                                                 |
 Final checks pass? -- no ------------------------------------------>+
   | yes                                                             |
   v                                                                 |
 Make the evidence, one git commit                                   |
   |                                                                 |
   v                                                                 |
 Agent review in a fresh session (two for merge, Commit or storage): |
 something to fix? -- yes ------------------------------------------>+
   | no                                                              |
   v                                                                 |
 Your person approves the evidence and the text? -- no ------------->+
   | yes                                                             |
   v                                                                 |
 Push, open the pull request                                         |
   |                                                                 |
   v                                                                 |
 The maintainer asks for a change? -- yes -------------------------->+
   | no
   v
 Merged: sync main
```

Each line has its details in [the steps](#a-contribution-in-steps) and on
the type's page.

## Pick the type

The type says **what is wrong**, not which code changes. Take the first
line that fits:

| Type | It fits when | Page |
| --- | --- | --- |
| `fix` | a wrong result, lost data, a crash, a hang, memory that grows without limit, a wrong refusal or message | [fix](types/fix.md) |
| `feat` | LayerFS cannot do this yet | [feat](types/feat.md) |
| `change` | it works as intended, and should work differently: a renamed option, a new default, a command that goes away | [change](types/change.md) |
| `perf` | the result is right, but it is slow or uses too much CPU, memory or disk | [perf](types/perf.md) |
| `docs` | the code is right and the text is wrong or missing | [docs](types/docs.md) |
| `refactor` | cleaner code, with the same behaviour and speed | [refactor](types/refactor.md) |
| `setting` | build, tests, tools, an updated dependency or repository settings | [setting](types/setting.md) |

- **One type per issue.** If two fit, take the earlier line, or open two
  issues.
- **The title of an issue and of a pull request is**
  `<type>(<area>): <what>`, for example
  `perf(mount): file search is slow with many hidden folders`. Quote it with
  single quotes in a shell. Its [area](#name-the-area) is the part where the
  problem shows.
- **`fix` or `change`?** If the docs promise it and LayerFS does
  not do it, `fix`. If LayerFS does what the docs promise and you
  want something else, `change`.
- **A slowdown LayerFS caused is `perf`.** Its priority says it got
  worse.
- **Docs that promise what the code does not do** are `fix`.
- **A format change is not a type.** It can come with any type, and the
  owner decides on it before any code.

### Name the area

One area for each title. When two fit, take the one a user would look in first.
When none fits, leave the brackets out: `docs: the install page names an old command`.

| Part | Areas |
| --- | --- |
| core | `storage`, `merge`, `files`, `trees`, `history` |
| engine | `store`, `overlay`, `mount` (FUSE and NFS), `workspace`, `commit`, `daemon` |
| control | `machine`, `sandbox`, `backup`, `doctor`, `home` |
| api | `cli`, `node`, `mcp` |
| the rest | `skills`, `tests`, `board` |

The topic labels stay exact, and an issue can carry several of them. The area
is only the short word in the title.

**Every change to code also brings,** whatever its type:

| When | Bring |
| --- | --- |
| always | tests inside the [test time](guides/tests.md) |
| it touches merge, Commit, publish, storage, upgrade or removal | random-input tests |
| it changes what users see or call: a command, option, answer or error code | what its class of [public change](guides/public-changes.md) asks |
| it is a new feature (`feat`) in the `layerfs` repository | a concise patch entry in `HISTORY.md` recording the change |
| it touches a speed-sensitive path, or adds work for each file, line or request | a [mini benchmark](guides/mini-bench.md#when-to-run-one) |

## Before you start

Read [develop-in-layerfs](../develop-in-layerfs/SKILL.md) first. Every
contribution is developed inside LayerFS with it: the project, the task
Branch, `file` edits, builds and tests with `workspace exec`, delivery.
This skill only adds what a contribution needs around that work and never
repeats it. Without develop-in-layerfs, stop and install it: never edit a
host checkout instead. The [documentation-only exemptions](types/docs.md)
cover evidence and review. The same Branch workflow and ban on Git worktrees
apply to people and agents for every change.

## Words

| Word | Meaning |
| --- | --- |
| **tag** | the log tag `gh:<repo>:<number>` every call of the task carries, naming the GitHub issue |
| **evidence block** | the part of an issue or pull request body that `scripts/evidence.py` writes from the tagged calls; nobody edits it |
| **trailers** | three `LayerFS-…` lines that end the git commit message and name the evidence |
| **final checks** | the `workspace exec` calls marked `:check` on the current task Branch after its last change |
| **mini benchmark** | a small script and result for one issue, in the repository's `perf/` folder ([guide](guides/mini-bench.md)) |
| `<n>` | the issue number |
| `<repo>` | the GitHub repository's name: `layerfs`, `dsh-layerfs`, `layerfs-project` |

## The tag

Every call made for an issue uses the base tag `gh:<repo>:<n>`, for example
`gh:layerfs:1234`. LayerFS writes it into the home's call log with each
call. A check adds `:check` to that tag for the duration of one command.

- **There is no `--tag` option.** The tag is the setting
  `LAYERFS_LOGS_TAG`. A Bash tool call is a new shell, so begin each one
  with `export LAYERFS_LOGS_TAG=gh:<repo>:<n>`, as you pass `--caller` on
  each call.
- **Keep one base tag per issue.** Leave six bytes for the suffix (122 bytes maximum for the base).
  Mark a check with `LAYERFS_LOGS_TAG="$LAYERFS_LOGS_TAG:check" layerfs workspace exec <ws> '<command>'`.
  Keep the base tag on mounts, edits, probes and evidence generation. Pass the base tag to the Rust helper.
  It marks builds, lint and tests itself. For other checks use `rb run $B <task> '<command>' --check`.
- **A tag LayerFS cannot use is dropped without a word** (over 128 bytes or
  a control character). After the first call, check it landed:
  `layerfs home log --tag gh:<repo>:<n> --limit 1`.
- **Calls made before the tag was set are not evidence.** Make them again
  under the tag (a reproduction, a final check).

## Rules

1. **Issue first.** Every pull request closes exactly one issue, except a
   [documentation only](types/docs.md) one. One issue has at most one open
   pull request.
2. **Some work waits for a yes.** A `feat` waits for a maintainer's
   `Implementation approval` on its issue. A new capability, public call,
   CLI option, user setting, backend, platform or dependency is a `feat`, whatever its
   title says; a new name or default for a released one is a `change`,
   also with the option that brings the old default back. These wait for the owner, at any type: a `change`; a
   [public change](guides/public-changes.md) that adds or breaks something; a
   new dependency; a change to a stored format or to the concurrency model.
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
   into one issue per pull request under a tracking issue. New tests and
   benchmarks stay short too ([test time](guides/tests.md),
   [benchmark time](guides/mini-bench.md#keep-it-small)).
8. **No pull request without an agent review of its head.** Before it
   opens, and after every push, a fresh agent session that never saw the
   author's work tries to break the head commit, and every finding is fixed
   or answered. Merge, Commit and storage changes need two ([start one](../maintain-layerfs/agent-review.md#start-one)).
   After a push, the same reviewer reads only the difference.
9. **Say what got worse.** Every cost of a change is reported, also when
   nobody asked. A small, honest cost is fine; a hidden one is not
   ([trade-offs](guides/trade-offs.md)).

## A contribution in steps

| Step | Done by |
| --- | --- |
| 1. Pick the type and read its page | [above](#pick-the-type) |
| 2. Find or open the issue; wait for a yes where rule 2 asks for one | [issue](contribute/issue.md) |
| 3. Set the caller and the tag; check the tag landed | [above](#the-tag) |
| 4. Set up the project; fork the task Branch `gh-<n>-<slug>` from `main` | develop-in-layerfs [setup](../develop-in-layerfs/references/setup.md) and [work](../develop-in-layerfs/references/work.md) |
| 5. Reproduce, edit, build and test in a Sandbox | develop-in-layerfs [work](../develop-in-layerfs/references/work.md) |
| 6. `perf`, or a speed-sensitive path: run the mini benchmark | [mini benchmark](guides/mini-bench.md) |
| 7. Deliver: take `main`, run the final checks, merge into `<task>-pub` | develop-in-layerfs [deliver to main](../develop-in-layerfs/references/deliver.md#deliver-to-main), steps 1 to 6 |
| 8. Make the evidence on the host mount of `<task>-pub`; the person approves it | [pull request](contribute/pull-request.md#make-the-evidence) |
| 9. One git commit ending in the trailers; write the body | [pull request](contribute/pull-request.md#commit-and-write-the-body) |
| 10. Agent review of that commit in a fresh session; a fix goes back to step 5 and is reviewed again | maintain-layerfs [agent review](../maintain-layerfs/agent-review.md#start-one) |
| 11. Push; open the pull request with the report (never publish to `main`) | [pull request](contribute/pull-request.md#push-and-open) |
| 12. After a review change: new final checks, new evidence, one more commit on `<task>-pub-2`, a new agent review | [pull request](contribute/pull-request.md#after-review) |
| 13. After it merges: sync `main` from upstream | [pull request](contribute/pull-request.md#after-it-merges) |

A report without a change is steps 1 to 3 and 5, then
[the issue's evidence](contribute/issue.md#open-an-issue).

## Done when

- The issue or pull request body holds an evidence block (or the issue is
  a `Cannot run LayerFS` report, a `feat` or a `change`), its `Proposed labels:` line
  names one priority and one type, and
  `python3 skills/contribute-to-layerfs/scripts/evidence.py check --pr <number>`
  (or `--issue <n>`) answers `PASS`. The repository's triage workflow runs
  the same check and labels what fails `needs-evidence`
  ([the triage check](contribute/issue.md#the-triage-check)).
- The pull request has everything its type page lists under **Bring**.
- Its body opens with what goes wrong, then before and after with a
  [diagram](guides/diagrams.md) and a table, so a reader needs nothing else to follow it.
- Its head commit ends in the trailers `make` printed, and its body has an
  `Agent review report` that names that head commit in full, what was tried,
  and a disposition for every finding.
- Its Tests section names the command of every final check, in order, with
  its result.
- develop-in-layerfs's own [done when](../develop-in-layerfs/SKILL.md#done-when) holds.

## Every page

| Folder | Pages |
| --- | --- |
| `types/` | [fix](types/fix.md), [feat](types/feat.md), [change](types/change.md), [perf](types/perf.md), [docs](types/docs.md), [refactor](types/refactor.md), [setting](types/setting.md): what each type needs |
| `contribute/` | [issue](contribute/issue.md), [pull request](contribute/pull-request.md), [evidence](contribute/evidence.md): the author's steps |
| `maintain/` | [weekly](maintain/weekly.md): the weekly benchmark run |
| `guides/` | [public changes](guides/public-changes.md), [test time](guides/tests.md), [mini benchmark](guides/mini-bench.md), [perf scenarios](guides/perf-scenarios.md), [trade-offs](guides/trade-offs.md), [diagrams](guides/diagrams.md): how to classify, test, measure and draw |
| `templates/` | [pr-body.md](templates/pr-body.md), one [issue](templates/issue/) body per type, and a [block](templates/pr-block/) for `perf` and for a public change |
| `scripts/` | [evidence.py](scripts/evidence.py): `make` and `check`; `--help` lists every option |
