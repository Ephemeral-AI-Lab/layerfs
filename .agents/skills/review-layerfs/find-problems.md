# Find problems

For every reviewer, agent or maintainer.

**Contents:** [How to look](#how-to-look) · [By type](#by-type) · [When to stop](#when-to-stop)

## How to look

Look first, then test, then classify. The tests are the least you do, not
the plan: most bugs that got past a review were ones nobody thought of.

1. **List what could go wrong,** from the diff, before reading the
   description. What does the change promise, and when would that not hold?
2. **Read the callers** of each changed function, and what it calls. Bugs
   often sit in code the diff does not show.
3. **List every place the same failure can start.** A fix often covers the
   places its author saw. Name the failure, search the whole tree for each
   call that can give it, and mark each one: covered, not covered, or cannot
   happen, and why. Include code that runs only in some cases.
4. **Look for the gap in time.** Find each place that reads a state and acts
   on it later: a check and then an unmount, two reads of one thing, a lock
   let go in between. Put another writer, a Commit, a failure or a stop into
   each gap, and follow the code to the end. What does it answer then?
5. **Follow the failure paths.** For each call that can fail: what is left
   behind, and what does the user read? Follow a changed answer up to what
   the CLI, SDK and doctor show, and let a refusal last through the clean-up
   too.
6. **[Classify the change](classify.md#the-change)** and run the
   [tests you must run](tests.md), with your own list first. Reading alone
   rarely proves a timing problem.
7. **Doubt the tests.** Was a check removed or weakened? Is a new test slow,
   or does it wait for a time instead of an event?
8. **[Classify each finding](classify.md#a-finding).**

## By type

| Type | Look for |
| --- | --- |
| `{correctness}` | a place left out of the [list](#how-to-look); a test that passes without the fix; a new failure in the code around it |
| `{feat}` | more than the approved scope; a failure halfway; refusals that do not say what to do |
| `{change}` | people who use the old form and get no clear answer; an expected value changed without its reason; a way in (CLI, SDK, Node, MCP) that was forgotten |
| `{perf}` | a cost not reported; a diagram whose counts differ from `result.json`; the trap its [scenario](../contribute-to-layerfs/guides/perf-scenarios.md) names; a [count](../contribute-to-layerfs/guides/mini-bench.md#counts) that rose, or that does not explain the gain; a case chosen to look good; a script that measures the wrong thing; a warm cache; a buffer without a limit; results that changed |
| `{refactor}` | behaviour that changed; a deleted test that nothing replaces |
| `{setting}` | a check that can no longer fail; a new dependency |
| `{docs}` | text that does not match the source |

## When to stop

Stop when every [test you must run](tests.md) has run, and a fresh round
finds nothing that [holds the change](classify.md#a-finding). Another review
will nearly always find something, so "no findings at all" is not the goal.

After a fix, review at least what changed, and try again what failed
before.
