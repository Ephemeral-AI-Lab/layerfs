# `perf/layerfs-project-217` — Boundary Checker Phase 1 Optimizations

**Scale / phase:** Phase 1 (free wins — zero extra caches, memory, disk, or threads; exact byte-identical stdout and exit codes on all modes). Even while adding the 14-entry `PANIC_BOUNDARIES` `catch_unwind` verification, `tools/check_product_boundary.py` is faster and uses less RAM than `main`.

Mechanisms applied:
1. Pre-resolve `packages` once in `main()` and prefilter `test_path_violations` (`"path" in source` + `TEST_PATH_ATTR_RE` before calling `Path.resolve()`): `O(N_tests * N_packages)` -> `O(1)` resolves when `#[path = "..."]` is absent.
2. C-speed substring prefilters before `LIFECYCLE_NAMES`, `DOMAIN_FORBIDDEN_PATTERNS` (split by hyphen parts so mixed `-`/`_` forms such as `layerfs_api-core` are never skipped), `ATTR`, `CFG_MACRO`, `DOC_CODE`, and `unsafe_violations` `splitlines()`.
3. Single-read and single-`tomllib.loads` `Cargo.toml` manifests in `main()` (`dependency_violations(..., manifest=data)` / `fault_feature_violations(..., manifest=data)`), `os.walk` in `production_files()`, and inline `retired_name_violations` for tracked files already read during `violations()`.
4. In `tools/ci_tests.py fault`: `workspace_build_groups()` collapses 30+ per-package `-p` builds into at most 3 `--workspace` builds (`plain`, `fault`, `extra`), isolating any row containing a `*-fault` feature into `target/fault`.

## Two-Size Count Test (`Path.resolve()` inside `test_path_violations`)

| Case | Crates | Test files | Baseline resolves | Candidate resolves |
| --- | ---: | ---: | ---: | ---: |
| `small_10x10` | 10 | 10 | 110 | **0** |
| `large_20x200` | 20 | 200 | 4,200 | **0** |

## All 6 Axes (Before -> After, Raw & Relative, Single Sample in `s3-gh-217`)

Source data: [`result.json`](result.json). Baseline: `src/layerfs` `main` (`325c8815a31d51`) `tools/check_product_boundary.py`.

| Case | Wall s (base -> cand) | CPU user+sys s (base -> cand) | Peak RSS KiB (base -> cand) | Disk B | Cache B | Threads | Output |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `synth_10x10_200f` (200 files) | 0.099 -> 0.045 (**2.20×**) | 0.098 -> 0.045 (**2.20×**) | 29,828 -> 29,828 (1.00×) | 0 -> 0 | 0 -> 0 | 1 -> 1 | byte-identical (`rc=0`) |
| `synth_20x100_4000f` (4,000 files, **20×**) | 1.420 -> 0.182 (**7.79×**) | 1.418 -> 0.182 (**7.79×**) | 29,828 -> 29,828 (1.00×) | 0 -> 0 | 0 -> 0 | 1 -> 1 | byte-identical (`rc=0`) |
| `real_full` (4,723 tracked + 14 `PANIC_BOUNDARIES`) | 6.016 -> 2.546 (**2.36×**) | 4.963 -> 2.230 (**2.23×**) | 52,988 -> 38,176 (**0.72×**) | 0 -> 0 | 0 -> 0 | 1 -> 1 | byte-identical (`rc=1`, 28 pre-existing) |
| `real_skip_sdk` (`--skip-sdk`) | 6.976 -> 2.537 (**2.75×**) | 6.419 -> 2.248 (**2.85×**) | 52,828 -> 38,428 (**0.73×**) | 0 -> 0 | 0 -> 0 | 1 -> 1 | byte-identical (`rc=1`, 28 pre-existing) |
| `real_retired_names` (`--retired-names`) | 1.319 -> 0.439 (**3.01×**) | 1.117 -> 0.307 (**3.64×**) | 51,100 -> 34,876 (**0.68×**) | 0 -> 0 | 0 -> 0 | 1 -> 1 | byte-identical (`rc=0`) |

### Scaling Ladder & Honest Limits

- Synthetic 20× file jump (40× in `files * crates`, since crates doubled 10 -> 20 and files/crate grew 10 -> 100): baseline grew **14.39×** (`0.0987s -> 1.4200s`, `k = 0.89` wrt 20× files, `k = 0.72` wrt 40× `files * crates`); candidate grew **4.06×** (`0.0449s -> 0.1823s`, `k = 0.47` wrt 20×, `k = 0.38` wrt 40×).
- Remaining floor on the real repo: `rust_tokens` (`~0.7 s` on 133 files with `spawn`/`PANIC_BOUNDARIES`) plus ~6,100 single-open file reads over the Workspace mount.
- Measurement notes:
  - Single sample per arm (baseline then candidate); treat real-repo wall speedups as ~2.4–3.0× with exact `Path.resolve()` counts pinned at `4,200 -> 0`.
  - `bench.py` records `disk_bytes=0`, `cache_bytes=0`, and `threads=1` without tracing OS read bytes or child `git ls-files` CPU/RSS (`RUSAGE_SELF` excludes child processes).
  - `api/scripts/coverage-doc.mjs --check` measured `0.873s` in a separate `s3-gh-217` run across ~102 `layerfs help` invocations (`~8.5 ms/spawn`, process-spawn floor without adding a new CLI batch/JSON help command; not in `result.json`).
