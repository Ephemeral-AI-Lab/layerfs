# Quarry v4 speed: where 2 h 56 min went

> **Status:** Research; informative and not a product contract. Computed
> on 2026-12-12 from the run's call log.

LayerFS's own calls took milliseconds. The wall time went to cargo
builds and test gates, which ran inside `workspace exec`. The one LayerFS
figure worth watching is `workspace commit` of large build directories.

Unless a row says otherwise, numbers come from the call trace (8,163
calls by the lead and its workers, 19:13:40 to 22:11:19 UTC), computed for
this record. Percentiles are nearest-rank over integer milliseconds. See
[Sources and method](README.md#sources-and-method).

## Run totals

| Measure | Value | Source |
| --- | --- | --- |
| Wall time | 2 h 56 min, 19:08 to 22:04:21 | LEDGER start, terminal pass end |
| Agent presence | 22.6 agent-hours | sum over the 11 callers of first call to end of last call |
| LayerFS calls | 8,163 (8,011 by 21:59:10) | trace (home-log snapshot) |
| Refused | 279, 3.4 % | trace |
| New Commits | 1,190: 1,117 source, 73 build | `commit list --detail` by caller |
| Branches | 104 source, 14 build | `branch list` |
| Publishes | 30 landed, 6 refused | trace |
| Tests at the end | 2,783 | terminal pass |

## Where the time went

| What | Calls | Time | Share of call time |
| --- | ---: | ---: | ---: |
| `workspace exec` (cargo build, test, clippy, corpus, acceptance) | 1,500 | 7.36 h | 97.7 % |
| `workspace commit` | 93 | 424 s (7.1 min) | 1.6 % |
| Every other LayerFS call | 6,570 | 0.05 h (about 3 min) | 0.7 % |
| **All calls** | **8,163** | **7.53 h** | 100 % |

The agents were present for 22.6 agent-hours and spent 7.5 of them waiting
on calls, 7.36 of those on cargo. The remaining 15 hours were the agents
reading, reasoning and writing between calls, which the call log does not
time. Calls ran in parallel: up to nine `workspace exec` calls at once
(20:42:52) and 2.5 on average over the run.

## Per family

| Family | Calls | Refused | p50 | p90 | p99 | Max |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| workspace | 3,401 | 141 | 20 ms | 6.5 s | 198 s | 515 s |
| file | 2,681 | 74 | 10 ms | 45 ms | 166 ms | 1.2 s |
| commit | 1,011 | 11 | 8 ms | 37 ms | 96 ms | 225 ms |
| branch | 956 | 50 | 5 ms | 48 ms | 175 ms | 685 ms |
| sandbox | 100 | 3 | 6 ms | 478 ms | 1.3 s | 8.8 s |
| machine, store, project, home | 14 | 0 | — | — | — | 6.1 s |
| **Everything but `workspace exec`** | 6,663 | 264 | **10 ms** | **57 ms** | 801 ms | 31.7 s |
| **… and but `workspace commit`** | 6,570 | 263 | **10 ms** | **52 ms** | **291 ms** | 8.8 s |

## Per call

| Call | Calls | Refused | p50 | p90 | p99 | Max |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `file read` | 990 | 48 | 6 ms | 28 ms | 93 ms | 142 ms |
| `file edit` | 548 | 8 | 15 ms | 70 ms | 187 ms | 712 ms |
| `file write` | 200 | 0 | 15 ms | 44 ms | 123 ms | 142 ms |
| `file apply` | 140 | 5 | 21 ms | 81 ms | 235 ms | 577 ms |
| `file grep` | 554 | 6 | 8 ms | 50 ms | 198 ms | 1.2 s |
| `branch get` | 588 | 6 | 4 ms | 20 ms | 95 ms | 137 ms |
| `branch fork` | 36 | 0 | 5 ms | 15 ms | 54 ms | 54 ms |
| `branch merge` | 221 | 38 | 32 ms | 118 ms | 413 ms | 685 ms |
| `branch publish` | 36 | 6 | 15 ms | 63 ms | 148 ms | 148 ms |
| `commit list` | 386 | 0 | 4 ms | 13 ms | 49 ms | 133 ms |
| `commit diff` | 573 | 9 | 13 ms | 46 ms | 119 ms | 225 ms |
| `workspace mount` | 683 | 10 | 13 ms | 56 ms | 159 ms | 261 ms |
| `workspace unmount` | 767 | 103 | 16 ms | 86 ms | 235 ms | 588 ms |
| `workspace status` | 186 | 12 | 16 ms | 435 ms | 1.4 s | 1.5 s |
| `workspace commit`, build output | 73 | — | **3.4 s** | **14.6 s** | 31.7 s | 31.7 s |
| `workspace commit`, other | 20 | — | 9 ms | 29 ms | — | — |
| `workspace exec` | 1,500 | 15 | 62 ms | 41.4 s | 270 s | 515 s |

- **Mount is cheap.** A mount binds the committed tree and copies nothing.
  The 478 source mounts (trees up to 6.9 MB) had a median of 13 ms and a
  p90 of 59 ms; the 195 build-output mounts (trees up to 1.25 GB) 11 ms
  and 52 ms.
- **`workspace commit` of build output** saves every changed file of a
  cargo `target/` tree of 0.25 to 1.25 GB, and that is the slow LayerFS
  call: p50 3.4 s, p90 14.6 s, the longest 31.7 s (wal's target at 21:30).
  It ran 73 times in the whole run, so it cost 7 minutes in total, but it
  is the figure to watch if builds grow. Its size comes from unpruned
  cargo output (see [Storage](storage.md#build-branches)).
- **`workspace exec`** has a median of 62 ms because most calls were quick
  shell steps (making a folder, reading a log). 124 calls ran over 60 s
  and 11 over 300 s; the longest was a 515 s sorter gate. Exit codes: 0 for
  1,371 calls, 1 for 90, 101 (a failing cargo test) for 20, and none for
  the 15 refused before they ran. The log redacts command arguments, so it
  cannot split the 7.36 hours into build, test and acceptance time.

## Refusals

| Calls | Call | Code (trace) | What it was |
| ---: | --- | --- | --- |
| 95 | `workspace unmount` | `NotMounted` | 90 of them from two workers' scripts that unmounted before mounting, all through the run |
| 46 | `file read` | `InvalidInput` | `--offset` without `--at`, wrong flag names; 38 from one worker |
| 37 | `branch merge` | `Conflict` | conflicts on hot shared files ([Workflow](workflow.md#conflicts-on-hot-shared-files)) |
| 19 | `workspace status`, `workspace exec` | `NotMounted` | a mount closed by a runtime swap |
| 14 | several | `NoSuchSandbox` | the Sandbox was being recreated by swap 4 |
| 10 | several | `Busy` | a command still running (unmount needed `workspace cancel`), or a swap in progress |
| 7 | `file edit` | `NoMatch` | the old text was not in the file |
| 7 | `commit diff` | `InvalidInput` | bad guard values, among them an empty Commit id |
| 6 | `branch publish` | `HeadMoved` | `main` moved since the head named (the home log says `Conflict`) |
| 38 | other | various | wrong paths and Branch names, one `Dirty` unmount, one `Exists` |

Nothing was retried automatically and nothing was forced. The refusal rate,
3.4 %, is higher than v3's 1.8 %; most of the difference is the two
workers' defensive unmounts and one worker's `file read` flags.

## Calls over time

Calls per 10 minutes, all v4 callers:

| 19:10 | 19:20 | 19:30 | 19:40 | 19:50 | 20:00 | 20:10 | 20:20 | 20:30 | 20:40 | 20:50 | 21:00 | 21:10 | 21:20 | 21:30 | 21:40 | 21:50 | 22:00 | 22:10 |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 26 | 529 | 585 | 666 | 640 | 411 | 874 | 594 | 677 | 553 | 512 | 434 | 587 | 396 | 178 | 236 | 243 | 19 | 3 |

The dip at 20:00 and the peak at 20:10 are runtime swap 3 and the
remounting after it. Calls fall after 21:30 as workers finish.

## The lead's numbers, checked

The lead's report used the home-log snapshot. Run on the same snapshot,
the script for this record gives the same counts and the same p50 and p90
for every family and call. Where figures differ:

| Figure | Lead's report | Computed here | Why |
| --- | --- | --- | --- |
| Calls | 8,011 | 8,163 | the trace also holds the terminal pass and cleanup, after the snapshot |
| Commits by v4 callers | ≈ 1,196 | **1,190** | the lead counted distinct Commit ids that write calls answered; 6 fast-forward merges answer a Commit that already existed. A third count, 925 in the lab file `logs/commit-counts.txt`, joins each Branch's `commit list`, which lists a Branch's Commits only back to where it last took `main`; it misses 265 Commits reachable through merge parents |
| `workspace exec` | ≈ 7.3 h, ≈ 1,500 calls | 7.36 h, 1,500 calls | 7.27 h and 1,499 calls in the snapshot; the terminal pass adds one |
| `workspace commit` p90 | 14.2 s | 14.2 s over all 93; 14.6 s over the 73 of build output | |
| 97 `workspace unmount` NotFound | "mostly cleanup scripts after runtime swap 4" | 95 `NotMounted`, 90 from two workers, spread over the whole run; 8 between 21:07 and 21:20 | defensive unmounts, not swap 4 |
| v3 refused | 79 (v3's report) | 69 in v3's home log | v3's figure could not be reproduced from its log |

## Compared with Quarry v3

The same script on v3's home log (4,420 calls, 2026-12-11) and on v4's
home-log snapshot (8,011 calls):

| Call | v3 calls | v3 p50 | v3 p90 | v3 p99 | v4 calls | v4 p50 | v4 p90 | v4 p99 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `file read` | 469 | 6 ms | 11 ms | 26 ms | 990 | 6 ms | 28 ms | 93 ms |
| `file edit` | 221 | 14 ms | 33 ms | 123 ms | 548 | 15 ms | 70 ms | 187 ms |
| `file write` | 118 | 14 ms | 29 ms | 94 ms | 200 | 15 ms | 44 ms | 123 ms |
| `file grep` | 376 | 7 ms | 20 ms | 58 ms | 554 | 8 ms | 50 ms | 198 ms |
| `branch merge` | 131 | 18 ms | 30 ms | 74 ms | 221 | 32 ms | 118 ms | 413 ms |
| `branch publish` | 32 | 12 ms | 29 ms | 126 ms | 36 | 15 ms | 63 ms | 148 ms |
| `branch fork` | 20 | 8 ms | 11 ms | 19 ms | 36 | 5 ms | 15 ms | 54 ms |
| `commit list` | 198 | 4 ms | 9 ms | 53 ms | 260 | 4 ms | 20 ms | 62 ms |
| `commit diff` | 138 | 9 ms | 18 ms | 43 ms | 571 | 13 ms | 45 ms | 119 ms |
| `workspace mount` | 611 | 11 ms | 21 ms | 81 ms | 683 | 13 ms | 56 ms | 159 ms |
| `workspace unmount` | 607 | 9 ms | 33 ms | 113 ms | 765 | 16 ms | 86 ms | 235 ms |
| `workspace commit`, build output | 160 | 134 ms | 1.2 s | 2.1 s | 73 | 3.4 s | 14.6 s | 31.7 s |
| `workspace exec` | 488 | 528 ms | 16.9 s | 64.9 s | 1,499 | 62 ms | 41.4 s | 270 s |
| Everything but `exec` | 3,932 | 8 ms | 28 ms | 603 ms | 6,512 | 10 ms | 58 ms | 801 ms |
| `exec` total | | | | 0.79 h | | | | 7.27 h |

Medians barely moved; tails grew. The runs are not strictly comparable:

- **Load.** v4 had 11 agents against v3's 7, on the same 14-CPU machine,
  with up to nine cargo commands at once.
- **Size.** The Store grew from 0.74 GB to 4.78 GB during v4; the source
  tree doubled to 6.9 MB; v4's build directories reached 1.25 GB against
  v3's 0.23 to 0.32 GB, which is most of the `workspace commit` change.
- **Work.** v4's gates ran up to about 2,400 tests plus the v3 and v4
  acceptance checks; v3's ran up to 359 tests. That is most of the 9×
  growth in `exec` time.
- **Builds.** Each run used several LayerFS builds: v4 began on
  `2f64a73aa7` and went through runtime swaps 3 and 4.

## Compared with Quarry v2

Quarry v2 (2026-11-13) built the same scope in one run with DeepSeek agents
through dsh-layerfs. Its figures come from the v3 and v4 reports.

| | v2 | v3 | v4 | v3 + v4 |
| --- | ---: | ---: | ---: | ---: |
| Wall time | 13 h 22 min | 2 h 49 min | 2 h 56 min | **5 h 45 min** (43 % of v2) |
| Commits, as each report counted | 4,330 | 568 | ≈ 1,196 | ≈ 1,764 |
| Commits in the Store, by caller (computed) | — | 648 | 1,190 | 1,838 |
| Tests at the end | 1,567 | 359 | 2,783 | **2,783** (1.78× v2) |
| LayerFS calls | 59,331 | 4,420 | 8,011 | 12,431 |
| Refused | 1.2 % | 1.8 % | 3.5 % | |
| `branch merge` p50 | 287 ms | 18 ms | 32 ms | |

The Commit counts are not strictly comparable. v2's and v3's reports
counted Commits in first-parent lists; v4's counts every new Commit,
merges included. Counted the same way from the Store, v3 made 648 Commits
(495 source, 153 build), not 568. The model, harness, front end (MCP tools
against the CLI) and LayerFS version all differ between v2 and the later
runs.
