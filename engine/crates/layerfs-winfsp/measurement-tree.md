# Full-tree scan and distributed rewrites on Windows

[Read the paired observations](measurement-comparison.md#full-tree-scan-and-distributed-rewrites).

## Selection

Measure the original draft release [A](measurement-run.md) against
the [current D release](measurement-access.md#seals). The Git base
offers neither Windows route and cannot serve this workload. Keep
the [previous registration](measurement.md) and [all of its limits](measurement-results.md).
T provides a direct comparison with verified NTFS extent counts and
does not replace a historical sample.

One sample per row in order. PG-Ta, PG-Td, SQL-Ta, SQL-Td.
Use a fresh clone of the sealed master per row and the same private
release builds for both commands in a row. Keep the [v2 controls and
budgets](measurement-append.md#source-and-controls). No retry, replacement
or overlapping build. Only Normal, WAL and synchronous NORMAL for SQLite.
Use the [driver](tests/measure.ps1) with `PerfT` followed by `VerifyT`
in fresh processes. PostgreSQL uses `spike1217_tree` on a new 17.12
instance for each row. Require zero input pages and zero shared buffers.
On SQLite require a fresh Windows boot with direct I/O, zero reads of
the database extents before launch and a positive count during the
command, checked from the trace. Do not claim control of global caches.
Keep preparation, the first Store import, and the independent proof
outside product timing. Count all cleanup in command wall. Charge
serial transport to the SQLite controller. Limits are 15 s per command
and 9.5 s per proof. Keep failures, incomplete and unrun rows.

Start at cold mount, enumerate all 16,384 files in 64 directories,
read 4 KiB at `f000.bin` per directory, then overwrite `f031.bin` in
each of those directories and Commit. Each replacement is 65,549 bytes
generated in memory before timing with `System.Random(1217 + directory)`.
Use the same launcher edition per platform. Record the scan and all
4,195,136 written bytes as a single interval. There is no credit for
any later operation as a separate cold sample. The independent process
mounts the published Branch, enumerates all names, verifies each of
the 64 input probes and all 64 complete outputs from the generator.
Require clean owner exit and complete detach on both mounts.

Report D minus A and that difference as a percentage of A. Flag growth
above both 20% and 5 ms, or above 20% and 1 MiB for working set or
allocated storage. Report peak and post-Commit working set, mounted
overlay extents and detached database allocation per the earlier
controls. No throughput claim from a single observation.

## Seals

The A and D toolchains, release hashes, upstream identities, fixture
generator, SQLite master and Windows guest are pinned in the linked
registrations. The Y driver seal remains the pre-T version.

| Input | SHA-256 |
| --- | --- |
| PG master | `5653f032da535cf564b55f7b17ae4b0d5cb04a575c7f26aa6713227ddd30c215` |
| PG controller | `7e01f88e0e9be0664a4ad38d5dbc1c7669dfc311d7888c99af1c0352678b67ec` |
| Driver | `6974bb07d86e4c794752b11bbb0e0cb536e984a81c3df43dba43a3275c1f1811` |
| SQL controller | `ab2e0cb65176f1d576a15ef27223314e0afa3ff8f18d6fc1b6f0b2291030d217` |
| SQL media manifest | `47c388c234c366304301c0629dca20537f55c1c3da2f9d26449b3116fd2b9ca9` |
