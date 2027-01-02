# `file.cp` private hard-link map benchmark (`layerfs#1951`, Step 2 of `layerfs-project#545`)

## What it measures

`file.cp` runs in-process inside `StoreService` (mount kind `none`), not over FUSE
or a spawned CLI process. Timing the Rust examples' `StoreService` call measures
the exact `Mutation::copy` / `Mutation::copy_at` path without FUSE request or
process-spawn noise, so 1-file and 1,000-file CPU and per-entry `operation_record`
counts are readable. The timed span covers one `file.cp` call through its committed
reply (including committing overlay/Store state for the call); fixture `Init`,
Store open and result checks are outside it. Diagnostic counters are linked only
into the untimed `diag` examples, never into `time_main` / `time_change`.

Compared with `perf/example/read_small_files.py`, the measured step is `file.cp`
through `layerfs_store_service::families::call` (compiled as an example of
`layerfs-store-service`) rather than mounted file reads through a daemon.

- Fresh prebuilt SQLite Store fixtures per run (`BENCH_MODE=setup`, sha256 pinned).
  Each sample starts after `sync` and `drop_caches`. The child then copies the
  fixture to a fresh path and opens it before timing. Those steps can warm pages.
- Predeclared order per case: three `main`-vs-`main` noise pairs first, then three
  alternating pairs `AB, BA, AB`. `quick` (20,000) and `scale_small` (1 / 1,000 /
  10,000) each ran once (exact `scale_small` source pins and their machine-code
  identity proof with this run are stated in the `scale_small` section below);
  100,000 large cases each ran one measured cold sample per arm on pinned CPUs.
  Raw runs are in `result.json`.
- `cpu_ms` is `CLOCK_PROCESS_CPUTIME_ID` of the benchmark process (all threads);
  `getrusage` child `process_cpu_s` is also in `raw_runs_ms`.
- Exact 64-hex committed root ids are compared on **untimed** verification runs
  with `CLOCK_REALTIME` frozen (`LD_PRELOAD` `freeze_rt.c`, `CLOCK_MONOTONIC` left
  real). Timed runs never preload `freeze_rt`. Runs stop immediately if hard-link
  partitions, file counts, or frozen-clock root ids differ between arms.

## Pins and release settings

- Measured `main` LayerFS Commit: `32aafe0405f77bbabbed8b1825f7affd09ba2bbe49932f33ede9f67c52c62ee963`
  (exported git HEAD `9e2930ed9290abff1c572aaa1acd3ce161ac0107`, upstream git `main` `9e2930ed9290abff1c572aaa1acd3ce161ac0107`).
- Measured `<task>` LayerFS Commit: `12d37a94a16ce7e66a81b4b1c6b194a1351074918a171e72527171e6c21b7fc37e` (`pins.task_measured_commit`).
- **Measured-source identity:** `result.json` is assembled from this one fresh run
  (`task_measured_commit` = `task_final_commit` = `12d37a94a16ce7e66a81b4b1c6b194a1351074918a171e72527171e6c21b7fc37e`).
  The subsequent `<task>` commit that adds this `result.json` and `README.md` changes
  only `perf/layerfs-1951/`; `pins.product_sha256_change` lists the exact sha256 of
  `copy_at.rs`, `mutation.rs`, `recursive.rs` and `run.rs` in the measured `change`
  build, and `product_sha256_main` for the `main` build, so anyone can verify the
  delivered product files hash to the measured bytes.
- Release settings: `cargo 1.85.1 build --release --locked --offline -p layerfs-store-service --example <name> --jobs=28`
  (workspace default release profile `opt-level=3`). Both arms seed `CARGO_TARGET_DIR`
  from the same warm target seed and reuse incremental builds; each build's wall
  time and output binary sha256 are in `builds_meta` in the raw run log.
- Machine: Linux x86_64 VM (30 vCPUs, 231 GiB RAM); benchmark processes pinned to
  CPUs `4-11` (`taskset -c 4-11`). The shared host also ran an unrelated continuous
  KVM guest process during measurement; per-case main-vs-main noise pairs are
  reported verbatim next to every timing pair.
- Store: SQLite, explicit profile `Normal` (WAL, `synchronous=NORMAL`).
  PostgreSQL equivalence checks: isolated PostgreSQL 17.12 instance,
  `synchronous_commit=local` (PostgreSQL Store default; `Normal` label applies to
  SQLite only). `Durable`: `NOT_RUN — disabled by owner until explicit reauthorization`.

## Results: 20,000 source names, 4 shapes × `ws` and `at` (SQLite)

`ws` = live Workspace `file.cp` (`Mutation::copy`); `at` = committed-source copy
(`file.cp` from a Branch/Commit, `Mutation::copy_at`). Three predeclared `AB, BA, AB`
pairs; `wall Δ%` and `CPU Δ%` are relative differences of the 3-pair medians
(negative = lower on change). Map entries and capacity slots in the last column are
from the untimed instrumented build at the same 20,000-name shape. Expected map
entries are **0, 1, 10,000 and 20,000** — exact match in both modes.

| Shape | Mode | main wall ms | change wall ms | wall Δ% | main CPU ms | change CPU ms | CPU Δ% | noise max pair wall Δ% | noise max pair CPU Δ% | map entries / cap (change) |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| ordinary | ws | 1201.6 | 1031.7 | -14.14 | 1247.4 | 1078.3 | -13.56 | 7.43 | 7.55 | 0 / 0 |
| ordinary | at | 1267.8 | 1295.0 | +2.15 | 1313.9 | 1340.5 | +2.03 | 5.06 | 5.02 | 0 / 0 |
| one_inode | ws | 666.4 | 622.1 | -6.64 | 654.7 | 609.2 | -6.95 | 2.63 | 2.77 | 1 / 3 |
| one_inode | at | 631.3 | 601.3 | -4.76 | 619.9 | 587.4 | -5.24 | 5.72 | 6.12 | 1 / 3 |
| pairs | ws | 972.2 | 812.6 | -16.42 | 987.8 | 825.1 | -16.47 | 8.92 | 8.75 | 10000 / 14336 |
| pairs | at | 1094.8 | 996.4 | -8.99 | 1108.9 | 1005.2 | -9.35 | 6.55 | 6.54 | 10000 / 14336 |
| outside | ws | 1199.8 | 1000.7 | -16.60 | 1246.5 | 1027.4 | -17.57 | 2.92 | 3.48 | 20000 / 28672 |
| outside | at | 1499.2 | 1245.9 | -16.90 | 1545.6 | 1273.6 | -17.60 | 3.43 | 4.20 | 20000 / 28672 |

Main-vs-main noise control (three main-vs-main pairs per case, run before A/B pairs):

- `ordinary` `ws`: main-vs-main pair wall deltas 7.43, 2.69, 1.34%; max pair wall Δ 7.43%, max pair CPU Δ 7.55%
- `ordinary` `at`: main-vs-main pair wall deltas 5.06, 4.37, 3.13%; max pair wall Δ 5.06%, max pair CPU Δ 5.02%
- `one_inode` `ws`: main-vs-main pair wall deltas 2.63, 0.57, 0.96%; max pair wall Δ 2.63%, max pair CPU Δ 2.77%
- `one_inode` `at`: main-vs-main pair wall deltas 0.86, 1.53, 5.72%; max pair wall Δ 5.72%, max pair CPU Δ 6.12%
- `pairs` `ws`: main-vs-main pair wall deltas 8.92, 2.26, 7.37%; max pair wall Δ 8.92%, max pair CPU Δ 8.75%
- `pairs` `at`: main-vs-main pair wall deltas 5.74, 3.86, 6.55%; max pair wall Δ 6.55%, max pair CPU Δ 6.54%
- `outside` `ws`: main-vs-main pair wall deltas 2.92, 0.80, 1.14%; max pair wall Δ 2.92%, max pair CPU Δ 3.48%
- `outside` `at`: main-vs-main pair wall deltas 3.43, 0.17, 0.45%; max pair wall Δ 3.43%, max pair CPU Δ 4.20%

**Headline target (10,000 pairs, 20,000 names, Workspace `ws` on SQLite):**
median wall `972.220 → 812.620 ms` (**-16.42%**,
cut `16.42%`), CPU median `987.761 → 825.077 ms`
(**-16.47%**). Three pair wall deltas: `-17.42%, -18.16%, -9.10%`.
Main-vs-main max pair wall delta for this case: `8.92%`.

**Flagged deviations (computed from all cells and all `scale_small` cells; never cherry-picked):**
- `outside` size 1 `at`: CPU 27.5→28.5 ms (+3.79%, +1.04 ms absolute, max pair noise 1.26%), wall +4.77%
- 20k `ordinary` `at`: wall +2.15% (within noise 5.06%)

## Scale sizes 1, 1,000 and 10,000 (same protocol, once per shape)

| Size | Shape | Mode | main wall ms | change wall ms | wall Δ% | main CPU ms | change CPU ms | CPU Δ% | noise max pair wall Δ% | noise max pair CPU Δ% |
| ---: | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | ordinary | ws | 40.8 | 38.3 | -6.33 | 27.0 | 25.5 | -5.46 | 25.55 | 37.75 |
| 1 | ordinary | at | 40.9 | 27.2 | -33.60 | 28.2 | 13.7 | -51.54 | 22.74 | 33.24 |
| 1 | outside | ws | 40.0 | 39.0 | -2.51 | 26.7 | 25.5 | -4.49 | 50.84 | 119.42 |
| 1 | outside | at | 40.5 | 42.4 | +4.77 | 27.5 | 28.5 | +3.79 | 4.01 | 1.26 |
| 1000 | ordinary | ws | 136.7 | 131.1 | -4.09 | 124.6 | 120.4 | -3.40 | 7.14 | 7.13 |
| 1000 | ordinary | at | 117.1 | 140.3 | +19.85 | 106.3 | 131.6 | +23.75 | 52.05 | 58.49 |
| 1000 | pairs | ws | 117.0 | 106.6 | -8.89 | 104.4 | 94.0 | -9.95 | 54.46 | 67.03 |
| 1000 | pairs | at | 119.3 | 87.1 | -26.99 | 106.4 | 76.8 | -27.82 | 10.88 | 12.48 |
| 1000 | outside | ws | 122.4 | 104.5 | -14.67 | 111.1 | 95.4 | -14.08 | 29.09 | 31.71 |
| 1000 | outside | at | 161.8 | 151.1 | -6.59 | 151.1 | 139.9 | -7.42 | 52.89 | 58.60 |
| 10000 | ordinary | ws | 668.7 | 530.7 | -20.64 | 679.0 | 537.8 | -20.79 | 25.84 | 26.29 |
| 10000 | ordinary | at | 706.5 | 647.1 | -8.42 | 721.1 | 654.4 | -9.25 | 14.92 | 14.74 |
| 10000 | pairs | ws | 483.6 | 498.6 | +3.09 | 481.9 | 497.6 | +3.27 | 8.00 | 7.84 |
| 10000 | pairs | at | 574.8 | 494.6 | -13.95 | 576.2 | 491.9 | -14.64 | 11.91 | 12.24 |
| 10000 | outside | ws | 688.9 | 577.0 | -16.24 | 702.0 | 594.0 | -15.39 | 8.63 | 8.60 |
| 10000 | outside | at | 812.1 | 722.8 | -11.00 | 827.0 | 737.4 | -10.83 | 20.33 | 21.31 |

Provenance and machine-code identity (why `scale_small` is not re-rolled):

- This table's 16 rows are the completed predeclared single-sample measurements on
  `time_change` built from task commit `12f80c6ff33549aac578f67f7244b888891857971335548bc90154a4f31df4953b`
  and `time_main` built from Store `main` `32aae3659ebb645dd843b4e207a8b8adc190177276e55e711b144b730996218cc2`
  (git `ceff54e62e3f6f1a2cbea6174e2b4e9559f53604`). Frozen-clock root ids are equal on all 16 rows
  and Store SQL counts match (`store_sql_equal` true on 16/16).
- `quick` (20,000) and `large` (100,000) were measured on `time_change` from `12d37a94a16ce7e66a81b4b1c6b194a1351074918a171e72527171e6c21b7fc37e`
  and `time_main` from Store `main` `32aafe0405f77bbabbed8b1825f7affd09ba2bbe49932f33ede9f67c52c62ee963` (git `9e2930ed9290abff1c572aaa1acd3ce161ac0107`).
- Between those two builds, the only non-comment change in `change` product source is
  `bool::then(|| expr)` to `bool::then_some(expr)` (clippy `unnecessary_lazy_evaluations`);
  Store `main` moved between two upstream commits. Both arms were compiled and compared with
  `machine_code_identity.py` (full report in `machine_code_identity.json`, committed alongside):
  - `time_change`: **11277 / 11277** function symbols matched, byte-size multiset mismatches **0**, instruction-sequence multiset mismatches **0** (binary sha256 `e8ed8a6d84f876c8` vs `761a59e41ce0ac50`).
  - `time_main`: **11263 / 11263** function symbols matched, byte-size multiset mismatches **0**, instruction-sequence multiset mismatches **0** (binary sha256 `af4e9a9fbedf1871` vs `68b996d25f65bc40`).
  - Every instruction operand (immediates other than absolute addresses, struct offsets,
    registers, scales, instruction counts and byte sizes) was compared verbatim; only
    objdump comments, bare hex branch targets, `(%rip)` displacements and absolute address
    immediates were normalized. The comparison pairs each arm with its own earlier build.
    It makes no claim of identity between main and change.
  - Per `AGENTS.md` ("One sample per case and arm ... never re-run for a better result"),
    re-running `scale_small` on instruction-identical machine code would only re-roll the
    same measurement, so we keep the single completed measurement and disclose its pins.
- The only `scale_small` CPU flag is `at_outside_1` (size 1 `at` outside): CPU `+3.79%` and wall `+4.77%`
  (median CPU `27.50` ms vs `28.54` ms, i.e. `+1.04` ms absolute on a ~30 ms one-file copy,
  vs 3-pair noise CPU `1.26%`). One CPU tick/scheduler slice on a shared 30-core host moves a 1-file case
  by several percent; the same shape at 20,000 and 100,000 names is faster (`outside at` CPU `-17.60%` at 20k
  and `-15.17%` at 100k).


Sub-100 ms cases (size 1 and 1,000) have large pair noise on this shared VM
(single-tick timer quantization and host background work); compare each row's
delta with its own `noise max pair` columns above.

## Hard-link bookkeeping and memory diagnostics (untimed instrumented build)

Counts are over one `file.cp` call plus its committed result; pairs are `main→change`.
The remaining `1` operation-owner acquire/release on `change` is normal copy/Commit
work, not the map: the map itself does **0** acquires, **0** releases, **0**
`commit_record` / `operation_record` reads or writes, **0** reclaim jobs and **0**
added Store round trips per entry (`store_sql_delta_statements` and
`store_sql_delta_round_trips` in `result.json` are `main − change` deltas reported by
`copy_hardlinks.py`). Per-cell Store SQL statements, round trips and write commits
for normal timed runs are also recorded under each cell's `counts` (`equal: true`).

| Shape | Mode | map peak len (change) | map peak cap slots (change) | op_record_get main→change | op_record_apply main→change | op owner acquire main→change | op owner release main→change | write_at calls main→change | write_at bytes main→change | Store SQL stmts Δ / round trips Δ |
| --- | --- | ---: | ---: | --- | --- | --- | --- | --- | --- | --- |
| ordinary | ws | 0 | 0 | 20000→0 | 20000→0 | 2→1 | 2→1 | 0→0 | 0→0 | +0 / +0 |
| ordinary | at | 0 | 0 | 0→0 | 0→0 | 2→1 | 2→1 | 0→0 | 0→0 | +0 / +0 |
| one_inode | ws | 1 | 3 | 20000→0 | 1→0 | 2→1 | 2→1 | 0→0 | 0→0 | +0 / +0 |
| one_inode | at | 1 | 3 | 20000→0 | 1→0 | 2→1 | 2→1 | 0→0 | 0→0 | +0 / +0 |
| pairs | ws | 10000 | 14336 | 20000→0 | 10000→0 | 2→1 | 2→1 | 0→0 | 0→0 | +0 / +0 |
| pairs | at | 10000 | 14336 | 20000→0 | 10000→0 | 2→1 | 2→1 | 0→0 | 0→0 | +0 / +0 |
| outside | ws | 20000 | 28672 | 20000→0 | 20000→0 | 2→1 | 2→1 | 0→0 | 0→0 | +0 / +0 |
| outside | at | 20000 | 28672 | 20000→0 | 20000→0 | 2→1 | 2→1 | 0→0 | 0→0 | +0 / +0 |
| multi_window | ws | 1 | 3 | 3→0 | 2→0 | 2→1 | 2→1 | 5→5 | 512000→512000 | +0 / +0 |
| multi_window | at | 1 | 3 | 2→0 | 1→0 | 2→1 | 2→1 | 5→5 | 512000→512000 | +0 / +0 |

### Map bytes vs process RSS

`HashMap<u64, u64>` stores 16-byte `(source_serial, copied_serial)` pairs; SwissTable
capacity is 7/8 of the power-of-two bucket count (so 1 entry uses capacity 3, 10,000
uses 14,336, 20,000 uses 28,672). Ordinary files never insert (`link` is `None` unless
`RegularFile` with `namespace_refs`/`namespace_ref_count` > 1, and the top-level root
passes `track=false`), so the map stays `len=0, capacity=0` (zero heap allocation).

| Distinct multiply linked source inodes H (upper bound on entries) | Peak map len | Peak capacity slots | Payload bytes (`cap × 16`) |
| ---: | ---: | ---: | ---: |
| 0 | 0 | 0 | 0 B (0.00 MiB) |
| 1 | 1 | 3 | 48 B (0.00 MiB) |
| 10,000 | 10,000 | 14,336 | 229,376 B (0.22 MiB) |
| 20,000 | 20,000 | 28,672 | 458,752 B (0.44 MiB) |
| 100,000 | 100,000 | 114,688 | 1,835,008 B (1.75 MiB) |
| 1,000,000 | 1,000,000 | 1,835,008 | 29,360,128 B (28.00 MiB) |

The map is a stack-local `let mut links = HashMap::new()` inside `Mutation::copy` or
`Mutation::copy_at` and is dropped on both `Ok` and `Err` return. Process RSS is
reported separately below (`VmRSS` before, `VmHWM` peak, RSS after each of 6
consecutive copies in one process, and RSS after a fixed 1 s idle), not inferred
from map bytes. Each copy creates a new destination. The curves alone cannot separate
allocator retention from other growth. At 100k names with outside aliases,
`at` peak RSS rose from 48.926 to 55.582 MiB in one run per arm.

| Case | Arm | RSS before MB | RSS after each copy MB (6 copies) | Peak HWM MB | RSS after 1 s idle MB |
| --- | --- | ---: | --- | ---: | ---: |
| outside | main | 13.62 | 40.72, 43.27, 45.76, 48.07, 50.23, 52.59 | 52.73 | 52.59 |
| outside | change | 13.67 | 40.31, 43.24, 46.77, 47.89, 51.35, 53.66 | 53.66 | 53.66 |
| ordinary | main | 13.34 | 40.84, 43.72, 45.73, 47.85, 50.26, 52.76 | 52.76 | 52.76 |
| ordinary | change | 13.69 | 44.07, 46.84, 49.67, 51.72, 53.95, 56.28 | 56.28 | 56.28 |

## Large stress runs (100,000 names, one cold sample per arm on CPUs 4-11)

| Shape | Mode | main wall s | change wall s | wall speedup | main CPU s | change CPU s | CPU Δ% | map entries / cap (change) | frozen root equal |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| ordinary | ws | 5.374 | 4.438 | +17.41% | 5.733 | 4.788 | -16.47% | 0 / 0 | True |
| ordinary | at | 5.679 | 5.936 | -4.51% | 6.017 | 6.335 | +5.28% | 0 / 0 | True |
| pairs | ws | 4.224 | 3.718 | +11.98% | 4.404 | 3.891 | -11.65% | 50000 / 57344 | True |
| pairs | at | 4.988 | 4.321 | +13.38% | 5.165 | 4.473 | -13.39% | 50000 / 57344 | True |
| outside | ws | 5.271 | 4.356 | +17.35% | 5.638 | 4.723 | -16.24% | 100000 / 114688 | True |
| outside | at | 6.800 | 5.760 | +15.30% | 7.161 | 6.075 | -15.17% | 100000 / 114688 | True |

Note on `at_ordinary` at 100,000: this is one unpaired cold-cache sample per arm without a
100k noise pair. On this exact shape both arms allocate **no** map (`map len/cap = 0/0` on change) and
`operation_record` get/apply counts are `0` to `0` (diagnostics row `ordinary at`), **but the two arms do
not execute identical work**: `change` removes the per-copy `linking` operation-owner acquire/release
(`overlay_operation_acquire` / `overlay_operation_release` move `2 -> 1` whole-call). The
instruction-identity check across all 11,263 `time_main` symbols holds only between two `main` build pins,
not between `main` and `change`. Because 100,000 names has only one unpaired sample per arm and no 100k
`main`-vs-`main` noise pair, this measured single-sample `+5.28%` CPU (`6017.2` to `6335.1` ms) and
`-4.51%` wall speedup (`5679` to `5936` ms, i.e. wall `+4.51%` higher in this sample) are **unresolved and
noise-unmeasured at 100k** (neither proven a regression nor proven noise; `mini-bench.md` reserves
tie-breaking an unclear result to the maintainer's one run on a quiet machine; per the no-re-roll rule we
did not re-run 100k timings to seek a better sample). They are reported verbatim. With 3 predeclared pairs
at 20,000 names, `at_ordinary` measured CPU `+2.03%` (noise max pair CPU `5.02%`) and wall `+2.15%`
(noise max pair wall `5.06%`).


All completed large cases have `frozen root equal` and partition equality and equal
Store SQL counts (`counts.equal` in `result.json`).

1,000,000-name `outside` fixture (2,000,000 hard-linked source names) did **not**
complete untimed fixture setup (`Store` Project Init of 2M names) within 180 s on
this shared VM in the earlier probe, so **no 1M timing is claimed**; the largest
completed stress size is **100,000 copied names**, limited by fixture setup wall
time, not disk or RAM.

## PostgreSQL tree-id and work equivalence

`pg_equivalence.py` starts and stops its own isolated PostgreSQL 17 instance and
compares `main` vs `change` across 5 fixtures (`ordinary`, `one_inode`, `pairs`,
`outside`, `multi_window`) × `{ws, at:main}` = **10 cases per arm**:

- Unfrozen clock: 10 cases compared; differing fields only
  `['root']` (wall-clock inode/commit timestamps hashed into root);
  Store work equal: `True`, hard-link partitions equal:
  `True`, inode maps equal: `True`.
- Frozen `CLOCK_REALTIME` (untimed): 10 cases,
  `root` id equal for all: `True` (`mismatch_count` =
  `0`), Store work equal:
  `True`.
- Same frozen-clock equality holds for all SQLite quick and large cases above
  (`frozen_clock_root_id_equal: true` in `result.json`).

## Production LOC delta of this revision

Computed with `tools/production_loc.py` `counted_lines` (the function `--detail` /
`--files` uses) on `main` vs `<task>`:

| Product file | `main` LOC | `<task>` LOC | Delta |
| --- | ---: | ---: | ---: |
| `copy_at.rs` | 204 | 157 | -47 |
| `mutation.rs` | 440 | 458 | +18 |
| `recursive.rs` | 371 | 296 | -75 |
| `run.rs` | 572 | 572 | 0 |
| **Total product LOC (4 changed files)** | **1,587** | **1,483** | **-104** |

Net production LOC cut is **104 lines** (maintainer minimum: 100; tests, docs and
`perf/` excluded from the count). No files are added or removed under `src/`.

## Reproduce

Scripts live in `perf/layerfs-1951/` (`copy_hardlinks.py` is the entry point and also
assembles `result.json`; `pg_equivalence.py` runs the PostgreSQL equivalence check).
Requires Linux root (for `drop_caches` and host mounts), `layerfs` CLI (`LAYERFS_CLI`),
`setpriv`, `taskset`, `cargo +1.85.1`, an existing Store/project (`CP_BENCH_PROJ`)
containing branches `main` and `<task>`, a warm target seed (`CP_BENCH_SEED_TARGET`)
and cargo registry (`CP_BENCH_CARGO_HOME`), an ext4 scratch dir (`CP_BENCH_OUT`, not
tmpfs) and Python 3. Private paths and hostnames are scrubbed from `result.json` and
asserted absent.

```bash
export LAYERFS_CLI=<path-to-layerfs>
export CP_BENCH_PROJ=<store>/<project> CP_BENCH_TASK=<task-branch>
export CP_BENCH_OUT=<ext4-scratch>/bench_out CP_BENCH_EXP=<ext4-scratch>/bench_out/exported
export CP_BENCH_SEED_TARGET=<warm-target-seed> CP_BENCH_CARGO_HOME=<cargo-home>
export CP_BENCH_AGENT_HOME=<caller-home> CP_BENCH_LAYERFS_ROOT=<layerfs-root>
export BENCH_CPUS=4-11 CARGO_BUILD_JOBS=28
: "${LAYERFS_CALLER:?Set the LayerFS caller for this run}"

python3 perf/layerfs-1951/copy_hardlinks.py build
python3 perf/layerfs-1951/copy_hardlinks.py quick
python3 perf/layerfs-1951/copy_hardlinks.py scale_small
python3 perf/layerfs-1951/copy_hardlinks.py diag
python3 perf/layerfs-1951/copy_hardlinks.py rss
python3 perf/layerfs-1951/copy_hardlinks.py large
python3 perf/layerfs-1951/copy_hardlinks.py disk
python3 perf/layerfs-1951/copy_hardlinks.py rss_control

# For PG equivalence (defaults to the exported main and <task> from `build`):
python3 perf/layerfs-1951/pg_equivalence.py

# Use a fresh CP_BENCH_OUT per build pair. Assembly checks src_ids.json and
# timing_builds.json and writes CP_BENCH_OUT/result.json. Optional pins.json
# must match this build. The checked-in result retains the original VM data.
python3 perf/layerfs-1951/copy_hardlinks.py result
```

## Store file storage (`disk_storage` in `result.json`)

The 73,728-byte `overlay_after_bytes` values below measure the immutable
`overlay.sqlite` template. The original run did not measure Workspace growth.
New disk runs retain the first numbered Workspace file separately and record
`workspace_after_bytes` in each raw sample when observed. This is the file's
final size, not peak usage. Neither value contributes to `disk_kb`.
The absence of map reclaim jobs follows from removing the map owner and
record writes. A snapshot of queued jobs cannot count completed jobs.

20,000 names: 6 main-vs-main runs (3 noise pairs) then 3 predeclared AB/BA/AB pairs, cold fixture copy per sample, median of 3 pairs reported and all raw pairs kept; 100,000 names: one cold sample per arm matching cmd_large. Each child runs under `timeout --kill-after=5 110` (SIGKILL by 115 s). Frozen CLOCK_REALTIME on all disk samples so tree ids are compared exactly. Sizes are read after child exit via O_RDONLY file descriptors opened on each inode at creation/open (no locks taken, st_nlink left at 1, no polling during copies) because common.rs unlinks BENCH_RUN_DIR after opened.stop() before exiting. Two initial harness-only attempts aborted before writing any row to disk_results.json: (1) FileNotFoundError from that unlink after the first child exited 0; (2) hard-linking overlay.sqlite raised its nlink to 2 so overlay's nlink==1 allocation-file identity check refused it during open_sdk_at in 0.057 s before any timed span. Only the Python size-reading helper run_measure_keep_dir changed (switching to unlocked O_RDONLY fds; benchmark binaries and time_main/time_change sha256 unchanged), after which cmd_disk ran to completion once, keeping every produced sample without re-running. Sizes 1/1,000/10,000 carry disk_kb: null (not measured at those sizes, never interpolated).

| Size | Shape | Mode | `store_before_bytes` | `disk_kb` `[m, c]` | `disk_kb_relative_pct` `[m, c]` | `store_after_bytes` median `[m, c]` | `wal_after_bytes` median `[m, c]` | Template `overlay_after_bytes` median `[m, c]` | `main`-vs-`main` max pair `disk_kb` Δ KiB |
| ---: | --- | --- | ---: | --- | --- | --- | --- | --- | ---: |
| 20000 | `one_inode` | `at` | 462,848 | `[116.0, 116.0]` | `[25.6637, 25.6637]` | `[581632, 581632]` | `[0, 0]` | `[73728, 73728]` | 0.0 |
| 20000 | `one_inode` | `ws` | 462,848 | `[116.0, 116.0]` | `[25.6637, 25.6637]` | `[581632, 581632]` | `[0, 0]` | `[73728, 73728]` | 0.0 |
| 20000 | `ordinary` | `at` | 573,440 | `[232.0, 232.0]` | `[41.4286, 41.4286]` | `[811008, 811008]` | `[0, 0]` | `[73728, 73728]` | 0.0 |
| 20000 | `ordinary` | `ws` | 573,440 | `[232.0, 232.0]` | `[41.4286, 41.4286]` | `[811008, 811008]` | `[0, 0]` | `[73728, 73728]` | 0.0 |
| 20000 | `outside` | `at` | 786,432 | `[232.0, 232.0]` | `[30.2083, 30.2083]` | `[1024000, 1024000]` | `[0, 0]` | `[73728, 73728]` | 0.0 |
| 20000 | `outside` | `ws` | 786,432 | `[232.0, 232.0]` | `[30.2083, 30.2083]` | `[1024000, 1024000]` | `[0, 0]` | `[73728, 73728]` | 0.0 |
| 20000 | `pairs` | `at` | 561,152 | `[196.0, 196.0]` | `[35.7664, 35.7664]` | `[761856, 761856]` | `[0, 0]` | `[73728, 73728]` | 0.0 |
| 20000 | `pairs` | `ws` | 561,152 | `[196.0, 196.0]` | `[35.7664, 35.7664]` | `[761856, 761856]` | `[0, 0]` | `[73728, 73728]` | 0.0 |
| 100000 | `ordinary` | `at` | 1,667,072 | `[1292.0, 1292.0]` | `[79.3612, 79.3612]` | `[2990080, 2990080]` | `[0, 0]` | `[73728, 73728]` | n/a |
| 100000 | `ordinary` | `ws` | 1,667,072 | `[1292.0, 1292.0]` | `[79.3612, 79.3612]` | `[2990080, 2990080]` | `[0, 0]` | `[73728, 73728]` | n/a |
| 100000 | `outside` | `at` | 2,658,304 | `[1296.0, 1296.0]` | `[49.923, 49.923]` | `[3985408, 3985408]` | `[0, 0]` | `[73728, 73728]` | n/a |
| 100000 | `outside` | `ws` | 2,658,304 | `[1296.0, 1296.0]` | `[49.923, 49.923]` | `[3985408, 3985408]` | `[0, 0]` | `[73728, 73728]` | n/a |
| 100000 | `pairs` | `at` | 1,585,152 | `[1100.0, 1100.0]` | `[71.0594, 71.0594]` | `[2711552, 2711552]` | `[0, 0]` | `[73728, 73728]` | n/a |
| 100000 | `pairs` | `ws` | 1,585,152 | `[1100.0, 1100.0]` | `[71.0594, 71.0594]` | `[2711552, 2711552]` | `[0, 0]` | `[73728, 73728]` | n/a |

All 20k cells have identical frozen-clock root ids and hard-link partitions across all 12 runs (`main` noise runs plus AB/BA/AB runs) and between `main` and `change`; all 6 100k cells have equal frozen root ids and partitions between arms. Every raw per-run byte count (`raw_samples`) and the 3 raw `disk_pairs_kb` pairs are in `result.json` `disk_storage.cells[]` (raw samples kept on benchmark record). Two harness-only pre-row attempts aborted before writing any `disk_results.json` row (directory self-unlink by `common.rs`, then hard-link `nlink=2` rejected by overlay's `nlink==1` identity check); fixed with unlocked `O_RDONLY` held fds, then `cmd_disk` ran to completion once with no sample re-run.

## RSS idle `main`-vs-`main` noise control (`rss_idle_noise_control` in `result.json`)

Resolves the retained-RSS question on 6 consecutive copies in one process: 6 main-vs-main runs (3 noise pairs) then 3 predeclared AB/BA/AB pairs per shape (ordinary and outside at 20,000 names, ws), frozen CLOCK_REALTIME like cmd_rss, each child under `timeout --kill-after=5 110`. All raw RSS curves and both predeclared noise comparisons are published without resampling.

| Shape | `main` 6 noise idle runs MB | `main` max pair idle Δ MB | `main` 6-run idle min–max (spread) MB | `main` AB idle median MB | `change` AB idle median MB | Idle Δ `change − main` MB (%) | Slopes `main`/`change` MB/copy |
| --- | --- | ---: | --- | ---: | ---: | --- | --- |
| `ordinary` `ws` | `[52.926, 53.008, 54.887, 56.48, 52.641, 56.629]` | 3.988 | 52.641–56.629 (3.988) | 52.961 | 52.586 | -0.375 (-0.71%) | 2.4446 / 2.4376 |
| `outside` `ws` | `[56.285, 52.988, 53.207, 52.68, 52.969, 56.422]` | 3.453 | 52.680–56.422 (3.742) | 56.395 | 52.582 | -3.813 (-6.76%) | 2.4500 / 2.2594 |

On both shapes the `change` 3-pair median idle RSS after 6 copies is lower than `main`'s median, and well within `main`'s own `main`-vs-`main` pair-noise magnitude; all 24 raw RSS curves are published unabridged in `result.json` `rss_idle_noise_control.shapes[]`.
