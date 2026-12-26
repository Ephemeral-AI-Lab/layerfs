# Commit, per-file ACLs and checkpoint costs on Windows

These Windows runs are one-sample diagnostics for [#1217](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1217).
See the [operands](optimization-observations.txt), [commands and seals](optimization-verification.md)
and [guest faults](automatic-results.md). The [previous results](verification.md#faults-and-measurements)
stand. No row here replaces a previous result. There is no release qualification.

## Linux release check after #1615

The [comparison](../../../perf/layerfs-1217/README.md) for the
current draft uses main at
[ee0a1a32d](https://github.com/Ephemeral-AI-Lab/layerfs/commit/ee0a1a32d72093380efce892a039dd9fe741d218).
See the [three alternating pairs](../../../perf/layerfs-1217/result.json)
and [same-build control](optimization-observations.txt).
The unit is ms. Total includes mount and the first counters.
The edit and Commit interval is part of that total. PostgreSQL
17.12 ran with 10 ms added to server egress. The 36 independent
exports matched every expected name, mode and byte.

| Case | Main vs main, total | Main vs change, total | Edit + Commit | PG trips | PG statements | FUSE requests |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 64 mode changes | 612.42 / 614.55 | 611.73 / 611.31 | 147.07 / 147.08 | 11 / 11 | 23 / 23 | 129 / 129 |
| 1,024 mode changes | 998.49 / 995.14 | 989.70 / 979.60 | 514.00 / 501.31 | 21 / 20 | 33 / 32 | 2,049 / 2,049 |
| One replacement | 620.06 / 625.83 | 634.97 / 634.18 | 158.20 / 157.37 | 13 / 13 | 25 / 25 | 9 / 9 |

The 1,024 edits again crossed one fewer window. Each of the three
totals fell, by 5.79, 45.90 and 7.94 ms. The difference between the
two medians was 10.10 ms. Main against itself differed by 3.35 ms
at that width. CPU medians were 233.67 / 233.55 ms. The overlay
counts in the first pair were 1,362 / 1,357 statements and 28 / 27
transactions, with zero full scan steps. Database growth matched
in every pair. The largest median change in daemon peak RSS was
0.25 MB. The 64-edit result is within the same-build difference.

One replacement raised median client and daemon CPU from 116.84
to 123.97 ms (+6.1%). The same-build gap was 0.91 ms. The paired
changes were +7.95, −0.53 and +0.23 ms. First-pair counts held at
nine kernel requests, 67 overlay statements and 25 PostgreSQL
statements. These counts do not locate the CPU cost. Keep this
trade-off open for review. Three pairs cannot establish a general
latency gain.

The independent, highly compressible 1 GiB pair used the same
64-file recipe below. Total was 667.18 / 649.34 ms, edit plus
Commit 185.19 / 184.55 ms and client and daemon CPU
137.83 / 113.57 ms. Both arms issued 13 trips and 25 statements,
added 90,112 bytes and passed the full export check. This pair
does not measure large write throughput.

## Earlier Linux check on #1611

The [mini benchmark](../../../perf/layerfs-1217/README.md) compares
[6bb16a1e5](https://github.com/Ephemeral-AI-Lab/layerfs/commit/6bb16a1e5b1781379c5ef1d1470c4bb5598f0148)
with the earlier draft in Linux release builds. This is a separate FUSE
experiment with 10 ms added to PostgreSQL server egress. It does
not exercise the Windows redirector. Timings are medians of three
alternating pairs in ms under the [exception for perf/](../../../AGENTS.md#measurements).
See the [original pairs, counts and control](optimization-observations.txt).

| Case | Main vs main, total | Main vs change, total | Edit + Commit | PG trips | PG statements | FUSE requests |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 64 mode changes | 608.42 / 604.80 | 597.52 / 601.64 | 145.79 / 145.52 | 11 / 11 | 23 / 23 | 129 / 129 |
| 1,024 mode changes | 977.80 / 965.75 | 984.80 / 982.58 | 519.10 / 508.12 | 21 / 20 | 33 / 32 | 2,049 / 2,049 |
| One replacement | 634.61 / 631.89 | 629.49 / 610.13 | 156.35 / 155.17 | 13 / 13 | 25 / 25 | 9 / 9 |

The large case saved one trip. At 64 edits both inputs fit in
one window. At 1,024 they cross the old window, while the new
one still fits. The new cost per file at that width was about
0.0195 trips and 0.0313 statements. Each file still needs a
lookup and a setattr. Overlay statements at 1,024 fell from
1,362 to 1,357, overlay transactions from 28 to 27. No SQLite
full scan was reported.

```text
                  1,024 files, unchanged contents
             +------------------+                +------------+
before       | 2,048 size terms | == 2 windows => | PostgreSQL |
             +------------------+                +------------+
after        | 1,024 size terms | == 1 window ==> | PostgreSQL |
             +------------------+                +------------+
Both still validate each distinct length. The step also has 19 other trips.
```

The gain in median total time there was 2.22 ms, below the
12.05 ms main vs main difference. The third large pair reversed
direction, both in the total and the narrower edit interval.
CPU at that width rose 7.85 ms (3.51%). The pair differences
were −12.37, +10.40 and +32.74 ms. The large noise medians
differed by 1.33 ms. The largest absolute CPU difference among
the three noise medians was 10.25 ms. The largest noise gaps in
peak and idle RSS were 0.25 and 0.43 MB, with no disk difference.
No change in median idle RSS exceeded 0.25 MB. There was no
difference in database growth. The goal was elapsed time.
The evidence shows fewer waits at the boundary, with mixed CPU
and elapsed time. Keep the cost review open. NFS not measured.

The separate manual **1 GiB** pair changed 64 modes on 16 MiB
files. Each file repeats its four-byte index. It exercises logical
size with highly compressible, repeated data. Both databases grew
by 90,112 bytes, with the same 13 trips and 25 statements.
Total was 637.71 / 631.99 ms, edit plus Commit 181.85 / 174.29 ms,
client CPU 112.57 / 113.47 ms, daemon peak 29.95 / 29.95 MB
and idle 22.71 / 22.45 MB. Both exports matched all bytes and
modes. This says little about an incompressible GiB or write
throughput. One pair provides no estimate of variability.

## Encrypted SMB with both sides in release builds

On #1611 we isolated the same five changes as in the #1600 pair
below. Both Linux executables and the common Windows client now
use the locked release profile. One sample per cell, M / N. All
18 commands completed and detached. All 18 independent remount
checks passed. See [the setup](optimization-verification.md#smb-release-pair)
and [raw counters](optimization-observations.txt). Keep this series
separate from the earlier one with the optimized test daemon.

K changes one protected file ACL per directory. C edits in one
directory. Z rewrites a file through an alias. B runs a full and
incremental MSBuild. S is share access and F is file ACLs.
The edit column for B includes preparation and both builds.
Total includes mounting and publication. Command also includes the
driver and surrounding checks.

| Case | Edit ms | Total ms | Command ms | Daemon CPU ms | Detached Store KiB |
| --- | ---: | ---: | ---: | ---: | ---: |
| ZS | 290.73 / 284.70 | 4694.78 / 4044.59 | 7442.02 / 6646.22 | 170 / 180 | 5884 / 5884 |
| ZF | 378.74 / 373.56 | 4322.96 / 4135.94 | 6900.22 / 6761.96 | 200 / 200 | 5892 / 5888 |
| K1 | 116.29 / 113.58 | 3827.37 / 3861.93 | 6366.79 / 6408.96 | 80 / 90 | 3292 / 3292 |
| K10 | 929.73 / 874.36 | 4707.06 / 4564.83 | 7255.82 / 7185.53 | 380 / 360 | 3276 / 3276 |
| C10 | 254.29 / 237.49 | 3982.06 / 4012.61 | 6555.02 / 6606.74 | 100 / 100 | 3292 / 3292 |
| K64 | 4954.54 / 4972.09 | 8678.75 / 8715.33 | 11186.37 / 11279.26 | 1840 / 1820 | 3304 / 3304 |
| C64 | 1019.38 / 1004.53 | 4696.81 / 4878.91 | 7259.81 / 7560.22 | 160 / 160 | 3292 / 3276 |
| BS | 3281.77 / 3410.48 | 6926.71 / 7020.44 | 9463.38 / 9578.22 | 240 / 230 | 3276 / 3276 |
| BF | 3493.37 / 3444.22 | 7255.31 / 7130.54 | 9859.29 / 9640.89 | 320 / 330 | 3292 / 3292 |

Across 64 parents the edit took **0.35% more** in N. In one
directory the edit took **1.46% less**, but total time rose 3.88%.
Both ACL shapes at 64 edits allocated 108 KiB of overlay in both builds. In N the
scattered edit cost 4.95 times the one-directory edit. The separate
[request counts](#smb-per-file-access-control) show the additional
directory searches. The earlier small gain across parents did not
repeat here. The two optimizations leave the Windows client's
directory requests in place.

With per-file permissions, MSBuild itself took 1,567.63 / 1,560.13
ms full and 1,559.30 / 1,521.65 ms incremental. With share
permissions it took 1,508.76 / 1,619.95 and 1,469.81 / 1,496.30 ms.
The remount checked both object and library outputs, changed source
and alias identity. The client reported one link where Linux reported
two. These small projects do not establish a general build advantage.

## Paired check after the upstream changes

The original measurements below use the named 2.0.0 builds. This
separate comparison uses [2.0.1 after #1600](https://github.com/Ephemeral-AI-Lab/layerfs/commit/32b5e1439f52c06e23378cee9d6a4645803abb4b).
M and N share the updated Save and PostgreSQL protocol, importer,
Windows code outside these changes, private driver and counters.
M removes the five production hunks in the logical size and attribute
read paths. N has them. The only measurement code in either build is
in the PostgreSQL Windows example. SMB runs the normal Linux daemon
and uses the same Windows release CLI in both arms.
See [the method](optimization-verification.md#paired-check-on-201) for
the source identities and admission rules.

### PostgreSQL on the new base

Each cell gives M / N. The primary interval starts and ends inside
`commit_captured`. Total includes mount, edit and Commit through
reply. Command also includes test process overhead. No clocks in this
table should be added to those they enclose. W25 also writes a
protected file. A edits only the indicated number of DACLs.

| Case | Count trips | Count ms | Commit ms | Edit ms | Total ms | Command ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| W25 | 1 / 1 | 1.63 / 1.55 | 64.42 / 69.22 | 385.74 / 381.76 | 723.53 / 710.28 | 2015.11 / 1791.62 |
| A1 | 1 / 1 | 0.81 / 0.77 | 34.04 / 44.59 | 32.24 / 33.36 | 266.67 / 285.76 | 1384.15 / 1358.62 |
| A10 | 1 / 1 | 1.32 / 1.14 | 37.60 / 37.76 | 206.38 / 203.03 | 446.05 / 454.08 | 1559.03 / 1566.86 |
| A100 | 1 / 1 | 1.43 / 1.29 | 135.06 / 143.18 | 991.40 / 980.10 | 1345.66 / 1333.74 | 2486.38 / 2433.02 |
| A1000 | 2 / 1 | 91.05 / 47.02 | 314.04 / 225.73 | 2208.43 / 2131.54 | 2722.73 / 2551.30 | 3872.67 / 3628.77 |
| A1024 | 2 / 1 | 89.02 / 48.29 | 271.23 / 244.25 | 2232.36 / 2151.54 | 2694.56 / 2593.10 | 3794.20 / 3700.29 |
| A4096 | 8 / 4 | 354.22 / 193.35 | 824.27 / 698.98 | 6141.41 / 6178.03 | 7163.40 / 7067.99 | 8303.50 / 8192.01 |
| A10000 | — | — | — | — | — | HANG / NOT_RUN |

At 4,096 files, lookup time fell by 160.86 ms. Startup and construction
together rose by 39.79 ms. The inner Commit improved 15.20% and total
improved 1.33%. Both arms sent 163,840 bind bytes for logical size,
got 4,128 rows in that phase and reported 5,010 rows over all writer
calls. Writer statements went from 584 to 580, trips from 267 to
263. PostgreSQL reported 1,336 and 1,332 top-level executions, 599
blocks read and 1,507,027 WAL bytes from statements in each arm.
Whole-run executor time was 167.18 and 174.83 ms respectively. This
is consistent with reducing client waits for results. Overlay allocation
fell from 2,031,616 to 1,769,472 bytes. Detached database allocation
was 16,289,792 bytes in both.

At one file, Commit **regressed 31.00%** (+10.55 ms). The increase
in fused publication alone was 10.86 ms. Both sent ten statements
and 4,780 bytes of bindings in that one trip, and both had 23 writer
statements and eleven round trips overall. Each arm used one size
query, with two rows back. Total time spent in cluster-wide WAL
syncs rose from 11.46 to 35.07 ms. Host load at admission rose from
3% to 23%. Neither counter timestamps the individual publication.
The caller interval through the diagnostic reply also grew by 22.69 ms
at one file and by 10.58 ms at ten. Time outside the internal Commit
rose from 4.49 to 16.63 ms and from 4.85 to 15.27 ms respectively.
This interval also includes generating and parsing diagnostic lines.
At 100 files publication took an extra 14.56 ms. At 1,000 it took
15.81 ms less. W25 did not reproduce the old large shift in this
span (26.53 / 27.06 ms). No systematic small-Commit speedup follows.

At 10,000 files M projected 13.25 s for edit plus Commit, then hit
the **14.90 s command deadline** without a complete answer. No proof
ran. N projected 13.55 s, above the registered 13.50 s admission
limit, and is **NOT_RUN**. The older arm comparison below cannot
qualify either of these builds. On a private offline copy of the stopped M database, a read-only
transaction found the original work Branch base, no head and zero rows
in both the Commit and Commit lineage tables. The pack count was 189
versus 34 in a separate copy of the seed. Object locations numbered
17,173 versus 16,784. Some work had reached the Store, with no new
published Commit visible in that copy. This inspection does not turn
a missing client reply into a definitive reply. No command was resent.

### Which part of a small publication moved?

A second diagnostic keeps the M and N binaries and measures the
**server** too. These are new inputs. Each value is M / N, in ms.
The client interval wraps the whole fused publication. Server time
is the sum of backend duration records. The last three columns
show distinct parts of that sum, two for the publication rows
and one for SQL COMMIT. The
[method](optimization-verification.md#server-timing) explains the
matching. There is no comparison between different machines' clocks.

| Case | Client | Server | Rows Bind | Rows Execute | SQL COMMIT |
| --- | ---: | ---: | ---: | ---: | ---: |
| W1 | 24.99 / 22.89 | 22.94 / 20.58 | 7.61 / 7.42 | 5.71 / 4.21 | 2.10 / 1.99 |
| A2 | 20.79 / 18.67 | 19.22 / 16.96 | 8.36 / 6.41 | 4.03 / 3.94 | 1.97 / 1.92 |
| W10 | 48.98 / 21.72 | 46.78 / 19.85 | 24.70 / 6.41 | 6.39 / 4.49 | 6.99 / 2.93 |
| A16 | 20.07 / 18.76 | 18.36 / 16.90 | 6.20 / 5.56 | 5.34 / 4.24 | 2.42 / 2.63 |
| W128 | 37.05 / 37.68 | 34.53 / 35.27 | 6.83 / 5.64 | 5.76 / 5.38 | 16.18 / 17.71 |
| A128 | 20.41 / 21.72 | 18.52 / 19.61 | 6.14 / 6.16 | 5.32 / 4.72 | 2.23 / 3.85 |

- W10 has the largest publication gap. Of 27.26 ms more on the
  client in M, 26.93 ms was present on the server. Bind for the Rows
  request accounts for 18.29 ms of the difference, its execution for
  1.89 ms and COMMIT for 4.05 ms. Both messages still took one round
  trip. A Bind record includes binding and any planning in that step.
  It cannot isolate a plan or a particular wait.
- W128 had a much longer SQL COMMIT in **both** builds. The two
  client intervals differed by only 0.63 ms. An instance-wide WAL
  sync total alone cannot account for a particular change.
- A128 went the other way. Internal Commit took 94.57 / 111.79 ms.
  Of the extra 17.22 ms, 12.18 was in construction and 3.87 in
  begin. Publication contributed 1.31. A2's caller overhead, outside
  the internal Commit, differed by 12.32 ms even though fused
  publication differed by only 2.12.
- The client interval minus the server duration sum was 1.57 to
  2.52 ms across the twelve publications. It includes scheduling,
  logging gaps, transport and client work. This does not identify
  the cause of an earlier untraced outlier. It does identify
  phases that move without a change in request count. No setting
  or SQL plan is forced by the optimization.


### SMB on the new base

M / N pairs. Z rewrites the same file through an alias, patches,
truncates and renames. ZS uses share permissions and ZF uses file
ACLs. K visits a different parent per file. C stays in one parent.
Only K and C explicitly replace DACLs. The process limits apply
independently to the command and the verifier after remount.

| Case | Edit ms | Commit and reply ms | Total ms | Command ms | Daemon CPU ms |
| --- | ---: | ---: | ---: | ---: | ---: |
| ZS | 387.10 / 275.24 | 824.80 / 813.30 | 5099.51 / 4241.72 | 7936.16 / 6936.23 | 330.00 / 230.00 |
| ZF | 414.49 / 351.16 | 782.25 / 780.33 | 4454.82 / 4393.22 | 7158.69 / 7020.00 | 290.00 / 320.00 |
| K1 | 122.43 / 125.36 | 714.90 / 689.23 | 4208.15 / 4127.04 | 6875.36 / 6893.21 | 110.00 / 120.00 |
| K10 | 987.94 / 1010.98 | 671.05 / 686.91 | 4777.63 / 4836.94 | 7440.49 / 7479.84 | 440.00 / 440.00 |
| C10 | 253.15 / 248.31 | 671.01 / 657.55 | 4101.02 / 4008.69 | 6681.94 / 6624.99 | 120.00 / 110.00 |
| K64 | 5335.07 / 5200.56 | 657.77 / 650.24 | 9151.41 / 9025.10 | 11870.02 / 11680.98 | 2160.00 / 2050.00 |
| C64 | 1057.36 / 1050.88 | 663.91 / 635.09 | 4877.57 / 4799.30 | 7537.74 / 7418.08 | 190.00 / 180.00 |

K64 went from 5,335.07 to 5,200.56 ms (−2.52%). Daemon CPU fell
from 2.16 to 2.05 s. Both allocated 110,592 overlay bytes. The
detached SQLite file was 3,334,144 bytes on both. M still had a
12,392-byte WAL file, N had an empty one. Total detached allocation
including the shared memory file was 3,383,296 and 3,366,912 bytes.
K1 and K10 were respectively 2.92 and 23.04 ms slower in N.
C64 was 1,057.36 / 1,050.88 ms, a 0.61% decrease. In N, spreading
the same number of edits over 64 parents took 4.95 times as long.
Across case sizes the per-file result is mixed. There is no
uniform SMB speedup.

Within N, switching from ZS to ZF raised edit time from 275.24
to 351.16 ms (+27.58%). Of that 75.91 ms increase, 58.16 ms
was in the rewrite and 16.76 ms in the link. The same switch
on M cost 27.39 ms. Comparing the same ZF permission contract
between builds, N was 63.34 ms faster than M. This does not
establish a fixed ACL overhead. The request and syscall counts
in the earlier, separate diagnostics below show why the directory
layout matters.

Two initial C10 selections (`p9-m-c10` and `p9-n-c10`) are
**INELIGIBLE**. The harness picked `named` from the slot prefix.
The proof reported that mismatch. Neither is used as a K or a C
sample. Both corresponding C64 selections were stopped before
cloning or timing. The actual C rows use fresh `c-p9-` slots,
the first to exercise contiguous edits on these builds, with a
check for `shape=contiguous` in the independent proof. The earlier
one-parent measurements already had the correct prefix.

## PostgreSQL Commit on the earlier draft

On the instrumented draft, editing the DACL on 10,000 files and committing
them took 12.97 s in E and 12.55 s in L. About 10.9 s was spent editing
in each case. Commit itself fell from 1,838 to 1,477 ms. These two
samples span a Windows restart. A same-session comparison at 4,096 files
also had half the length queries and a smaller Commit interval.

E is the old draft with common observers. F changes only the signed
weights. L includes the combined changes on this path. All times in this
table are milliseconds. Commit is the interval inside `commit_captured`.
Count is inside Commit. Total starts before mount and includes editing.
Command also pays for process setup and teardown. No inner span gets
independent cold credit.

| Files | Arm | Count trips | Count | Commit | Total | Command |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | E | 1 | 0.99 | 27.96 | 258.90 | 1160.67 |
| 1 | F | 1 | 0.64 | 29.68 | 241.85 | 1162.35 |
| 1 | L | 1 | 0.64 | 32.15 | 241.52 | 1139.48 |
| 10 | E | 1 | 0.83 | 33.72 | 405.13 | 1337.40 |
| 10 | F | 1 | 0.85 | 34.98 | 416.10 | 1342.33 |
| 10 | L | 1 | 0.77 | 35.37 | 414.96 | 1323.68 |
| 100 | E | 1 | 1.18 | 138.98 | 1590.67 | 2524.21 |
| 100 | F | 1 | 1.06 | 119.63 | 1220.10 | 2135.37 |
| 100 | L | 1 | 1.15 | 119.65 | 1522.64 | 2442.71 |
| 1,000 | E | 2 | 92.47 | 387.06 | 2480.30 | 3431.00 |
| 1,000 | F | 1 | 45.34 | 257.47 | 2344.69 | 3279.55 |
| 1,000 | L | 1 | 46.74 | 248.12 | 2340.64 | 3239.93 |
| 4,096 | E | 8 | 352.91 | 863.80 | 6185.25 | 7133.74 |
| 4,096 | F | 4 | 190.49 | 724.13 | 6062.71 | 6985.84 |
| 4,096 | L | 4 | 189.91 | 702.56 | 5846.34 | 6772.55 |
| 10,000 | E | 20 | 838.39 | 1838.12 | 12967.58 | 13930.96 |
| 10,000 | F | 10 | 481.47 | 1478.31 | 12730.69 | 13643.14 |
| 10,000 | L | 10 | 472.56 | 1477.32 | 12553.71 | 13431.54 |

**What changed.** The old logical size calculation put both a positive
and a negative term in a 1,024-slot window for the same unchanged regular
file. Even a DACL-only edit consumed two slots. Storage already deduplicates
keys inside each request. Combining the terms in
[`file_weights`](../../../core/crates/layerfs-content/src/filesystem/construction/statistics.rs)
retains an authoritative lookup with weight zero. It saves barriers and
full 48 KiB spill records. It does not remove the validation, change the
Store schema or cache lengths. Different content, different link counts
and counts above the signed safety bound retain both terms.

At 4,096, all three arms sent 163,840 logical bind bytes and received
4,128 logical rows. At 10,000 they sent 400,000 bytes. The 20 to 10
logical trips at 10,000 account for all ten of the 521 to 511 trips
removed in the Commit. The PostgreSQL top-level executor total for
the whole run was 205.698, 201.309 and 202.673 ms in E, F and L.
Server work alone does not explain the lost time. A client barrier
includes waiting, transport, decoding and scheduling. The probes do
not separate those costs. The same 16,879,616 Store bytes were allocated
after each of the three runs. The Windows overlay measured 6,684,672
bytes in E and 6,160,384 in F and L.

**Window boundary check.** With added server counters, the old E and
signed F arms show exactly where the number of calls changes.

| Files | Bind B both | Trips E / F | Logical ms E / F | Commit ms E / F |
| ---: | ---: | ---: | ---: | ---: |
| 512 | 20,480 | 1 / 1 | 45.71 / 45.46 | 200.94 / 225.40 |
| 513 | 20,520 | 2 / 1 | 45.45 / 46.36 | 199.11 / 198.84 |
| 1,024 | 40,960 | 2 / 1 | 88.39 / 47.24 | 310.45 / 266.59 |
| 1,025 | 41,000 | 3 / 2 | 90.15 / 47.49 | 306.88 / 263.04 |

Eliminating a one-file tail at 513 saved one trip without a material
time difference. At 1,024 the saving was a full window. At 512 both
arms made 62 Commit trips and the length counts were nearly identical.
F was 24.46 ms slower. The begin phase accounted for 24.23 ms of the
difference. Its transaction commit counter rose from 2.13 to 26.23 ms.
The server recorded 20 WAL syncs in both runs, totaling 25.57 and
49.83 ms. This is consistent with a synchronization delay. A
cluster-wide counter does not identify an individual sync.

### Why the small mixed case varies

The [earlier access run](measurement-comparison.md) measured a change from
53.740 to 74.735 ms in the Commit phase of Y.
W is a different path selection with a common observer. It writes a
protected 1,048,765-byte file and replaces the DACL on 25 existing
files. The C to D change did not reproduce as an increase in W. Y timed the
call through reply. In W, including receipt of the diagnostic output,
C and D measured 76.60 and 72.27 ms, E and L 81.75 and 87.41 ms.
The instrumented table below isolates the inner call.
The access checks on the file path precede Commit.

| W25 | Commit ms | Construct ms | Logical ms | Fused publish ms | Calls / trips / rows |
| --- | ---: | ---: | ---: | ---: | --- |
| C | 60.07 | 24.97 | 1.20 | 22.23 | 31 / 28 / 313 |
| D | 56.69 | 23.59 | 1.14 | 21.42 | 31 / 28 / 313 |
| E | 55.72 | 22.74 | 0.89 | 21.33 | 31 / 28 / 313 |
| F | 63.47 | 28.59 | 1.06 | 21.89 | 31 / 28 / 313 |
| L | 72.85 | 22.87 | 1.02 | 36.36 | 31 / 28 / 313 |

E to L inside Commit crossed the 20% and 5 ms review threshold. Of the 17.12 ms
difference, 15.03 ms is in `publish.fused`. The same eleven statements
were issued in one trip there. Across the entire sample, statements
which emitted WAL accounted for 8.464 and 7.764 ms of executor time.
The latter excludes planning and other waits. It cannot establish
where the original Y delay occurred. We keep the checks and report the
regression. PG cgroup peaks in W also increased in F and L. Their
pre-measurement peaks were already about 38 and 41 MB above E.
The W peak is a whole-container high-water mark.

The added 32-file W control enabled statement planning and WAL I/O
timing on every arm. The inner commits in C/D/L/E were 60.02, 58.68,
58.49 and 60.00 ms. Fused publication took 21.79, 20.50, 20.42 and
21.22 ms. Each whole command reported 146 top-level SQL calls and
92 plans. Whole-run plan time was 37.78 to 40.75 ms. These runs show
no similar spike. The separate plan and WAL counters are inclusive
and have no matching historical Y sample. A stable security-related
increase has not been established.

### Separate integration experiment

I is the clean integration of the draft at `40aa92213c` and upstream
`ede452c267`. J adds the signed change. K also reuses the immutable inode
memo. None is the PR build. In the 4,096-file control I and K measured
689.54 and 512.32 ms. At 10,000 they measured 1,415.67 and 1,107.41 ms
across a restart. No upstream reduction is credited to this change.

J at 1,000 **regressed** from 242.73 to 317.97 ms against I while
count fell from 90.59 to 49.39 ms. Construction rose from about
116 to 226 ms. Host CPU at admission rose from 3% to 27%. At 10,000
the J command reached the 14.9 s ceiling. No verifier ran. The isolated
postmortem found no confirmed publication. No resend or inference of
the caller's outcome followed. The smaller J samples and W on K also
have flags in the observations. Keep J unqualified.

## SMB per-file access control

One DACL change can involve every sibling in its parent directory. The
cost grew with both directory width and the number of different parents
visited. Keep ACL checks, signing, encryption, cache policy and the
link rules in place. When independent edits can already be scheduled
in any order, grouping them by parent reduces enumeration on this setup.
The filesystem does not reorder requests.

In the following independent, count-only diagnostics both clients
replaced ten protected file DACLs. Each replacement checked the same
principal, mask and inheritance flags after a new mount. Each observer ran against a separate clone of the isolated share.
No tracing result contributes a speed measurement.

| Shape | SMB2 Create / GetInfo / SetInfo / Close | Find | Find response B | Samba readdir / fstat | getxattr + fgetxattr |
| --- | --- | ---: | ---: | ---: | ---: |
| 10 parents | 30 / 20 / 10 / 30 | 22 | 311,120 | 2,590 / 2,781 | 2,650 + 90 |
| One parent | 30 / 20 / 10 / 30 | 4 | 31,256 | 259 / 459 | 328 + 90 |

The SMB counters come from `q-k10` and `c-q10`. The independent
syscall counts are `sum-k10` and `c-d2`. Each syscall run issued
ten setxattr calls. Changing the calling API from a named lookup to a
handle (`d-n2` and `h-d3`) still gave 274 attribute reads and
one write for one file. With width 32 there were 41 + 9 reads. With
width 256 there were 265 + 9. The width-128 diagnostic logged 137 + 9
but failed its verifier deadline.

The [historical rewrite](../../../tools/windows-smb/measurement-rewrite.md)
was 201.45 to 288.88 ms (+43.40%). It had no per-operation timing.
In b the edit rose from 347.10 to 460.20 ms. Creating the link
accounted for 67.37 ms of that increase and rewriting the file for
30.87 ms. In g the patch write rose from 8.60 to 49.36 ms. In m
that same split went from 8.46 to 8.14 ms. The extra work is
reproducible in counts. Its distribution over timings varies.

The rewrite case shows the other cost of file ACLs. Moving from share
to file rules gave 84 to 618 attribute reads and two additional
attribute writes in the traced server. Samba's
[`acl_xattr` option](https://www.samba.org/samba/docs/current/man-html/vfs_acl_xattr.8.html)
also enables storing DOS attributes when ignoring system ACLs. The
[profile data](https://github.com/samba-team/samba/blob/samba-4.17.12/source3/profile/profile.c)
is cumulative across the isolated server, so we take differences during
the edit. The observer includes the connections that were already open.
These counts do not apportion wall time across the redirector, Samba,
FUSE and application.

### What changed in LayerFS

- [Base reads](../layerfs-vfs/src/base/read.rs)
  keep the live overlay check first. For immutable data reuse an
  existing positive inode answer only for that exact table root and
  serial. A miss follows the existing lookup. There is no negative or
  permission cache, new TTL or stale descriptor shortcut.
- [Construction](../layerfs-vfs/src/construction/namespace/inodes.rs)
  now asks for both fields of the captured inode in one owner job.
  The two reads are ordered and still use the retained generation.
  This saves one owner handoff per changed inode during Commit. It
  cannot remove directory requests during a Windows edit.
- A lookup probe observed all 274 immutable fallbacks for
  one file already present in the memo. The independent verifier timed
  out, so the result motivated an experiment only. Regression tests
  cover lookup work, distinct roots, missing data, live mutation,
  paired captured fields and stale-reader refusal.

### Timings without tracing

b is the draft before this round. m keeps the same Windows executable
and changes the Linux inode lookup. g is the combined pair. P appends
and links, Z rewrites through an alias, patches, truncates and renames. B
runs MSBuild on a full and an incremental change. S grants share
permissions and F uses `--file-acls`. K and C both **set DACLs**
in F. K cycles across parents and C works in one directory.

| Case | b edit ms | m edit ms | g edit ms | g total ms | g command ms |
| --- | ---: | ---: | ---: | ---: | ---: |
| PS | 258.22 | 217.78 | 214.73 | 4153.08 | 6449.69 |
| PF | 310.04 | 245.42 | 234.62 | 3497.58 | 5672.99 |
| ZS | 347.10 | 237.09 | 216.07 | 3455.40 | 5777.90 |
| ZF | 460.20 | 271.07 | 303.23 | 3536.59 | 5744.55 |
| BS | HANG | 2854.25 | 2775.67 | 5955.34 | 8190.29 |
| BF | 3612.62 | 3081.59 | 3053.11 | 6257.95 | 8473.08 |
| K1 | 161.49 | 102.07 | 101.11 | 3389.95 | 5631.07 |
| K10 | 946.27 | 768.49 | 846.95 | 4074.97 | 6307.96 |
| K100 | 6042.00 | 4612.92 | 4615.83 | 7763.02 | 9944.67 |
| C10 | 384.10 | 206.08 | 213.34 | 3484.90 | 5635.98 |
| C100 | HANG | 1301.25 | 1310.27 | 4564.29 | 6722.57 |

The original b edits and the g/m edits span a host restart. BF in b
ran after the restart. BS in b had already timed out. Use them as
observations only. At K100, daemon CPU was 2.10 / 1.60 / 1.60 s in
b / m / g. All had a 143,360-byte overlay and 3,387,392 Store bytes
after detach. The g and m edit times are within 3 ms, so this pair
does not show a further K100 edit benefit from the Commit changes.
In g the Z edit still rose from 216.07 to 303.23 ms between S and F,
a 40.34% increase. Full plus incremental build work
rose from 2,775.67 to 3,053.11 ms. These permission contracts differ.

### Matched 64-parent control

This comparison uses the same host session, including the baseline.
Every run verified all 64 DACLs after remount. The scattered control
visits exactly one file per parent. The one-parent control starts at
the same index and stays in d00.

| Arm | Scattered edit ms | Scattered total ms | One parent edit ms | One parent total ms |
| --- | ---: | ---: | ---: | ---: |
| b | 4493.36 | 8085.71 | 946.63 | 4159.44 |
| m | 4389.60 | 7679.03 | 880.50 | 4139.79 |
| g | 4341.03 | 7600.04 | 878.11 | 4151.56 |

From b to g the edit fell by 3.39% across 64 parents and 7.24% in
one. Daemon CPU was 1.64 to 1.58 s across parents, 0.15 to 0.13 s
in one. The scattered daemon's Linux write_bytes counter went from
2,007,040 to 1,179,648 with the same 122,880 overlay bytes and
3,383,296 detached Store bytes. The measurement does not attribute
that I/O difference to one function. Within g the scattered edit
took 4.94 times the one-parent edit. The number of directories touched
has a much larger effect on this workload than the code change.

K1,000 and K10,000 were **NOT_RUN** in all three arms. From K10 and
K100 we projected the next edit at the preceding log slope and
retained the fixed part of the last wall. The g and m command
projections were 30.48 and 33.12 s against 14.75 s. Size, limits and
security settings were held fixed. The ten-file syscall trace already
took 11.18 s all-in, so the 100-file trace was also excluded.

## Direct allocation and timer timing

Use the [original case definitions](measurement.md). A and B are historical
draft builds. H is the corrected CLI. PostgreSQL measures the local
WinFsp overlay on NTFS and the Store on Linux. The NTFS rows here use a
local SQLite Store in a disposable Windows guest. B and H on E and P
span many changes. Never credit those differences to one patch.

| Arm | Operation | Mount ms | Read or edit ms | Commit or receipt ms | Total ms | Overlay B | Export B |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| PG A | C | 172.01 | 28.60 | 61.27 | 261.87 | 1441792 | — |
| PG B | C | 170.49 | 31.20 | 46.16 | 247.84 | 1376256 | — |
| PG A | M | 205.50 | 0.00 | 0.00 | 205.50 | 286720 | — |
| PG B | M | 200.64 | 0.00 | 0.00 | 200.64 | 262144 | — |
| PG A | R | 169.73 | 474.49 | 0.00 | 644.22 | 327680 | — |
| PG B | R | 168.72 | 476.86 | 0.00 | 645.58 | 458752 | — |
| NTFS A | C | 646.29 | 36.28 | 130.90 | 813.47 | 1310720 | — |
| NTFS B | C | 686.01 | 37.87 | 134.80 | 858.68 | 1310720 | — |
| NTFS B | E | 688.89 | 37.53 | 0.00 | 726.41 | 1310720 | — |
| NTFS H | E | 680.21 | 37.78 | 0.00 | 717.98 | 1310720 | — |
| NTFS A | M | 686.05 | 0.00 | 0.00 | 686.05 | 327680 | — |
| NTFS B | M | 641.63 | 0.00 | 0.00 | 641.63 | 327680 | — |
| NTFS B | P | 670.11 | 36.50 | 27.77 | 734.39 | 1310720 | 1052672 |
| NTFS H | P | 677.90 | 36.93 | 28.62 | 743.45 | 1310720 | 1052672 |
| NTFS A | R | 667.43 | 1962.97 | 0.00 | 2630.41 | 327680 | — |
| NTFS B | R | 679.36 | 2003.25 | 0.00 | 2682.60 | 327680 | — |
| NTFS H | U | 675.48 | 35.24 | 586.90 | 1297.62 | 1310720 | 1052672 |

All six PostgreSQL cases and all eleven guest cases completed both
processes within budget. The guest trace had zero reads intersecting
the sealed database before every command and 44 to 361 afterwards.
The detached SQLite Store occupied 3,334,144 bytes on each observation.
The fresh data disk was measured again for every arm.

H E wrote and renamed a file without saving. H P took 28.62 ms to save
an explicit checkpoint. H U waited 586.90 ms from the edit to observing
the current automatic receipt. This includes the remainder of the
one-second period, the export and status calls. The period began at
mount. A timer interval is neither export CPU time nor a recovery
guarantee. The U wall including the serial controller was 4.068 s,
and the independent proof took 6.711 s. It checked the original Branch
first and then the restored edit. Both P and U allocated 1,052,672
bytes for the export, 257 clusters. None of E, P or U issued a Commit.
Only a confirmed export is a recovery point. See the
[CLI](cli.md#save-changed-work-automatically) for busy and failed states.

## Failures and limits

- PostgreSQL AJ10000 reached 14,900 ms. Preserve the failed command and
  the missing proof. No other observation substitutes for it.
- SMB `psb` reached an expired private worker. `psnow` did not meet
  input residency. Their paired file arms did not start. The `ps2`
  controller failed to sample kernel I/O after the product ran. Its
  independent remount passed. `pf2` did not run. These are separate
  setup or observer revisions, with a separate home on each attempt.
- On the original `bs3` both the 14,750 ms command and the separate
  9,250 ms verifier timed out. The latter had checked distinct OBJ
  and LIB contents. A clean status allowed manual detach. This cannot
  qualify a build pair. The original contiguous `c-b100` edit completed
  but its proof timed out at 9,250 ms. The b / m / g table marks both
  HANG. The fresh MSBuild correctness checks have their own scope.
- Observer-only failures include the FUSE stat refusal (`dx-zs`),
  tracer termination (`cx-zs`), observer syntax (`sys-zs`), an invalid
  C# overload (`d-name1`), missing ReadPermissions on the test
  handle (`h-d2`) and a width fixture setup failure (`w32-name`).
  The `w128-path` and `look-k1` verifiers exceeded 9,250 ms. Widths
  256 and 512 on that width ladder and larger lookup probes were
  not run. No thresholds were extended.
- The Samba observer first failed on private messaging directory
  ownership (`p-n`). Using separate viewer directories yielded no
  counter changes with the parent-only request (`r-k1`). The former
  P-c/P-k and r-k10/c-r10 selections did not run. The q observer
  covered connected children in the isolated container. No credentials,
  filenames, file contents or network captures are needed.
- One sample per case. There is no spread estimate. Input pages are
  controlled as described in the [method](optimization-verification.md).
  Host CPU, OS caches outside the contract, memory pressure, antivirus,
  WSL forwarding and scheduling are uncontrolled. A matched command
  and its successful verifier establish only what that pair exercised.
  The earlier unresolved measurements, power-cut limits, native
  boundary and owner decisions remain open.

The separate server timing above locates the cost in the measured
publications. It cannot recover a trace for a previous sample. For
SMB the largest remaining difference is directory enumeration.
Any change there must preserve effective rights, entry order and
freshness. Reusing an immutable inode cannot determine how often
Windows requests a directory.
