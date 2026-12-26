# Diagrams

One architecture diagram by default. Add another only when it answers a
different question. All numbers here are examples. For `{perf}`, start from
its [scenario](perf-scenarios.md), which has the diagram ready.

**Contents:** [Which ones](#which-ones) · [Architecture](#architecture) · [Order and waiting](#order-and-waiting) · [Rules](#rules)

## Which ones

| What changed | Draw |
| --- | --- |
| any `{perf}` or `{feat}` | [architecture](#architecture) |
| fewer round trips, or less waiting | and [order](#order-and-waiting) |
| less disk, or a new format | and stored data ([scenario 6](perf-scenarios.md#6-less-disk)) |
| less memory, or a new buffer | and memory ([scenario 5](perf-scenarios.md#5-less-memory)) |
| `{correctness}`, where two things clash | [order](#order-and-waiting), showing the moment it goes wrong |
| `{refactor}` | architecture, or the file layout |
| `{change}` | none; the output before and after. Architecture when parts move |
| `{docs}`, `{setting}`, a one-line fix | none |

## Architecture

Where the change sits: the whole path, what changed, and a count on each
arrow. For `{perf}`, use the measured [counts](mini-bench.md#counts).

```text
Reading 1,000 small files          * changed   + new   - removed

BEFORE
             1,000 reads         1,000 reads        1,000 trips
 +---------+             +-------+           +--------+           +-------+
 | program | ----------> | mount | --------> | daemon | ========> | Store |
 +---------+             +-------+           +--------+           +-------+

AFTER
             1,000 reads         1,000 reads           10 trips
 +---------+             +-------+           +--------+           +-------+
 | program | ----------> | mount | --------> | daemon*| ========> | Store |
 +---------+             +-------+           +---+----+           +-------+
                                                 |
                                         +-------+--------+
                                         | + next 100     |
                                         |   files        |
                                         |   8 MB at most |
                                         +----------------+

---> same machine      ===> network or database
```

## Order and waiting

```text
BEFORE   daemon  [ask 1]      [ask 2]      [ask 3]
         Store          [find]       [find]       [find]
         time    0 ---------------------------------------> 60 ms

AFTER    daemon  [ask 1-3]
         Store            [find 1-3]
         time    0 -------------------> 25 ms
```

For a bug, mark the moment it goes wrong:

```text
writer A   [read v1]             [write v2]
writer B             [read v1]              [write v3]
                                                ^
                                                A's change is lost here
```

## Rules

1. **Before and after use the same boxes in the same places,** so the
   difference stands out.
2. **Mark the change** with `*`, `+` or `-`.
3. **Put a number on each arrow that matters:** calls, trips or MB. It
   matches the benchmark, or a count from the code.
4. **Show the limit of every new buffer, cache or queue.** One without a
   limit holds the change.
5. **Plain characters, at most 80 wide,** in a `text` block.
6. **A one-line title** says what the diagram shows. More than three
   diagrams usually means the pull request should be split.
