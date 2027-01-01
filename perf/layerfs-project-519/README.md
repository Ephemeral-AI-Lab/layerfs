# Save compression scratch reuse, issue 519

Measures `Ephemeral-AI-Lab/layerfs-project#519`: reserving a count-only ticket before cold workers borrow encode scratch,
scaling initial wakeups to slice size, suspending sleeping workers'
`IDLE_ENCODE` borrow counts, retaining the newest returned idle regions,
and retaining bounded worker regions across slices
within active Saves (at most 8 workers / 128 MiB encode scratch + 8 *
`ZSTD_estimateDCtxSize()` decoder-only scratch across all concurrent Saves
combined; `95,976 B` per decoder on Linux x86_64 with pinned `zstd-sys 2.0.16`,
build/target dependent). Sleeping workers are woken to release both once no
Save that used the pool remains active.

## Reproduction

Build release `layerfs` binaries for `main` and the candidate commit with
identical flags (`cargo +1.85.1 build --locked --offline --release --features
layerfs-cli/tls --bin layerfs`), then compile `count.c`:

```bash
gcc -O2 -Wall -Wextra -fPIC -shared perf/layerfs-project-519/count.c -o "$TMPDIR/count519.so"
# 1. Baseline noise (main vs main, no LD_PRELOAD)
python3 -B perf/layerfs-project-519/bench519.py "$MAIN" "$MAIN" "$MAIN_C" "$MAIN_C" --idle-waits 10
# 2. Timing comparison (3 alternating pairs AB/BA/AB, no LD_PRELOAD; adds 60s idle on pair 0)
python3 -B perf/layerfs-project-519/bench519.py "$MAIN" "$CHG" "$MAIN_C" "$CHG_C" \
  --idle-waits 10 --idle60-first-pair
# 3. Separate allocation tracing (LD_PRELOAD=count519.so)
python3 -B perf/layerfs-project-519/bench519.py "$MAIN" "$CHG" "$MAIN_C" "$CHG_C" \
  --preload "$TMPDIR/count519.so"
```

## Notes

- **Cache state:** warm OS page cache (inputs written immediately before
  timing; no `DONTNEED`). Timing runs never load `count.so`.
- **Non-colliding sizes:** `burst` (8 files) and `concurrent_4` (4 files) use
  `15 MiB` payloads so exact-`16 MiB` counters isolate `CompressionWorkspace`
  `calloc(1, 16 MiB)` allocations (verified `exact16_malloc_or_realloc_count = 0`).
- **Disk metrics:** `bench519.py` splits SQLite `*.sqlite`, `*.sqlite-wal`, and
  `*.sqlite-shm` sizes under `data/store`. `result.json` also records two
  1 GiB single-Save pairs (`project init` on local SQLite, default glibc vs
  `GLIBC_TUNABLES` `mmap_threshold=8388608`) to separate glibc arena retention
  from workspace-reuse savings.
- **Runtime:** default `--idle-waits ""` keeps the script quick; passing
  `--idle-waits 10 --idle60-first-pair` runs the full `#519` idle checks
  (~5 min including 320 s of idle sleep on `rand_100m` and `burst`).
- Every sample uses a fresh `LAYERFS_ROOT`, runs `store verify s --json`, and
  verifies byte-for-byte SHA-256 export equality (digests stored in `result.json`).
- `result.json` holds no hostnames, usernames, local paths, or secrets.
