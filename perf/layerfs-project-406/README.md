# `perf/layerfs-project-406` — TLA+ Model-Checking Optimization

**Scale / phase:**
- **Phase 1 (free wins, zero extra TLC workers/memory/disk, identical invariant coverage):** `SYMMETRY SymAll` over unordered model-value sets (`Writers`, `Regions`, `Mounts`, `Branches`) plus `CanonicalIdle = TRUE` dead-local reset when a writer/request is idle or settled. Benchmarked with `bench.py` at fixed TLC `-workers 1` (`-XX:+UseParallelGC -Xmx2g`; note OpenJDK parallel GC/JIT threads still run inside the JVM, so `cpu_user_s` exceeds `wall_s`).
- **Phase 2 (parallelism trade-off, separate from Phase 1):** `formal/tla/check.sh --workers 1 --jobs 8` runs 8 independent TLC JVM invocations concurrently across the 34-model suite.

## Phase 1: All 6 Axes (Before → After, Raw & Relative, TLC `-workers 1`)

Environment: `x86_64` Linux (30 CPUs, 226 GiB RAM), Temurin OpenJDK JRE `21.0.13.1+2`, TLC `v1.8.0` (`sha256:31fe0a81bb10c68f42b1a3fbfb9b3134122e866bfe6191869291b4d41a55191c`). Source data: [`result.json`](result.json).

| Case | Distinct states (base → opt) | Generated states (base → opt) | Wall s (base → opt) | CPU user+sys s (base → opt) | Peak RSS KiB (base → opt) | Disk retained B | Cache B | TLC workers |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `commit-head-2w-mc3` | 1,505 → 107 (**14.07×**) | 3,185 → 409 (**7.79×**) | 1.21 → 1.19 (**1.02×**) | 3.80 → 3.00 (**1.27×**) | 209,692 → 164,144 (**0.78×**) | 0 → 0 | 0 → 0 | 1 → 1 |
| `commit-head-3w-mc3` | 106,321 → 933 (**113.96×**) | 234,593 → 4,193 (**55.95×**) | 4.73 → 1.61 (**2.94×**) | 11.52 → 4.40 (**2.62×**) | 773,460 → 243,596 (**0.31×**) | 0 → 0 | 0 → 0 | 1 → 1 |
| `commit-head-3w-r3-mc3` | 383,341 → 1,169 (**327.92×**) | 837,805 → 5,769 (**145.23×**) | 12.43 → 1.19 (**10.41×**) | 23.00 → 4.21 (**5.46×**) | 994,996 → 332,148 (**0.33×**) | 0 → 0 | 0 → 0 | 1 → 1 |
| `mount-holders-2m` | 2,768 → 720 (**3.84×**) | 10,561 → 2,867 (**3.68×**) | 1.26 → 1.27 (**0.99×**) | 4.35 → 3.81 (**1.14×**) | 253,352 → 205,332 (**0.81×**) | 0 → 0 | 0 → 0 | 1 → 1 |
| `mount-holders-3m` | 28,080 → 2,510 (**11.19×**) | 106,641 → 10,043 (**10.62×**) | 1.76 → 1.38 (**1.27×**) | 5.43 → 5.36 (**1.01×**) | 605,232 → 295,548 (**0.49×**) | 0 → 0 | 0 → 0 | 1 → 1 |

Every state/memory/CPU axis improved; `mount-holders-2m` wall time (`1.26s → 1.27s`) sits inside cold JVM boot jitter while CPU fell `4.35s → 3.81s` and RSS fell `247 MiB → 200 MiB`.

### Scaling Ladder (≥ 10× jump in baseline state space)

- `CommitHead` (`2w-mc3` → `3w-r3-mc3`): baseline distinct states grew **254.7×** (`1,505 → 383,341`) and CPU time grew **6.05×** (`3.8004s → 22.9973s`). Optimized distinct states grew **10.9×** (`107 → 1,169`) and CPU time grew **1.40×** (`3.0012s → 4.2107s`). State-space reduction reached **327.92×** distinct / **145.23×** generated / **10.41×** wall.
- `MountHolders` (`2m` → `3m`): baseline distinct states grew **10.14×** (`2,768 → 28,080`). Optimized distinct states grew **3.49×** (`720 → 2,510`) after fixing `ClearMountRow` to preserve `mBranch` while `mState[m] = "live"`.
- **Per-process floor & jitter:** each cold TLC JVM invocation spends ~1.2–1.6 s on JVM bootstrap + SANY parsing, with single-sample cold variance (e.g., `commit-head-3w-mc3` opt `1.61s` vs `commit-head-3w-r3-mc3` opt `1.19s`).

## Phase 2: Full 34-Model Suite (`--jobs 1` vs `--jobs 8`, TLC `-workers 1`)

| Mode | Result | Wall s | CPU user+sys s | Max single-JVM RSS KiB | Estimated concurrent RAM | Disk retained B | Cache B | Parallel JVMs |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `--workers 1 --jobs 1` (pre-review `12bab7f7`) | 34/34 pass | 79.84 | 98.30 (91.62 + 6.68) | 1,538,736 | ~1.5 GiB peak (1 JVM) | 0 | 0 | 1 |
| `--workers 1 --jobs 8` (`v2`, after review fixes) | 34/34 pass | 9.81 (**8.14×** vs seq) | 122.06 (113.81 + 8.25) | 1,535,732 (`ru_maxrss`) | higher (up to 8 JVMs concurrently; not summed) | 0 | 0 | 8 |

`selftest/run.sh` passed **5/5** negative cases against TLC `v1.8.0`.

## Assumptions, Limits & Measurement Notes

- **Disk measurement:** `check.sh` runs TLC with `-cleanup` and sums `meta` after TLC exits, so `meta_disk_bytes = 0` records **retained** disk bytes after exit. **Peak** temporary disk written to `-metadir` during checking is **unknown** (not sampled).
- **RSS measurement:** `resource.getrusage(RUSAGE_CHILDREN).ru_maxrss` reports the peak RSS of the single largest child process, not the simultaneous sum across `--jobs 8` JVMs.
- **Model bounds & equivalence:** TLC checks finite bounds only (`Writers`, `Regions`, `Mounts`, `Branches`, `MaxCommits`); it does not prove refinement from Rust code. `SYMMETRY` is used only on unordered model-value sets with no `CHOOSE` or `<`/`>` over them. `CanonicalIdle` resets dead local fields on idle/settled records that are overwritten before any subsequent read (`ClearMountRow` preserves `mBranch` while `mState[m] = "live"`).
- **Threads & sampling:** `"threads": 1` in `result.json` records TLC `-workers 1`; OpenJDK `-XX:+UseParallelGC` runs internal GC/JIT threads (`cpu_user_s` reached `3.31×` `wall_s` on `commit-head-3w-r3-mc3` opt). `bench.py` records 1 sample per case (baseline then opt). Phase 2 numbers come from standalone `check.sh --metrics` runs (`--jobs 1` on `12bab7f7`, `--jobs 8` on the post-review tree).
- **No system Java:** `java` is not pre-installed on this host; verification used a portable Temurin JRE `21.0.13.1+2` under scratch.
