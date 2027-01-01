# Test time

Every test you add runs again on every later change, for everyone. Cover
the new behaviour, not a percentage of lines, and keep it fast.

## Limits

| What | At most |
| --- | --- |
| one quick test | 0.5 s |
| all quick tests a pull request adds | 2 s together |
| all slow tests it adds | 30 s together, in a default run |
| any test command | 2 minutes |

The first and the last are the repository's own rules
([test speed](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/develop/test-speed.md)).
The owner set the two in the middle (2026-12-26). Over a limit, say why in the pull
request; a maintainer can accept it.

## Staying inside them

1. **Extend a test before adding one.** One more row in a table of cases
   costs almost nothing. A new test file is the last choice: it is one more
   program to build and link on every change.
2. **One test for each cause,** at the lowest level that shows it. Test a
   function when it can fail there, and a mount only when it cannot.
3. **The smallest input that fails.** To reach a limit, lower the limit in
   the test instead of writing 1 GB.
4. **Wait for the event, never for a time.** A `sleep` is slow on a good day
   and fails on a busy one. With threads, waits or a clock: 100 runs, four at
   once, before it merges. It gets one fix, then
   [it goes](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/develop/test-speed.md#what-holds-a-merge).
5. **Random inputs: search long once, keep little.** Run the long search by
   hand and write how many cases it tried. Merge a few fixed seeds, and each
   input that found a bug.
6. **Replace, do not pile up.** When a new test covers an old one, remove
   the old one in the same pull request and list it.
7. **Share nothing.** Each test has its own Store, schema, folder and names.
   Run its whole test program, not only your test: a new test can break its
   neighbours.
8. **No time or memory checks in tests.** Those belong in a
   [mini benchmark](mini-bench.md), or, when only heavy load shows the fault, in a
   [load test](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/develop/test-speed.md#1-three-tiers), which is off by default.

A test that is there to guard what already worked passes without your change
too. Say so in its comment: a reviewer undoes your change and expects every
other new test to fail.

Write the time you added under **Tests** in the pull request.
