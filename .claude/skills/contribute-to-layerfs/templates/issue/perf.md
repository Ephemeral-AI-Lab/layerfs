### What goes wrong

<One or two sentences: the action, and what it costs.>

### Case

- **Runs:** <the command or action>, with <the data it needs>
- **Goal:** <time_ms, cpu_ms, peak_memory_mb, idle_memory_mb or disk_kb>, from <now> to <target>
- **Sizes:** <small> and <at least 10 times larger>
- **Opposite case:** <where a fix might make things worse>
- **Expected price:** <RAM, CPU, speed or disk it may cost, or none>

### Shown on main

| Size | Time | CPU | Peak memory | Idle memory | Disk added |
| --- | ---: | ---: | ---: | ---: | ---: |
| <small> | | | | | |
| <large> | | | | | |

### Counts on main

<Only the ones on the path; see guides/mini-bench.md#counts.>

| Size | Kernel requests | Round trips | SQL statements |
| --- | ---: | ---: | ---: |
| <small> | | | |
| <large> | | | |

### Evidence

<Paste evidence.md here, whole and unchanged.>

### Proposal: before and after

<One sentence with a count: which step does how much of what, and why.>

<Your scenario's diagram, from guides/perf-scenarios.md: BEFORE with the counts
on main, AFTER with the ones you expect.>

Growth today: O(<…>), where <what each letter means>.

### AI use

<Harness, model and what it did; or: None.>

Proposed labels: <priority>, perf, <topics>
