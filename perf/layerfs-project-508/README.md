# Directory lookup screen for layerfs-project#508

This is a Content microbenchmark. It measures grouped `TreeTable::lookups`
against a fresh in-memory test provider. It does not exercise a database,
network, FUSE, concurrent writes, export, or merge. Do not use it to certify
cold I/O, end-to-end memory, cache hit rates or tail latency.

## Reproduce

Use a private Linux build Sandbox with Rust 1.85.1 and CPUs 0-15 available.
Keep the same workspace and locked dependencies on both sides. For the
recorded comparison start with 01d284d9c3921997742e21491435a35c0a5b4d8f.
For A only, restore `core/crates/layerfs-content` from
1092508cd09cc51e5b5b540252a4b244247ddd8a. The only changes to that crate
in the interval were #1764, #1778, #1780 and #1782. Use this same probe and
the unchanged filesystem fixture for both. The test list change in this PR
has no part in either library.

Set `A` and `B` to those source mounts, `OUT` to fresh private build
space and `HERE` to this folder. Keep the Cargo cache in the build Store.
Run in an otherwise idle Sandbox. Avoid sharing the output paths.

```bash
set -eu
for arm in A B; do
    d="$OUT/$arm"
    cargo build --locked --offline --release -p layerfs-content \
        --manifest-path "${!arm}/Cargo.toml" --target-dir "$d"
    rustc --edition=2021 -O -Dwarnings -L dependency="$d/release/deps" \
        --extern layerfs_content="$d/release/liblayerfs_content.rlib" \
        -o "$d/probe" "$HERE/lookup.rs"
done
python3 -B "$HERE/screen.py" "$OUT/A/probe" "$OUT/B/probe" "$OUT/data.csv"
```

## Protocol

Each process builds one directory with a file-backed ordering scratch area.
The in-memory objects remain resident. Each worker starts with a new tree
handle, sharing the immutable provider. Each performs 32 waves of 1,024 names
in a fixed permutation with absent parents and missing names. At 1,000 entries
the request also contains duplicates. Every answer is checked against the
serial implied by the fixture. A separate untimed wave after sampling counts
authenticated batches, IDs and canonical bytes. Roots and all three counts
must match across clients, processes and revisions for each directory size.

The wall interval includes barrier release, lookup, answer checks and joins.
Latency percentiles pool individual wave durations across workers within one
process. Peak is Linux VmHWM reset just before release, including the resident
fixture and thread stacks. End RSS is sampled after joins. Neither measures
allocated bytes. All 108 peak readings equalled end RSS. These counters
cannot distinguish short-lived allocations from retained memory here.
Process setup is excluded from wall time.

Three pairs per cell in AB, BA, AB order, first with A in both slots. The
driver prints median B/A ratios for wall, peak and batch p99. Below one
means smaller. Keep the raw CSV, including failed runs. A partial file or
nonzero exit is ineligible. Each probe has 15 seconds and the screen has
two minutes. No automatic retry. Three pairs are for screening only.

## Recorded screen

[Raw pairs and executable hashes](data.csv) from a LayerFS Docker Sandbox,
Linux 6.6.87.2 WSL2, AMD Ryzen Threadripper 7960X, system allocator.
Locked release libraries in separate private target directories, shared
package cache. A used dev/layerfs base508f at 1201b10f21f70f and B used
proof508f at 124e75eb7826a5. Both used the B probe. A separate 2,000-entry
smoke fixture verified the two probes before the recorded cells.

| Entries | Clients | A/A wall | A/B wall | A/A peak | A/B peak | A/A p99 | A/B p99 |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 1000 | 1 | 0.9045 | 0.8370 | 1.1111 | 0.8889 | 0.7941 | 0.7034 |
| 1000 | 4 | 1.0308 | 0.8317 | 1.0000 | 0.6923 | 1.2562 | 0.6851 |
| 1000 | 16 | 0.9992 | 0.8316 | 1.0000 | 0.4000 | 0.9407 | 0.4333 |
| 10000 | 1 | 0.9607 | 0.9206 | 1.0389 | 1.0005 | 0.9678 | 0.8447 |
| 10000 | 4 | 1.0053 | 0.8579 | 0.9637 | 0.9753 | 0.9712 | 0.8009 |
| 10000 | 16 | 1.0046 | 0.8566 | 1.0201 | 0.9910 | 1.0679 | 0.7883 |
| 100000 | 1 | 1.0086 | 0.9340 | 0.9956 | 0.9927 | 0.9355 | 0.9087 |
| 100000 | 4 | 0.9377 | 0.8856 | 1.0064 | 0.9911 | 1.0045 | 0.9425 |
| 100000 | 16 | 1.1050 | 0.9410 | 1.0038 | 0.9968 | 1.0084 | 1.0555 |

A/A and A/B label the trials. Each column reports the second slot divided
by the first, irrespective of launch order. All roots and answers matched.
The 1k, 10k and 100k probes required 4, 5 and 6 batches, respectively,
for 12, 55 and 269 IDs on both builds.

Median wall time fell in every cell. At 100k with 16 clients, p99 rose
5.55%, and at 10k with one client peak rose 0.05%. The 32 waves per worker
give sparse tail samples. In particular the single-client p99 is the maximum.
Hold any no-regression claim pending independent balanced blocks, higher
sample counts and end-to-end storage measurements.
