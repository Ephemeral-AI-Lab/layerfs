# {perf}

The result is right, but it is slow or uses too much CPU, memory or disk.

If you do not know the cause yet, the
[optimization skill](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/skills/ephemeral-ai-lab-optimization-skill/SKILL.md)
helps to find it. What a pull request brings is on this page.

## Before coding

Write these in the issue ([template](../templates/issue/perf.md)). Writing
them first stops anyone from choosing the case that makes the result look
best.

1. **The case:** the action that is slow or heavy, and the data it needs.
2. **The goal:** the one number to improve: `time_ms`, `cpu_ms`,
   `peak_memory_mb`, `idle_memory_mb` or `disk_kb`.
3. **Two sizes,** at least 10 times apart, to show how the cost grows.
4. **The opposite case:** where the change is most likely to make things
   worse.
5. **The counts:** which requests, round trips or statements you expect to
   fall, and to what.
6. **Proof on `main`.** Run the case. If it does not show the problem,
   there is nothing to fix yet: close the issue. Running the script with
   `main` as both builds fills the table and shows the noise.

Never add threads, connections or locks, and never change a stored format,
without the owner's yes. If you expect to pay for the gain with RAM, CPU or
speed elsewhere, say so in the issue ([trade-offs](../guides/trade-offs.md)).

## Bring

Beside what [every change brings](../SKILL.md#pick-the-type):

| What | Detail |
| --- | --- |
| [the same results](#the-same-results) as before | the script compares them; existing tests pass, with no check weakened |
| `perf/<repo>-<n>/` | the script and `result.json` ([mini benchmark](../guides/mini-bench.md)) |
| the [counts](../guides/mini-bench.md#counts) on the path | kernel requests, PostgreSQL round trips, SQL statements: before and after |
| the results table, the Big O and [the trade](../guides/trade-offs.md) | what it gains and what it pays: RAM, CPU, speed or disk ([type block](../templates/pr-block/perf.md)) |
| at least one [before and after diagram](../guides/perf-scenarios.md) | copied from its scenario, with your counts |
| a limit for every new buffer, cache or queue | a fixed size, never one that grows with the input |
| one pair of a 1 GB run | when it touches Commit or storage; once, by hand, never in the script or the tests |

## The same results

A faster version can return a wrong answer that no test covers.

1. **The script compares results.** `main` and the change must answer the
   same and save the same files at every size. If they do not, it stops and
   prints no table.
2. **A new cache or a skipped step gets its own test:** change the data,
   read it again, and see the new data.
3. **A bug found on the way is a `{correctness}` issue.** It is fixed first,
   so the speedup is measured against correct code.

## The scenario decides the diagram and the counts

[Perf scenarios](../guides/perf-scenarios.md) has a before and after diagram,
the counts, the Big O and the usual trap for each:

Read only the scenario that fits; its table is at the top of that page.

## The goal decides what to show

| Goal | Big O of | Diagram shows | Extra stats |
| --- | --- | --- | --- |
| time | time | kernel requests, round trips or statements | p50 and p95 for small calls, MB per second for large ones |
| cpu | work done | the work skipped or shared | CPU per file or per MB |
| peak or idle memory | peak memory | what is held, and its limit | peak with 1 and with 4 Workspaces |
| disk | stored bytes | what each save stores | stored size against input size, after one save and after many |

## Several cases or goals

- **Several cases, one goal:** one script each, one table together.
- **One change improves several numbers:** mark each of them, and name one
  main goal. Over a maintainer's
  [limits](../../maintain-layerfs/costs.md#limits) it has to be at least 10%
  better.
- **Two separate changes:** two pull requests. Otherwise nobody can tell
  which one helped and which one cost something.

## Big O

- Explain every letter: "M = hidden markers, D = folder depth".
- Prove it with a count at both sizes: "statements went from 28 a file to 3".
- It must match the measurement. If the claim is steady time and ten times
  more data takes ten times longer, explain it.
- "Same growth, less work per item" is a good result. Say so plainly.
