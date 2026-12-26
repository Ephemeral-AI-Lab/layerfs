# #1217 Windows experiment v1, execution pins

This register supplements [the frozen cases](measurement.md), LayerFS
Commit `129bdc23da`. This local experiment has no upstream release
admission. Do not change a case or replace a sample after its result.
Both arms use a fresh release build under a private checkout lock and
the target inside that checkout. No incremental product artifacts were
copied between them. Reuse is limited to the offline dependency sources,
SDK and toolchain. No VM RAM or mutable fixture is reused.

The driver and workload hashes below identify the v1 bytes at the time
of measurement. Both links now point to the later driver that also
handles [multi-window writes](measurement-append.md). The archived v1
files and their hashes stay with the v1 receipts. The updated driver
cannot reproduce a v1 identity.

| Identity | Exact value |
| --- | --- |
| A source and tree | `7819836824c7350648c2302ce5bee58fb809ef44` · `6b8722404dfd728bb1fd21f2c7e1621371959b2a` |
| B LayerFS source and Git tree | `128ce4f860dcebca5fb2ca131b2e4745a36e35c94be9e15ed2456290e86873450d` · `711fc4e013e3bd669a16289c6f12c0eb88d9f9ce` |
| Upstream | `1794fe6f1d3c0482ebdf6af0af0d8c8899e612a3` |
| A PostgreSQL launcher | `33eba8539845bc925d161b5c0441961c6558e80a7934b46a0d2d44c2ccdc76d2` |
| B PostgreSQL launcher | `ed05e8b466bbe5aee0d48d677d1dc4f01d37193940dc1a3343bc56d163970fa5` |
| A SQLite CLI | `5199ef9048273ce94bd0f9645886870d564fb2f8b6c5db0c1298cc967bffce2a` |
| B SQLite CLI | `82bb7f109a86b3513c2e32b2d384232f3c5e74f75b07deacc26e7736df4fd60a` |
| Cargo.lock, both | `19bb7e2a43818d6580f24999ff58e41c2a15f5b4f3a5c90b74a9325992e7f742` |
| Cargo config, both | `42b344a6ee9f90c403ff06a340a0158446ea1a826123d4d059a35fba0d7665c2` |
| [Driver](tests/measure.ps1) | `281fcf768af417487c934c08cc2e6455a0b4075f740d9d3abc124d9a16a8ecea` |
| [Workload and verifier](tests/NativeWorkload.cs) | `22e324ce063cc70b7ff082754c613e3e7d0b7356fbe7a8963a812c484a5152ef` |
| [Linux seed script](fixture.sh) | `5ec8a86f6bd4486f74b80a4d6c63f5a20c2865b62d070c126bf3c6244c77c045` |
| PostgreSQL image | `postgres@sha256:b05ed042e6779f57c6a9b67eb475035c254a7ac8b6dfb1280491aa5bd83da3b8` |
| Closed PostgreSQL cluster | `42da5b458b76195d09fce1cc4b5e6ceb1db85b9ce87a744a6f4fa283c109c1cd` |
| Closed Windows system disk | `4f0b609ec5c61a6e6f2b15f839c642020d988f5a9dc2c1def26609902ecbbff5` |
| Closed NTFS data disk | `1f05eba7013e101eeb1daacf46acf8a7cecfadae52d86cc18c9e8b141da19b6d` |
| SQLite root | `40033f5f443cde36cbc1e1a73594a2541d5868c20e8618871213bd036ac01f40` |

Hashes other than Git and LayerFS IDs are SHA-256. The cluster hash feeds
each sorted relative POSIX path, NUL and raw file digest into SHA-256.
The PostgreSQL initializer is a setup-only Linux test-profile example,
digest `76980e794ab7904cd1ec11bf24a06e81a3cbac74314e7f80bddd52a2c183a6af`.
The NTFS initializer is a separate release build of B from the same
source, digest `201d3a205548e76bb4f609468e7c2f341db681b8427fe8f81085a686e183b934`.
No preparation operation is timed.

## Invocation

Use Rust 1.85.1 x64 MSVC, the repository's Windows SQLite flags from
[build.ps1](build.ps1), six build jobs and WinFsp 2.2.26323.
Set the build commit to A or B's upstream as appropriate, with dirty
set, then build each tree with
`cargo +1.85.1 build --locked --release -p layerfs-cli --bin layerfs -p layerfs-daemon --example winfsp_spike`.

For each row in the [registered order](measurement.md#selection-and-order),
take a byte copy of the closed master with `cp --reflink=never --sparse=always`.
Check the copy hash before boot. Never copy RAM. Hold an exclusive lock
for the row. Run the following driver once with `Perf` followed by the
case letter and once in another process with `Verify` and that letter.

~~~powershell
& $powershell -NoProfile -NonInteractive -File .\tests\measure.ps1 -Action $action -Exe $absoluteBinary @provider
~~~

Use PowerShell 7 for PostgreSQL with `-Schema spike1217_pagec` and a
private 48-hex fixture credential on stdin. Use Windows PowerShell 5.1
in the isolated guest for SQLite with an empty provider argument list
and `LAYERFS_ROOT=S:\trial`. Keep R: free. The supervisor enforces
14.75 s and 9.25 s on the respective children inside the registered
walls. Stop a row on failure and retain the receipt. Keep preparation,
measurement, verifier and cleanup outputs separate.

* PostgreSQL 17.12 uses a new server for each independent cluster copy.
  Probe readiness against the maintenance database. Evict target shared
  buffers with `pg_buffercache_evict`. Apply `POSIX_FADV_DONTNEED` to
  the target database files and check every page with `mincore`, then
  query `pg_buffercache` for zero buffers for that database. Count
  allocated bytes of its files using `st_blocks * 512` before launch
  and after teardown. Exclude shared catalogs outside it and WAL.
* SQLite uses a 4-vCPU, 2560 MiB QEMU 8.2.2 KVM guest, Windows Server
  2022 build 20348, no NIC, two independent IDE disks and direct host
  I/O. Before shutdown record the NTFS extents with
  `fsutil file queryextents`. Log `blk_co_preadv` at boot. Compare the
  data device trace length and byte sum with QMP counters, accounting for
  an initial 512-byte device probe at zero. Require no reads overlapping
  the database or SHM extents before the command and observed database
  reads afterward. This excludes NTFS metadata, the 64-byte resident
  authority, the empty WAL, OS code and hardware caches. Record Defender
  and SysMain state without changing them. Use the sum of per-file
  `GetCompressedFileSizeW` results as the NTFS allocation observation.
* Both use the same Windows workload. The recorded primary duration is
  end-to-end from pre-launch to acknowledgement. The command wall
  additionally includes driver startup, setup of the probe, collection of
  allocations, detach and owner exit. Record host process working set and
  lifetime peak before detach. Count live overlay directory files in
  that window and any retained checkpoint separately. No accounting of
  directory metadata, system page cache or other processes is implied.
* Keep the controller receipts under `samples/logs/<provider>-<case><arm>`
  and the console and trace boundaries by guest name. Read the
  [report template](../../../docs/policy/benchmark_agent_report.md)
  for the table fields. No measured operation selects a product code path
  by case name. Registration and evidence stop at these exact products.
