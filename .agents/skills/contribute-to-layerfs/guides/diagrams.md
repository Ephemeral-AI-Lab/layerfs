# Diagrams

Every pull request but a `docs` one opens with a diagram, before and after, and
a table below it; a one-line change too. Add another only when it answers a
different question. All numbers here are examples.

**Contents:** [Which ones](#which-ones) · [A small change](#a-small-change) · [Architecture](#architecture) · [Order and waiting](#order-and-waiting) · [Rules](#rules)

## Which ones

| What changed | Draw |
| --- | --- |
| `fix` | [the path the call takes](#a-small-change), with a mark where it goes wrong; [order](#order-and-waiting) where two things clash |
| `feat` | [architecture](#architecture): where the new part sits |
| `change` | [what the user does and gets](#a-small-change), old and new; architecture when parts move |
| `perf` | its [scenario](perf-scenarios.md), which has the diagram ready |
| fewer round trips, or less waiting | also [order](#order-and-waiting) |
| less disk, or a new format | also stored data ([scenario 6](perf-scenarios.md#6-less-disk)) |
| less memory, or a new buffer | also memory ([scenario 5](perf-scenarios.md#5-less-memory)) |
| `refactor` | the file layout in a `diff` block, or architecture |
| `setting` | [the steps](#a-small-change) a contributor or a tool goes through |
| `docs` | none |

## A small change

One line for each side is enough: what starts it, what it passes, what comes
out. Mark where it goes wrong.

```text
fix: restoring an older backup
BEFORE  backup restore --> older file --> replaces the Store  <-- new work lost
AFTER   backup restore --> older file --> Conflict, nothing replaced
```

```text
change: unmount no longer asks about uncommitted work
BEFORE  unmount --> uncommitted work --> refused, or --discard, or --force
AFTER   unmount --> ends the mount, then its commands --> that work is lost
```

```text
setting: a skipped test counts
BEFORE  run the tests --> 3 skipped --> PASS               <-- nobody sees them
AFTER   run the tests --> 3 skipped --> INCOMPLETE, names all 3
```

## Architecture

Where the change sits: the whole path, what changed, and a count on each
arrow. For `perf`, use the measured [counts](mini-bench.md#counts).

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
BEFORE   writer A   [read v1]             [write v2]
         writer B             [read v1]              [write v3]
                                                         ^
                                                         A's change is lost here

AFTER    writer A   [read v1]             [write v2]
         writer B             [read v1]              [refused: read again]
```

## Rules

1. **It is true.** Every box and arrow is something in the code, and the
   reviewer follows them there.
2. **Before and after use the same boxes in the same places,** so the
   difference stands out.
3. **Mark the change** with `*`, `+` or `-`.
4. **Put a number on each arrow that matters:** calls, trips or MB. It
   matches the benchmark, or a count from the code.
5. **Show the limit of every new buffer, cache or queue.** One without a
   limit holds the change.
6. **Plain characters, at most 80 wide,** in a `text` block.
7. **A one-line title** says what the diagram shows. More than three
   diagrams usually means the pull request should be split.
