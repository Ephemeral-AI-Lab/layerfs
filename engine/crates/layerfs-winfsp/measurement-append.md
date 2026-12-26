# WinFsp writes spanning multiple overlay windows

## Frozen cases

This follow-up to [the first experiment](measurement.md) covers the
short-write fix in `Kernel::write`. The first experiment keeps its original
results and allocation limitation. No v1 case is repeated here. Run
exactly once in this order. A failure, missing cache evidence or resource
measurement remains in the ledger. No replacement samples.

1. PG-Qb, PG-Qc
2. SQL-Qb, SQL-Qc
3. SQL-Xc, SQL-Xb

Q measures native mount, a pair of writes to an **existing** file and
Commit. X substitutes an explicit retained checkpoint and discards the
uncommitted view at unmount. X is available only on the native SQLite
route. There are no publish or checkpoint retries. Use a new instance of
the 64 × 256 file fixture for each row, taken from one independently
sealed, closed Store image per provider. Use the same root, no mutable
files shared between samples, no restoration of guest RAM.

[AppendWorkload.cs](tests/AppendWorkload.cs) opens `d07/f123.bin` for
append only. It sends 786,439 bytes in one synchronous Win32 WriteFile,
closes, reopens for writing at offset 131,073 and sends 524,349 bytes in
a second WriteFile. Each call must report the complete count. Short
writes under an actual overlay capacity limit are a separate correctness
test in [winfsp_capacity.rs](../../../control/crates/layerfs-windows/tests/winfsp_capacity.rs).
They are never scored for speed.

The independent proof remounts without sharing open state. It verifies
all 16,384 names, 64 unchanged 4 KiB probes and the complete file being
edited, including its original prefix, patched region and remaining
tail. Expect 790,535 bytes after Q. For X first check that the committed
file still has exactly the original 4,096 bytes. Then recover the named
checkpoint and verify all paths, probes and the 790,535-byte file again.
Every mount must drain all opens and lookups, detach and exit normally.

## Source and controls

The [v1 release pins](measurement-run.md) for B, toolchain, dependency
sources, PostgreSQL image and Linux initializer apply unchanged. C uses
LayerFS Commit `12bb29f8a2dbfc162a2bde1faf286dc22cb75060bcb36d412707666a256d753de1`,
Git tree `371191a0b0ca43097fa9b16a2e71a8acec48fed9`. The sole product source
difference is `engine/crates/layerfs-winfsp/src/kernel.rs`. Both arms
use private release builds and the same offline toolchain, flags, upstream
identity and six jobs. Reuse the original immutable B binaries, rebuild C
from an empty target, verify SHA-256 before running. No shared writable
builds. C executables are

* PostgreSQL `d3e027f61a600dd1d27d097b7ac18dc9e190e384340a07e4737491ca523c6479`
* SQLite `c24e9986b784c65e9306461b2de720e9d357c1895522b05a567ea3964ee4b383`

Follow the [cold input checks and command](measurement-run.md#invocation)
with the v2 [driver](tests/measure.ps1) before the [Y extension](measurement-access.md), this case letter, PostgreSQL
schema `spike1217_append` and the new image seals. Use only Normal, WAL
and synchronous NORMAL for SQLite. Hold each checkout's measurement lock
and never overlap a sample with a build. Confirm zero cached database
pages and buffers for PostgreSQL. Use independent powered-off Windows
clones and match QEMU reads to Store extents for SQLite. Require no
prelaunch Store data reads and at least one within the command.
Shared host caches outside that scope are unmeasured. No global flush.

Collect mount, writes including both opens and closes, and publication
or export in nanoseconds within a single continuous interval. No other
phase gets credit for warmed inputs. Record the total, complete child
wall including cleanup (15 s limit), separate proof wall (9.5 s limit),
and the mounted process's working set and lifetime peak as in v1. Measure
after publication, before teardown, outside the product timer. Retain the
[v1 thresholds](measurement.md#custody-and-limits) using C minus B and
100 times that difference divided by B. This is a local diagnostic,
not an upstream qualification.

For NTFS use [retrieval pointers](https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ni-winioctl-fsctl_get_retrieval_pointers)
for every ordinary file and compare nonresident lengths in clusters
with [AllocationSize](https://learn.microsoft.com/en-us/windows/win32/api/winbase/ns-winbase-file_standard_info).
Count resident data as zero additional clusters. Refuse incomplete maps,
sparse ranges and hard-link ambiguity. Sum unnamed data extents for
the Workspace and retained export while mounted and Store after teardown.
Exclude directory indexes, MFT records, system journals and underlying
image or hardware amplification. Use allocated PostgreSQL database file
blocks before launch and after teardown as in v1. Report each scope
separately. The raw logs and image seals live under the local v2 ledger,
in independent PG and SQL directories named for each case and arm.
