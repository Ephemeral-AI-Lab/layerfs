# PostgreSQL store/project verify (#388, #299)

Reproduces the frozen comparison between `main` (`325c8815a31d51`) and
`gh-388-pg-store-verify` (`12dc3d8c56819f` for the 3-pair cold benchmark in
`result.json`; post-review delta re-verified on `12c5e72802517e` below) across
two PostgreSQL 17 Stores **13.3x apart** in pack bytes:

- `bench_small`: 1,898 packs, 46.6 MiB packs (`48,858,086` bytes), 6,970 objects (2 projects: `src`, `bld`).
- `bench_large`: 2,789 packs, 621.1 MiB packs (`651,251,702` bytes), 39,370 objects (1 project: `big`, 665 MB canonical, 686 MB relation bytes).

## Key results (`12dc3d8c56819f`, cold PostgreSQL restart before each arm, 3 alternating pairs, median)

| Case | Wall time (0 ms) | CPU | Peak RSS | Threads | PG conns | Round trips | `locate_diag` | `pack_single` | Server MB (10^6 B) | Cand (+10 ms RTT) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `store_verify_small` | 38,960 -> 4,105 ms (9.5x) | 39.7 -> 17.4 s | 85.6 -> 160.5 MB | 7 -> 25 | 4 -> 5 | 20,931 -> 323 (64.8x) | 3,648 -> 13 (281x) | 15,149 -> 2 (7,575x) | 716.8 -> 63.1 | 6,866 ms |
| `project_bld_small` | 4,490 -> 1,244 ms (3.6x) | 2.34 -> 1.17 s | 100.7 -> 166.8 MB | 7 -> 16 | 4 -> 5 | 15,765 -> 340 (46.4x) | 11,524 -> 56 (206x) | 3,389 -> 3 (1,130x) | 549.8 -> 46.7 | 5,836 ms |
| `project_src_small` | 2,761 -> 849 ms (3.3x) | 1.23 -> 0.71 s | 46.7 -> 60.6 MB | 7 -> 16 | 4 -> 5 | 12,624 -> 375 (33.7x) | 9,459 -> 75 (126x) | 2,508 -> 10 (251x) | 49.3 -> 4.0 | 4,735 ms |
| `store_verify_large` | 6,439 -> 2,268 ms (2.8x) | 6.43 -> 5.29 s | 105.1 -> 270.9 MB | 7 -> 24 | 4 -> 5 | 8,017 -> 630 (12.7x) | 3,807 -> 130 (29.3x) | 3,552 -> 140 (25.4x) | 1,505.1 -> 825.0 | 6,359 ms |
| `project_big_large` | 17,614 -> 5,707 ms (3.1x) | 18.56 -> 9.04 s | 123.6 -> 258.0 MB | 7 -> 16 | 4 -> 5 | 55,070 -> 607 (90.7x) | 46,676 -> 103 (453x) | 6,977 -> 111 (62.9x) | 6,622.9 -> 1,335.1 | 7,786 ms |

- **Units:** Pack sizes and throughput rates use binary `MiB` / `MiB/s` (`2^20` bytes); the `Server MB` column reports decimal MB (`10^6` bytes).
- **Floors (recorded verbatim in `result.json`):**
  - `bench_small`: server MD5 `147.8 MiB/s` (`315.2 ms`, PG CPU `229.8 ms`); same-client binary sequential raw read `589.3 MiB/s` pack / `591.1 MiB/s` wire (`79.1 ms`); text-hex `265.5 MiB/s` pack / `532.0 MiB/s` wire (`175.5 ms`).
  - `bench_large`: server MD5 `242.7 MiB/s` (`2,558.7 ms`, PG CPU `2,505.2 ms`); same-client binary sequential raw read `705.2 MiB/s` pack / `705.5 MiB/s` wire (`880.7 ms`); text-hex `315.3 MiB/s` pack / `630.7 MiB/s` wire (`1,969.8 ms`).
- **Throughput vs floors (`bench_large`):** End-to-end `store verify` median in `result.json` (`2,267.8 ms`, incl. physical, structural, inventory, auxiliary, and 26-root history qualification) reaches **273.9 MiB/s** (`38.8%` of binary raw sequential read, `86.9%` of text-hex pack rate). On the post-review `12c5e72802517e` spot-check, steady-state `content` `--progress` samples reached **571.4 MiB/s** (`599,131,540 bytes/s`, `81.0%` of binary raw sequential read) and **478.1-504.5 MiB/s** at final content completion (`67.8%-71.5%` of binary raw sequential read); unproxied end-to-end `store_verify_large` ran in `1,829.0 ms` (`339.6 MiB/s`, `48.2%` of binary raw sequential read).
- **Disk / scratch files:** `disk_added_kb` is `0` measured at process exit because temporary files are unlinked on close. During execution, up to `cpu_count` (`cores.clamp(2, 8)`) per-worker temporary SQLite scratch databases exist in `TMPDIR` (vs `1` on `main`), all deleted on close.
- **Cancellation (`SIGINT` at +10 ms RTT on `bench_large`):** `43.01 ms` on `12dc3d8c56819f` (`149.72 ms` on `12c5e72802517e`), `0` leftover backends, `0` leftover temp files, partial JSON `status: not_checked`, `content: not_checked (cancelled)`.
- **Post-review delta verification (`12c5e72802517e`, single-run spot-check):**
  - `postgresql_diagnostic` against PG 17 (`LAYERFS_TEST_EXPECT_AMCHECK=1`): **47 passed, 0 failed, 0 ignored** (`5.60 s`).
  - Proxied wire counts (`bench_small` / `bench_large`): `store_verify_small` `316` RT / `54.41 MB` / `14` loc / `2` ps / `13` pb / `27` ib; `project_bld_small` `340` RT / `46.73 MB` / `56` loc / `3` ps / `42` pb / `87` ib; `project_src_small` `394` RT / `4.00 MB` / `85` loc / `18` ps / `52` pb / `76` ib; `store_verify_large` `720` RT / `788.99 MB` / `169` loc / `197` ps / `107` pb / `15` ib; `project_big_large` `573` RT / `1,336.58 MB` / `86` loc / `86` ps / `237` pb / `30` ib. (Minor variance between `12dc3d8c` and `12c5e728` reflects concurrent reader scheduling across the 4 PG connections.)
  - Damaged-Store parity (8 cases x 3 scopes = 24 checks on `bench_small`): **21/24 exact byte-for-byte JSON**, **1/24 `PASS_SET_ORDER`** (`missing_pack_row/project:src`, `11/11`), **2/24** (`flipped_pack_byte/project:src` `1,254/1,254` and `project:bld` `1,273/1,273`) matching exit code, status, scanned counts, layer verdicts, and total `problems_count`, with the 64-entry JSON report cap surfacing the first 64 problems in `pack` order (`ORDER BY pack, id`) rather than `id` order.
- **Limitations:** A 50 GB pack Store was not run on this shared container host (`NOT_RUN`); scaling projections from `621.1 MiB` are reported transparently in the PR body. A/A wall-time noise reached `6.05%-32.0%` on the shared host while all single-threaded query counts on `main` are deterministic.
