# Hidden constraints: speed that comes from a smaller problem

Use this when a design, diff, or benchmark looks fast and you need to verify it solved the real problem rather than quietly narrowing it. **A cap is worse than slowness: a slow call finishes, a capped call loses work.**

## 1. Artificial constraint vs legitimate bound

An **artificial constraint** is a fixed count, size, depth, time, or input shape past which code refuses, kills, truncates, drops, or returns wrong answers — where the limit does not come from physical resources, platform/format maximums, or an explicit user-chosen admission. A **legitimate bound** limits one step; past it, work continues.

| Dimension | Artificial constraint | Legitimate bound |
| --- | --- | --- |
| **Past the number** | Refuses, kills, truncates, drops, or breaks | Next page, next batch, spill to disk, wait (backpressure), or exact slower route |
| **Total work** | Capped by constant | Bounded only by real disk, active memory, platform/format max, or user config |
| **Error** | `Capacity`/`Busy`/`ENOSPC` with free resources, or silent drop | Real `ENOSPC` on full disk, format error, or named user-configured refusal |
| **Origin** | Benchmark cell, power of two, "enough for now" | Page size, kernel/format limit, measured per-window budget, user setting |
| **Example** | 128 changed files per generation → `Capacity` | 128-entry directory listing page continuing via cookie |

Fixed waiter queues callers cannot change (e.g., 1,024 waiters) are artificial. Benchmark budgets and test ceilings are measurement gates, never product kill timers.

## 2. Eleven kinds of constraint-specialized speed

| # | Pattern | Signal | Fix | LayerFS example |
| --- | --- | --- | --- | --- |
| 1 | **Total count/size caps** | `MAX_*`/`*_LIMIT` returning `Capacity`/`TooLarge`/`ENOSPC` just above benchmark | Move state to indexed disk rows; stream via bounded cursors | 4,096-edit-per-file cap rejected edit 4,097 even on 1 B rewrites; removed (`#116`). 128-file generation frontier failed `create 127: Capacity` on package installs (`#256`, `#276`) → replaced by per-Workspace SQLite overlay (`#321`) |
| 2 | **Benchmark-sized resident containers** | In-memory table/budget holding "all changed X"; one shared pool | Bounded resident window over backed state, per window not per job | Shared 8 MiB budget across Workspaces failed at 10,240 writes (`#276`) |
| 3 | **Whole-result message/frame** | Request/reply/upload sized up front for everything | Stream through fixed-size page frames; batch frames, don't grow them | 32 KiB Commit metadata frame and 256 MiB prepared upload retired for streamed final state (`#252`) |
| 4 | **Timers on user work** | Automatic command deadline or timed writer queue (`Busy`) | No automatic command timeout; untimed FIFO queues; caller owns cancellation | 30 s command timer killed builds (`#249`); 2 s writer wait failed valid Commits `Busy` → untimed FIFO |
| 5 | **Silent truncation / dropped flags** | "Keep first N"; ignored `truncated` flag | Spill past window to temp file and page back via **one reused buffer** (never drop data) | 1 MiB stream cap cut test reports; spill+reused 1 MiB buffer delivered 1.18 MiB whole (first version allocated per page and leaked 126.5 MiB) |
| 6 | **Unrequested default quotas** | Default "reservation" refusing with free disk | Drop default; enforce only user-set quotas and report them | Removed default 4 GiB file/overlay and 1 GiB backing caps for format max + explicit quotas |
| 7 | **Benchmark-shaped structures / branches** | Compact form landing just under a budget; special case on all-zero data; workload recognition | Generic mechanisms; product code never branches on scenario IDs; report unfitted shapes beside fitted | 64 B descriptor made 32k files fit 2.048 / 2.097 MB; audit flagged all-zero shortcut (`dd if=/dev/zero` fast while random data stayed ~100 ms) |
| 8 | **Warm-only / serial-only / small-only** | All warm runs; concurrency/loop cut tested serially; 1 size | Run cold, concurrent, and 10× size beside original; state cache class | Receive loops 2 → 1 flagged "validated on serial commands only" |
| 9 | **Shortcut route told the answer** | Dedicated API/ioctl naming what changed while ordinary writes stay slow | Make ordinary generic route cheap; measure what real programs use | SDK range-edit API rejected ("not acceptable"); ordinary writes streamed final state instead (`#252`) |
| 10 | **Flat heap while spool/page cache grows** | Flat heap quoted while disk spool or page cache scales `O(N)` | Measure anonymous RAM, file cache, and spool; bound the growing layer | 500 MiB payload sat in page cache (19 GB/s); bounded spool cut residency to ≤ 2.6 MiB and exposed honest time miss |
| 11 | **Raising the constant** | Diff bumps 128→256 or 4,096→65,536 | Remove total caps from every container on the path | Lifting 128-file frontier just hit 256-node table, then 1,024-cookie table (`#256`) |

*Other caps LayerFS caught via real history replay (not benchmarks) and removed:* 1,024 pieces / 256 intervals / 8 MiB per file at Commit (`#248`, `#252`), 4,096-Commit lineage cap (`#353`), 262,144 merge paths / 65,536 resident entries (`#355`), and 15 artificial refusal sites across a codebase audit.

## 3. How to test for hidden constraints

1. **Run 10× the benchmark size** (8,192 → 81,920). A general mechanism scales; a capped one refuses.
2. **Run past every constant (`N + 1` and `10N`).** Expect next page, spill, or wait — never an error.
3. **Run cold and concurrent**, and **unfitted data beside fitted** (random bytes beside zeros, deep beside flat, long beside short histories); report both.
4. **Grep source** for `MAX*`, `*_LIMIT`, `*_ROWS`, `WINDOW`, `*_DEPTH`, `*_WAIT` and sites returning `Capacity`, `ENOSPC`, `Busy`, `TooLarge`, or setting `truncated`. Classify every hit as artificial, legitimate, or threshold.
5. **Check refusal timing:** refusing *after* publishing or doing irreversible work is worst; silent drop is next.

## 4. Replacing a constraint safely

- **Keep the window, drop the total:** stream through fixed frames, spill past window to indexed disk, page with cursors, apply backpressure.
- **Give fast paths an exact, counted fallback** to the general route (a fallback changing results is a bug).
- **Authoritative data is not a cache:** never enforce a memory bound by silently evicting data you cannot recompute; use owned disk spill or explicit pre-admission refusal ([experiences.md](experiences.md)).
- **Re-verify RAM, spill, and page cache at 10× size** so removing a cap doesn't introduce unbounded `O(N)` memory; weigh any new disk/round-trip cost on the six axes.
