# Native WinFsp results for #1217

Local observations from 2026-12-26. See the [registered experiment](measurement.md),
[identities and commands](measurement-run.md) and [raw observations](observations.txt).
The question was how the draft changed on Windows with PostgreSQL and SQLite.
The released product has no matching native route. A is the earlier
draft, B the checkpoint implementation with a newer upstream.
Both include scope outside the owner-approved PostgreSQL experiment.
The [follow-up](measurement-append-results.md) covers a subsequent
write-path fix, with direct NTFS extent counts on new inputs. The
[SMB compiler observations](../../../tools/windows-smb/measurement.md#compiler-results)
use a separate Linux Store. Neither experiment replaces a v1 row.

## Outcome

All 14 registered processes and all 14 independent verifiers completed
within their walls. Every mount drained its opens and lookups and the
owner exited. No row was replaced. No matched A/B pair crossed a
threshold on the recorded metrics. PASS below covers the command,
input checks and verification. The NTFS allocation limitation is
reported separately.
This is one sample per case, in a fixed order. There is no variance
estimate, repeatability claim or release qualification.

| Route and case | A or E ms | B or P ms | Δ ns | Δ total | Δ WS B | Δ peak B | Δ Store B | Δ overlay B | Δ export B |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| PG M | 225.089 | 209.888 | -15201200 | -6.75% | +90112 | +90112 | 0 | 0 | 0 |
| PG R | 618.737 | 634.043 | +15305800 | +2.47% | +73728 | +73728 | 0 | 0 | 0 |
| PG C | 275.508 | 289.415 | +13907000 | +5.05% | +77824 | +122880 | 0 | 0 | 0 |
| SQL M | 660.544 | 686.131 | +25587280 | +3.87% | +57344 | +57344 | 0 | 0 | 0 |
| SQL R | 2627.226 | 2610.653 | -16572710 | -0.63% | -479232 | -479232 | 0 | 0 | 0 |
| SQL C | 847.687 | 827.713 | -19974150 | -2.36% | +102400 | +212992 | 0 | 0 | 0 |
| SQL E-P | 756.227 | 748.462 | -7764520 | -1.03% | +77824 | +32768 | 0 | 0 | +1051018 |

| Route and case | Δ WS | Δ peak | Δ Store | Δ overlay | Flag |
| --- | ---: | ---: | ---: | ---: | --- |
| PG M | +0.52% | +0.52% | 0.00% | 0.00% | none |
| PG R | +0.20% | +0.20% | 0.00% | 0.00% | none |
| PG C | +0.30% | +0.41% | 0.00% | 0.00% | none |
| SQL M | +0.43% | +0.43% | 0.00% | 0.00% | none |
| SQL R | -1.36% | -1.36% | 0.00% | 0.00% | none |
| SQL C | +0.45% | +0.90% | 0.00% | 0.00% | none |
| SQL E-P | +0.46% | +0.18% | 0.00% | 0.00% | none |

Δ is B minus A and 100 × Δ / A. For the last row both runs are on B.
E ends after the edit. P saves the pending state and waits for a receipt.
P minus E includes different boot and mount costs. The export itself
took 36.274 ms inside P and produced a file of 1051018 bytes.
The separate verifier checked the original Branch and then recovered
that export. E and P have different output contracts. Neither publishes
a Commit. The [restart tests](checkpoint-results.md) address survival
across guest faults separately.

## Time and checks

PG uses the PostgreSQL launcher on the Windows host. SQL uses the CLI
and a local NTFS Store in a fresh Windows guest. M ends at readiness,
R includes a tree walk and file reads, C includes writing, renaming and
Commit. The client clock is Stopwatch (QPC at 10 MHz on the host and
100 MHz in the guest). The first five numeric columns are elapsed ns
from pre-launch to the selected acknowledgement and its diagnostic
parts. A zero part means the operation was outside that case. Individual
parts have no separate cache verdict. The last two times are whole
command walls in ns, including detach, with limits 15 s and 9.5 s.

| Case | Total | Mount | Read | Edit | Commit or export | Wall | Verify wall | Verdict |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| PG-Ma | 225089200 | 225089200 | 0 | 0 | 0 | 1345053800 | 1324027100 | PASS |
| PG-Mb | 209888000 | 209888000 | 0 | 0 | 0 | 1091043400 | 1289996800 | PASS |
| PG-Ra | 618736900 | 169171800 | 449565100 | 0 | 0 | 1522897800 | 1254623600 | PASS |
| PG-Rb | 634042700 | 168536300 | 465506400 | 0 | 0 | 1562915400 | 1261350700 | PASS |
| PG-Ca | 275507900 | 197255400 | 0 | 31322700 | 46929800 | 1195823200 | 1377654500 | PASS |
| PG-Cb | 289414900 | 212694400 | 0 | 31739100 | 44981400 | 1180672600 | 1318509300 | PASS |
| SQL-Ma | 660543870 | 660543870 | 0 | 0 | 0 | 3087598800 | 4655180000 | PASS |
| SQL-Mb | 686131150 | 686131150 | 0 | 0 | 0 | 3192414800 | 4432983000 | PASS |
| SQL-Ra | 2627226020 | 719984430 | 1907241590 | 0 | 0 | 5133494200 | 3864616800 | PASS |
| SQL-Rb | 2610653310 | 701537830 | 1909115480 | 0 | 0 | 5073260000 | 3808428800 | PASS |
| SQL-Ca | 847686890 | 665613510 | 0 | 42372230 | 139701150 | 3178331500 | 3938187200 | PASS |
| SQL-Cb | 827712740 | 639830130 | 0 | 45917450 | 141965160 | 3284161900 | 4046561500 | PASS |
| SQL-Eb | 756226690 | 717396610 | 0 | 38830080 | 0 | 3182116400 | 4070035600 | PASS |
| SQL-Pb | 748462170 | 675745630 | 0 | 36442180 | 36274360 | 3198067700 | 5797420600 | PASS |

In each new verifier process the driver enumerated the 16,384 original
files and checked 64 payloads. C also checked every added byte and the
absence of the old name. The second P mount checked the restored change.
In the verifier and measured paths the controller required a zero exit
and a detached drive. Guest wall times above are the inner controller's
observations. The outer serial deadlines are also recorded below.

## Resources and input eligibility

All sizes below are bytes. WS and peak are current and lifetime peak
working set of the Windows filesystem process, read before detach.
Store is measured before the row and after detach. PG Store reports
allocated bytes in the selected database. SQL Store, both overlays
and export use the [registered file API](measurement-run.md#invocation)
at their respective boundaries. On ordinary NTFS files
[GetCompressedFileSizeW](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-getcompressedfilesizew)
can return the length. The NTFS values in this table are file sizes.
Cluster allocation for these rows is UNAVAILABLE. The space gate on
physical NTFS allocation is INCOMPLETE. See the
[separate extent case](#two-retained-versions) below. The closed SQLite master includes
the 32 KiB SHM file. Its absence after close is no content saving.

| Case | WS | Peak | Store before | Store after | Overlay | Export |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| PG-Ma | 17506304 | 17506304 | 15437824 | 15601664 | 180224 | 0 |
| PG-Mb | 17596416 | 17596416 | 15437824 | 15601664 | 180224 | 0 |
| PG-Ra | 36065280 | 36065280 | 15437824 | 15601664 | 180224 | 0 |
| PG-Rb | 36139008 | 36139008 | 15437824 | 15601664 | 180224 | 0 |
| PG-Ca | 26124288 | 30224384 | 15437824 | 15724544 | 1249280 | 0 |
| PG-Cb | 26202112 | 30347264 | 15437824 | 15724544 | 1249280 | 0 |
| SQL-Ma | 13365248 | 13365248 | 3358784 | 3326016 | 180352 | 0 |
| SQL-Mb | 13422592 | 13422592 | 3358784 | 3326016 | 180352 | 0 |
| SQL-Ra | 35106816 | 35106816 | 3358784 | 3326016 | 180352 | 0 |
| SQL-Rb | 34627584 | 34627584 | 3358784 | 3326016 | 180352 | 0 |
| SQL-Ca | 22888448 | 23633920 | 3358784 | 3326016 | 1249408 | 0 |
| SQL-Cb | 22990848 | 23846912 | 3358784 | 3326016 | 1249408 | 0 |
| SQL-Eb | 16953344 | 17698816 | 3358784 | 3326016 | 1249408 | 0 |
| SQL-Pb | 17031168 | 17731584 | 3358784 | 3326016 | 1249408 | 1051018 |

| Case | CPU % | Free KiB | Input reads before | Through measurement | Outer ns | Outer verify ns |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| PG-Ma | 5 | 2522060 | — | — | — | — |
| PG-Mb | 2 | 2452000 | — | — | — | — |
| PG-Ra | 5 | 2443576 | — | — | — | — |
| PG-Rb | 7 | 2379048 | — | — | — | — |
| PG-Ca | 6 | 2503860 | — | — | — | — |
| PG-Cb | 3 | 2524136 | — | — | — | — |
| SQL-Ma | 8 | 1420328 | 0 | 45 | 3199243967 | 4688869997 |
| SQL-Mb | 27 | 1430096 | 0 | 45 | 3329926196 | 4467093203 |
| SQL-Ra | 10 | 1432284 | 0 | 360 | 5265164568 | 3892837391 |
| SQL-Rb | 12 | 1434412 | 0 | 360 | 5179870077 | 3845461380 |
| SQL-Ca | 33 | 1434564 | 0 | 188 | 3303105842 | 3969359558 |
| SQL-Cb | 30 | 1433464 | 0 | 189 | 3397792830 | 4077707637 |
| SQL-Eb | 18 | 1446628 | 0 | 58 | 3293285493 | 4102572947 |
| SQL-Pb | 12 | 1437672 | 0 | 58 | 3317225062 | 5833525125 |

* Host Windows 11 Pro for Workstations build 26300 on Ryzen 9 7940HX,
  16 cores, 32 logical processors, 16,337,313,792 bytes RAM. WSL2 kernel
  6.6.87.2-microsoft-standard-WSL2. No build or other timed case ran in
  parallel. CPU and free memory are preflight observations on the
  respective Windows system. Interference during the operation is
  unmeasured. Security settings were unchanged.
* PG used fresh PostgreSQL 17.12 containers. For each row the 3,840
  relation pages had zero resident pages and zero target shared buffers
  at the boundary. There is no block trace for PG. Defender reported
  AntivirusEnabled and RealTimeProtectionEnabled false. Security Center
  also listed 360 (state 335872). Its actual scanning is unknown.
* SQL used an independent closed-system and data-disk copy per row.
  Defender and real-time protection reported enabled, signature
  1.321.69.0. SysMain was running, the Prefetch registry value absent.
  The two read columns count overlapping block requests to recorded
  Store extents. Trace length and byte totals were checked against the
  virtual device counters. Zero before and nonzero through measurement
  bound the cold claim to the selected inputs. Serial timings include
  the control channel. No hardware-cache or cross-provider comparison.
* Internal SDK, protocol, storage spans, CPU time, other processes,
  cache sizes, directory metadata and verifier-only resources are
  UNAVAILABLE. The experiment instruments the client, filesystem
  process and selected files. No Server, FUSE or container memory gate
  can be inferred. The SMB backend is outside this native experiment.
  Durable execution is NOT_RUN — disabled by owner until explicit reauthorization.

## Two retained versions

[Case SQL-Db](measurement-retention.md) is a separate observation
with a [separate receipt](two-versions.txt). It passed. On a fresh B
guest, writing the first file, saving, changing one byte with a full
overwrite and saving again took 785,571,900 ns including mount.
The inner command took 3,273,543,700 ns, its independent verifier
2,831,081,000 ns. The respective outer observations were
3,348,644,626 and 2,863,278,871 ns. The two input-read counts were
0 and 58. At preflight CPU was 33% and free memory 1,429,740 KiB.
WS was 17,076,224 bytes and peak 18,296,832 bytes.

| Retained export | File length B | 4096-byte NTFS data clusters | Allocated B |
| --- | ---: | ---: | ---: |
| First | 1,051,018 | 257 | 1,052,672 |
| Second | 1,051,064 | 257 | 1,052,672 |
| Together | 2,102,082 | 514 | 2,105,344 |

The verifier opened the original Branch with no new file, then
recovered the two different IDs and checked all 1,048,765 bytes of
each version. Both files are full exports. Retaining the second
consumed another 257 clusters even though the edit changed one byte.
Budget for each retained file independently. Data extents exclude
NTFS bookkeeping. No inference about the allocation of other rows.

## Evidence

The recorded hashes in [the manifest](measurement-run.md) identify
the executed bytes. Two files on the test media ended in an extra LF.
To reproduce those bytes, read the Git blobs of `tests/measure.ps1`
and `tests/NativeWorkload.cs` without checkout line-ending conversion
and append one byte `0x0a` to each in the scratch copy. The same
helper was used in D. All other bytes match the checked-in drivers.
The v1 and D controller records and trial digests are retained locally.

The v1 observation file records the original console SHA-256 and the
SHA-256 after normalizing line endings to LF. The hashed console text
starts on the next line and ends after the final WALL (PG) or BYE
(SQL), including its newline. SQL then has the two device checkpoints
and complete trace digest. The private run retains the independent log
directories named in the manifest. The Windows VM disks, credentials
and writable database clones are disposable. No live Store is part of
the report.

Before sampling, setup exposed a PostgreSQL readiness connection that
loaded catalog pages in the target database. Readiness moved to the
maintenance database and the registered measurements required both
zero checks. An earlier guest setup script hit a PowerShell command
name collision before the registered runs. No setup timings are
credited. Product source size is reported against the first Git
parent in the delivery commit. The next qualification question is
behavior on supported physical Windows devices after owner decisions
on the route, storage and case handling.
