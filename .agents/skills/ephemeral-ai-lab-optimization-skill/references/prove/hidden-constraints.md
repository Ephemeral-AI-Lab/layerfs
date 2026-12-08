# Hidden constraints: speed that comes from a smaller problem

Use this when a design, diff or benchmark looks very fast and you need to know
whether it solved the problem or quietly made the problem smaller.

**In short**

- Ask what happens past every number in the design. If the answer is refuse,
  kill, truncate or drop, the number is a cap, and part of the speed is the cap.
- Keep the window, drop the total. Memory may bound what is resident at once;
  it must never bound how much work a user can do.
- Run at 10× the benchmark size, past every constant, cold, concurrent and on
  data nobody tuned for. Report the fitted and unfitted numbers side by side.
- A route that is fast because the caller says what changed is not a faster
  ordinary route. Judge the route everyone else uses.
- Raising the constant is not a fix. It moves the refusal to the next container.
- A cap is worse than slowness: a slow call finishes, a capped call loses work.
- Removing a cap must keep memory and disk bounded. Check both after the fix.

## Artificial constraint or legitimate bound

An **artificial constraint** is a fixed count, size, depth, time or input shape
past which the code refuses, kills, truncates or drops work, or is simply no
longer correct, where the number does not come from a physical resource, a
platform or file-format limit, or an admission the user chose. It usually lives
in a resident container (array, table, budget, frame) sized so the benchmark fits.

A **legitimate bound** limits one step, not the job. Past it, the work goes on.

| Past the number | Artificial constraint | Legitimate bound |
| --- | --- | --- |
| Behaviour | Refuses, kills, truncates, drops, or is wrong | Next page, next batch, spill to disk, wait (backpressure) |
| Total work accepted | Bounded by the constant | Bounded by real disk, memory in use, platform or format limits |
| Error | Generic `Capacity`/`Busy`/`ENOSPC`, or none (silent drop) | A real `ENOSPC` on a full disk, a format error, or a named refusal the caller configured |
| Where the number comes from | A benchmark cell, a round power of two, "enough for now" | Page size, kernel or format limit, a measured per-window resource bound, the user's setting |
| Example | 128 changed files per Workspace generation, then `Capacity` | A 128-entry directory listing page that continues with a cookie |

Two edge cases. A fixed admission count the caller cannot change (a waiter
queue of 1,024) counts as artificial: the user never chose it. Test ceilings
and benchmark budgets are measurement gates, not product limits; they never
belong in product code as kill timers.

## Kinds of constraint-specialized speed

LayerFS terms: a **Workspace** is a mounted writable view for one call; a
**Commit** saves its changes into the **Store**, the one database holding
committed history; an **overlay** is a Workspace's private SQLite file of changes.

### 1. Total count or size caps

- **Signal:** a `MAX_*` or `*_LIMIT` constant whose enforcement returns
  `Capacity`, `TooLarge` or `ENOSPC`; the benchmark's largest cell sits just under it.
- **Do:** move the state to indexed rows on disk and read it through bounded cursors.
- **Why it works:** admission stops depending on N (changed files, edits,
  Commits); each step touches O(window), total work grows with N, nothing refuses.
- **Costs and limits:** disk rows and indexes instead of RAM; a real full disk still fails.
- **Example:** an edit budget refused the 4,097th edit to one file, even when
  10,000 one-byte rewrites left a tiny final change. With the counter removed,
  10,000 edits were accepted (measured) ([#116](https://github.com/Ephemeral-AI-Lab/layerfs/issues/116)).
- **Don't:** count a proxy (edits, writes) and call it a resource.

### 2. Resident containers sized for the benchmark

- **Signal:** an in-memory table, budget or arena that holds "all changed X";
  one budget shared by every user; a fix that frees a little budget so a row passes.
- **Do:** keep a bounded resident window over backed state; size it per window,
  never per job.
- **Why it works:** RAM goes from O(N) to O(window), so concurrent users stop
  competing for one fixed pool.
- **Costs and limits:** the window must evict without losing live state or refusing work.
- **Example:** one 8 MiB budget served all Workspaces. An 8,192-write cell
  charged 9,045,803 B against 8,388,608 B and passed only after a two-line fix
  (measured); 10,240 writes still failed ([#276](https://github.com/Ephemeral-AI-Lab/layerfs/issues/276)).
- **Don't:** swap one total cap for a different resident container
  ([optimization guide §4.1](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/general/optimization-guide.md)).

### 3. One message or frame that must hold the whole result

- **Signal:** a request, reply or upload sized up front to carry everything.
- **Do:** stream the result through a fixed frame that carries a page, never the whole.
- **Why it works:** the frame stays constant while the result grows. **Costs:**
  more messages and round trips; batch them, do not grow the frame.
- **Example:** a whole Commit had to fit one 32 KiB metadata request; another
  route sized a 256 MiB prepared upload up front. Both were retired for a
  streamed save of the final file state ([#252](https://github.com/Ephemeral-AI-Lab/layerfs/issues/252)).

### 4. Timers on user work

- **Signal:** a deadline that kills a command, or a queue wait that fails `Busy`.
- **Do:** let user work run as long as the user wants; queue correct work
  without a deadline. Cancellation belongs to the caller.
- **Why it works:** a long install is correct work; killing it wastes it and
  leaves a half-written result. **Costs:** a stuck call waits for a cancel.
- **Example:** a 30 s whole-command deadline killed installs and builds; the
  owner ruled "Elapsed wall time alone must not kill it"
  ([#249](https://github.com/Ephemeral-AI-Lab/layerfs/issues/249)). A 2 s
  writer-admission window returned `Busy` to Commits queued behind large ones;
  writers now queue first-in first-out with no deadline.
- **Don't:** inflate a timeout so an input-proportional algorithm finishes
  ([benchmark rules §11](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/general/benchmark_rules.md)).

### 5. Silent truncation and dropped flags

- **Signal:** "keep the first N"; a `truncated` flag that is ignored or dropped.
- **Do:** spill past the window and page the rest back; never drop data.
- **Why it works:** memory stays at one window; output size is limited by disk only.
- **Costs and limits:** spill bytes on disk; reuse one page buffer or memory grows again.
- **Example:** command output kept the first 1 MiB per stream and dropped the
  rest, cutting a test report. The fix spills to a temp file and pages back
  through one reused 1 MiB buffer; the report arrived whole at 1,185,213 B
  (measured). Its first version returned a new buffer per page and left the
  client 126.5 MiB larger after 64 MiB per stream (measured).
- **Don't:** treat a silent drop as a size limit. It is data loss.

### 6. Default quotas nobody set

- **Signal:** a "reservation" or "default quota" that refuses with free disk.
- **Do:** drop the default; keep a quota only when the user sets it, and report it.
- **Costs and limits:** a runaway job can now fill the real disk; that failure is honest.
- **Example:** a 4 GiB file limit, a 4 GiB overlay quota and 1 GiB backing
  were removed for the file format's own maximum and explicit, reported quotas.

### 7. Benchmark-shaped structures and special cases

- **Signal:** a compact form that lands the benchmark just under a budget;
  constants tuned to the cells; a branch on input content the benchmark happens
  to use (all-zero data); any code that recognizes the workload.
- **Do:** use generic mechanisms; product code never branches on scenario IDs
  ([benchmark rules §1](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/general/benchmark_rules.md)). If a
  rule is exact but helps one data shape, report both shapes.
- **Why it works:** an unfitted case shows the mechanism's real effect.
- **Example:** a 64-byte compact descriptor let the 32,000-file case fit
  2,048,000 of a 2,097,152-byte budget (measured): the workload was made to fit
  the cap. An audit flagged storing all-zero data as absence: it would put
  `dd if=/dev/zero` cells under target while incompressible data stayed near
  100 ms. "Report both numbers or it is fitting."

### 8. Valid only warm, only serial, only small

- **Signal:** every sample warm; a thread or loop count cut and tested on
  serial runs; no case past one size.
- **Do:** run cold, concurrent and large next to the original case. State the
  cache class beside every time quoted.
- **Example:** a change cut receive loops per mount from 2 to 1; the audit
  marked it "validated on serial commands only" and the change most exposed to
  having been tuned to the cells. See [honest-measurement.md](honest-measurement.md)
  for warm-cache credit.

### 9. Special routes fast because the caller hands over the answer

- **Signal:** a dedicated API, ioctl or tool call that says what changed,
  beside an ordinary route (plain writes) that must discover it.
- **Do:** make the ordinary route cheap; measure the operation users run
  ([benchmark rules §2](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/general/benchmark_rules.md)).
- **Why it works:** a generic route helps every program, not one client.
- **Example:** an SDK range-edit call made large-file edits cost O(edit) only
  because the caller gave the byte range. The owner rejected it as non-generic
  ("the sdk of range edit is not acceptable"); ordinary writes were made to
  stream the final state instead ([#252](https://github.com/Ephemeral-AI-Lab/layerfs/issues/252)).

### 10. Bounded heap while spool or page cache grows

- **Signal:** a flat heap figure offered while disk spool, temp files or page
  cache grow with input; throughput near memory bandwidth on a storage path.
- **Do:** measure every resident layer (anonymous, file cache, spool) and bound
  the one that grows.
- **Example:** a 500 MiB payload read back in 0.026 s (19 GB/s, measured)
  because the workload's own writes were still in page cache; about 500 MiB of
  the sandbox's memory was that payload. A bounded window cut residency to
  ≤ 2.6 MiB, and the Commit then honestly missed its time limit
  ([measurement policy §5](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/general/agent-measurement-policy.md)).

### 11. Raising the constant as the fix

- **Signal:** a diff that changes 128 to 256, or 4,096 to 65,536.
- **Do:** find every container on the path and remove the total from all of them.
- **Example:** lifting the 128-file frontier hit a 256-entry node table, then
  a 1,024-entry directory cookie table at 1,022 entries listed (measured)
  ([#256](https://github.com/Ephemeral-AI-Lab/layerfs/issues/256)).

## The headline story: 128 changed files per generation

In September 2026, LayerFS kept each Workspace generation's changes in small
in-memory structures and admitted them by count: at most 128 changed files and
128 changed names, and the whole Commit had to fit one 32 KiB message
(`e95c90d757`). Around it sat a 256-entry node table, 128 open handles and one
8 MiB budget for all Workspaces.

It looked fast for a real reason: every mutation touched a tiny resident
structure and every Commit was one bounded message. The benchmark cells sat
under the numbers, so the speed was real *inside the cap*. Users met the cap at
once. A package refresh failed with `create 127: Capacity` ([#256](https://github.com/Ephemeral-AI-Lab/layerfs/issues/256)). A
10,240-write case was refused `Capacity` *after* its Commit had already been
published upstream ([#276](https://github.com/Ephemeral-AI-Lab/layerfs/issues/276)).
Ordinary shells, not the benchmark, caught it. Raising the constant moved the
refusal downstream (128 → 256 → 1,024).

The owner ruled on 2026-10-03: "No capacity ceiling on accumulated changes"
([ruling](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/301/README.md)),
and the rule entered the repository guide in `c9861bc878`. The replacement
stores changes as SQLite rows and indexes, later one overlay database per
Workspace ([#321](https://github.com/Ephemeral-AI-Lab/layerfs/issues/321)).
State is rows on disk; memory is a window. A count of changed things is never
an admission criterion.

The owner's summary on 2026-10-09: "in the past some agents used warm cache,
hard coded specialized datastructure, metadata or throughput limitation but
suit well to pass the benchmark. we must avoid those."

**Other caps found and removed** (counts are source constants unless marked):

| Cap | What a user saw | Replaced by |
| --- | --- | --- |
| 4,096 edits per file; 2 MiB piece budget | Edit 4,097 refused; 32,000-file case fit only after compaction | Counter removed; pending state spilled ([#116](https://github.com/Ephemeral-AI-Lab/layerfs/issues/116)) |
| 1,024 pieces, 256 intervals, 8 MiB per file at Commit | 4,097 separated writes to one file could not Commit | Streamed final file state ([#248](https://github.com/Ephemeral-AI-Lab/layerfs/issues/248), [#252](https://github.com/Ephemeral-AI-Lab/layerfs/issues/252)) |
| 30 s whole-command deadline | Installs and builds killed mid-write | No automatic command timeout ([#249](https://github.com/Ephemeral-AI-Lab/layerfs/issues/249)) |
| 1 MiB output per stream | Test report silently cut | Spill and page, `truncated` always false |
| 4 GiB file, 4 GiB overlay quota, 1 GiB backing | `ENOSPC` with free disk | Format maximum; explicit quotas only |
| 4,096 Commits of lineage | Merge refused on long histories | Unbounded lineage walk ([#353](https://github.com/Ephemeral-AI-Lab/layerfs/issues/353)) |
| 262,144 merge paths; 65,536 resident entries | Large merge refused | Merge built on the disk-backed route ([#355](https://github.com/Ephemeral-AI-Lab/layerfs/issues/355)) |
| 2 s writer wait; 1,024 waiters | `Busy` / `Capacity` on correct queued Commits | First-in first-out queue, no deadline, no waiter cap |

The output cap and the last three rows surfaced when a real project history
was replayed, not in the benchmark. An audit of every bound-like constant and
refusal site then found 15 that refused work past a count, history length, depth
or time that was no resource limit (audit). Owner rule (2026-10-18): no
`Busy`/`Capacity` "on a wait or count that is not a resource limit".

## How to test for a hidden constraint

1. **Run 10× the benchmark size.** If the cell stops at 8,192, run 81,920. A
   real mechanism gets slower in proportion; a capped one refuses.
2. **Run past every constant.** For each `MAX_*`, run N+1 and 10N. Expect a
   next page, a spill or a wait, never an error.
3. **Run cold and concurrent.** Drop caches, run several users at once. A
   change validated on one warm serial client is unproven.
4. **Run unfitted data next to fitted.** Random bytes beside zeros, deep trees
   beside flat ones, long histories beside short ones. Report both numbers.
5. **Grep the source** for `MAX*`, `*_LIMIT`, `*_ROWS`, `WINDOW`, `*_DEPTH`,
   `*_WAIT`, and for sites returning `Capacity`, `ENOSPC`, `Busy`, `TooLarge` or
   setting `truncated`. Classify each: artificial, legitimate, or a threshold.
6. **Check where refusals land.** A refusal after work is published or
   finished is the worst kind; a silent drop is next.
7. **Ask the user's question:** what does someone doing more than the
   benchmark see? If the answer is an error, the speedup is not general.

## Replacing a constraint

- **Keep the window, drop the total.** Bound what is resident per step, not the steps.
- **Stream, spill, page, apply backpressure.** Results flow through a fixed
  frame; state past the window goes to indexed disk; readers page with a
  cursor; producers wait when the consumer is behind.
- **Give a fast path an exact fallback.** A fast path may have a cap if,
  past it, the work takes the exact general route. Count the fallbacks and
  report them; a fallback that changes results is a bug.
- **Keep memory bounded after the cap goes.** Measure RAM, spill bytes and
  page cache at 10× size. Removing a cap by growing a container in proportion
  to input is a new cap waiting for a bigger machine.
- **Name the trade-off.** Disk rows instead of RAM, more round trips instead of
  one big frame: those are costs on the six axes (speed, RAM, disk, cache, CPU,
  multithreading). Weigh them as in [macro-design.md](../improve/macro-design.md) and
  [micro-optimizations.md](../improve/micro-optimizations.md).

Caveats: measured numbers are one sample each; the 15-limit count audits one
source revision, and its remaining rows were not re-checked for this guide.

## Checklist

- [ ] Every constant on the path is classified: window, resource, format,
      user-chosen admission, or artificial. None refuses, kills or drops work.
- [ ] Ran at 10× the benchmark and past every constant; no new error appeared.
- [ ] Ran cold and concurrent, fitted and unfitted; cache class beside every time.
- [ ] No branch on scenario IDs or benchmark-shaped inputs; the measured route
      is the one ordinary users take.
- [ ] RAM, spill and page cache stay bounded at 10× size.
- [ ] Fast-path caps have exact, counted fallbacks; no timeout was raised.

## Sources

Rules:
- [Repository guide, "No artificial caps"](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/AGENTS.md)
- [Benchmark rules §1, §2, §11, §12](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/general/benchmark_rules.md)
- [Optimization guide §1, §4.1](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/general/optimization-guide.md)
- [Measurement policy §5](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/general/agent-measurement-policy.md)

Records (pinned):
- [Overlay limitation inventory](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/303/02-base-overlay.md)
- [Limits audit (15 artificial limits)](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/352/LIMITS_AUDIT.md)
- [Benchmark-fitting audit](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/307/HANDOFF-R7-BEAT-A2-20261009-2.md)
- [Owner's fitting warning](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/307/PROMPT-R7-NEXT-AGENT-20261009.md)
- [Output spill fix](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/352/fixes/056-exec-stdout-pages.md)
- [Writer queue without deadline](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/352/fixes/038-f040-untimed-writer-admission.md)
- [Overlay quota removal](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/307/S1-EXIT-AUDIT.md)
- [Range-edit ruling](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/316/LOCALIZED-EDIT-REQUIREMENTS.md)
- [Family 4 checkpoint (8 MiB budget)](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/286/FAMILY4-CHECKPOINT-20260930.md)

Issues (`layerfs/issues/N`): [#116](https://github.com/Ephemeral-AI-Lab/layerfs/issues/116), [#245](https://github.com/Ephemeral-AI-Lab/layerfs/issues/245), [#248](https://github.com/Ephemeral-AI-Lab/layerfs/issues/248), [#249](https://github.com/Ephemeral-AI-Lab/layerfs/issues/249), [#252](https://github.com/Ephemeral-AI-Lab/layerfs/issues/252),
[#256](https://github.com/Ephemeral-AI-Lab/layerfs/issues/256), [#276](https://github.com/Ephemeral-AI-Lab/layerfs/issues/276), [#321](https://github.com/Ephemeral-AI-Lab/layerfs/issues/321), [#353](https://github.com/Ephemeral-AI-Lab/layerfs/issues/353), [#355](https://github.com/Ephemeral-AI-Lab/layerfs/issues/355)

Related: [auditing-a-speedup.md](auditing-a-speedup.md), [honest-measurement.md](honest-measurement.md)
