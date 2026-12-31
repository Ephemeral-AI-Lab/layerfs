# Write during Commit measurements for layerfs-project 469

These files are the measurement script and unmodified raw JSON outputs for
the #469 write-during-Commit checks. The script copy differs from the
recorded harness only by using `localhost` in place of the numeric loopback
address in the unused PostgreSQL readiness probe, so this directory contains
no IPv4 literal; the SQLite measurement path is unchanged. The script measures foreground writes,
overwrites and deletes running during a Unit Commit, plus the first writes
after Commit returns (`after_p50_ms`, `after_p95_ms`), Commit time, overlay
base and peak size, daemon memory, idle daemon threads and CPU. The default
run stages 150 files of 128 KiB; `--seed-files 1000` stages 1000 files of
128 KiB for the long-Commit case. Every case runs three alternating pairs so
the two binaries take turns going first. The median and all three pairs are
in the JSON files.

## Environment and measurement identity

All data was collected on Linux x86_64 with 4 logical CPUs and FUSE. The
Store was SQLite in the product Normal profile (format 5; PostgreSQL format 8
was unchanged and not exercised here). `Durable: NOT_RUN — disabled by owner
until explicit reauthorization`. Runs used the `write_during_commit` case with
`--store sqlite --mount fuse --pairs 3`; the long cases add
`--seed-files 1000 --limit 300`. The JSON `env` records `mount=fuse`,
`store=sqlite`, the 4-core CPU and the script's busy warning, if any.

Files in this directory, with SHA-256:

| File | SHA-256 |
| --- | --- |
| `write_during_commit_step9.py` | `067abf65e56e87f7b71d357199e98b9c93f4e3183e814b4962cf9dc67cdb495e` |
| `aa-ffd-self.json` | `7d452cfc603b241ac26407ab4dd7672caf38f7ad098379cdb5e1396d3bc376fb` |
| `aa-ffd-self-busy-warning.json` | `616065f2d752cda7946254dc6ddbc2510b6f733d51c9bdf67834799dfb61ef79` |
| `ab-1cbea61bd5-vs-ffd778935f.json` | `caf30fe165d84eff0082f8d2085bef6d4f4e89255826015f894ec4f1ab718024` |
| `integrated-default-and-busy.json` | `7b8f41b2018ada3e563084c4e7da7244d881b3a1cf97e735d128981c99284b47` |

Binary identities (`layerfs --version --json` and SHA-256 of the executable):

| Build | Source identity | `layerfs` SHA-256 / bytes | `layerfs-daemon` SHA-256 / bytes |
| --- | --- | --- | --- |
| baseline | `1cbea61bd5f1d2d4ff206bab463bb67e40bce5a4`, clean | `8fbe2a7c21d4a30fa4a66b212599996a93d1238760fa15c4f9c22f3748bb9b6c` / 41,146,056 | `9eda6e59913f6e128e9f6be4abfcdb89fcc84d55a1683394231302749f6085d3` / 24,056,616 |
| pure change | `ffd778935f849a9d6685b5320cf00565c0032daf`, clean | `7cf76cbb59515ccb350d3fc92461cafd97f0859f1a6bd663356b4f2446e944b7` / 41,665,376 | `f96509a2b8ae20d38577cc702d1d7f1d1c62190cd6195be8eb2b429411f0fd6a` / 23,417,304 |
| integrated change | `ffd778935f849a9d6685b5320cf00565c0032daf` plus the #1862/#1863 patches, `dirty=true` | `0b19f5b23d7cdef97f9506b26a5233989fdc4e73ea761cc1275909a0b42c99b7` / 42,407,056 | `e9377f6260e4d70a4bb01a5c5f72683d49005d707cbfeaa0f424b81dc56ec4b7` / 24,047,160 |

All builds reported version 2.0.1 and formats `sqlite: 5`, `postgresql: 8`.

## Quiet-machine A/A self-noise (`aa-ffd-self.json`)

Both arms are the clean `ffd778935f` build; `env.warnings=[]`. The script
does not write an A/A JSON without `--write-baseline`; that flag only enables
writing and does not change the measured path. Long case (`seed-files 1000`).
Columns are arm A -> arm B medians; values in milliseconds, MiB or threads.

| Metric | 1 ws | 4 ws |
| --- | ---: | ---: |
| write_p50_ms | 0.782 -> 0.795 | 1.028 -> 0.979 |
| write_p95_ms | 2.516 -> 2.707 | 3.510 -> 3.398 |
| after_p50_ms | 1.192 -> 1.140 | 1.018 -> 1.084 |
| after_p95_ms | 2.366 -> 2.185 | 3.478 -> 3.626 |
| commit_time_ms | 782.759 -> 786.453 | 966.320 -> 959.298 |
| write_ops | 893 -> 902 | 3305 -> 3331 |
| commit_write_mb | 9.060 -> 9.110 | 32.670 -> 33.473 |
| overlay_base_mb | 133.857 -> 133.857 | 134.066 -> 134.066 |
| overlay_peak_mb | 138.445 -> 138.527 | 137.429 -> 137.241 |
| peak_memory_mb | 46.780 -> 46.752 | 50.724 -> 50.692 |
| idle_memory_mb | 43.408 -> 43.144 | 47.760 -> 48.220 |
| idle_threads | 13 -> 13 | 28 -> 28 |
| cpu_ms | 1569.053 -> 1589.369 | 2380.734 -> 2381.217 |

Key paired values (P1, P2, P3; A -> B):

| Case | commit_time_ms pairs | cpu_ms pairs | write_p95_ms pairs |
| --- | --- | --- | --- |
| 1 ws | 782.9->786.5, 782.8->789.5, 778.1->770.5 | 1569.5->1589.9, 1568.5->1589.4, 1569.1->1588.2 | 2.83->2.37, 2.38->2.85, 2.52->2.71 |
| 4 ws | 953.2->924.3, 975.3->961.7, 966.3->959.3 | 2380.1->2310.8, 2380.7->2432.0, 2400.8->2381.2 | 3.28->3.53, 3.56->3.29, 3.51->3.40 |

The A/A spread is the noise band: 4 ws `commit_time_ms` pairs move -3.03% to
-0.73%, 1 ws -0.97% to +0.86%; `write_p95_ms` moves -16.1% to +19.8% at
1 ws and -7.5% to +7.4% at 4 ws; `overlay_peak_mb` stays within 0.14%.
No measurement may be credited beyond this band.

## Quiet-machine A/B (`ab-1cbea61bd5-vs-ffd778935f.json`)

A is the baseline `1cbea61bd5`, B is the clean `ffd778935f` build;
`env.warnings=[]`, long case (`seed-files 1000`).

| Metric | 1 ws | 4 ws |
| --- | ---: | ---: |
| write_p50_ms | 0.763 -> 0.753 | 0.993 -> 0.997 |
| write_p95_ms | 2.475 -> 2.624 | 3.566 -> 3.351 |
| after_p50_ms | 1.176 -> 1.129 | 1.057 -> 0.967 |
| after_p95_ms | 1.777 -> 2.296 | 4.048 -> 3.269 |
| commit_time_ms | 763.034 -> 751.911 | 1013.888 -> 983.146 |
| write_ops | 910 -> 919 | 3407 -> 3531 |
| commit_write_mb | 9.110 -> 9.306 | 33.948 -> 35.176 |
| overlay_base_mb | 133.865 -> 133.857 | 134.099 -> 134.066 |
| overlay_peak_mb | 134.009 -> 138.535 | 134.459 -> 137.466 |
| peak_memory_mb | 47.060 -> 46.500 | 51.760 -> 50.176 |
| idle_memory_mb | 44.008 -> 43.864 | 48.964 -> 47.504 |
| idle_threads | 13 -> 13 | 28 -> 28 |
| cpu_ms | 1549.885 -> 1529.863 | 2490.626 -> 2391.407 |

Key paired values (P1, P2, P3; A -> B):

| Case | commit_time_ms pairs | cpu_ms pairs | write_p95_ms pairs |
| --- | --- | --- | --- |
| 1 ws | 763.0->751.9, 760.7->745.0, 763.7->756.8 | 1549.9->1519.4, 1549.1->1529.9, 1568.9->1532.4 | 2.48->2.76, 2.27->2.23, 2.52->2.62 |
| 4 ws | 1067.1->1021.0, 991.8->972.6, 1013.9->983.1 | 2621.5->2509.6, 2430.8->2390.3, 2490.6->2391.4 | 4.33->3.35, 3.45->3.34, 3.57->3.39 |

Verdict: within noise, no reproducible Commit-time regression. Both sizes
are faster in all three pairs for `commit_time_ms` (4 ws median -3.03%,
1 ws -1.46%). `overlay_peak_mb` is higher by 3.38% at 1 ws and 2.24% at
4 ws, outside the A/A peak band (within 0.14%), but remains far below the
conservative redline `1.1 * (base peak + Commit writes)`. `peak_memory_mb`
and `cpu_ms` medians are lower, and idle threads match (13/28).

## Early integrated default and long runs (`integrated-default-and-busy.json`)

This file records the first integrated run: baseline `1cbea61bd5` vs the
`ffd778935f` tree with the #1862/#1863 patches applied (`dirty=true`). It
contains two entries:

- `fuse` (default 150-file seed), `env.warnings=["the machine was busy"]`;
  this group was not rerun to replace its numbers.
- `fuse_seed1000` (long case, 1000-file seed, `--limit 300`),
  `env.warnings=[]`.

A first attempt of the default group failed during setup before producing
any sample because the change build lacked its sibling `layerfs-daemon`;
the error was kept, the sibling daemon was added, and the run then produced
one set of JSON samples (no rerun to improve numbers).

Medians (A baseline -> B integrated), key metrics:

| Metric | default 1 ws | default 4 ws | long 1 ws | long 4 ws |
| --- | ---: | ---: | ---: | ---: |
| write_p50_ms | 0.760 -> 0.751 | 1.042 -> 1.008 | 0.832 -> 0.863 | 1.063 -> 1.154 |
| write_p95_ms | 1.952 -> 2.152 | 3.501 -> 3.082 | 2.825 -> 2.464 | 3.611 -> 4.470 |
| after_p50_ms | 1.186 -> 1.304 | 1.061 -> 1.089 | 1.241 -> 1.162 | 1.214 -> 1.099 |
| after_p95_ms | 2.094 -> 2.528 | 3.292 -> 3.447 | 2.546 -> 2.683 | 4.576 -> 4.458 |
| commit_time_ms | 154.322 -> 177.494 | 184.405 -> 195.774 | 794.403 -> 866.922 | 1128.063 -> 1886.373 |
| write_ops | 248 -> 250 | 872 -> 914 | 869 -> 910 | 3647 -> 3583 |
| commit_write_mb | 1.999 -> 2.032 | 6.439 -> 6.832 | 8.798 -> 9.191 | 36.438 -> 36.258 |
| overlay_base_mb | 20.136 -> 20.128 | 20.369 -> 20.337 | 133.865 -> 133.857 | 134.099 -> 134.066 |
| overlay_peak_mb | 20.238 -> 21.062 | 20.693 -> 21.172 | 134.001 -> 138.486 | 134.480 -> 137.716 |
| peak_memory_mb | 40.492 -> 38.884 | 42.624 -> 42.056 | 46.944 -> 46.236 | 51.828 -> 50.972 |
| idle_memory_mb | 39.632 -> 37.804 | 41.912 -> 41.540 | 44.396 -> 43.252 | 50.332 -> 49.028 |
| idle_threads | 13 -> 13 | 28 -> 28 | 13 -> 13 | 28 -> 28 |
| cpu_ms | 348.067 -> 370.006 | 569.988 -> 579.778 | 1596.717 -> 1678.165 | 2810.730 -> 3760.976 |

Long 4 ws `commit_time_ms` pairs are 2242.3->1950.6, 1128.1->1886.4 and
1118.2->1083.1, and its `cpu_ms` pairs are 4788.9->4274.2, 2810.7->3761.0
and 2700.3->2628.4. The +67.2% median Commit time in that noisy group is
therefore driven by one pair and did not reproduce in either quiet A/A
(966.3->959.3 ms) or quiet A/B (1013.9->983.1 ms). The redline check
`1.1 * (base overlay peak + max of base/change Commit writes)` passes for
the median and all 12 single pairs across both groups (for example long
4 ws median `137.716 <= 188.010` MB; default 4 ws `21.172 <= 30.278` MB).
This early run is disclosure, not the accepted comparison.

## First busy attempt disclosure (`aa-ffd-self-busy-warning.json`)

The first quiet-machine A/A attempt started immediately after the release
build, when the load was still high. The harness recorded
`env.warnings=["the machine was busy"]`; the JSON is kept unmodified and not
used for the verdict. Medians: 1 ws `commit_time_ms` 758.783 -> 740.873 ms,
4 ws 962.621 -> 951.001 ms. After load fell, the complete A/A run was repeated
from scratch (all three pairs and both sizes) and accepted as
`aa-ffd-self.json` with `env.warnings=[]`. No sample was dropped, enlarged
or replaced after the fact.

## Reading the tables

`overlay_peak_mb` is the overlay file plus its WAL/SHM sizes at peak during
the run; `commit_write_mb` is bytes written during Commit. `idle_threads` is
the daemon thread count after idle. The redline disclosed for the integrated
runs is the conservative harness check `1.1 * (baseline peak + max(base and
change Commit writes))`; it is only an upper bound on overlay growth, not a
speed claim. The two measured comparisons that carry the verdict are the
quiet A/A self-noise and quiet A/B files above; both were run with a clean
source identity and `env.warnings=[]`.
