# WinFsp access and full-tree comparison

On 2026-12-26, we ran two new comparisons with [the Windows driver](tests/measure.ps1).
The first covers the path that changed in the last security and write
review. The second measures the combined scan, edit and publication path
from the previously published draft to the candidate. The Git base has
no native Windows mount to measure. The original [size-only NTFS
observations](measurement-results.md) retain that limitation. This
report uses NTFS data runs in both arms, including on A.

All four matched pairs used one observation per arm, in registered
order. No replacement trials. All eight commands and the eight separate
content proofs met both their own and controller budgets. A command
PASS means the registered workload, verifier and input checks passed.
A highlighted phase increase is still a review item. Do not infer
a reliable speedup or a regression rate from individual observations.

## Protocol and scope

Use [the release and fixture procedure](measurement-run.md) with the
case's specific schema, release pair, registration and image seals.
The samples were serialized with private builds, an exclusive run lock
and separate closed-master copies. No image from a mutated row was
reused. The D driver additions are test code. No release build ran
concurrently. The v3 logs cover Y and v4 covers T. Each raw section is
identified by its original and LF-normalized SHA-256 and the two SQLite
traces per comparison include extent-overlap summaries and the original
trace hashes.

* Host was x64 Windows 11 build 26300, PowerShell 7, WinFsp 2.2.26323,
  WSL2 kernel 6.6.87.2, Docker 29.1.3. PostgreSQL 17.12 used a fresh
  server per copy. Windows host Defender reported antivirus and real-time
  protection disabled. Guest Defender was enabled along with SysMain.
  We did not change scanner settings. Other host caches, third-party
  scanning, background activity and storage below the virtual devices
  are uncontrolled. The cold-input claim is scoped to the checked files.
* For PG the driver checks residency for the target database files with
  mincore and server buffers via pg_buffercache. For SQL the controller
  checks QEMU reads against the SQLite data runs on a separate NTFS
  volume, with a new boot and no restored memory. The guest reports
  its own load and free memory. Device bytes count reads during the
  entire command on the data disk, not just reads of Store data.
* Timings are nanoseconds. Product is mount + edits (including the scan
  for T) + Commit. Later work in that interval is never credited as an
  independent cold phase. The command includes process startup and
  teardown. The SQL controller also times the transport. The verifier
  is outside the speed comparison. The command budget is 15 s and
  the proof budget 9.5 s. Every view detached and its owner exited.
* Resident memory is the Windows mount owner's working set after
  publication and peak to that point, excluding the client and external
  database. Workspace is the active overlay's unnamed data extents.
  PG Store allocation is in Linux 512-byte blocks for the measured
  database directory. SQL Store allocation is the NTFS unnamed data
  clusters in the Store directory. The [extent accounting rules](measurement-append.md#source-and-controls)
  exclude directory and system records, PostgreSQL WAL outside the
  directory and lower-level device amplification. Do not add these
  figures to process memory. The detached SQLite Store can be smaller
  than its sealed starting state because file allocation changes on
  opening, checkpointing and closing.

## Protected creation and DACL publication

[Registration](measurement-access.md) at LayerFS
`1259efc412f1bc1e8f5cdac5d267950f7a8e42f4a655900fd174278f0983bb343c`.
[Four transcripts and sector evidence](access-observations.txt).
Each DACL verifier checked seventeen protected files, the two exact
grants, the entire new payload and the unchanged input probes. Both
PostgreSQL copies began with 0 of 3,838 input pages resident and zero
shared buffers. Both SQLite boots recorded the same device read volume
during the command, with the first Store extent access after the interval
started.

PostgreSQL D took 53.25 ms more than C (+10.24%). Of that difference,
30.17 ms went to mount, 2.09 ms to edits and 20.99 ms to Commit.
**PostgreSQL Commit grew 39.07%, above the two-part threshold.**
The admission and unknown-write changes run in the WinFsp callbacks,
prior to this Commit. The matched edits add no new database call to the
Commit path. They do not explain the observed difference in publication
time. The fixed-order samples did not isolate scheduling, storage or
server activity. Keep this as an open timing observation. No storage
benefit justifies relaxing the access or write failure checks.

SQLite D took 70.77 ms less (−6.72%). The mounted overlay, detached
Store and controller read counts matched. Neither provider crossed a
memory or allocation threshold. The difference in the direction of
change between the providers is a reason to keep the results separate.

### Times and resource use

| PG-Y | C | D | D − C | Change |
| --- | ---: | ---: | ---: | ---: |
| Mount ns | 164007400 | 194175900 | +30168500 | +18.39% |
| Writes ns | 302283600 | 304373500 | +2089900 | +0.69% |
| Commit ns | 53740000 | 74734600 | +20994600 | +39.07% |
| Product ns | 520031000 | 573284000 | +53253000 | +10.24% |
| Command wall ns | 1484628500 | 1522975900 | +38347400 | +2.58% |
| Verifier wall ns | 1631061400 | 1592057300 | -39004100 | -2.39% |
| Working set B | 35692544 | 35737600 | +45056 | +0.13% |
| Lifetime peak B | 39034880 | 38678528 | -356352 | -0.91% |
| Workspace B | 1376256 | 1298432 | -77824 | -5.65% |
| Store before B | 15429632 | 15429632 | 0 | 0.00% |
| Store after B | 15749120 | 15740928 | -8192 | -0.05% |

| SQL-Y | C | D | D − C | Change |
| --- | ---: | ---: | ---: | ---: |
| Mount ns | 632974810 | 587178850 | -45795960 | -7.24% |
| Writes ns | 339817370 | 321229790 | -18587580 | -5.47% |
| Commit ns | 80475420 | 74088920 | -6386500 | -7.94% |
| Product ns | 1053267600 | 982497560 | -70770040 | -6.72% |
| Command wall ns | 3598688900 | 3471794000 | -126894900 | -3.53% |
| Verifier wall ns | 4923328800 | 4981694700 | +58365900 | +1.19% |
| Controller ns | 3670468434 | 3546416732 | -124051702 | -3.38% |
| Controller proof ns | 4962555786 | 5015942678 | +53386892 | +1.08% |
| Working set B | 33681408 | 33767424 | +86016 | +0.26% |
| Lifetime peak B | 33996800 | 33992704 | -4096 | -0.01% |
| Workspace B | 1310720 | 1310720 | 0 | 0.00% |
| Store before B | 3358720 | 3358720 | 0 | 0.00% |
| Store after B | 3325952 | 3325952 | 0 | 0.00% |

### Cache and host observations

| Case | CPU % | Free KiB | Resident input pages or Store sector overlaps before | Overlaps through teardown | Device read bytes |
| --- | ---: | ---: | ---: | ---: | ---: |
| PG-Yc | 7 | 5436724 | 0 / 3838 | n/a | n/a |
| PG-Yd | 4 | 5289132 | 0 / 3838 | n/a | n/a |
| SQL-Yc | 1 | 1240356 | 0 | 262 | 1638400 |
| SQL-Yd | 1 | 1232400 | 0 | 262 | 1638400 |

## Full-tree scan and distributed rewrites

[Registration](measurement-tree.md) at LayerFS
`12cabf9e6cd38fde484574cbe3d28880f28dac2e75a029f33e7f5cd5bc706017ba`.
[Four transcripts and trace summaries](tree-observations.txt).

Both T proofs checked all 16,384 names, 64 original probes and all
4,195,136 replacement bytes after remount. PostgreSQL started with
zero resident pages out of 3,836 and zero target shared buffers in
each arm. SQLite recorded 529 overlaps with the original Store runs
during each command, none beforehand.

From A to D the PostgreSQL product interval decreased by 105.06 ms
(10.14%). The scan and edit interval fell by 9.72 ms. Most of the
difference is in mount and Commit. SQLite took 115.42 ms longer
(3.01%), with 75.72 ms more in mount, 106.13 ms more in the combined
scan and edits and 66.42 ms less in Commit. The SQL command also
grew outside the product interval. Startup, resource checks and
teardown were not timed separately. There is no evidence attributing
that additional wall time to any one operation. The SQLite overlay
allocation was unchanged. Detached database allocation increased by
12,288 bytes and peak working set by 237,568 bytes. No T increase
exceeded a joint threshold. Neither the T results nor the smaller
SQLite Y time cancels the flagged PostgreSQL Y Commit observation.

### Times and resource use

| PG-T | A | D | D − A | Change |
| --- | ---: | ---: | ---: | ---: |
| Mount ns | 200041500 | 163052900 | -36988600 | -18.49% |
| Scan and writes ns | 605406500 | 595691300 | -9715200 | -1.60% |
| Commit ns | 230895200 | 172540200 | -58355000 | -25.27% |
| Product ns | 1036343200 | 931284400 | -105058800 | -10.14% |
| Command wall ns | 2031123000 | 1914667200 | -116455800 | -5.73% |
| Verifier wall ns | 1858646500 | 1808038000 | -50608500 | -2.72% |
| Working set B | 48267264 | 47702016 | -565248 | -1.17% |
| Lifetime peak B | 56274944 | 55726080 | -548864 | -0.98% |
| Workspace B | 4653056 | 4587520 | -65536 | -1.41% |
| Store before B | 15421440 | 15421440 | 0 | 0.00% |
| Store after B | 20213760 | 20205568 | -8192 | -0.04% |

| SQL-T | A | D | D − A | Change |
| --- | ---: | ---: | ---: | ---: |
| Mount ns | 621302860 | 697019150 | +75716290 | +12.19% |
| Scan and writes ns | 2298850970 | 2404976260 | +106125290 | +4.62% |
| Commit ns | 918313070 | 851889550 | -66423520 | -7.23% |
| Product ns | 3838466900 | 3953884960 | +115418060 | +3.01% |
| Command wall ns | 6522196800 | 7279385000 | +757188200 | +11.61% |
| Verifier wall ns | 4515139400 | 4508946400 | -6193000 | -0.14% |
| Controller ns | 6582554535 | 7345133858 | +762579323 | +11.58% |
| Controller proof ns | 4548649993 | 4546345817 | -2304176 | -0.05% |
| Working set B | 45150208 | 43507712 | -1642496 | -3.64% |
| Lifetime peak B | 53751808 | 53989376 | +237568 | +0.44% |
| Workspace B | 4587520 | 4587520 | 0 | 0.00% |
| Store before B | 3358720 | 3358720 | 0 | 0.00% |
| Store after B | 7548928 | 7561216 | +12288 | +0.16% |

### Cache and host observations

| Case | CPU % | Free KiB | Resident input pages or Store sector overlaps before | Overlaps through teardown | Device read bytes |
| --- | ---: | ---: | ---: | ---: | ---: |
| PG-Ta | 14 | 6154200 | 0 / 3836 | n/a | n/a |
| PG-Td | 5 | 6091660 | 0 / 3836 | n/a | n/a |
| SQL-Ta | 1 | 1276640 | 0 | 529 | 3138048 |
| SQL-Td | 1 | 1236808 | 0 | 529 | 3138048 |
