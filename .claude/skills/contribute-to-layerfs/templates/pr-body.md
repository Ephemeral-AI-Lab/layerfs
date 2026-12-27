Tier: <P0–P3> (<the most important path>) ; risks: <risk sets, or none> ; gate: <yes|no> ; de-escalated: none
Closes #<n>
Proposed labels: <priority>, <type>, <topics>

## Summary

<What changes for a user, in two or three sentences.>

<Put the block for your type here, from templates/pr-block/<type>.md.>

<If users can see or call something new or different: templates/pr-block/public.md too. Otherwise delete this line.>

## Changes

- `<path>`: <what and why>

## Tests

The final checks, in the order of the evidence table:

1. `<command>`: <result: counts passed and failed>
2. `<command>`: <result>

Not run: <NOT_RUN (reason)>, or none.

Test time added: <+a s quick, +b s slow for one turn, c new test files; or none>.

<If a mini benchmark ran and the type is not {perf}: a `## Benchmark` section with the tables your script printed. Otherwise delete this line.>

## Docs

<Topics updated, or: no architecture impact (reason).>

<Paste evidence.md here, whole and unchanged.>

## Production LOC

<The Production LOC block from the commit message.>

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

## AI usage

<Harness, model and what it did; or: AI Usage Statement: None.>
