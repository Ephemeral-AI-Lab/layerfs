## Result

<What is measured>: **<main> → <change> (<percent>)**.
Paid with: <what got worse and by how much, or nothing measured got worse>.

## Why it was slow

<One sentence with a count: which step did how much of what, and why.>

## Architecture

<Copy the diagram of your scenario from guides/perf-scenarios.md and put your
measured counts in. This one is the default. Add a second only when it answers
another question.>

```text
<what runs, and how many>

BEFORE
 +---------+  <count> +---------+  <count> +---------+  <count> +---------+
 | program | -------> | kernel  | -------> | daemon  | =======> | Store   |
 +---------+   calls  +---------+ requests +---------+   trips  +---------+

AFTER
 +---------+  <count> +---------+  <count> +---------+  <count> +---------+
 | program | -------> | kernel  | -------> | daemon* | =======> | Store   |
 +---------+   calls  +---------+ requests +---------+   trips  +---------+
                                                |
                                 +-----------------------------+
                                 | <what changed, its limit>   |
                                 +-----------------------------+

* changed   + new   - removed       ---> same machine   ===> network or disk
```

| | Before | After |
| --- | --- | --- |
| Time | O(<…>) | O(<…>) |
| Memory | O(<…>) | O(<…>) |
| Disk | O(<…>) | O(<…>) |

<What each letter means.>

## Benchmark

<Paste the table your script prints. Each cell is main → change.>

| <case> | Time, ms | CPU, ms | Peak memory, MB | Idle memory, MB | Disk added, KB |
| --- | ---: | ---: | ---: | ---: | ---: |
| large: <n> | **<a → b (percent)>** | <a → b> | <a → b> | <a → b> | <a → b> |
| small: <n> | | | | | |
| opposite: <n> | | | | | |

**Noise,** `main` against itself: <the largest difference of each number>.

`python3 perf/<repo>-<n>/<case>.py <main> <change>` · <FUSE on Docker, NFS on a Mac, or no mount> · <SQLite or PostgreSQL> · 3 pairs, median · same results: <yes> · took <n> s

### Counts

<Paste the second table your script prints. Name the kernel requests that changed, by type.>

| Count | Small | Large | For each <item> |
| --- | ---: | ---: | ---: |
| kernel_requests | <a → b> | <a → b> | <a → b> |

<First read or repeated read. Name any count that rose, and why.>

**Growth, <k> times more <what>:** main <x> times, this change <y> times.

## The trade

<Every price, also a small one; see guides/trade-offs.md. If there is none, write
"Nothing measured got worse" and delete the table.>

| Gains | Pays with | Who pays, and when | Fixed limit |
| --- | --- | --- | --- |
| <time -55%> | <+8 MB peak RAM> | <only a call that reads ahead> | <8 MB for each Workspace> |

- **With 4 Workspaces at once:** <the gain and the price, or "not measured" and why it cannot matter>
- **Smaller price tried:** <sizes and results, or why there is none>
- **Threads, caches and stored format:** <changed or not>
