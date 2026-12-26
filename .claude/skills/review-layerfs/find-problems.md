# Find problems

For every reviewer, agent or maintainer.

**Contents:** [How to look](#how-to-look) · [What to try](#what-to-try) · [By type](#by-type) · [Sort the findings](#sort-the-findings) · [When to stop](#when-to-stop)

## How to look

1. **List what could go wrong,** from the diff, before reading the
   description.
2. **Read the callers** of each changed function. Bugs often sit in a
   caller the diff does not show.
3. **Follow the failure paths.** For each call that can fail: what is left
   behind, and what does the user read? Follow a changed answer up to what
   the CLI, SDK and doctor show, and let a refusal last through the clean-up
   too.
4. **Run the most likely ones.** Reading alone rarely finds a timing
   problem.
5. **Doubt the tests.** Undo the change in your own Branch: does the new
   test fail? Was a check removed or weakened? Is a new test slow, or does
   it wait for a time instead of an event?

## What to try

Choose the ones the change can reach, and at least three:

| Try | Looks for |
| --- | --- |
| two writers at once on one path or Branch | lost changes, a hang |
| a stop or a refusal halfway | leftovers, a success that did not happen, wrong advice in the message |
| empty, one, and very many | limits, slow growth |
| a very large file, a deep folder, odd names and line endings | cut-off or changed content |
| a Store written by an older release | misread data |
| SQLite and PostgreSQL | a fix that works on one only |
| the same call twice | work done twice, a wrong refusal |
| a rename, a hard link or a symlink in the way | the wrong file changed |
| every pooled connection taken while a lock is held | a call that waits for itself |
| writers that never pause | background work that never gets a turn |
| two projects in one Store | a cache that mixes them |

**Merge, Commit and storage changes** also need a test with random inputs,
written by a reviewer and compared with a simple, obviously right answer.
Try each case in both directions, and keep the program with its results.

## By type

| Type | Look for |
| --- | --- |
| `{correctness}` | the cause fixed in one caller only; a test that passes without the fix; a new failure in the code around it |
| `{feat}` | more than the approved scope; a failure halfway; refusals that do not say what to do |
| `{perf}` | a cost not reported; a diagram whose counts differ from `result.json`; the trap its [scenario](../contribute-to-layerfs/guides/perf-scenarios.md) names; a [count](../contribute-to-layerfs/guides/mini-bench.md#counts) that rose, or that does not explain the gain; a case chosen to look good; a script that measures the wrong thing; a warm cache; a buffer without a limit; results that changed |
| `{refactor}` | behaviour that changed; a deleted test that nothing replaces |
| `{setting}` | a check that can no longer fail; a new dependency |
| `{docs}` | text that does not match the source |

## Sort the findings

| Finding | Do |
| --- | --- |
| **must fix:** a wrong result, lost data, a hang, a broken rule or a hidden cost that this change causes | it is fixed, or the author shows why it is not one |
| **already on `main`** | open a separate issue; it does not hold this change |
| **optional:** style, names, a smaller improvement | the author decides, in one line |

Write each one so that someone else can repeat it:

```text
must fix   src/store/save.rs:120
When:      two saves of the same file at once
Happens:   the second save removes the first one's block
Seen by:   test two_saves on Branch review-1234, 3 of 20 runs
```

Say so when you only read it and did not see it happen.

## When to stop

Stop when a fresh round finds no must-fix problem that this change causes.
Another review will nearly always find something, so "no findings at all"
is not the goal.

After a fix, review at least what changed, and try again what failed
before.
