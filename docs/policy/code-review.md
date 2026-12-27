# Code review and triage policy

> **Status:** Current general guide (owner-approved 2026-11-13).

How a pull request gets a tier, who approves it, what evidence it carries, and
how an issue gets a priority. The tier follows the most important component a
change touches, ranked by the owner: **core** (P0), **engine** (P1),
**control** (P2), **api** (P3). The tier sets how carefully a PR is read and
what evidence it needs. A shorter list of **gate** risks decides when the
owner must approve. This policy points to the rules it relies on and does not
repeat them:

| Rule | Owner |
| --- | --- |
| Measurement: one sample (three pairs in `perf/`), declared cache state, speed and storage, 5 ms floor | [measurement workflow](agent-measurement-policy.md), [benchmark rules](benchmark_rules.md) |
| One attempted operation, no retries; SQLite Stores Normal only, Durable `NOT_RUN` | root [`AGENTS.md`](../../AGENTS.md) §Active persistence profile and §4; [engine guide](../../engine/AGENTS.md#failure-persistence-and-dependencies) |
| Tests built with `--no-run` first, then each run under a 120-second wall timeout | root `AGENTS.md` §4 |
| Production LOC in every commit | root `AGENTS.md` §Production LOC comparison |
| 999/200-line ceilings, no tests in `src/`, unsafe allowlist | [engine guide](../../engine/AGENTS.md#production-file-size-and-responsibility) |
| fuser Git source and revision | [engine guide](../../engine/AGENTS.md#fuser-git-source) |
| When architecture docs must change | [architecture doc update policy](architecture-doc-update.md) |
| Release waivers | [release policy](release-policy.md) |
| There is no CI | root `AGENTS.md` §4 |

The policy applies to PRs into the release branch, `main` (LayerFS 2.0 moved
there from `layerfs_v2_0_0` on 2026-12-02).
A PR into a feature branch can be reviewed the same way. The PR that merges a
feature branch links the reviewed PRs and is reviewed only for what they did
not cover.

### Documentation-only PRs

PRs that change only documentation or repository instructions are exempt from
code review, the contributor agent report and the `Review record`. Scope the
author's checks to the documentation change. Owner approval still applies
to changes to owner-only documents.

## The tier of a pull request

A PR's tier is the **highest tier of any path it changes or renames from**.
Risk sets (listed under [Path sets](#path-sets)) can raise a path's tier
whatever layer it sits in. When in doubt, use the higher tier.

| Tier | Paths | What review protects |
| --- | --- | --- |
| **P0** | `core/crates/**` except `layerfs-telemetry`; the `risk:format` set in core and engine | canonical identity, content correctness, encoding and packing, history, the cost of the algorithms, the Store bytes a later release must read |
| **P1** | `engine/crates/**`, `core/crates/layerfs-telemetry/**` (its call-log encoding is in `risk:format`); the `risk:format` set in control and tools (records, migration); the `risk:store`, `risk:wire`, `risk:kernel`, `risk:delete`, `risk:security` and `risk:deps` sets; what breaks or adds something in the `risk:public` set; the guard tools | Store integrity and custody, Commit capture, overlay custody, FUSE/NFS ownership and caches, record and wire compatibility, deletion, secrets and isolation |
| **P2** | `control/crates/**`, `control/SUPPORT.json`, `.github/**`, `.config/**`, release tools (`tools/linux_bundle.py`, `tools/machine_image*`); owner-only documents; the contract docs set | machines and workers, Sandbox launch, CI, the rules agents follow and documents they treat as instructions |
| **P3** | `api/**`, `plugins/**`, `.agents/**` (except skills), `perf/**`, other `docs/**` and `tools/**`, `README.md` | the call table, argument checks, front ends, packaging, text |

Manifests (`Cargo.toml`, `package.json`, `pyproject.toml`) take the tier of
their crate. A manifest change to dependencies, features or build flags also
falls into the `risk:deps` set.

### Gate risks: when the owner approves

The owner approves a PR, at any tier, in the following cases.

- changes production source under `core/crates/*/src/`, except
  `layerfs-telemetry` outside its `risk:format` file;
- falls in the `risk:format`, `risk:store`, `risk:delete` or `risk:security` set;
- changes an owner-only path: every `AGENTS.md`, `docs/policy/**` (the
  measurement workflow, benchmark rules, release and documentation policies
  among them), `.config/nextest.toml`, or a guard
  tool (`tools/{check_product_boundary,production_loc,ci_tests}.py`);
- adds a dependency;
- changes the concurrency model: which threads, readers, writers or locks
  exist, or who waits for whom;
- changes the fuser source: its `git` or `rev` in
  `engine/crates/layerfs-fuse/Cargo.toml` or its `Cargo.lock` entry. The new
  revision's fork diff is read in full and a native FUSE mount test runs on
  Linux, because the fork's code is reviewed nowhere in this repository;
- adds a loop around a fallible call, a busy handler, a resend or an
  error-driven fallback (normally refused as a retry);
- weakens a guard, an allowlist, a pin or a test lane;
- breaks or adds something in the `risk:public` set
  ([Public surface](#public-surface)), or is a `change`, also one that only
  **differs**; the author asks for this approval on the issue, before code.

Path sets find most gate risks. A gate risk that the paths miss, such as a
control change that alters who holds a Store, is added by hand by the author
or the reviewer on the `Tier:` line (`gate: yes: <risk>`).

### Public surface

`risk:public` is what a user, a script or an agent can see and call: a CLI
command or option and its default, a call or argument of the SDK, the Node
package or MCP, an MCP profile, a field of an answer, a refusal kind (the
error code), an exit code, or a setting a user can set. **What changes puts a PR in the set, not
its path.** Take the first class that fits:

| Class | What changes | Tier and approval |
| --- | --- | --- |
| **breaks** | something released is removed or renamed; its default or its meaning changes; input that worked as the docs say is refused | at least P1; the owner, before code |
| **adds** | a new command, call, tool, option, answer field, refusal kind or setting | at least P1; the owner, before code |
| **differs** | the same names, but another output, exit code or moment of refusal | the tier of its paths; the approver of that tier, with the old and the new output in the PR; for a `change`, the owner, before code |

Refusing input that lost data or gave a wrong answer is **differs**, not
**breaks**: it did not work. What no release has yet may be renamed or removed
within what was approved, and a change to the words of a help line or a
message alone is not in the set.
The `Tier:` line names the class: `risks: risk:public (adds)`.

A PR in the set also takes `risk:security` when it lets someone do one of
these that they could not do before: delete or overwrite something, skip a
check, pass in a secret or a URL, reach a path outside the project, run a
command, open a port, or give a Sandbox more access.

### De-escalation

De-escalation lowers the evidence a PR needs. Only D1 also lowers its tier.
The author records the code on the `Tier:` line. The reviewer checks that the
diff contains only what the code claims.

| Code | Applies when | Effect | Never applies to |
| --- | --- | --- | --- |
| **D1 editorial** | only Markdown wording, links or formatting change | tier P3 | the contract docs set, owner-only paths, or a doc that states a new invariant, limit, format or design (use the tier of the component it describes) |
| **D2 comment-only** | only comments or rustdoc change | P3 evidence | a removed code line (commenting code out is a code change); a `SAFETY` comment |
| **D3 test-only** | only `tests/`, `examples/`, `benches/` change | no measurement or mount proof unless the test is one; the same reviewer | golden and fixture files in the `risk:format` set; a changed expected value or weakened assertion (a contract change); a file that names Durable |
| **D4 generated** | blocks from `coverage-doc.mjs` or `mcp-profiles.mjs` | the block is not read; the generator's `--check` passes | |
| **D5 relocation-only** | files moved or renamed with no behaviour change | LOC labelled relocation; tests run | a move mixed with a behaviour change (land the move as its own commit) |

### Recording the tier

The first line of the PR body records the tier the author claims:

```text
Tier: P1 (engine/crates/layerfs-fuse) ; risks: risk:kernel ; gate: no ; de-escalated: none
```

The risk sets (`risk:format`, `risk:store` and the others under
[Path sets](#path-sets)) are names in this policy, not GitHub labels; the
`Tier:` line names the ones a PR hits. The PR's `P0`–`P3` label carries the
tier after de-escalation, which the reviewer confirms in the review record. When the author and the reviewer disagree, the higher tier
applies.

## Who approves

| | P0 | P1 | P2 | P3 |
| --- | --- | --- | --- | --- |
| Approver | the owner | any maintainer other than the author; the owner for a gate risk | any maintainer other than the author; the owner for a gate risk | one maintainer |
| Reading depth | every changed production line; every changed assertion, fixture and golden; callers of every changed public port | every changed line in gate-risk and lock code, read end to end; the rest by diff; tests read for weakened or deleted assertions | every line of custody, secret, worker-protocol, isolation and deletion code; the rest by diff | the diff; call-table entries and refusal text in full |
| The reviewer runs again | the boundary guard; the covering tests on Linux | the boundary guard; one covering test of the reviewer's choice | the boundary guard | nothing more |

- **A `correctness` or `perf` change is run again at every tier.** The
  maintainer sees the failure on `main` and not on the change, or runs a copy
  of the `perf/` script once and sees the gain with every answer still right.
- **The review record** is a PR comment or review, by any account, that starts
  `Review record` and gives the reviewed head commit, the tier, what was read,
  what was run again with the result, and what was not checked. Merge when the
  record names the current head; a later push needs a new record, at least for
  what changed. For a security finding, or a PR that closes a security hole,
  it names neither the hole nor the command and its result. The record is LayerFS's evidence of approval and covers the
  self-review cases in this policy.
- **The owner's own PRs.** Agents push from the owner's account, so most
  owner PRs have no second person. Their reviewer is an
  **independent-context AI review**: a fresh session given only the diff and
  this policy, not the author's description, recorded with the model and the
  head commit. Where possible, a different model from the authoring agent
  writes it. That review is enough to merge. For `risk:format` and
  `risk:store` hunks, a contributor also reads only those hunks within a week
  after merge and files an issue for each finding.
- **Measurements are checked, never sampled again.** The measurement workflow
  allows one sample per arm. The reviewer checks the receipt (identities, cache
  state, timer scope, speed, RSS, storage and arithmetic) and diagnoses a doubtful
  number with a labelled count, not a second run. The exception is `perf/`
  ([root `AGENTS.md`](../../AGENTS.md#measurements)): its scripts run three
  pairs, and each reviewer may run a copy once to check the author's numbers.
- CODEOWNERS, once added, requests reviewers for gate-risk paths only and
  requires nobody.

### Contributor agent review report

Before requesting maintainer review, the contributor runs a code review of
their PR against this policy using their own agent in a fresh review session.
This applies at every tier that requires code review. The contributor posts
the report under `Agent review report` in the PR body and is responsible for
its accuracy. The report includes the reviewed head SHA, the agent's model,
what it reviewed, its findings and their disposition, and checks it ran or
left open. State explicitly when the agent had no findings.

After a push, refresh the report for the new head and cover at least the new
changes. A maintainer's fix commits are the exception: the maintainer's review
record covers them ([Merging](#merging)). A maintainer returns a PR with a
missing, incomplete or stale report to the contributor for revision before
starting code review; a PR opened on 2026-12-27 or earlier is reviewed first,
and gets one answer with everything it needs. A current report is required to merge, alongside the
review record and approvals for the tier.

## Evidence the author reports

R = required, C = required when the condition holds, — = not needed.
"Report" means the exact command, its timeout and its outcome. List failures
one by one, and list tests that already fail on the base against the base.
Nothing runs on a PR: there is no CI ([AGENTS.md](../../AGENTS.md) §4), so this evidence is the author's word plus whatever the reviewer runs
again.

| Evidence | P0 | P1 | P2 | P3 |
| --- | --- | --- | --- | --- |
| `Tier:` line | R | R | R | R |
| [Agent review report for the current head](#contributor-agent-review-report) | C: contributor PR requiring code review | C: same | C: same | C: same |
| `Production LOC: <before> -> <after> (delta <±n>)` per commit, with scope and method | R | R | R | R |
| Tests: the test executables the change reaches, built with `cargo +1.85.1 test --locked --workspace --test <name> --no-run` (or `--lib`, `--bin <name>`; never `-p` or `--exclude`: they compile a second copy). The PR says which it did not run: nothing runs them before the merge. Then the runs, each under a ≤120 s wall timeout ([test speed](../develop/test-speed.md)) | R | R | R | C: Rust changed |
| `clippy --locked --workspace --all-targets -- -D warnings` and `fmt --all -- --check`; a finding only in `layerfs-node` does not block (the owner keeps it out) | R | R | R | C: Rust changed |
| `python3 -B tools/check_product_boundary.py` and the tool tests | R | R | R | C: Rust or tools changed |
| Linux mount proof: the affected `ci_tests.py` mount targets in a fresh container with `/dev/fuse` | C: reachable from a mount | R for fuse, nfs, daemon, vfs, overlay | C: Sandbox backend, daemon channel | — |
| [Performance measurement and explanation](#performance-review) | C: any condition below fails or is uncertain | C: same | C: same | C: same |
| [Public change block](#public-surface-evidence) | C: `risk:public` | C: same | C: same | C: same |
| Compatibility (below) | C: `risk:format` | C: `risk:format`, `risk:wire` | C: same | — |
| `Docs:` topics updated, or `Docs: no architecture impact (<reason>)` | R | R | R | R |
| `Durable: NOT_RUN — disabled by owner until explicit reauthorization`; every Store selects Normal explicitly | C: `risk:store` | C: `risk:store` | C: `risk:store` | — |
| A test that protected data survives | C: `risk:delete` | C: `risk:delete` | C: `risk:delete` | C: `risk:delete` |
| Lock order and hold described; nothing in the publication lane grows with tree, history or Branch count | C: locks or lane changed | C: same | C: same | — |
| Deleted tests listed, with surviving behaviour covered again | C | C | C | C |
| Dependency: why no existing crate covers it | C | C | C | C |

**A mount proof that cannot run** (a macOS host) is reported
`NOT_RUN (host: macOS)`. At P1 the PR does not merge until the reviewer or
another maintainer with a Linux host runs it, unless the owner waives it in
the PR.

**Risky lines.** The reviewer scans the added lines for `Durable`, `unsafe`,
retry or busy-handler patterns, `remove_dir_all`, `rmtree`, `DELETE FROM` and
`#[ignore]`, for removed `assert` lines, for changed fixtures and goldens, for
renames with large edits, and for dependency hunks. A report-only bot comment
may list these later (see [Labels](#labels)); until then the reviewer greps
the diff. The author does not write "no retry" or "no unsafe" lines.

### Performance review

A `perf` PR always measures: its gain is what it is for. Any other PR can skip
additional performance measurement when the diff or applicable
existing evidence establishes all three of the following conditions.

1. No speed regression in the affected workload.
2. No increase in resident set size (RSS).
3. No change to the database format, including its schema and on-disk encoding.

Apply this rule at every tier. The `perf` [path set](#path-sets) points to hot
paths. Changes elsewhere, including callers, dependencies and configuration,
can affect the same workloads. A slowdown still needs to be measured and
explained if the author suspects it comes from a different source.

Review changes to database queries, worker paths and round trips end to end.
In core and engine, also read data structure and algorithm changes end to end,
including the callers that bear their cost.

- **Database queries.** Check statement count, index use, rows and bytes read
  or written, and queries repeated per item or across phases.
- **Workers.** Check launches, connections, work sent to each worker, and
  time spent queued or holding locks. Check whether work multiplies with files,
  requests or concurrent Workspaces.
- **Round trips.** Check Store and worker exchanges per operation. For Store
  paths, attribute them by phase and reader or writer, across the relevant
  cache and batch thresholds.
  [Store access review checklist](../lesson/store-access/costly-patterns.md#using-this-list-in-review)
- **Data structures and algorithms.** Check time and memory growth with input
  size, including worst-case input shapes. Look for extra scans,
  copies, allocations or I/O, including work on untouched data.

In the `Review record`, name the paths checked and any added work. The author
explains why the added work is needed and how it grows.

If any condition fails or is uncertain, measure the affected workload against
the base under the [measurement workflow](agent-measurement-policy.md).
Report speed, RSS and storage under comparable conditions. Explain what
triggered measurement, what the evidence says about the cause, and why the
change is warranted. If a measurement cannot fit the budget, report `NOT_RUN`
with its wall time and reason. At P0, this requires the owner's waiver.

### Compatibility evidence

A change in the `risk:format` or `risk:wire` set:

- names the format change and the version it bumps (SQLite or PostgreSQL
  schema, record version, bridge or worker protocol), and updates the page
  that owns the format;
- shows that a Store, home or record written by every earlier 2.x release is
  read correctly or refused with a documented refusal, never misread
  (`engine/crates/layerfs-persistence/tests/upgrade/old_format_open.rs` is the shape);
- for core encodings, shows that the identity of unchanged content does not
  change, or links the owner's approval of an identity break;
- for the wire, says whether an older and a newer peer refuse each other
  cleanly (a macOS or Windows host talks to a Linux worker of its own build);
- for a change that refuses old Stores without a migration, links the owner's
  decision.

### Public surface evidence

A change in the `risk:public` set shows these, in the block the
[contribution skill](../../skills/contribute-to-layerfs/guides/public-changes.md#what-it-brings)
gives:

- why nothing of today can do it, and the owner's approval (breaks, adds);
- each name with its form, default, answer and refusals, before and after
  (every class);
- the CLI, SDK, Node and MCP: changed, or left out on purpose (breaks, adds);
- what an older `layerfs` does with a newer daemon or worker, and the reverse
  (breaks, adds);
- that nothing changes without the new option (adds), and that the old form
  is refused with the new one named, if there is one (breaks);
- the differences between `layerfs help --json` of the base and of the
  change (every class). The reviewer makes this comparison again: a public change that the
  PR does not name is a finding that holds it.

### Reviewable size

Each commit does one kind of thing: a move or rename is its own commit,
labelled relocation, before the behaviour change; a format change and a
dependency each land apart from unrelated code. As a guide, gate-risk hunks
beyond about 800 production lines are hard to read at the required depth in
one sitting; split such a PR where it can be split, or say in one line why it
cannot (an atomic format migration).

### Merging

PRs are squash-merged. The author writes the squash commit's message,
including its `Production LOC:` line computed against the base branch's head
at merge time.

Every PR gets one of four answers
([how to decide](../../skills/maintain-layerfs/decide.md)):

| Answer | When |
| --- | --- |
| merge | nothing holds it |
| fix and merge | the problems are small enough for the maintainer to fix |
| reply | the idea is right, and the problems are larger, or the PR is too large to review |
| reject | the author would have to start again, or the change is not wanted; closed with the reason and what would be accepted |

A maintainer fixes small problems on the PR itself, before it merges: pull
its head into a LayerFS Branch, make the fix there and run the checks on the
contributor's change and the fix together. A fresh agent reviews the fix,
since the maintainer wrote it. Then push the fix commit to the PR's branch and
say so in a PR comment. A small conflict with `main` is solved the same way:
`main` moves fast, and an author is not sent back for it when the maintainer can
push to the branch. The review record names the new head and
the fix's evidence. The squash commit stays credited to the PR's author and
the PR shows Merged. A fix that
changes the design goes back to the author. A small one that the author
disputes, or that cannot be pushed to the PR's branch (a fork without
maintainer edits), lands after the merge in its own PR, but only when it does
not hold the merge. Never fold a contributor's PR
into a new commit and close it.

GitHub deletes a merged PR's head branch automatically ("Automatically
delete head branches" is on). If another open PR uses that branch as its
base, retarget it before merging. Push follow-up work to a new branch, not
to a merged one. Deleting a GitHub branch does not touch anyone's local
branch or checkout: each owner runs `git fetch --prune` and removes their
own.

### Removing branches

`main` is the only branch never deleted. GitHub deletes a branch only when
its PR merges; a PR that is closed instead keeps its branch, so the person
who closes it deletes it in the same step, as below.

A branch on GitHub counts as **landed** when one of these holds:

- its tip is an ancestor of `main`;
- every one of its commits is patch-equivalent to a commit on `main`
  (`git cherry main <branch>` prints no `+` line);
- it is the head of a PR closed as superseded by a PR that merged, or as
  landed at a named commit on `main`, and its tip is the one that PR
  closed with.

**Closing a superseded or landed PR.** Close it with a comment that names
the replacement PR or the landed commit, and delete its branch at once:

```bash
gh pr close <n> --delete-branch --comment "Superseded by #<m> (<sha>): a new revision; PRs are not force-pushed."
```

The comment and the PR's recorded head keep the branch's name and tip, so it
can be restored.

**Closing a PR for good.** A PR closed without its change landing: its
author deletes the branch when closing, or says in the closing comment why
it is kept.

**Inactive branches.** A branch with no open PR and no push for 30 days is
stale. A sweep lists the stale branches on a tracking issue and mentions
each one's last committer; after 7 more days with no objection, the sweep
deletes them.

**Deleting.** Anyone may delete a landed branch, or a stale branch at the
end of its notice, without asking. Never delete a branch that is the base or
head of an open PR. Delete with the tip you checked as a lease, so a branch
pushed to since then is refused rather than lost:

```bash
git push origin --force-with-lease=refs/heads/<branch>:<sha> :refs/heads/<branch>
```

Record the name and tip of each branch a sweep deletes (in the issue, PR or
commit that did it), so one can be restored from its tip:
`git fetch origin <sha>` and then
`git push origin <sha>:refs/heads/<branch>`.

## Issue intake and planning

[LayerFS Issues](https://github.com/Ephemeral-AI-Lab/layerfs/issues) accepts
public product bugs, feature requests and change requests, filed as
[contribute-to-layerfs](../../skills/contribute-to-layerfs/contribute/issue.md)
says (owner, 2026-12-12; blank issues are off).

**Triage check.** The `triage` workflow
([.github/workflows/triage.yml](../../.github/workflows/triage.yml),
[tools/triage.py](../../tools/triage.py)) runs on every new or edited issue,
label change and `Implementation approval` comment. A pull request is
triaged after each run of the `pull request` workflow (opened, edited,
reopened or pushed), by a `workflow_run` job that finds it by that run's head
commit: GitHub restricts `pull_request_target` on public repositories, and a
`pull_request` run gets no token that can label (#1261). Four times an hour a
schedule also triages the open pull requests updated in the last hour, for
runs GitHub drops or holds for a first-time contributor's approval. It
reads only the body, labels, events and comments through the GitHub API and
never runs contributed code; it gates nothing.

| Label | Set while |
| --- | --- |
| `needs-evidence` | `evidence.py check` fails: no evidence (or a damaged one, or another issue's), a malformed `Cannot run LayerFS` report, or a wrong `Proposed labels:` line. One comment lists the failures and is edited in place |
| `cannot-run` | the issue is a `Cannot run LayerFS` report |
| `awaiting-approval` | a feature request has no `Implementation approval` comment from a maintainer, or from an owner (`LAYERFS_P0_OWNERS`, counted by login since a private member reads as `CONTRIBUTOR` to the workflow); a `change` waits for an owner's. The label does not know about `risk:public`: for any other type the reviewer looks for the owner's approval on the issue |

It applies the proposed labels that exist: the priority, the type and the
topics, each only while the item has none of that kind, so a maintainer's
correction is never replaced (owner, 2026-12-13: no separate triage step).
The check reads the type from the `Proposed labels:` line, not from the
label: a maintainer who corrects a type to or from `feat` or `change` edits
that line too.
A proposed `P0` is never applied to an issue. An issue still labelled `needs-evidence`
7 days after the comment is closed as not planned by a triager; a pull
request labelled `needs-evidence` is not reviewed, unless it was opened on
2026-12-27 or earlier. A maintainer can run it
by hand (`LAYERFS_P0_OWNERS=<owners> python3 tools/triage.py --repo <repo> --number <n> --dry-run`, or
the workflow's manual run, which defaults to a dry run). Maintainers file internal
implementation, verification and planning work in
[layerfs-project](https://github.com/Ephemeral-AI-Lab/layerfs-project/issues).
When a public report needs a private task, link the task to the original
report and post progress and the outcome on the public issue.

Use **Track** on the [LayerFS project board](https://github.com/orgs/Ephemeral-AI-Lab/projects/2)
to record the sprint, **Lane** for the owning area and **Status** for progress.
Place work awaiting a sprint decision in **Staging**. Apply `v2.0.0` to planned
**Sprint 2** issues and `v3.0.0` to planned **Sprint 3** issues. When an issue
changes between these tracks, update its version label in the same triage
step. Work without a release assignment can remain unversioned in Staging.

Before starting a task, assign one accountable owner, record the outcome and
give it a checkable acceptance criterion. Start with one active implementation
task per assignee. Use **Todo** for queued work and tasks waiting on a
dependency, **In Progress** for active work, and **Done** for completed work.
Record dependencies and who can clear them on the issue. Record change review
on the pull request under this policy. The `workstream` label identifies
parent issues that belong in planning views. Use sub-issues for independently
owned tasks and checklists for smaller steps.

Close work as completed after recording the accepted result and its evidence.
For a duplicate or superseded task, link the issue that carries the work.
Keep benchmark failures and unrun cases in the evidence when closing a
completed campaign task.

## Issue priority

An issue's priority comes from **impact first** (severity), then exposure
(urgency). The layer only sets the starting guess before triage: core and
engine start at S2, control and api at S3. Impact beats layer: corruption is
S1 in any layer, a typo is S4 in any layer.

| Severity | Impact | Examples |
| --- | --- | --- |
| **S1** | data lost, corrupted, or wrong content read or committed; history lost or wrong; success reported for something that did not happen; a secret leaked, a Sandbox escape or a worker auth bypass; a Store left unopenable | a read returns wrong bytes; Commit captures a tree that is not the frontier; a CLI call deletes a Branch it was not asked to |
| **S2** | crash, hang, deadlock or unbounded growth; a failure with no workaround; an owner rule broken (a retry added, Durable executed); a speed or storage regression past its band and the 5 ms floor on a hot path | daemon deadlock on unmount; FUSE stale cache after rename |
| **S3** | wrong result or refusal with a workaround; a misleading error; a regression off the hot path | a short id reported as a missing Branch |
| **S4** | text, formatting, help, docs | a misspelled help line; a stale link |

| Urgency | Exposure |
| --- | --- |
| **U1** | in a released version or the active release branch, on a default path or a supported platform, or happening now |
| **U2** | a non-default path, a less common platform, or unreleased code only |
| **U3** | unusual conditions, an experimental platform, or a frozen component |

| | U1 | U2 | U3 |
| --- | --- | --- | --- |
| **S1** | P0 | P0 | P0 |
| **S2** | P1 | P1 | P2 |
| **S3** | P2 | P2 | P3 |
| **S4** | P3 | P3 | P3 |

| Priority | Expectation |
| --- | --- |
| **P0** | assigned at triage by the owner only (owner, 2026-12-12; the triage workflow removes an issue's `P0` that anyone else adds). The path is disabled or refused at once, with an exact refusal and no silent fallback. The affected Store or home is kept unchanged as evidence. The fix, with a regression test, is the next change merged in the area. An S1 blocks a release and is never waived ([release policy](release-policy.md#release-requirements)). |
| **P1** | assigned at triage; regression test; fixed for the next release unless the owner waives it under the release policy |
| **P2** | scheduled at triage; does not block a release |
| **P3** | backlog; `good first issue` candidates |

A fix takes its **PR tier from its paths**, not from the issue's priority,
plus every gate risk it hits. The owner reviews every fix for a P0 issue. An
S1 found in an unmerged PR is a review finding that blocks that PR, not an
issue. Security reports go through GitHub private vulnerability reporting,
never a public issue.

## Labels

Each PR and issue carries one priority, one or more topics and one type. The
author proposes them on a `Proposed labels:` line (outside contributors
cannot set labels); the [triage check](#issue-intake-and-planning) refuses
a proposed name that is not a label and applies the rest, and a maintainer
corrects them. `P0` on an issue is the owner's alone.

**Priority: exactly one.** On a PR it is the tier; on an issue it is the
priority from the severity and urgency table. Search separates the two:
`is:pr label:P0` is the P0 review queue, `is:issue label:P0` the P0 bug queue.

| Label | Colour | Description |
| --- | --- | --- |
| `P0` | `#B60205` | PR: core source or a Store format. Issue: data loss, corruption or a security breach |
| `P1` | `#D93F0B` | PR: engine, records, Store custody, wire, kernel, deletion, security, deps. Issue: major |
| `P2` | `#FBCA04` | PR: control, CI, policy and contract docs. Issue: minor |
| `P3` | `#C5DEF5` | PR: api, docs, plugins, local tools. Issue: cosmetic or rare |

**Topic: one per architecture topic touched.** A topic label names the
[architecture topic](../architecture/README.md#every-topic) that owns a
changed file (by the topic's Source row), so it also says which page may need
updating. A PR or issue that touches several topics, in one layer or across
layers, carries each of them; its priority is the highest. Topics share one
colour per layer. A PR that touches no product code (docs only, tools, CI,
plugins) carries no topic label; its type says what it is.

| Layer (colour) | Topic labels |
| --- | --- |
| core (`#0B3D91`) | `core/objects`, `core/files`, `core/trees`, `core/merge`, `core/storage`, `core/history`, `core/telemetry` |
| engine (`#1F6FEB`) | `engine/store`, `engine/store-calls`, `engine/project-init`, `engine/overlay`, `engine/workspace`, `engine/commit`, `engine/kernel-routes`, `engine/bridge`, `engine/daemon` |
| control (`#54AEFF`) | `control/home`, `control/machines`, `control/stores`, `control/sandboxes`, `control/backups`, `control/doctor` |
| api (`#B6E3FF`) | `api/calls`, `api/sdk`, `api/front-ends` |

Each label's description is the topic's one-line summary from the topic
table. `core/trees` is the Filesystem trees topic, `core/merge` Compare and
merge, `core/storage` Physical storage and `control/stores` Stores and
projects; the rest match their topic names. A new topic gets a label in the
commit that adds it to the topic table.

**Type: exactly one.** No type label means none fits.

| Label | Colour | Description |
| --- | --- | --- |
| `correctness` | `#D73A4A` | Something LayerFS does wrong, or its fix |
| `feat` | `#1F883D` | A new user-facing capability |
| `change` | `#BF8700` | Works as intended, and should work differently |
| `perf` | `#8250DF` | Faster or smaller, same behaviour |
| `refactor` | `#C2E0C6` | Structure changes, same behaviour and speed |
| `docs` | `#0075CA` | Documentation only |
| `setting` | `#6E7781` | Build, CI, tooling, dependencies or repository configuration |

`correctness`, `feat` and `perf` replace `bug`, `new feature` and
`optimization`, and `docs` replaces `documentation` (a rename keeps its
history); `enhancement` and `document` duplicate
`feat` and `docs` and are retired. Version labels (`v2.0.0` and the
rest), `hold` (do not merge), `release`, `plugin` and the existing
cross-cutting labels such as `postgresql` and `garbage collection` stay.
Severity and urgency stay in the issue form and the triage comment.

## Path sets

Globs are relative to the repository root. Renames count from both their old
and their new path.

| Set | Globs |
| --- | --- |
| `risk:format` | `core/crates/layerfs-content/src/object/**`, `core/crates/layerfs-content/src/**/*{codec,wire}.rs`, `core/crates/layerfs-content/src/{policy.rs,file/cdc.rs,file/construction/bytes.rs,file/mapping/{build,node}.rs}`, `core/crates/layerfs-content/src/filesystem/{root.rs,limits.rs,name/symlink.rs,tree/attribute/{build,keys,portable,value}.rs,tree/pages/{finish,format,merge,page}.rs}`, `core/crates/layerfs-history/src/{identity,records,catalog/path}.rs`, `core/crates/layerfs-storage/src/{encoding,pack}/**`, `core/crates/layerfs-storage/src/{policy.rs,port/object_key.rs}`, `core/crates/layerfs-telemetry/src/output/encode.rs`, `engine/crates/layerfs-persistence/sql/**`, `engine/crates/layerfs-persistence/src/backend/*/{schema.rs,upgrade/**}`, `engine/crates/layerfs-persistence/src/{backend/sqlite/lifecycle/heads,history/counters/facts}.rs`, `engine/crates/layerfs-persistence/src/{storage/blocks,upgrade}/**`, `control/crates/layerfs-home/src/{json/{mod,read,strings,value}.rs,record/**}`, `control/crates/layerfs-machine/src/record/machine.rs`, `control/crates/layerfs-sandbox/src/record/**`, `control/crates/layerfs-store/src/{admin,data/project}/record/**`, `control/crates/layerfs-store/src/backup/{bucket/record.rs,copy/{heads,link,object}.rs}`, `tools/store_blocks.py`; fixtures and goldens: `fixtures/store-formats/**`, `**/tests/fixtures/**`, `engine/crates/layerfs-persistence/tests/support/fixtures/sqlite_compact_golden.json`, `**/*.sqlite`, `**/*.bin`, `engine/crates/layerfs-persistence/tests/upgrade/**`, `core/crates/layerfs-content/tests/{object/identity,object/inode_leaf,filesystem/codec,fixture_seal}.rs`, `core/crates/layerfs-history/tests/history/identity_bytes.rs`, `core/crates/layerfs-storage/tests/{encoding/codec_frames,pack/physical_formats,pack/stored_packs,pack/written_bytes,port/object_key}.rs` |
| `risk:store` | `engine/crates/layerfs-persistence/src/**`, `engine/crates/layerfs-store-service/src/{store,write,history}/**`, `engine/crates/layerfs-vfs/src/construction/**`, `engine/crates/layerfs-project/src/store/**`, `engine/crates/layerfs-daemon/src/install/receive.rs`, `engine/crates/layerfs-overlay/{sql,src/database}/**`, `control/crates/layerfs-store/src/{open,open_args,lease,identity,place}.rs`, `control/crates/layerfs-store/src/{sqlite,postgresql,backup}/**`, `control/crates/layerfs-store/src/data/project/{init,postgres_init,add}.rs`, `control/crates/layerfs-store/src/backup/**`, `control/crates/layerfs-sandbox/src/**` |
| `risk:wire` | `engine/crates/layerfs-protocol/src/{wire,daemon_wire,provision_wire,initial_record}.rs`, `engine/crates/layerfs-protocol/src/{control_,sdk_}*.rs`, `engine/crates/layerfs-protocol/src/duplex/**`, `control/crates/layerfs-machine/src/route/{frame,hello,client}.rs`, `control/crates/layerfs-sandbox/src/route/machine/frame.rs`, `control/crates/layerfs-store/src/data/project/frame.rs`, `api/crates/layerfs-cli/src/framed.rs` |
| `risk:kernel` | `engine/crates/layerfs-{fuse,nfs}/**`, `engine/crates/layerfs-vfs/src/ports/**`; the fuser source pin in `Cargo.lock` |
| `risk:delete` | `tools/cleanup*`, `control/crates/layerfs-store/src/data/project/delete/run.rs`, `control/crates/layerfs-machine/src/lifecycle/remove.rs`, `control/crates/layerfs-store/src/backup/bucket/**`, `engine/crates/layerfs-overlay/src/reclaim/{garbage,orphan}.rs`, `engine/crates/layerfs-daemon/src/workspace/status/cleanup.rs`, `core/crates/layerfs-telemetry/src/output/retention.rs` |
| `risk:security` | `control/crates/layerfs-home/src/secret/keys.rs`, `control/crates/layerfs-store/src/backup/{bucket/auth.rs,s3_api/sign.rs}`, `control/crates/layerfs-machine/src/table/postgresql_url.rs`, `control/crates/layerfs-sandbox/src/backend/namespaces/**`, `control/crates/layerfs-inspect/src/{worker_server.rs,worker_server/**}`, `control/crates/layerfs-machine/src/route/{hello,client}.rs`, `engine/crates/layerfs-protocol/src/duplex/handshake.rs`, `engine/crates/layerfs-os/src/process/**`, `engine/crates/layerfs-persistence/src/backend/sqlite/lifecycle/file_control.rs`, `core/crates/layerfs-storage/src/encoding/codec.rs`; new `unsafe` or FFI anywhere (found by the boundary guard and the risky-lines scan, not by path) |
| `risk:public` | no globs: [what changes](#public-surface) decides. Look first in `api/crates/layerfs-api/src/{dispatch,families}/**`, `api/crates/layerfs-cli/src/{parse,help,run,output}.rs`, `api/{node,mcp}/src/**` |
| `risk:deps` | `Cargo.lock`, `**/package-lock.json`, `.cargo/**`; and dependency, feature or build-flag hunks in any `Cargo.toml`, `package.json` or `pyproject.toml` |
| `perf` | `core/crates/layerfs-content/src/file/construction/**`, `core/crates/layerfs-storage/src/{encoding,save,pack}/**`, `engine/crates/layerfs-store-service/src/store/commit*.rs`, `engine/crates/layerfs-persistence/src/backend/*/lane/**`, `engine/crates/layerfs-vfs/src/construction/**`, `engine/crates/layerfs-fuse/src/dispatch/**`, `engine/crates/layerfs-overlay/src/payload/**` |
| contract docs | `docs/architecture/**/README.md`, `docs/develop/{cluster_one_handbook,cas_cdc_deltaencoding_handbook}.md`, `skills/**` and its mirrors `.agents/skills/**`, `.claude/skills/**` |

A path set changes with the code: a PR that adds, moves or removes a file that
belongs in a set updates this table in the same commit.

## What this asks of each role

- **Author:** fill in the `Tier:` line and the evidence; run the tests and
  guards yourself; say what you did not run and why.
- **Maintainer:** answer every PR: merge, fix and merge, reply or reject;
  confirm the tier; read at the tier's depth; run the boundary
  guard again; check measurements, never sample them again, except one run of
  a `perf/` script; run a `correctness` or `perf` change again; write the review record against the head commit.
- **Owner:** approve P0 and gate risks; grant waivers in the PR or the
  release record.

Maintainers check the contributor report at intake and before merge. Labels,
CODEOWNERS and templates support the review recorded in the PR.
