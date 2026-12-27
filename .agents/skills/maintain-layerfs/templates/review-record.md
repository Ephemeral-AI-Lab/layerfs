Review record

- **Head:** `<the full 40-character head commit>`
- **Reviewer:** <person or harness and model>
- **Tier:** <P0–P3>, <agrees with the `Tier:` line, or what it should be>
- **Decision:** <merge | fixed and merged | the owner decides>
- **Read:** <the diff; the callers read; the policy pages>
- **Touches:** <the rows of the review's tests that apply>
- **Places:** <for a fix: each place the same failure can start, and covered, not covered or cannot happen; or: not a fix>
- **Tried:**
  1. <what was tried>: <what happened>
- **Run again:** <{correctness}: the failure on `main` and on this head; {perf}: your own numbers beside the author's>
  - `<command>`: <result>
- **Findings:**
  1. <S1–S4, this change or already on main, seen, read or suspected>: <finding>: <fixed in `<commit>`, issue #<n>, or left to the author>

  or: none.
- **Trade:** <what it gains, what it pays, and who accepted that price; or nothing got worse>
- **Approval:** <the owner's words and link, or: not needed>
- **Not checked:** <what, and why; or none>
