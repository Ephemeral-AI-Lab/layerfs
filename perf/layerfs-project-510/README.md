# Calls on Linux, issue 510

The paired results in result.json identify source commits in dev/layerfs.
Use those commits and the release SHA-256s. The binaries share a fixed
embedded build identity and must never be installed. The intermediate tree
129e53aa2b0108 isolates dispatch, ownership and host encoding from the later
PostgreSQL fix and decimal length adjustment. Only the integrated tree is
the final product under test.

## Reproduction

Use Linux x86_64 in the LayerFS Docker sandbox (48 logical CPUs here),
Rust 1.85.1, Python 3.11, fresh homes and a scratch SQLite Store per sample.
Build each tree with a separate private build target, using the same image
and the same Cargo package cache. Check the two executable hashes differ.

    cargo build --locked --release --features layerfs-cli/tls --bin layerfs -j 16

Set A and B to absolute paths of the baseline and candidate executables
and OLD and NEW to the corresponding source commits. For the baseline
comparison use A as B and OLD as NEW. Run that first for each case.
Under this directory run

    for c in small medium large read1 read4 burst verify export; do
      timeout 120 python3 -B calls.py "$A" "$B" "$OLD" "$NEW" "$c"
    done
    gcc -O2 -fPIC -shared count.c -o "$CARGO_TARGET_DIR/count510.so"
    timeout 120 python3 -B alloc.py "$A" "$B" "$OLD" "$NEW" "$CARGO_TARGET_DIR/count510.so"

Each output holds three pairs in AB, BA, AB execution order, normalized
to [baseline, candidate]. Compare column medians with the largest absolute
within-pair percent difference in the baseline comparison. For the recheck,
run three more rounds of baseline then comparison per case (small, read1,
read4). Recheck rows are grouped by binary pair and case. Keep all results.
These scripts are the existing perf510-a72 harness, including its fixed
caller name inside private homes.

## Interpretation

For a random 100 MiB guest write, worker peak RSS fell from 353.16 to
153.70 MiB. The process peaks are lifetime high-water marks that include
setup. Never add caller and worker peaks. Separate glibc allocation
instrumentation counted about 200 MiB less cumulative worker allocation at
the median. Compression workspaces also vary between samples. This does
not measure bytes copied or prove a memory leak. No compression changes.

A guest write uses a real worker on loopback. Each export is compared
byte-for-byte by digest. Export and verification worker peaks include the
setup write. The read4 time is elapsed batch time per completion. Burst
includes eight 1 MiB writes and 10 seconds idle. The shared machine ran
other work including builds during this series. Treat timing as screening
only. No long-duration stability or PostgreSQL latency claim.

The first small write CPU comparison rose 25.6% against 16.5% baseline
spread. Single-reader worker peak rose 4.0% against 3.85%. In nine further
pairs for each case, small write CPU rose 7.0% within 16.9% spread and
single-reader worker peak rose 2.0% within 3.8% spread. Small worker peak
was unchanged. Four-reader CPU fell 5.7% within 12.9% spread. These runs do
not demonstrate a reproducible regression or a general speed improvement.
The 100 MiB worker peak fell by 199 to 201 MiB in every integrated pair.

The cross-version check uses both binaries from these paths in the sandbox,
with LAYERFS_ROOT set separately for each invocation group. Run with
python3 -B cross.py in this folder after staging the binaries at the paths
shown, or set the two variables for equivalent locations. It compares CLI
help and invalid arguments, writes and exports eight payloads in each
client/worker direction. Inputs are deterministic with seed 510.
