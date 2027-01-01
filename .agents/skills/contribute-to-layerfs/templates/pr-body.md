Tier: <P0–P3> (<the most important path>) ; risks: <risk sets, or none> ; gate: <yes|no> ; de-escalated: none
Closes #<n>
Proposed labels: <priority>, <type>, <topics>

## What goes wrong

<One to three sentences for someone who never saw this code: who does what, and what they get, cannot do, or wait for.>

## Before and after

```text
<One diagram, at most 80 wide: the same boxes before and after, and a mark where
it goes wrong. Which one to draw: guides/diagrams.md>

BEFORE

AFTER

```

| | Before | After |
| --- | --- | --- |
| <command, call or case> | <what it did, with its real output> | <what it does now> |

## The change

<The lines of your type; delete the others.>

- **Cause** (`fix`): <which code did what, and when>
- **Fix** (`fix`): <what it does now, and which other callers were checked>
- **Test** (`fix`): `<test name>` fails without the fix: `<the failure, one line>`
- **Example** (`feat`): <the command and its real output, and each input it refuses>
- **Why** (`change`): <why it is worth it for people who use it today>
- **Way over** (`change`): <what the old form answers, and what to do>. Release note: <one line>
- **Same behaviour** (`refactor`): <the tests that cover it; each deleted test, and what still covers it>
- **Undo** (`setting`): <one command or one revert>
- **Can still fail** (`setting`): <what was broken on purpose, and how the changed check caught it; or: no check changed>

Files:

- `<path>`: <what and why>

<`perf`: templates/pr-block/perf.md. A public change: templates/pr-block/public.md. Otherwise delete this line.>

## Tests

The final checks, in the order of the evidence table:

1. `<command>`: <result: counts passed and failed>
2. `<command>`: <result>

Not run: <NOT_RUN (reason)>, or none.

Test time added: <+a s quick, +b s slow, c new test files; or none>.

<If a mini benchmark ran and the type is not `perf`: a `## Benchmark` section with the tables your script printed. Otherwise delete this line.>

## Docs

<Topics updated, or: no architecture impact (reason).>

## Production LOC

<The Production LOC block from the commit message.>

<details><summary>LayerFS evidence</summary>

<Paste evidence.md here, whole and unchanged.>

</details>

<details><summary>Agent review report</summary>

## Agent review report

- **Head:** `<the full 40-character head commit>`
- **Reviewer:** <harness and model>, a fresh session that never saw the author's work
- **Read:** <the diff from `<base>`; the callers; the review policy; the AGENTS.md files>
- **Touches:** <the rows of the review's tests that apply>
- **Places:** <for a fix: each place the same failure can start, and covered, not covered or cannot happen; or: not a fix>
- **Tried:**
  1. <what was tried>: <what happened>
- **Findings:**
  1. <finding> (<S1–S4, this change or already on main, seen, read or suspected>): <fixed in `<commit>`, or not changed: why>

  or: none.
- **Tier:** <the tier found from the paths, and whether the `Tier:` line agrees>
- **Evidence the tier requires:** <each row that applies: present, or missing>
- **Not checked:** <what it could not check, or none>

</details>

## AI usage

<Harness, model and what it did; or: AI Usage Statement: None.>
