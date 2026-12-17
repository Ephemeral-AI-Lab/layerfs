# PostgreSQL Read-Path Netem Benchmark Harness (#384 / PR #1286)

Reproducible single-host benchmark harness for comparing `main` vs `pr384` against
PostgreSQL 17 with **no user-space proxy**, using Linux kernel `tc netem` fixed
delay (no jitter, no loss, no rate limit) and `nftables` per-port byte counters.

## What it measures

- **Warm mount** from the running daemon's `bind.*` spans (`store.bind`, `bind.reader`,
  `bind.snapshot`, `bind.root`, `bind.overlay`) and attach spans via `obs_probe`
  (`Request::Observed { traced: true }`), with the daemon already running and Store open.
- **Cold start** (daemon spawn + Store open) reported separately.
- **Phase times**: `blob_read` (`rr200`) and `make` + verification (`multilib_c`, `rr200`).
- **Round trips** from LayerFS `SqlWork` session counters (daemon observation records).
- **Client and PG server bytes** from kernel `nftables` counters on TCP `dport`/`sport`.
- **PostgreSQL server CPU** from `/proc/<postmaster>/stat` (including reaped children)
  plus active backend children.
- **Peak client memory** from `layerfs-daemon` `VmHWM`.
- **`full_tar_tcp`** baseline over the same loopback link and `tc netem` settings.

## Prerequisites

1. Passwordless `sudo` for `/usr/sbin/tc` and `/usr/sbin/nft` (rules are scoped to
   `lo` + `dport` for PostgreSQL and `full_tar_tcp`, and cleaned up on exit).
2. PostgreSQL 17 running on `127.0.0.1:$BENCH_PG_PORT` with `ssl = on` and a SAN cert
   trusted by the host CA store (for `sslmode=require`), seeded with `keepalive`,
   `multilib_c` (`bench_mlib`), and `rr200` (`bench_rr200`).
3. Release bundles for `main` and `pr384` under `$BENCH_BUNDLES/{main,pr384}/`
   (`bin/layerfs`, `bundle/linux-x86_64/layerfs-daemon`, `bundle/linux-x86_64/layerfs-sandbox-helper`).
4. Build `obs_probe`:
   ```bash
   cargo build --manifest-path tools/bench/pg_read_netem/obs_probe/Cargo.toml --release
   ```

## Usage

```bash
BENCH_PG_BIN=/path/to/pg17/bin \
BENCH_PG_DATA=/path/to/pgdata \
BENCH_BUNDLES=/path/to/bundles \
BENCH_OBS_PROBE=tools/bench/pg_read_netem/obs_probe/target/release/obs_probe \
BENCH_BASE_DIR=/path/to/workload_bases \
python3 tools/bench/pg_read_netem/bench_384_netem.py --n 5 --out results_netem.json
```
