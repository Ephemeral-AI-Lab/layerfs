# Recovering a stopped Windows mount

On 2026-12-26 the new registration handoff restored the pending view
in 755.82 ms versus 764.40 ms on D. Restoring a saved checkpoint into
a fresh registration took 653.49 ms versus 614.53 ms. Detached space
was identical. Neither pair crossed the predeclared review thresholds.
Each cell is one observation. These numbers cannot establish a speedup,
a regression rate or crash safety.

[Serial output and SHA-256 values](recovery-observations.txt) ·
[Earlier comparisons](measurement-comparison.md) ·
[Crash tests and other verification](verification.md)

## Why two pairs

J uses `workspace recover host:previous --pending --path R:`. It must
replace the registration while preserving the prior view if the new
attachment fails. K uses
`workspace recover host:rescued --checkpoint <id> --path R:`.
It reads the acknowledged export from the same home into a new Workspace.
Neither path publishes. K controls for recovery work without replacement.
The two inputs differ, so compare E with D separately within each pair.

The registered order was SQL-Jd, SQL-Je, SQL-Kd, SQL-Ke. Invoke
`bash sample-handoff.sh <jd|je|kd|ke>` once per arm in the isolated lab.
The protocol and lab controller are on LayerFS Branch
`check-1217-recovery-cost-527ed3a2` at
`125eac65a3fc11cea31c10d77acdaadf5bad91a9b724a5022a0c0f07dbbf4b2d2f`.
We retained the controller, original command logs, allocation observations
and compressed QEMU traces locally. No guest image accompanies the record.

## Inputs

* [D](measurement-access.md#seals) uses the previous registration code.
  E is [527ed3a2](https://github.com/Alyosha28/layerfs/commit/527ed3a2c9210726050c3ef921cc63ad8d742dda),
  Git tree `e2c8289edc8c36b0653e53dbbe8ced7d52eb9ffa`.
  Both builds used private release targets, six jobs, the same Windows x64
  toolchain, Rust 1.85.1, WinFsp 2.2.26323 and locked offline dependencies.
  D had source-build metadata. E recorded the new Git identity.
* Host Windows 11 x64, WSL2 Linux 6.6.87.2, KVM and QEMU. Each arm
  booted a new offline copy of a shut-down Server 2022 guest, build 20348,
  four vCPUs and 2,560 MiB. Defender real-time protection and SysMain
  were active in all four guests. Each used its own 1 GiB NTFS volume.
  SQLite Normal, WAL, synchronous NORMAL in every case. No concurrent
  builds or other experiments. One exclusive lock and fresh output per arm.
* During setup only, D started on the 64 by 256 file tree, wrote
  `d00/saved.bin` (1,048,765 bytes), linked `alias.bin` in the same
  directory and wrote `value-i` in each `d00/xi` for i from 0 to 259.
  It closed all handles and obtained a checkpoint receipt. We stopped
  the owner, recorded allocations and extents, then shut the guest down.
  Each new writable copy matched the sealed master before boot. The
  starting home occupied 5,758,976 bytes in data clusters.
* We fixed the registration, source and input hashes before timing.

| Item | SHA-256 |
| --- | --- |
| D CLI | `a8399d0a4e8fcdcf172bab4603913423f626e8e1d09808811d8a973ea343c6cf` |
| E CLI | `62401c1873ab3d0cda8cbb38405211bd3f146961ac8cd4b593e00812778063e0` |
| Guest base | `302f1499e4ea1a3fcf961d5a762ca90b86726d49104db744d4e1db45aaa73177` |
| NTFS master | `ca7af3be1b0b47de2c6cee4818c67d796d9282855d79df4eb13056495fd0647c` |
| Saved checkpoint | `dd4c01975b29ccaadbfb814fb4ba31f1cd0282598abbdb9e72a100c3e0b729d5` |
| File through either name | `988d72dca8b9ea39a6a0f8142c6b27ffac1f2a17a18d7f3badd2637b096fc151` |

## What was timed

Before recovery we requested host file-page eviction with POSIX_FADV_DONTNEED
and used direct QEMU disk I/O. The guest only checked the environment,
volume and binary. No measured boot opened the Store for setup.
The cold check covered allocated NTFS data runs in the private home.
We matched the QEMU read stream to volume counters by operations and
bytes, allowing the initial LBA 0 probe. Each arm required zero overlaps
before launch, then reads of the Store and the selected input. This
excludes resident MFT records, system and directory metadata, code
pages, lower device caches and unrelated scanner activity.

The CLI interval runs from just before launch through decoding the reply,
using the guest performance counter. The working set and peak belong to
the new owner immediately after the reply. The enclosing command checks
revision 527, 262 dirty inodes and 262 dirty entries, a fresh overlay,
both payload hashes and every small file. J must have exactly one
byte-identical archived registration, K none. The command unmounts
with explicit discard, waits for owner exit and checks cleanup. The
independent proof mounts the original Branch clean, enumerates 16,384
names, probes 64 contents, checks both added names are absent, verifies
the saved checkpoint hash and unmounts. All four controllers completed
within the 15 s command and 9.5 s proof budgets including the serial
round trip. The proof gets no timing credit.

## Observations

E minus D and the change relative to D are shown for each pair.
The thresholds were increases over both 20% and 5 ms for elapsed time,
or over both 20% and 1 MiB for working set or allocation. Allocation
uses 4 KiB NTFS data clusters. The detached home includes the Store,
retained export and prior directory. Exclude the live overlay after
discard. File lengths and memory are separate measures.

| Metric | Jd | Je | Change | % | Kd | Ke | Change | % |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| CLI ns | 764399800 | 755820690 | -8579110 | -1.12% | 614531460 | 653488280 | +38956820 | +6.34% |
| Command ns | 4926848700 | 4855173700 | -71675000 | -1.45% | 4828562900 | 4756819500 | -71743400 | -1.49% |
| Controller ns | 4996825738 | 4928920196 | -67905542 | -1.36% | 4901105273 | 4822985763 | -78119510 | -1.59% |
| Proof ns | 4837291400 | 4595094400 | -242197000 | -5.01% | 4714174000 | 4673373400 | -40800600 | -0.87% |
| Controller proof ns | 4866535499 | 4628928775 | -237606724 | -4.88% | 4746835132 | 4712531908 | -34303224 | -0.72% |
| Working set B | 15273984 | 15294464 | +20480 | +0.13% | 15302656 | 15212544 | -90112 | -0.59% |
| Lifetime peak B | 16166912 | 16175104 | +8192 | +0.05% | 15302656 | 15212544 | -90112 | -0.59% |
| Live overlay B | 1441792 | 1441792 | 0 | 0.00% | 1441792 | 1441792 | 0 | 0.00% |
| Detached home B | 5726208 | 5726208 | 0 | 0.00% | 5726208 | 5726208 | 0 | 0.00% |
| Export B | 1126400 | 1126400 | 0 | 0.00% | 1126400 | 1126400 | 0 | 0.00% |
| Store B | 3325952 | 3325952 | 0 | 0.00% | 3325952 | 3325952 | 0 | 0.00% |
| Prior overlay directory B | 1273856 | 1273856 | 0 | 0.00% | 1273856 | 1273856 | 0 | 0.00% |
| Detached file lengths B | 5723870 | 5723870 | 0 | 0.00% | 5723870 | 5723870 | 0 | 0.00% |

| Case | Guest CPU % | Guest free KiB | Data hits before | Through teardown | Store | Prior overlay | Export | Device bytes before | Through teardown |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| SQL-Jd | 1 | 1241388 | 0 | 201 | 58 | 142 | 0 | 785408 | 2685952 |
| SQL-Je | 2 | 1268984 | 0 | 201 | 58 | 142 | 0 | 785408 | 2685952 |
| SQL-Kd | 1 | 1242268 | 0 | 73 | 58 | 0 | 14 | 785408 | 2671616 |
| SQL-Ke | 1 | 1239224 | 0 | 73 | 58 | 0 | 14 | 785408 | 2658816 |

The data hit total also includes the Store shared-memory file. In each pair the
traces distinguish the two data sources. J accessed the previous overlay
and no saved file data. K accessed the saved file and no previous overlay
data. The owner peaks moved by +8 KiB on J and −88 KiB on K. No space
saving offsets K's longer observed CLI interval. A future run should use
a newly registered fixture and retain these four samples unchanged.
