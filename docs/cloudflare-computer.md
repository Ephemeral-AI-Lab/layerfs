# LayerFS vs Cloudflare Computer

LayerFS 2.0.1 and Cloudflare Computer 0.11.6 ran the native workloads on local infrastructure. This page records the [published benchmark snapshot](https://github.com/Ephemeral-AI-Lab/layerfs-vs-cloudflare-computer/tree/c10297507e0173f132de60d669c980cf1f417b67).

**32 scripted coding agents finished in 3.34 seconds on LayerFS and 47.49 seconds on Computer.** Both systems retained all 32 tasks. The 14.2× difference covers setup through independent verification, including Computer’s initial replica synchronization. Publication alone took 0.78 and 1.55 seconds.

[Interactive report](https://ephemeral-ai-lab.github.io/layerfs-vs-cloudflare-computer/) · [All 20 groups](#results-at-a-glance) · [API diagnostics](#api-diagnostics) · [Reproduce](https://github.com/Ephemeral-AI-Lab/layerfs-vs-cloudflare-computer/blob/c10297507e0173f132de60d669c980cf1f417b67/benchmark/RUN.md) · [Verify the data](#verify-without-running-workloads)

Each scripted agent read 100 files, modified 20, created 10 and deleted five. A task counted only when a fresh view contained every expected change. [B14](#b14-parallel-coding-agents) breaks down where the time went.

## Results at a glance

Select a group for its full measurements. Each row highlights one configuration. Ratios use the values in the detailed tables and name the system that took less time or used less storage. An operation with no equivalent on the tested default Computer API has no ratio. Optional Git integration was outside scope.

| Group | Workload | LayerFS | Cloudflare Computer | Comparison |
| --- | --- | ---: | ---: | --- |
| [B01 Native filesystem operations](#b01-native-filesystem-operations) | 1,000-file churn on a warm mount | **338 ms** | 3,881 ms | LayerFS 11.47× |
| [B02 Workspace startup and reuse](#b02-workspace-startup-and-reuse) | 16 independent clients, warm, later batches | **95 ms** | 460 ms | LayerFS 4.84× |
| [B03 Time to a usable workspace](#b03-time-to-a-usable-workspace) | First check, 10,000 files + 250 MB | **79.48 ms** | 5.64 s | LayerFS 70.97× |
| [B04 One-shot tasks](#b04-one-shot-tasks) | 1,024 small writes on a warm mount | **207 ms** | 8,438 ms | LayerFS 40.84× |
| [B05 Localized file edits](#b05-localized-file-edits) | 4 KiB change in a 256 MiB file, median through sync | **44.33 ms** | 622.79 ms | LayerFS 14.05× |
| [B06 Content storage efficiency](#b06-content-storage-efficiency) | Database growth, 64 compressible writes | **72 KiB** | 2,092 KiB | LayerFS 29.06× |
| [B07 Storage for independent forks](#b07-storage-for-independent-forks) | Encoded growth, 1,024 branches | 5.29 MiB | No equivalent | LayerFS only |
| [B08 Retained version history](#b08-retained-version-history) | Encoded growth, 10,000 revisions | 32.40 MiB | No equivalent | LayerFS only |
| [B09 Non-destructive rollback](#b09-non-destructive-rollback) | Recovery, 100,000 files + 1 GB | 66.51 ms | No equivalent | LayerFS only |
| [B10 Multi-file publication](#b10-multi-file-publication) | Publish 1,000 files together | **20.29 ms** | 609.89 ms | LayerFS 30.06× |
| [B11 Concurrent readers and writers](#b11-concurrent-readers-and-writers) | Publish with 32 writers and a reader | **220 ms** | 862 ms | LayerFS 3.92× |
| [B12 Concurrent publication](#b12-concurrent-publication) | Publish 128 independent edits | **1.79 s** | 3.44 s | LayerFS 1.93× |
| [B13 Merge and conflict detection](#b13-merge-and-conflict-detection) | Eight same-line edits, explicit conflicts | 7 of 8 | 0 of 8 | One edit kept by each |
| [B14 Parallel coding agents](#b14-parallel-coding-agents) | 32 coding agents, setup through verification | **3.34 s** | 47.49 s | LayerFS 14.20× |
| [B15 Speculative execution](#b15-speculative-execution) | 64 candidates, including discard | **5.32 s** | 9.37 s | LayerFS 1.76× |
| [B16 Recursive branch trees](#b16-recursive-branch-trees) | Verify 511 nodes in a binary tree | 2.26 s | No equivalent | LayerFS only |
| [B17 Distributed synchronization](#b17-distributed-synchronization) | Remote visibility, 80 ms added round trip | 4.75 s | **872 ms** | Computer 5.45× |
| [B18 Fault recovery](#b18-fault-recovery) | Local interruption cases passed | 10 / 10 | 10 / 10 | Both passed |
| [B19 Developer workflows](#b19-developer-workflows) | Refactor and test on a warm mount | **162 ms** | 534 ms | LayerFS 3.30× |
| [B20 Sustained agent workload](#b20-sustained-agent-workload) | 1,000 verified tasks, cumulative time | **26.74 s** | 55.28 s | LayerFS 2.07× |

## Scope and evidence

Native runs used LayerFS 2.0.1 and Computer 0.11.6 with real FUSE mounts in disposable privileged Docker containers. The local SQLite Durable Object ran outside the executor CPU and memory limit. LayerFS SQLite ran inside it. The separate SDK controls used LayerFS 2.0.2.

Each configuration ran once. The summary uses Computer’s primed path for B11, B12 and B14. The report also shows first pulls, failures and timeouts. B05 and the other [control workloads](https://github.com/Ephemeral-AI-Lab/layerfs-vs-cloudflare-computer/blob/c10297507e0173f132de60d669c980cf1f417b67/controls/orchestration/NATIVE.md) ran on a physical host shared with a separate campaign. B17 used two endpoints in one VM with network shaping. These results describe the tested configurations.

Each native setup had an executor budget of four CPU cores and 8 GiB of RAM. The main campaign ran 97 scheduled cases and 27 targeted controls serially inside one VM. B01, B02, B04, B05, B06, B18 and B19 use [separate control measurements](https://github.com/Ephemeral-AI-Lab/layerfs-vs-cloudflare-computer/tree/c10297507e0173f132de60d669c980cf1f417b67/evidence/). Medians and percentiles describe operations within a run.

- **p50** is the median. **p95** is the 95th percentile. Times are in milliseconds unless marked otherwise.
- **ENOENT** means a file was missing. **EFBIG** means the file exceeded the size limit. A dash means unavailable or inapplicable.
- **B** means bytes. **Δ** measures growth from the starting state. Encoded data, metadata and allocated database space overlap. The write-ahead log (WAL) can shrink after a checkpoint.

[Workload definitions](https://github.com/Ephemeral-AI-Lab/layerfs-vs-cloudflare-computer/blob/c10297507e0173f132de60d669c980cf1f417b67/benchmark/SPEC.md) · [Analysis](https://github.com/Ephemeral-AI-Lab/layerfs-vs-cloudflare-computer/blob/c10297507e0173f132de60d669c980cf1f417b67/benchmark/RESULTS.md) · [Case ledger](https://github.com/Ephemeral-AI-Lab/layerfs-vs-cloudflare-computer/blob/c10297507e0173f132de60d669c980cf1f417b67/benchmark/MATRIX.md) · [Offline HTML](https://github.com/Ephemeral-AI-Lab/layerfs-vs-cloudflare-computer/blob/c10297507e0173f132de60d669c980cf1f417b67/docs/index.html)

## Files and execution

### B01 Native filesystem operations

Both filesystems completed the small-file and 16 MiB block workloads. LayerFS took less time in all four cold and warm pairs. Each interval includes synchronization.

**Command through synchronization · ms**

| Operation | LayerFS cold | Computer cold | LayerFS warm | Computer warm |
| --- | ---: | ---: | ---: | ---: |
| 1,000-file churn | 400.51 | 3,954.38 | 338.41 | 3,881.39 |
| 16 MiB block I/O | 301.33 | 1,143.02 | 224.19 | 901.95 |

[Back to results](#results-at-a-glance)

### B02 Workspace startup and reuse

Cold starts use a fresh daemon and mount with storage already initialized. Warm starts use a ready mount. “Later” is the median of batches two through eight. Computer completed the first shared cold batch sooner at 16 clients. Four independent cold runs could not find a seed file. The cause remains unresolved.

**Shared · cold start · ms**

| Clients | LayerFS first | Computer first | LayerFS later p50 | Computer later p50 |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 98.42 | 350.76 | 37.80 | 70.08 |
| 2 | 142.02 | 382.13 | 52.09 | 81.28 |
| 4 | 239.50 | 379.82 | 64.67 | 124.68 |
| 8 | 403.79 | 456.12 | 108.53 | 193.53 |
| 16 | 778.48 | 653.14 | 253.84 | 316.20 |

**Shared · warm start · ms**

| Clients | LayerFS first | Computer first | LayerFS later p50 | Computer later p50 |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 40.67 | 75.04 | 38.95 | 69.53 |
| 2 | 44.53 | 88.94 | 50.66 | 77.90 |
| 4 | 49.99 | 131.88 | 67.32 | 119.72 |
| 8 | 98.80 | 206.74 | 101.05 | 192.25 |
| 16 | 244.76 | 318.84 | 238.32 | 315.82 |

**Independent · cold start · ms**

| Clients | LayerFS first | Computer first | LayerFS later p50 | Computer later p50 |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 102.79 | 339.40 | 37.52 | 70.12 |
| 2 | 96.54 | ENOENT | 36.04 | ENOENT |
| 4 | 100.59 | ENOENT | 39.40 | ENOENT |
| 8 | 129.85 | ENOENT | 56.40 | ENOENT |
| 16 | 205.05 | ENOENT | 98.30 | ENOENT |

**Independent · warm start · ms**

| Clients | LayerFS first | Computer first | LayerFS later p50 | Computer later p50 |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 43.11 | 69.31 | 37.41 | 69.63 |
| 2 | 39.97 | 107.77 | 38.36 | 103.51 |
| 4 | 44.14 | 144.19 | 39.87 | 140.45 |
| 8 | 61.19 | 258.09 | 55.10 | 256.84 |
| 16 | 92.10 | 476.81 | 95.08 | 459.89 |

[Back to results](#results-at-a-glance)

### B03 Time to a usable workspace

LayerFS forks and mounts an independent branch. Computer pushes current state to an empty, provisioned replica. The Python check reads the marker and the beginning and end of an ignored runtime file. Initial dataset creation is separate. The 1 GB payload exceeded the Computer daemon’s single-file limit.

**Time through the first successful Python check · ms**

| Files + payload | LayerFS fork only | LayerFS ready | Computer ready | LayerFS checked | Computer checked |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1K + 50 MB | 5.04 | 51.57 | 1,024.12 | 67.45 | 1,071.82 |
| 10K + 250 MB | 14.82 | 63.71 | 5,588.14 | 79.48 | 5,640.90 |
| 100K + 1 GB | 5.01 | 48.82 | EFBIG | 64.56 | EFBIG |

**Initial dataset creation · ms · excluded from readiness**

| Files + payload | LayerFS | Computer |
| ---: | ---: | ---: |
| 1K + 50 MB | 398.33 | 8,542.22 |
| 10K + 250 MB | 2,800.68 | 81,179.15 |
| 100K + 1 GB | 22,879.23 | EFBIG |

[Back to results](#results-at-a-glance)

### B04 One-shot tasks

Each command runs against a real mount. Setup and final verification happen outside the timed command and synchronization interval. The large edit changes 4 KiB in the middle of a 32 MiB file.

**Command through synchronization · ms**

| Operation | LayerFS cold | Computer cold | LayerFS warm | Computer warm |
| --- | ---: | ---: | ---: | ---: |
| Write 1,024 files | 295.09 | 8,494.49 | 206.62 | 8,437.64 |
| Read 1,024 files | 201.58 | 2,711.60 | 134.44 | 1,153.21 |
| Rename 8 directories | 110.78 | 2,312.07 | 44.95 | 1,115.49 |
| Patch 32 MiB file | 118.78 | 1,259.91 | 43.16 | 207.42 |

[Back to results](#results-at-a-glance)

### B05 Localized file edits

Each stream reopens a file 100 times. Each edit writes 4 KiB at a distinct offset, flushes and closes the file, then synchronizes. “File calls” covers open through close. “Sync total” also includes dispatch and acknowledgement. The peak measures executor memory and excludes the external Durable Object. Computer reached its file size limit during 1 GiB setup.

**LayerFS · 4 KiB edits**

| File | Write p50 ms | File calls p50 ms | Sync total p50 ms | Sync total p95 ms | All edits s | Peak MiB | Edits |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 MiB | 0.224 | 0.781 | 41.067 | 48.039 | 4.227 | 48.523 | 100 |
| 16 MiB | 0.230 | 0.816 | 41.951 | 51.873 | 4.314 | 76.551 | 100 |
| 128 MiB | 0.225 | 0.817 | 42.153 | 49.979 | 4.303 | 201.918 | 100 |
| 256 MiB | 0.274 | 0.887 | 44.328 | 56.680 | 4.620 | 334.629 | 100 |
| 1 GiB | 0.321 | 1.134 | 54.627 | 67.290 | 5.357 | 1,151.383 | 100 |

**Computer · 4 KiB edits**

| File | Write p50 ms | File calls p50 ms | Sync total p50 ms | Sync total p95 ms | All edits s | Peak MiB | Edits |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 MiB | 1.642 | 2.874 | 101.221 | 130.626 | 10.539 | 159.379 | 100 |
| 16 MiB | 18.846 | 21.495 | 133.144 | 161.531 | 13.610 | 216.887 | 100 |
| 128 MiB | 146.503 | 151.066 | 376.696 | 412.308 | 37.920 | 470.273 | 100 |
| 256 MiB | 280.686 | 284.834 | 622.795 | 665.162 | 62.670 | 744.309 | 100 |
| 1 GiB | EFBIG | — | — | — | — | — | — |

[Back to results](#results-at-a-glance)

## Storage and history

### B06 Content storage efficiency

The result changes with the data pattern. Computer used less storage for identical content and repeated overwrites. LayerFS used less for unique, compressible and closely related contents. Each related copy changes 64 bytes. LayerFS also retains committed history.

**Database growth after 64 × 32 KiB writes · KiB**

| Pattern | LayerFS | Computer |
| --- | ---: | ---: |
| Unique content | 1,632.00 | 2,092.00 |
| Identical content | 76.00 | 32.00 |
| Highly compressible | 72.00 | 2,092.00 |
| Overwrite one path | 76.00 | 32.00 |
| Related copies on distinct paths | 100.00 | 2,092.00 |

[Back to results](#results-at-a-glance)

### B07 Storage for independent forks

Each branch changes 4 KiB at offset zero in a 1 GiB pseudorandom parent. All 1,024 branches reopened correctly and the parent hash matched. The 4 MiB of edits added 5.29 MiB of encoded data. The SQLite file grew by 13.11 MiB. A checkpoint freed WAL space during the run, which explains the negative combined allocation change.

**Cumulative growth since the seed · bytes and ms**

| Forks | Changed B | Encoded Δ B | Metadata Δ B | DB + WAL Δ B | Fork p50 ms | Edit + commit p50 ms |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 4,096 | 6,260 | 4,043 | 6,254,592 | 5.67 | 16.70 |
| 2 | 8,192 | 11,679 | 12,182 | 6,430,720 | 3.68 | 10.72 |
| 4 | 16,384 | 22,513 | 16,172 | 6,766,592 | 3.68 | 12.56 |
| 8 | 32,768 | 44,175 | 32,344 | 7,454,720 | 3.54 | 10.72 |
| 16 | 65,536 | 87,501 | 56,496 | 8,798,208 | 3.54 | 11.73 |
| 32 | 131,072 | 174,158 | 100,704 | 11,661,312 | 3.54 | 10.57 |
| 64 | 262,144 | 347,473 | 209,600 | 17,395,712 | 3.58 | 10.53 |
| 128 | 524,288 | 694,103 | 456,064 | 29,392,896 | 3.75 | 11.59 |
| 256 | 1,048,576 | 1,387,447 | 891,648 | -1,276,284,928 | 3.67 | 11.64 |
| 512 | 2,097,152 | 2,774,272 | 1,779,200 | -1,241,055,232 | 3.67 | 12.01 |
| 1,024 | 4,194,304 | 5,548,142 | 3,427,328 | -1,262,895,104 | 3.66 | 13.31 |

**Storage accounting · bytes**

| Measurement | Seed | Sampled high | After unmount |
| --- | ---: | ---: | ---: |
| Database length | 1,080,082,432 | 1,093,828,608 | 1,093,828,608 |
| Journal length | 1,288,361,112 | 1,314,041,072 | 28,872 |
| Combined allocated blocks | 2,368,450,560 | 2,401,304,576 | 1,093,861,376 |

[Back to results](#results-at-a-glance)

### B08 Retained version history

The full ordered chain matched 10,000 commit receipts. Pinned reads succeeded at the original revision and all four checkpoints. The 4 KiB base64 text payloads compress well. The database and journal together reached about 887.5 MiB of sampled allocation before the journal shrank.

**Cumulative growth since the seed · bytes and ms**

| Revisions | Changed B | Encoded Δ B | Metadata Δ B | DB + WAL Δ B | Edit + commit p50 ms |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 10 | 40,960 | 33,957 | 13,476 | 671,744 | 8.37 |
| 100 | 409,600 | 339,578 | 192,093 | 7,622,656 | 9.49 |
| 1,000 | 4,096,000 | 3,397,109 | 1,838,992 | 88,825,856 | 8.99 |
| 10,000 | 40,960,000 | 33,975,120 | 18,320,397 | 930,209,792 | 9.24 |

**Storage accounting · bytes**

| Measurement | Seed | Sampled high | After unmount |
| --- | ---: | ---: | ---: |
| Database length | 311,296 | 50,176,000 | 50,176,000 |
| Journal length | 82,432 | 880,456,392 | 0 |
| Combined allocated blocks | 397,312 | 930,607,104 | 50,180,096 |

[Back to results](#results-at-a-glance)

### B09 Non-destructive rollback

The script alters a marker and an ignored runtime file, then commits the failed state. Recovery ends when a fresh branch from the last good state passes its check. The failed branch remains available after remount. The tested Computer API has no equivalent persistent branch operation.

**New good sibling through the first successful check · ms**

| Files + payload | LayerFS recovery | Failed sibling | Computer |
| ---: | ---: | ---: | ---: |
| 1K + 50 MB | 64.85 | Preserved | No equivalent |
| 10K + 250 MB | 67.05 | Preserved | No equivalent |
| 100K + 1 GB | 66.51 | Preserved | No equivalent |

[Back to results](#results-at-a-glance)

## Collaboration

**Sent** counts proposals. **Ack** counts positive replies. **Kept** counts complete proposals found in a fresh view. **Superseded** means a proposal disappeared from shared state after acknowledgement. A local copy may still exist. **Overlap** counts reader intervals that intersected publication.

**Computer** uses the first reverse pull. **Computer · primed** first pulls each unchanged replica to establish its sync cursor. The extra step can prevent unchanged files from overwriting other agents’ edits.

**Publish** spans the release barrier through the last acknowledgement. **Verified** spans preparation through independent readback, including priming when used. Phase totals can differ from wall time because of scheduling and checks. **Over budget** marks runs beyond the 120 s window.

### B10 Multi-file publication

One actor submits all changes at once. Readers sampled the shared state while publication ran. Both systems passed all four sizes without an observed partial batch. Only one LayerFS sample interval overlapped publication per size, so this cannot establish atomicity for all schedules.

**Publication and independent readback · ms**

| Files | System | Sent | Ack | Kept | Conflicts | Outcome | Publish ms | Verified ms | Overlap |
| ---: | --- | ---: | ---: | ---: | ---: | --- | ---: | ---: | ---: |
| 1 | LayerFS | 1 | 1 | 1 | 0 | Pass | 10.60 | 275.90 | 1 |
| 1 | Computer | 1 | 1 | 1 | 0 | Pass | 56.69 | 362.50 | 12 |
| 10 | LayerFS | 1 | 1 | 1 | 0 | Pass | 9.03 | 312.58 | 1 |
| 10 | Computer | 1 | 1 | 1 | 0 | Pass | 60.83 | 433.82 | 12 |
| 100 | LayerFS | 1 | 1 | 1 | 0 | Pass | 12.18 | 347.48 | 1 |
| 100 | Computer | 1 | 1 | 1 | 0 | Pass | 118.74 | 1,002.24 | 13 |
| 1,000 | LayerFS | 1 | 1 | 1 | 0 | Pass | 20.29 | 799.38 | 1 |
| 1,000 | Computer | 1 | 1 | 1 | 0 | Pass | 609.89 | 6,531.80 | 16 |

**Workflow phases · ms**

| Files | System | Prepare | Prime + checks | Actors | Publish | Readback | Verified total |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | LayerFS | 90.91 | — | 32.10 | 10.60 | 50.24 | 275.90 |
| 1 | Computer | 55.32 | — | 66.90 | 56.69 | 179.66 | 362.50 |
| 10 | LayerFS | 115.27 | — | 29.74 | 9.03 | 51.00 | 312.58 |
| 10 | Computer | 52.11 | — | 85.72 | 60.83 | 230.93 | 433.82 |
| 100 | LayerFS | 109.62 | — | 45.42 | 12.18 | 66.72 | 347.48 |
| 100 | Computer | 123.63 | — | 302.77 | 118.74 | 445.33 | 1,002.24 |
| 1,000 | LayerFS | 118.13 | — | 175.62 | 20.29 | 193.59 | 799.38 |
| 1,000 | Computer | 596.83 | — | 2,267.26 | 609.89 | 2,853.09 | 6,531.80 |

[Back to results](#results-at-a-glance)

### B11 Concurrent readers and writers

One reader checks the current state while another view stays open. Both systems retained all 32 independent edits after Computer priming. Neither combined two writes to separate 4 KiB regions in one binary file. LayerFS reported a conflict. Computer acknowledged both writes and retained one.

**Publication and independent readback · ms**

| Writers | Case | System | Sent | Ack | Kept | Conflicts | Outcome | Publish ms | Verified ms | Overlap |
| ---: | --- | --- | ---: | ---: | ---: | ---: | --- | ---: | ---: | ---: |
| 2 | Separate ranges | LayerFS | 2 | 1 | 1 | 1 | Excess conflict | 12.97 | 348.29 | 1 |
| 2 | Separate ranges | Computer | 2 | 2 | 1 | 0 | Superseded | 80.45 | 437.91 | 9 |
| 2 | Separate ranges | Computer · primed | 2 | 2 | 1 | 0 | Superseded | 79.31 | 540.68 | 9 |
| 2 | Overlapping ranges | LayerFS | 2 | 1 | 1 | 1 | Conflict | 16.11 | 321.73 | 1 |
| 2 | Overlapping ranges | Computer | 2 | 2 | 1 | 0 | Superseded | 78.70 | 406.75 | 9 |
| 2 | Overlapping ranges | Computer · primed | 2 | 2 | 1 | 0 | Superseded | 77.26 | 533.28 | 7 |
| 2 | Writers + reader | LayerFS | 2 | 2 | 2 | 0 | Pass | 16.86 | 351.85 | 1 |
| 2 | Writers + reader | Computer | 2 | 2 | 1 | 0 | Superseded | 89.83 | 462.27 | 9 |
| 2 | Writers + reader | Computer · primed | 2 | 2 | 2 | 0 | Pass | 80.66 | 570.61 | 8 |
| 8 | Writers + reader | LayerFS | 8 | 8 | 8 | 0 | Pass | 40.81 | 647.16 | 1 |
| 8 | Writers + reader | Computer | 8 | 8 | 1 | 0 | Superseded | 240.91 | 783.72 | 6 |
| 8 | Writers + reader | Computer · primed | 8 | 8 | 8 | 0 | Pass | 229.80 | 1,129.03 | 6 |
| 32 | Writers + reader | LayerFS | 32 | 32 | 32 | 0 | Pass | 219.87 | 2,324.71 | 3 |
| 32 | Writers + reader | Computer | 32 | 32 | 1 | 0 | Superseded | 1,018.30 | 2,547.71 | 6 |
| 32 | Writers + reader | Computer · primed | 32 | 32 | 32 | 0 | Pass | 862.46 | 3,723.81 | 4 |

**Workflow phases · ms**

| Writers | Case | System | Prepare | Prime + checks | Actors | Publish | Readback | Verified total |
| ---: | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 2 | Separate ranges | LayerFS | 154.06 | — | 32.34 | 12.97 | 47.94 | 348.29 |
| 2 | Separate ranges | Computer | 63.00 | — | 92.55 | 80.45 | 196.80 | 437.91 |
| 2 | Separate ranges | Computer · primed | 66.50 | 143.59 | 64.05 | 79.31 | 181.58 | 540.68 |
| 2 | Overlapping ranges | LayerFS | 142.57 | — | 30.49 | 16.11 | 47.58 | 321.73 |
| 2 | Overlapping ranges | Computer | 68.33 | — | 86.82 | 78.70 | 167.38 | 406.75 |
| 2 | Overlapping ranges | Computer · primed | 68.86 | 142.51 | 64.30 | 77.26 | 175.31 | 533.28 |
| 2 | Writers + reader | LayerFS | 155.58 | — | 29.54 | 16.86 | 49.52 | 351.85 |
| 2 | Writers + reader | Computer | 66.96 | — | 102.97 | 89.83 | 196.41 | 462.27 |
| 2 | Writers + reader | Computer · primed | 69.53 | 142.33 | 75.38 | 80.66 | 195.90 | 570.61 |
| 8 | Writers + reader | LayerFS | 410.77 | — | 53.03 | 40.81 | 54.37 | 647.16 |
| 8 | Writers + reader | Computer | 225.47 | — | 127.49 | 240.91 | 183.89 | 783.72 |
| 8 | Writers + reader | Computer · primed | 220.26 | 355.45 | 110.28 | 229.80 | 203.75 | 1,129.03 |
| 32 | Writers + reader | LayerFS | 1,668.84 | — | 241.40 | 219.87 | 52.81 | 2,324.71 |
| 32 | Writers + reader | Computer | 866.00 | — | 379.56 | 1,018.30 | 276.30 | 2,547.71 |
| 32 | Writers + reader | Computer · primed | 844.40 | 1,353.04 | 370.24 | 862.46 | 287.63 | 3,723.81 |

[Back to results](#results-at-a-glance)

### B12 Concurrent publication

Each writer edits a different file from the same starting state. The controller releases all submissions together without merging or retrying them. Computer’s first reverse sync also transferred unchanged files. After priming, both systems retained 128 of 128 edits. LayerFS published faster at every width.

**Publication and independent readback · ms**

| Writers | System | Sent | Ack | Kept | Conflicts | Outcome | Publish ms | Verified ms |
| ---: | --- | ---: | ---: | ---: | ---: | --- | ---: | ---: |
| 2 | LayerFS | 2 | 2 | 2 | 0 | Pass | 15.42 | 194.98 |
| 2 | Computer | 2 | 2 | 1 | 0 | Superseded | 79.09 | 343.42 |
| 2 | Computer · primed | 2 | 2 | 2 | 0 | Pass | 69.53 | 460.60 |
| 4 | LayerFS | 4 | 4 | 4 | 0 | Pass | 20.83 | 281.73 |
| 4 | Computer | 4 | 4 | 1 | 0 | Superseded | 186.00 | 513.48 |
| 4 | Computer · primed | 4 | 4 | 4 | 0 | Pass | 121.17 | 602.04 |
| 8 | LayerFS | 8 | 8 | 8 | 0 | Pass | 59.96 | 552.20 |
| 8 | Computer | 8 | 8 | 1 | 0 | Superseded | 266.53 | 733.14 |
| 8 | Computer · primed | 8 | 8 | 8 | 0 | Pass | 229.44 | 1,009.55 |
| 16 | LayerFS | 16 | 16 | 16 | 0 | Pass | 76.37 | 980.79 |
| 16 | Computer | 16 | 16 | 1 | 0 | Superseded | 590.61 | 1,349.50 |
| 16 | Computer · primed | 16 | 16 | 16 | 0 | Pass | 466.30 | 1,880.59 |
| 32 | LayerFS | 32 | 32 | 32 | 0 | Pass | 224.45 | 2,012.23 |
| 32 | Computer | 32 | 32 | 1 | 0 | Superseded | 986.10 | 2,403.35 |
| 32 | Computer · primed | 32 | 32 | 32 | 0 | Pass | 868.65 | 3,686.43 |
| 64 | LayerFS | 64 | 64 | 64 | 0 | Pass | 457.14 | 4,212.70 |
| 64 | Computer | 64 | 64 | 1 | 0 | Superseded | 2,212.70 | 5,161.22 |
| 64 | Computer · primed | 64 | 64 | 64 | 0 | Pass | 1,680.64 | 7,929.34 |
| 128 | LayerFS | 128 | 128 | 128 | 0 | Pass | 1,786.61 | 9,605.80 |
| 128 | Computer | 128 | 128 | 1 | 0 | Superseded | 5,942.22 | 12,829.02 |
| 128 | Computer · primed | 128 | 128 | 128 | 0 | Pass | 3,441.18 | 17,995.14 |

**Workflow phases · ms**

| Writers | System | Prepare | Prime + checks | Actors | Publish | Readback | Verified total |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 2 | LayerFS | 95.66 | — | 31.50 | 15.42 | 50.04 | 194.98 |
| 2 | Computer | 64.96 | — | 85.08 | 79.09 | 114.16 | 343.42 |
| 2 | Computer · primed | 73.39 | 144.28 | 59.58 | 69.53 | 113.69 | 460.60 |
| 4 | LayerFS | 177.63 | — | 31.71 | 20.83 | 49.34 | 281.73 |
| 4 | Computer | 115.19 | — | 73.79 | 186.00 | 138.38 | 513.48 |
| 4 | Computer · primed | 99.33 | 173.53 | 68.81 | 121.17 | 139.01 | 602.04 |
| 8 | LayerFS | 382.73 | — | 56.09 | 59.96 | 49.81 | 552.20 |
| 8 | Computer | 215.53 | — | 124.61 | 266.53 | 126.37 | 733.14 |
| 8 | Computer · primed | 235.07 | 322.18 | 96.81 | 229.44 | 125.96 | 1,009.55 |
| 16 | LayerFS | 755.03 | — | 83.23 | 76.37 | 60.54 | 980.79 |
| 16 | Computer | 408.23 | — | 192.53 | 590.61 | 158.01 | 1,349.50 |
| 16 | Computer · primed | 407.59 | 635.33 | 203.42 | 466.30 | 167.83 | 1,880.59 |
| 32 | LayerFS | 1,550.92 | — | 176.81 | 224.45 | 51.22 | 2,012.23 |
| 32 | Computer | 852.21 | — | 396.45 | 986.10 | 168.47 | 2,403.35 |
| 32 | Computer · primed | 875.83 | 1,394.82 | 352.49 | 868.65 | 194.52 | 3,686.43 |
| 64 | LayerFS | 3,232.88 | — | 440.91 | 457.14 | 65.01 | 4,212.70 |
| 64 | Computer | 1,999.73 | — | 715.03 | 2,212.70 | 233.58 | 5,161.22 |
| 64 | Computer · primed | 1,945.12 | 3,296.59 | 737.64 | 1,680.64 | 269.18 | 7,929.34 |
| 128 | LayerFS | 6,849.29 | — | 860.41 | 1,786.61 | 79.78 | 9,605.80 |
| 128 | Computer | 5,052.71 | — | 1,483.37 | 5,942.22 | 350.59 | 12,829.02 |
| 128 | Computer · primed | 4,755.00 | 7,991.44 | 1,388.14 | 3,441.18 | 419.17 | 17,995.14 |

[Back to results](#results-at-a-glance)

### B13 Merge and conflict detection

When eight writers changed the same line, both systems retained one edit. LayerFS reported seven conflicts. Computer returned eight completed syncs without a conflict signal. The seven other proposals remained available locally on each system. LayerFS combined edits to different lines and a rename with an edit. Both systems accepted identical edits.

**Publication and independent readback · ms**

| Writers | Case | System | Sent | Ack | Kept | Conflicts | Outcome | Publish ms | Verified ms |
| ---: | --- | --- | ---: | ---: | ---: | ---: | --- | ---: | ---: |
| 2 | Binary | LayerFS | 2 | 1 | 1 | 1 | Conflict | 15.95 | 189.06 |
| 2 | Binary | Computer | 2 | 2 | 1 | 0 | Superseded | 84.60 | 382.98 |
| 2 | Binary | Computer · primed | 2 | 2 | 1 | 0 | Superseded | 72.53 | 487.28 |
| 2 | Delete / edit | LayerFS | 2 | 1 | 1 | 1 | Conflict | 16.92 | 192.08 |
| 2 | Delete / edit | Computer | 2 | 2 | 1 | 0 | Superseded | 77.78 | 364.05 |
| 2 | Delete / edit | Computer · primed | 2 | 2 | 1 | 0 | Superseded | 63.10 | 440.05 |
| 2 | Identical edits | LayerFS | 2 | 2 | 2 | 0 | Pass | 15.51 | 186.93 |
| 2 | Identical edits | Computer | 2 | 2 | 2 | 0 | Pass | 70.90 | 381.44 |
| 2 | Different lines | LayerFS | 2 | 2 | 2 | 0 | Pass | 13.03 | 184.68 |
| 2 | Different lines | Computer | 2 | 2 | 1 | 0 | Superseded | 80.52 | 359.73 |
| 2 | Different lines | Computer · primed | 2 | 2 | 1 | 0 | Superseded | 84.26 | 480.10 |
| 2 | Same line | LayerFS | 2 | 1 | 1 | 1 | Conflict | 19.33 | 199.94 |
| 2 | Same line | Computer | 2 | 2 | 1 | 0 | Superseded | 78.94 | 357.76 |
| 2 | Same line | Computer · primed | 2 | 2 | 1 | 0 | Superseded | 71.31 | 481.83 |
| 2 | Rename / edit | LayerFS | 2 | 2 | 2 | 0 | Pass | 18.41 | 208.13 |
| 2 | Rename / edit | Computer | 2 | 2 | 1 | 0 | Superseded | 69.27 | 343.63 |
| 2 | Rename / edit | Computer · primed | 2 | 2 | 1 | 0 | Superseded | 64.28 | 441.79 |
| 2 | Separate files | LayerFS | 2 | 2 | 2 | 0 | Pass | 16.25 | 200.23 |
| 2 | Separate files | Computer | 2 | 2 | 1 | 0 | Superseded | 74.32 | 338.06 |
| 2 | Separate files | Computer · primed | 2 | 2 | 2 | 0 | Pass | 74.14 | 477.26 |
| 8 | 0 on one line | LayerFS | 8 | 8 | 8 | 0 | Pass | 63.76 | 523.96 |
| 8 | 0 on one line | Computer | 8 | 8 | 1 | 0 | Superseded | 241.48 | 728.45 |
| 8 | 0 on one line | Computer · primed | 8 | 8 | 8 | 0 | Pass | 231.80 | 1,039.19 |
| 8 | 2 on one line | LayerFS | 8 | 7 | 7 | 1 | Conflict | 63.50 | 544.07 |
| 8 | 2 on one line | Computer | 8 | 8 | 1 | 0 | Superseded | 227.98 | 676.98 |
| 8 | 2 on one line | Computer · primed | 8 | 8 | 7 | 0 | Superseded | 220.50 | 1,018.18 |
| 8 | 4 on one line | LayerFS | 8 | 5 | 5 | 3 | Conflict | 55.54 | 506.18 |
| 8 | 4 on one line | Computer | 8 | 8 | 1 | 0 | Superseded | 233.73 | 733.55 |
| 8 | 4 on one line | Computer · primed | 8 | 8 | 5 | 0 | Superseded | 243.45 | 1,119.96 |
| 8 | 8 on one line | LayerFS | 8 | 1 | 1 | 7 | Conflict | 62.81 | 523.26 |
| 8 | 8 on one line | Computer | 8 | 8 | 1 | 0 | Superseded | 254.32 | 706.37 |
| 8 | 8 on one line | Computer · primed | 8 | 8 | 1 | 0 | Superseded | 251.79 | 1,037.31 |

**Workflow phases · ms**

| Writers | Case | System | Prepare | Prime + checks | Actors | Publish | Readback | Verified total |
| ---: | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 2 | Binary | LayerFS | 92.30 | — | 28.22 | 15.95 | 51.11 | 189.06 |
| 2 | Binary | Computer | 62.53 | — | 104.98 | 84.60 | 130.77 | 382.98 |
| 2 | Binary | Computer · primed | 69.13 | 178.24 | 60.23 | 72.53 | 107.01 | 487.28 |
| 2 | Delete / edit | LayerFS | 96.16 | — | 28.44 | 16.92 | 48.64 | 192.08 |
| 2 | Delete / edit | Computer | 65.15 | — | 84.95 | 77.78 | 136.06 | 364.05 |
| 2 | Delete / edit | Computer · primed | 61.56 | 141.72 | 59.54 | 63.10 | 114.03 | 440.05 |
| 2 | Identical edits | LayerFS | 92.86 | — | 29.72 | 15.51 | 47.28 | 186.93 |
| 2 | Identical edits | Computer | 85.83 | — | 97.30 | 70.90 | 127.32 | 381.44 |
| 2 | Different lines | LayerFS | 93.75 | — | 27.88 | 13.03 | 48.27 | 184.68 |
| 2 | Different lines | Computer | 61.02 | — | 87.03 | 80.52 | 131.06 | 359.73 |
| 2 | Different lines | Computer · primed | 62.66 | 129.73 | 76.38 | 84.26 | 126.93 | 480.10 |
| 2 | Same line | LayerFS | 93.04 | — | 34.37 | 19.33 | 51.62 | 199.94 |
| 2 | Same line | Computer | 76.72 | — | 90.08 | 78.94 | 111.93 | 357.76 |
| 2 | Same line | Computer · primed | 67.07 | 135.26 | 58.29 | 71.31 | 149.80 | 481.83 |
| 2 | Rename / edit | LayerFS | 97.42 | — | 36.35 | 18.41 | 54.09 | 208.13 |
| 2 | Rename / edit | Computer | 68.36 | — | 89.04 | 69.27 | 116.85 | 343.63 |
| 2 | Rename / edit | Computer · primed | 65.09 | 137.01 | 61.33 | 64.28 | 113.98 | 441.79 |
| 2 | Separate files | LayerFS | 94.59 | — | 26.98 | 16.25 | 60.97 | 200.23 |
| 2 | Separate files | Computer | 73.23 | — | 75.92 | 74.32 | 114.50 | 338.06 |
| 2 | Separate files | Computer · primed | 72.30 | 152.23 | 62.58 | 74.14 | 115.88 | 477.26 |
| 8 | 0 on one line | LayerFS | 355.53 | — | 49.03 | 63.76 | 53.00 | 523.96 |
| 8 | 0 on one line | Computer | 228.51 | — | 129.07 | 241.48 | 129.24 | 728.45 |
| 8 | 0 on one line | Computer · primed | 229.43 | 325.19 | 113.14 | 231.80 | 139.50 | 1,039.19 |
| 8 | 2 on one line | LayerFS | 374.02 | — | 50.39 | 63.50 | 52.98 | 544.07 |
| 8 | 2 on one line | Computer | 208.77 | — | 123.13 | 227.98 | 117.01 | 676.98 |
| 8 | 2 on one line | Computer · primed | 225.19 | 329.34 | 105.81 | 220.50 | 137.24 | 1,018.18 |
| 8 | 4 on one line | LayerFS | 359.48 | — | 34.77 | 55.54 | 53.77 | 506.18 |
| 8 | 4 on one line | Computer | 220.43 | — | 120.16 | 233.73 | 159.11 | 733.55 |
| 8 | 4 on one line | Computer · primed | 222.34 | 375.74 | 105.92 | 243.45 | 172.25 | 1,119.96 |
| 8 | 8 on one line | LayerFS | 357.50 | — | 48.66 | 62.81 | 51.64 | 523.26 |
| 8 | 8 on one line | Computer | 208.07 | — | 115.37 | 254.32 | 128.53 | 706.37 |
| 8 | 8 on one line | Computer · primed | 225.35 | 328.38 | 100.88 | 251.79 | 130.75 | 1,037.31 |

[Back to results](#results-at-a-glance)

### B14 Parallel coding agents

The agents are deterministic Python processes. Each edits a separate set of files and submits once. At 32 agents the primed comparison retained all 32 tasks on both systems. At 64 agents LayerFS finished in 7.96 s. Computer eventually retained 42 tasks on first pull and 64 after priming. Both Computer runs exceeded the 120 s window, so neither receives a speed ratio.

**Publication and independent readback · ms**

| Agents | System | Sent | Ack | Kept | Conflicts | Outcome | Publish ms | Verified ms |
| ---: | --- | ---: | ---: | ---: | ---: | --- | ---: | ---: |
| 1 | LayerFS | 1 | 1 | 1 | 0 | Pass | 11.51 | 190.17 |
| 1 | Computer | 1 | 1 | 1 | 0 | Pass | 113.11 | 892.31 |
| 4 | LayerFS | 4 | 4 | 4 | 0 | Pass | 29.60 | 372.63 |
| 4 | Computer | 4 | 4 | 1 | 0 | Superseded | 361.60 | 1,995.16 |
| 4 | Computer · primed | 4 | 4 | 4 | 0 | Pass | 161.36 | 2,385.05 |
| 8 | LayerFS | 8 | 8 | 8 | 0 | Pass | 111.02 | 731.13 |
| 8 | Computer | 8 | 8 | 1 | 0 | Superseded | 1,089.80 | 4,947.13 |
| 8 | Computer · primed | 8 | 8 | 8 | 0 | Pass | 308.22 | 6,263.22 |
| 16 | LayerFS | 16 | 16 | 16 | 0 | Pass | 226.19 | 1,454.37 |
| 16 | Computer | 16 | 16 | 1 | 0 | Superseded | 4,168.98 | 13,651.60 |
| 16 | Computer · primed | 16 | 16 | 16 | 0 | Pass | 1,162.91 | 14,208.19 |
| 32 | LayerFS | 32 | 32 | 32 | 0 | Pass | 781.03 | 3,343.37 |
| 32 | Computer | 32 | 32 | 20 | 0 | Superseded | 17,149.78 | 47,783.47 |
| 32 | Computer · primed | 32 | 32 | 32 | 0 | Pass | 1,549.07 | 47,491.69 |
| 64 | LayerFS | 64 | 64 | 64 | 0 | Pass | 2,891.33 | 7,962.23 |
| 64 | Computer | 64 | 64 | 42 | 0 | Over budget | 72,758.58 | 193,927.96 |
| 64 | Computer · primed | 64 | 64 | 64 | 0 | Over budget | 3,951.68 | 185,917.72 |

**Workflow phases · ms**

| Agents | System | Prepare | Prime + checks | Actors | Publish | Readback | Verified total |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | LayerFS | 59.85 | — | 45.42 | 11.51 | 71.53 | 190.17 |
| 1 | Computer | 129.97 | — | 316.94 | 113.11 | 332.19 | 892.31 |
| 4 | LayerFS | 193.91 | — | 52.28 | 29.60 | 94.89 | 372.63 |
| 4 | Computer | 392.19 | — | 238.69 | 361.60 | 1,002.60 | 1,995.16 |
| 4 | Computer · primed | 365.07 | 705.95 | 172.87 | 161.36 | 979.64 | 2,385.05 |
| 8 | LayerFS | 402.72 | — | 74.96 | 111.02 | 139.19 | 731.13 |
| 8 | Computer | 1,437.77 | — | 447.22 | 1,089.80 | 1,972.21 | 4,947.13 |
| 8 | Computer · primed | 1,415.40 | 2,461.35 | 277.92 | 308.22 | 1,800.15 | 6,263.22 |
| 16 | LayerFS | 826.97 | — | 186.89 | 226.19 | 207.22 | 1,454.37 |
| 16 | Computer | 4,717.59 | — | 918.64 | 4,168.98 | 3,846.22 | 13,651.60 |
| 16 | Computer · primed | 4,800.20 | 3,580.72 | 860.73 | 1,162.91 | 3,803.41 | 14,208.19 |
| 32 | LayerFS | 1,674.92 | — | 458.41 | 781.03 | 419.95 | 3,343.37 |
| 32 | Computer | 19,709.02 | — | 2,175.92 | 17,149.78 | 8,748.40 | 47,783.47 |
| 32 | Computer · primed | 19,969.94 | 14,932.68 | 2,111.05 | 1,549.07 | 8,928.84 | 47,491.69 |
| 64 | LayerFS | 3,379.25 | — | 903.31 | 2,891.33 | 769.96 | 7,962.23 |
| 64 | Computer | 91,395.38 | — | 5,737.57 | 72,758.58 | 24,036.22 | 193,927.96 |
| 64 | Computer · primed | 94,587.34 | 57,947.75 | 6,313.74 | 3,951.68 | 23,117.04 | 185,917.72 |

[Back to results](#results-at-a-glance)

### B15 Speculative execution

Only the predetermined winner publishes. Both systems kept the winner and isolated the other candidates. At 64 candidates Computer finished verification sooner. Discarding 63 workspaces took 1.47 s on LayerFS, while destroying the losing Computer executors took 6.28 s. This does not establish physical space reclamation.

**Publication and independent readback · ms**

| Candidates | System | Sent | Ack | Kept | Conflicts | Outcome | Publish ms | Verified ms |
| ---: | --- | ---: | ---: | ---: | ---: | --- | ---: | ---: |
| 1 | LayerFS | 1 | 1 | 1 | 0 | Pass | 9.82 | 146.79 |
| 1 | Computer | 1 | 1 | 1 | 0 | Pass | 66.79 | 423.78 |
| 4 | LayerFS | 1 | 1 | 1 | 0 | Pass | 10.08 | 321.36 |
| 4 | Computer | 1 | 1 | 1 | 0 | Pass | 62.82 | 479.59 |
| 16 | LayerFS | 1 | 1 | 1 | 0 | Pass | 10.79 | 983.99 |
| 16 | Computer | 1 | 1 | 1 | 0 | Pass | 53.79 | 975.89 |
| 64 | LayerFS | 1 | 1 | 1 | 0 | Pass | 19.97 | 3,843.08 |
| 64 | Computer | 1 | 1 | 1 | 0 | Pass | 63.75 | 3,084.12 |

**Workflow phases · ms**

| Candidates | System | Prepare | Prime + checks | Actors | Publish | Readback | Verified total |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | LayerFS | 52.45 | — | 29.89 | 9.82 | 47.49 | 146.79 |
| 1 | Computer | 53.60 | — | 74.41 | 66.79 | 141.95 | 423.78 |
| 4 | LayerFS | 203.54 | — | 33.39 | 10.08 | 64.36 | 321.36 |
| 4 | Computer | 90.67 | — | 74.77 | 62.82 | 168.23 | 479.59 |
| 16 | LayerFS | 813.50 | — | 97.67 | 10.79 | 47.14 | 983.99 |
| 16 | Computer | 401.41 | — | 185.63 | 53.79 | 115.63 | 975.89 |
| 64 | LayerFS | 3,322.42 | — | 414.78 | 19.97 | 53.03 | 3,843.08 |
| 64 | Computer | 1,348.43 | — | 771.00 | 63.75 | 115.66 | 3,084.12 |

**Winner selection and disposal · ms**

| Candidates | System | Winner ID | Discard | Through discard |
| ---: | --- | ---: | ---: | ---: |
| 1 | LayerFS | 0 | 0.00 | 151.63 |
| 1 | Computer | 0 | 0.02 | 427.66 |
| 4 | LayerFS | 3 | 43.17 | 369.06 |
| 4 | Computer | 3 | 453.99 | 936.74 |
| 16 | LayerFS | 15 | 244.65 | 1,233.03 |
| 16 | Computer | 15 | 1,760.60 | 2,742.06 |
| 64 | LayerFS | 63 | 1,474.17 | 5,321.77 |
| 64 | Computer | 63 | 6,283.14 | 9,372.46 |

[Back to results](#results-at-a-glance)

### B16 Recursive branch trees

Each child inherits the changes of its ancestors and adds a record. The verifier checks every head and namespace. Counts include the root. Up to four creators ran concurrently. The tested Computer API has no equivalent persistent branch tree.

**LayerFS · inherited branches**

| Fan-out | Depth | Nodes incl. root | Create ms | Verified ms |
| ---: | ---: | ---: | ---: | ---: |
| 2 | 2 | 7 | 35.23 | 55.68 |
| 2 | 4 | 31 | 110.30 | 164.67 |
| 2 | 6 | 127 | 385.75 | 617.31 |
| 2 | 8 | 511 | 1,427.11 | 2,257.74 |
| 4 | 4 | 341 | 1,011.77 | 1,606.29 |

[Back to results](#results-at-a-glance)

## Synchronization and recovery

### B17 Distributed synchronization

Two independent executors alternate 4 KiB writes. Traffic shaping adds delay to real backend links inside one VM. LayerFS uses PostgreSQL and a clean workspace commit to refresh. Computer uses explicit pull and push with a local DO. All 48 transfers verified. LayerFS acknowledged sooner, while Computer delivered the value to the other reader sooner at every delay.

**Two independent executors · mean over six transfers · ms**

| Added RTT | LayerFS ack | Computer ack | LayerFS visible | Computer visible |
| ---: | ---: | ---: | ---: | ---: |
| 0 ms | 51.10 | 53.76 | 246.89 | 115.37 |
| 5 ms | 79.47 | 86.65 | 459.16 | 171.64 |
| 25 ms | 186.65 | 211.78 | 1,619.09 | 355.76 |
| 80 ms | 485.75 | 557.93 | 4,746.49 | 871.54 |

[Back to results](#results-at-a-glance)

### B18 Fault recovery

Neither system showed a missing acknowledged write or duplicate effect. Local serving-process restarts were faster on the LayerFS route. The two restart boundaries differ. A missing write before dispatch is expected. These cases do not simulate disk failure or power loss.

**Local recovery · ms**

| Fault | When | LayerFS | Computer | LayerFS state | Computer state |
| --- | --- | ---: | ---: | ---: | ---: |
| backend exit | before send | 8.44 | 429.15 | absent | absent |
| backend exit | in flight | 8.62 | 405.59 | absent | absent |
| backend exit | after ack | 8.75 | 409.92 | present | present |
| client exit | before send | 16.15 | 14.29 | absent | absent |
| client exit | in flight | 18.39 | 19.86 | present | present |
| client exit | after ack | 14.43 | 12.87 | present | present |
| link cut | before send | 7.40 | 6.88 | absent | absent |
| link cut | in flight | 13.13 | 13.16 | present | present |
| link cut | after ack | 7.70 | 5.10 | present | present |
| lost ack | in flight | 7.28 | 5.15 | present | present |

[Back to results](#results-at-a-glance)

### B19 Developer workflows

Both systems completed all 16 measurements. The scripts install dependencies offline, check TypeScript, search source files and run tests after a refactor. The time difference narrows on CPU-heavy type checking.

**Command through synchronization · ms**

| Operation | LayerFS cold | Computer cold | LayerFS warm | Computer warm |
| --- | ---: | ---: | ---: | ---: |
| Offline npm install | 372.54 | 698.02 | 306.20 | 334.42 |
| TypeScript check | 911.67 | 1,233.88 | 842.92 | 900.85 |
| Source search | 103.43 | 457.86 | 46.42 | 66.78 |
| Refactor and test | 217.79 | 885.39 | 161.91 | 533.79 |

[Back to results](#results-at-a-glance)

### B20 Sustained agent workload

Each task checks the previous 4 KiB block, replaces it and reopens it. Both passed every checkpoint. LayerFS runs a local process followed by a CLI commit and retains 1,000 revisions. Computer uses runtime.exec with automatic sync. The LayerFS database measure includes the journal and history. Computer reports current-state SQLite databaseSize.

**LayerFS · cumulative times and reported database size**

| Tasks | Total ms | Median ms | P95 ms | Database B |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 27.13 | 27.13 | 27.13 | 504,968 |
| 10 | 321.24 | 24.95 | 91.72 | 904,584 |
| 100 | 2,726.03 | 25.35 | 32.76 | 1,453,544 |
| 250 | 6,815.94 | 25.49 | 34.15 | 2,577,360 |
| 500 | 13,519.08 | 25.60 | 34.10 | 5,873,488 |
| 750 | 20,138.85 | 25.55 | 33.23 | 7,842,304 |
| 1,000 | 26,742.37 | 25.50 | 33.04 | 10,252,288 |

**Computer · cumulative times and reported database size**

| Tasks | Total ms | Median ms | P95 ms | Database B |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 62.12 | 62.12 | 62.12 | 184,320 |
| 10 | 573.12 | 56.80 | 62.12 | 184,320 |
| 100 | 5,734.77 | 56.01 | 69.21 | 184,320 |
| 250 | 14,014.75 | 54.63 | 65.36 | 184,320 |
| 500 | 27,887.67 | 53.89 | 67.01 | 184,320 |
| 750 | 41,663.74 | 53.72 | 66.73 | 184,320 |
| 1,000 | 55,275.37 | 53.50 | 65.84 | 184,320 |

[Back to results](#results-at-a-glance)

## API diagnostics

These four tests isolate the client path and the write contract. Their timings are separate from the native filesystem results. [Client measurements](https://github.com/Ephemeral-AI-Lab/layerfs-vs-cloudflare-computer/blob/c10297507e0173f132de60d669c980cf1f417b67/evidence/paired.jsonl) · [In-process batches](https://github.com/Ephemeral-AI-Lab/layerfs-vs-cloudflare-computer/blob/c10297507e0173f132de60d669c980cf1f417b67/evidence/sdk-pair.json)

### D01 LayerFS Node SDK and CLI

LayerFS 2.0.2 used a resident Node SDK or launched the CLI once per operation. Each client issued 16 calls. On a shared target, clients wrote distinct paths. The table gives median call latency and whole-batch time in milliseconds. With one client on a shared target, the SDK read faster and the CLI wrote faster.

| Target | Clients | Operation | Calls | SDK p50 | CLI p50 | SDK batch | CLI batch |
| --- | ---: | --- | ---: | ---: | ---: | ---: | ---: |
| Shared | 1 | Mixed | 16 | 1.180 | 5.303 | 137.13 | 97.94 |
| Shared | 1 | Read | 16 | 0.469 | 4.369 | 8.06 | 70.77 |
| Shared | 1 | Write | 16 | 15.588 | 7.739 | 252.43 | 126.42 |
| Shared | 2 | Mixed | 32 | 1.015 | 5.331 | 91.97 | 100.20 |
| Shared | 2 | Read | 32 | 0.548 | 4.280 | 11.75 | 71.98 |
| Shared | 2 | Write | 32 | 3.935 | 7.335 | 133.25 | 122.62 |
| Shared | 4 | Mixed | 64 | 2.069 | 6.296 | 113.24 | 140.33 |
| Shared | 4 | Read | 64 | 1.271 | 5.037 | 23.86 | 87.39 |
| Shared | 4 | Write | 64 | 9.792 | 15.721 | 188.27 | 262.81 |
| Shared | 8 | Mixed | 128 | 5.789 | 9.272 | 522.25 | 342.20 |
| Shared | 8 | Read | 128 | 2.240 | 9.232 | 45.08 | 165.04 |
| Shared | 8 | Write | 128 | 44.880 | 32.045 | 863.79 | 537.94 |
| Shared | 16 | Mixed | 256 | 6.375 | 24.386 | 1,845.96 | 692.01 |
| Shared | 16 | Read | 256 | 3.871 | 17.940 | 87.76 | 325.12 |
| Shared | 16 | Write | 256 | 190.657 | 73.789 | 3,235.81 | 1,212.75 |
| Independent | 1 | Mixed | 16 | 0.830 | 5.227 | 119.06 | 99.47 |
| Independent | 1 | Read | 16 | 0.507 | 4.153 | 8.87 | 68.11 |
| Independent | 1 | Write | 16 | 15.053 | 7.101 | 234.29 | 115.03 |
| Independent | 2 | Mixed | 32 | 1.251 | 5.341 | 353.22 | 101.90 |
| Independent | 2 | Read | 32 | 0.480 | 4.287 | 9.08 | 71.38 |
| Independent | 2 | Write | 32 | 24.755 | 7.806 | 386.82 | 126.95 |
| Independent | 4 | Mixed | 64 | 1.493 | 6.552 | 224.30 | 115.01 |
| Independent | 4 | Read | 64 | 0.522 | 5.305 | 12.40 | 88.42 |
| Independent | 4 | Write | 64 | 25.219 | 8.091 | 437.51 | 134.73 |
| Independent | 8 | Mixed | 128 | 1.249 | 10.610 | 216.31 | 175.52 |
| Independent | 8 | Read | 128 | 0.767 | 9.013 | 16.44 | 161.30 |
| Independent | 8 | Write | 128 | 26.981 | 11.022 | 451.58 | 184.96 |
| Independent | 16 | Mixed | 256 | 1.496 | 19.527 | 250.56 | 354.87 |
| Independent | 16 | Read | 256 | 1.776 | 18.325 | 31.04 | 328.52 |
| Independent | 16 | Write | 256 | 32.178 | 22.815 | 556.12 | 378.53 |

### D02 In-process batches

Each batch ran 512 sequential operations. The Node SDK committed each guarded write. Computer ran the loop inside one Durable Object request. Those different commit boundaries affect the interpretation of the totals.

| Operation | Calls | LayerFS SDK total (ms) | Computer total (ms) |
| --- | ---: | ---: | ---: |
| Write | 512 | 8,214.48 | 93 |
| Read | 512 | 319.81 | 65 |
| Mixed | 512 | 4,376.54 | 61 |

### D03 Local HTTP

Both services were ready when timing began. Each client issued 16 requests. LayerFS used the resident SDK behind a local HTTP service. Computer used a local Worker and Durable Object. Median call latency and total batch time are in milliseconds.

| Target | Clients | Operation | Calls | LayerFS p50 | Computer p50 | LayerFS batch | Computer batch |
| --- | ---: | --- | ---: | ---: | ---: | ---: | ---: |
| Shared | 1 | Mixed | 16 | 2.275 | 1.804 | 164.34 | 29.12 |
| Shared | 1 | Read | 16 | 1.477 | 1.697 | 25.96 | 33.75 |
| Shared | 1 | Write | 16 | 16.100 | 1.743 | 274.51 | 30.39 |
| Shared | 2 | Mixed | 32 | 2.340 | 2.200 | 126.04 | 39.55 |
| Shared | 2 | Read | 32 | 1.458 | 2.281 | 28.13 | 43.14 |
| Shared | 2 | Write | 32 | 4.749 | 2.650 | 83.13 | 46.81 |
| Shared | 4 | Mixed | 64 | 3.225 | 4.095 | 135.35 | 67.67 |
| Shared | 4 | Read | 64 | 2.044 | 3.484 | 45.20 | 63.83 |
| Shared | 4 | Write | 64 | 10.327 | 4.855 | 215.88 | 80.64 |
| Shared | 8 | Mixed | 128 | 4.358 | 7.830 | 513.82 | 132.66 |
| Shared | 8 | Read | 128 | 3.290 | 7.439 | 58.41 | 128.46 |
| Shared | 8 | Write | 128 | 54.195 | 8.964 | 894.45 | 141.08 |
| Shared | 16 | Mixed | 256 | 7.856 | 15.323 | 2,025.77 | 243.98 |
| Shared | 16 | Read | 256 | 5.899 | 11.226 | 104.87 | 189.95 |
| Shared | 16 | Write | 256 | 183.547 | 17.238 | 3,210.11 | 286.94 |
| Independent | 1 | Mixed | 16 | 1.854 | 1.560 | 123.25 | 27.63 |
| Independent | 1 | Read | 16 | 1.186 | 1.167 | 19.97 | 20.35 |
| Independent | 1 | Write | 16 | 15.597 | 1.910 | 246.45 | 34.05 |
| Independent | 2 | Mixed | 32 | 2.272 | 2.212 | 186.50 | 38.73 |
| Independent | 2 | Read | 32 | 1.214 | 2.107 | 22.56 | 36.35 |
| Independent | 2 | Write | 32 | 24.637 | 2.498 | 384.45 | 44.20 |
| Independent | 4 | Mixed | 64 | 2.112 | 4.410 | 245.86 | 69.54 |
| Independent | 4 | Read | 64 | 1.236 | 3.011 | 22.72 | 53.59 |
| Independent | 4 | Write | 64 | 28.691 | 4.511 | 480.44 | 84.91 |
| Independent | 8 | Mixed | 128 | 2.596 | 7.759 | 224.28 | 124.45 |
| Independent | 8 | Read | 128 | 2.098 | 5.679 | 37.69 | 97.19 |
| Independent | 8 | Write | 128 | 27.249 | 9.776 | 780.09 | 162.29 |
| Independent | 16 | Mixed | 256 | 5.217 | 13.910 | 247.22 | 223.60 |
| Independent | 16 | Read | 256 | 4.114 | 10.652 | 69.46 | 170.23 |
| Independent | 16 | Write | 256 | 29.822 | 18.211 | 531.32 | 293.51 |

### D04 Same-key contention

Each writer submitted one value in each of five rounds. The LayerFS SDK guarded against a stale base. Computer accepted unconditional writes. Each system retained one final value per round, with no torn values observed. Superseded writes reflect overwrite semantics.

| Writers | Offered per system | LayerFS accepted | LayerFS conflicts | Computer accepted | Computer superseded | LayerFS kept | Computer kept |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 5 | 5 | 0 | 5 | 0 | 5 | 5 |
| 2 | 10 | 5 | 5 | 10 | 5 | 5 | 5 |
| 4 | 20 | 5 | 15 | 20 | 15 | 5 | 5 |
| 8 | 40 | 5 | 35 | 40 | 35 | 5 | 5 |
| 16 | 80 | 5 | 75 | 80 | 75 | 5 | 5 |
| 32 | 160 | 5 | 155 | 160 | 155 | 5 | 5 |
| 64 | 320 | 5 | 315 | 320 | 315 | 5 | 5 |

[Back to results](#results-at-a-glance)

## Verify without running workloads

Use Python 3.11 in the root of the [benchmark repository at this revision](https://github.com/Ephemeral-AI-Lab/layerfs-vs-cloudflare-computer/tree/c10297507e0173f132de60d669c980cf1f417b67). The scripts and evidence live there.

```sh
sha256sum -c SHA256SUMS
python3 -B benchmark/audit.py
python3 -B benchmark/build_report.py | cmp - docs/index.html
```

The [campaign archive](https://github.com/Ephemeral-AI-Lab/layerfs-vs-cloudflare-computer/blob/c10297507e0173f132de60d669c980cf1f417b67/benchmark/evidence.tar.gz) contains 97 scheduled cases and 27 targeted controls. The [control inputs](https://github.com/Ephemeral-AI-Lab/layerfs-vs-cloudflare-computer/tree/c10297507e0173f132de60d669c980cf1f417b67/evidence/) supply seven more workload groups and four client diagnostics. The [case ledger](https://github.com/Ephemeral-AI-Lab/layerfs-vs-cloudflare-computer/blob/c10297507e0173f132de60d669c980cf1f417b67/benchmark/MATRIX.md) lists the main campaign measurements. For a new run, follow the isolation requirements in the [run guide](https://github.com/Ephemeral-AI-Lab/layerfs-vs-cloudflare-computer/blob/c10297507e0173f132de60d669c980cf1f417b67/benchmark/RUN.md).
