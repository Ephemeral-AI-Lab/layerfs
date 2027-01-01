# layerfs-project#549 Benchmark

Reproducible real-machine Linux FUSE and PostgreSQL 17 (`10 ms` RTT via `tc netem`)
benchmark comparing matched GLIBC 2.36 release bundles (`layerfs 2.0.2`).

## Provenance

- **Mount search, SDK search, and 4-Workspace RSS** (`mount_*`, `sdk_*`, `rss_4ws`, plus archived `round1_*` rows):
  - `main`: `eefd62769d982741be0b8502a466c1b5ff56d0d6` (`dirty: false`)
  - `track-a`: `1261fac795250bf1c0977b3f45f5ff57139f8150` (`dirty: false`)
  - `full-549`: `1259a81b66063d73649e7a7e0b7a603493406f97` (`dirty: false`)
- **Refreshed 1,000-file non-regression, 3-pair alternating Commit, and noise check** (`non_regression`, `commits`, `noise_main_vs_main`):
  - `main`: `eedd7b5e8634e574f1903ff96b9a48ad372d737d` (`layerfs` `94b9d7b0...`, `layerfs-daemon` `235926fd...`)
  - `full-549`: LayerFS Branch `gh-549-nfs-cleanup` at `12623bd3a277ffddf3480d893e7bcfa5f8f4e137b247cd196bf4581d4dfecb9e4e` merged onto `eedd7b5e86` (`layerfs` `0d6a7ba6...`, `layerfs-daemon` `7a98423b...`)
  - Shared-host context: Round 2 ran under multi-tenant host load (`load average ~33-37` from external compute jobs and a concurrent build); zero rows were dropped or resampled, and Round 1 quiet-host rows are preserved under `round1_non_regression_512files` and `round1_commits_non_alternating`.

## Fixtures and assumptions

- Two sizes (`10x` ladder): `small = 4,332` files (with `.git`), `large = 43,324` files (~135 MiB, > 8x 16 MiB `DecodedPages`).
- Kernel cache TTL kept at `60 s`; `s1` (cold), `s2`/`s3` (`< 60 s`), and `s4` (`> 70 s`, pair 0 on `small` and SQLite `large`).
- 3 alternating pairs for mount search (1 pair for PG `large`), SDK search, `non_regression` (`read_1000_files` walks full mount: `1,000` files, `4,097,572 B`), and `commits` (`20` sequential rounds/pair for `ordinary` and `contended_80_nice19`); 2 alternating pairs for `noise_main_vs_main`; 1 run for 4-Workspace RSS.
- SHA-256 output parity checked across every build, tool, store, size, and scan (0 mismatches).
- Host OS page cache is not globally dropped across arms; each arm uses a fresh throwaway home, fresh daemon process, and fresh mount.

## Running

```bash
python3 perf/layerfs-project-549/bench_549.py --mode prepare --main-bin <main-layerfs>
RG_BIN=<rg> PG_HOST=<host> PG_PORT=5432 PG_USER=<user> PG_PASS=<pass> PG_CONTAINER=<container> VETH_IFACE=<iface> \
  python3 perf/layerfs-project-549/bench_549.py --mode all --pairs 3 --pg-large-pairs 1 \
  --out perf/layerfs-project-549/result.json \
  main=<main-layerfs> track-a=<track-a-layerfs> full-549=<full-549-layerfs>
python3 perf/layerfs-project-549/bench_549.py --mode commits --pairs 3 \
  --out commits_r2.json main=<main-layerfs> full-549=<full-549-layerfs>
```

## Headline medians (`result.json`, Phase 1 free wins only)

| Workload | `main` | `full-549` | Ratio / Delta |
| --- | ---: | ---: | ---: |
| SQLite small `grep` s1 / s3 / s4(>70s) | 641.6 / 163.5 / 291.1 ms | 417.7 / 35.2 / 153.7 ms | 1.54x / **4.64x** / 1.89x |
| SQLite small `rg -j6` s1 / s2 / s3 | 639.8 / 176.0 / 162.9 ms | 421.2 / 52.5 / 51.1 ms | 1.52x / **3.35x** / **3.19x** |
| SQLite large `grep` s1 / s3 / s4(>70s) | 5,770.2 / 1,489.2 / 3,194.6 ms | 4,410.6 / 417.3 / 1,480.5 ms | 1.31x / **3.57x** / 2.16x |
| SQLite large `rg -j6` s1 / s2 / s3 | 5,780.1 / 1,519.2 / 1,620.2 ms | 4,150.9 / 398.0 / 390.1 ms | 1.39x / **3.82x** / **4.15x** |
| PG 10 ms small `grep` s1 / s3 (cold RT) | 2,570.3 / 155.5 ms (188 rt) | 2,268.8 / 37.5 ms (176 rt) | 1.13x / **4.14x** (-12 rt) |
| PG 10 ms small `rg -j6` s1 / s3 (cold RT) | 2,467.8 / 168.0 ms (172 rt) | 2,114.3 / 47.6 ms (160 rt) | 1.17x / **3.53x** (-12 rt) |
| PG 10 ms large `grep` s1 / s3 (cold RT, 1 pair) | 25,169.8 / 2,001.0 ms (1,656 rt) | 22,970.7 / 410.5 ms (1,557 rt) | 1.10x / **4.87x** (-99 rt) |
| PG 10 ms large `rg -j6` s1 / s3 (cold RT, 1 pair) | 28,420.4 / 1,683.6 ms (1,656 rt) | 22,956.0 / 417.8 ms (1,557 rt) | 1.24x / **4.03x** (-99 rt) |
| SDK SQLite small `file.grep` cold / repeat | 174.3 / 158.2 ms | 70.4 / 51.3 ms | **2.48x** / **3.09x** |
| SDK SQLite large `file.grep` cold / repeat | 1,164.2 / 1,076.9 ms | 565.0 / 523.0 ms (`track-a`: 438.6 / 382.7) | **2.06x** / **2.06x** |
| SDK PG large `file.glob` cold | 182.5 ms (16 rt) | 122.2 ms (10 rt) | 1.49x (-6 rt) |
| R2 non-reg (`load avg ~34`): `find` / `du` / `ls -lR` / `tar` / `git` / `read1k` (`1,000` files) | 45.4 / 207.1 / 75.6 / 38.9 / 34.6 / 139.7 ms | 66.8 / 186.0 / 69.0 / 19.7 / 22.7 / 103.0 ms | 0.68x / 1.11x / 1.10x / **1.98x** / **1.53x** / **1.36x** |
| R1 quiet-host non-reg (`512` files in `read1k`): `find` / `du` / `ls -lR` / `tar` / `git` / `read512` | 42.9 / 175.9 / 61.5 / 33.1 / 28.0 / 62.8 ms | 43.2 / 160.5 / 47.5 / 16.8 / 18.2 / 42.2 ms | 0.99x / 1.10x / 1.30x / **1.96x** / **1.54x** / **1.49x** |
| R2 `commits.ordinary` (3 alt pairs × 20 rds, `load avg ~34`) | med 8.57 / p95 12.33 ms (CPU 80 ms) | med 13.00 / p95 29.62 ms (CPU 80 ms; pair 0: 7.41 ms) | CPU **1.00x** (bimodal wall jitter) |
| R2 `commits.contended_80_nice19` (3 alt pairs × 20 rds) | med 10.79 / p95 45.03 ms (pair med 10.79, pair p95 21.37, CPU 530 ms) | med 13.28 / p95 39.57 ms (pair med 14.75, pair p95 35.65, CPU 420 ms) | med +23.1%, pair med +36.7%, pair p95 +66.8%, pooled p95 -12.1% (main p0 1,000 ms CPU), CPU **-20.8%** |
| 4-Workspace RSS (after / CPU) | 51.12 MB / 1,340 ms | 51.54 MB / 830 ms | +0.42 MB (+0.8%) / **1.61x** less CPU |

`noise_main_vs_main` (`sqlite small`, 2 alternating pairs under `load avg ~34`): `grep` cold `473.62 vs 600.71 ms` (`23.66%` delta), `grep` warm `232.16 vs 242.25 ms` (`4.25%` delta), `commit` median `7.96 vs 8.88 ms` (`10.93%` delta).

In Round 2, `commits.ordinary` daemon CPU was identical (`80 ms` vs `80 ms`, `4.0 ms/round`), pair 0 ran faster than `main` (`7.41` vs `9.27 ms`), and pairs 1–2 spiked to `19.59` / `15.58 ms` wall time without additional daemon CPU (matching the shared-host `load average ~33-37` and Round 1's bimodal ~8.5 vs ~20.5 ms P-state behavior). Round 1's `round1_commits_non_alternating` raw samples are preserved verbatim in `result.json`.

Warm PostgreSQL `s2` scans send `0` PG round trips on all builds. Store sizes are unchanged (`1,777.7 KB` / `9,850.9 KB` SQLite; `11,572.9 KB` / `24,639.2 KB` PG) and daemon thread counts are unchanged (`9` SQLite, `8` PG, `10` Commit, `24` 4-WS).
