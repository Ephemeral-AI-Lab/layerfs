# PostgreSQL cancellation under a blocked verification query

Linux x86_64 WSL2 6.6.87.2, Docker sandbox, 48 logical CPUs, Rust 1.85.1,
Python 3.11.2 and PostgreSQL 17.12 on loopback with JIT off. No mounts in the
workload. FUSE, NFS, compaction, remote latency and PostgreSQL server resource
use are unmeasured. Source A is dev/layerfs base510-dec29 (32c0d2e0c96cc2).
Source B is finish510-dec29 (120266abfe0b06). The release build used
bench501-dec29 after merging B (12ea17c00a5bd9, timestamps only versus B).
The benchmark directly invokes the persistence library. CLI and worker costs
are outside the measured path.

## Reproduce

Use a disposable, isolated PostgreSQL 17 server on 127.0.0.1 port 55439,
database postgres, trust authentication for tester with schema creation and
access to pg_stat_activity. Use an empty test cluster. The probe takes locks
on its own tables and drops its generated schema. Build each source with
the same probe, in a dedicated Cargo target directory with one dependency
build per crate. Keep both binaries available for the comparison. P is the
absolute path of this benchmark directory.

```sh
# In each source tree set NAME to pgbase or pgchange respectively.
CARGO_BUILD_JOBS=22 cargo build --locked --release -p layerfs-persistence -p layerfs-storage -p layerfs-history
bash "$P/link.sh" "$NAME" "$P/probe.rs"
# A and B are the absolute paths to the two binaries under $CARGO_TARGET_DIR/release.
timeout 118 python3 "$P/run.py" "$A" "$B" 32c0d2e0c96cc2 120266abfe0b06 > timing.json
timeout 118 python3 "$P/rss.py" "$A" "$B" > memory.json
```

The two outputs are stored under timing and memory_kib in result.json.
Each run starts a fresh process with a temporary home, private schema and
new handles. A separate connection locks object_location. The monitor
observes a lock wait in pg_stat_activity, delays by 0/5/10/15/20 ms across
five independent probes, samples the relay and sets the stop flag. Each
probe requires an error, confirmed release and no backend still blocked or
idle in a transaction before releasing the fixture lock. It checks that the
relay has exited. Each pass measures three A/A pairs followed by AB, BA, AB.
Both sides are recorded in A,B order. Timing took 14.54 s, memory 19.61 s.

## Interpretation

Compute the mean over the five delay offsets on each side, then the median
of the three means. Noise is the largest absolute relative difference
between A/A means in a pair. All 120 probes passed.

| Measure | A | B | A/A noise |
|---|---:|---:|---:|
| Flag to diagnostic return, microseconds | 24140.4 | 24088.2 | 41.82% |
| Cancellation window CPU, microseconds | 458.8 | 428.0 | 20.23% |
| Sampled process peak RSS, KiB | 7065.6 | 7142.4 | 3.19% |
| Active relay threads before stop | 1 | 1 | 0% |
| Voluntary relay context switches before stop | 6.8 | 6.4 | 3.85% |
| Diagnostic statement counter | 131 | 131 | 0% |
| Diagnostic round trip counter | 138 | 137 | 0% |

Latency and CPU changes are within noise. All three memory pairs rose
76.8 KiB each, also within noise. The memory pass polls Linux VmHWM every
5 ms until process exit. It can miss a final peak. Disregard peak_kib in
timing, as ru_maxrss inherited a 27264 KiB launch high-water mark. CPU
includes monitor and relay threads of the probe. Voluntary switches sampled
from /proc/self/task are a scheduling proxy covering the relay's life until
the stop, with mixed pair directions. Exact wake-ups were not measured.
The diagnostic driver already performs the cancellation rollback. Skipping
a second rollback attempt reduces counted trips by one, which does not
establish a network saving. Actual wire trips and bytes are unmeasured.
No general performance improvement is inferred from this single case.
