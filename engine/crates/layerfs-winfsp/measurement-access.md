# Protected creation and DACL updates on WinFsp

[Read the paired observations](measurement-comparison.md#protected-creation-and-dacl-publication).

## Registration

A separate successful-write workload for the audit and write-receipt
changes. Keep every [earlier result](measurement-append-results.md).
Use this order once only, with an immutable release per arm and a
fresh independent clone for every row.

1. PG-Yc and PG-Yd on PostgreSQL 17.12, schema `spike1217_access`
2. SQL-Yc and SQL-Yd on native SQLite, Normal, WAL, synchronous NORMAL

Follow the [invocation](measurement-run.md#invocation), [multi-window
controls](measurement-append.md#source-and-controls) and [thresholds](measurement.md#custody-and-limits).
Use action `PerfY` followed by a separate process for `VerifyY`.
The cold interval begins before launch of the mount owner. It includes
one mount, creation of `d00/saved.bin` with a protected DACL, a single
synchronous stream write of 1,048,765 bytes and close, DACL replacement on
`f007.bin` in each of `d00` through `d15`, then Commit. Both the creation
and the sixteen DACL-only updates grant the caller full access and Local
System generic read. No audit updates. Use masks 0x1f01ff and 0x120089
in the proof. PowerShell 7 uses FileSystemAclExtensions and Windows
PowerShell uses the corresponding .NET Framework overloads. No warm
phase is credited separately. The verifier remounts, checks all 16,384
original paths plus the new path, 64 original contents, every saved byte,
17 protected DACLs, both exact grants per file, and absence of extra,
inherited or propagating rules. Both processes must drain and detach.

Reject a warm input, overlap with a build, missing allocation evidence
or an unverified result. Record unsuccessful and unrun rows without
replacement. The command including teardown must finish within 15 s,
the independent proof within 9.5 s. Include the serial round trip on
SQLite. Report D minus C and that difference as a percentage of C.
Flag elapsed growth over both 20% and 5 ms, working set or allocation
growth over both 20% and 1 MiB. Examine any trade of throughput for
space. The single observation per arm does not estimate variance.

## Seals

C uses the [previous release](measurement-append.md#source-and-controls).
D uses LayerFS Commit `12a57d5ddbfb95d08e96474abd3508e47bab6624b0fe314ae1da85337985efe11d`,
Git tree `0d99ec9fb356a29fec795bc6aa323d6a4a35e190`, private empty release
target, the same upstream identity, six jobs, pinned Rust and WinFsp
and locked offline build. The only dependency change is an existing
workspace crate used in a Windows test. D reports uncertain writes as
I/O errors and rejects unrepresentable SACL requests. No further product
changes in the [driver](tests/measure.ps1) or the [DACL workload](tests/AccessWorkload.ps1).
The SHA-256 seals below precede timing.

| Input | SHA-256 |
| --- | --- |
| D Cargo.lock | `5626e1d9ff186d4bf9312b54d6029a0d356955de8db8f78b7a4e0e406b978e36` |
| D PostgreSQL | `fe1959820db1b2c4167c5ac4569f8cc3ef631308d1b56ea6442099eab526f334` |
| D SQLite | `a8399d0a4e8fcdcf172bab4603913423f626e8e1d09808811d8a973ea343c6cf` |
| Driver | `a54af6dec28cc6f0eb620b866e413ac2209cf20121fb872c70ae327d27994841` |
| AccessWorkload.ps1 | `a4214052b633775a21bd94c8b5f250a3662632656dcc4f761bed3945684f85ae` |
| PG cold master | `975f6f45e202c8237e2cbb9fdf6b7bd1ed66ac6734b71a831b216212f6ffde1c` |
| PG controller | `51aefe648ec33a13a380098c95833617ac093754aa08fd908f3b5561b63f6eba` |
| SQL system | `302f1499e4ea1a3fcf961d5a762ca90b86726d49104db744d4e1db45aaa73177` |
| SQL input | `c910bfbda6937f8ea185552734553ec0ac63503de51777d5fffca9c76ba00938` |
| SQL controller | `0f3ab192ced96fdb3deb6572841f67eecc98d40b47752f62817025dd2f861695` |
| SQL media manifest | `09fbe4a1638060fcafd91253fa707ba1af9a223798fab18385a73f1eef38bf4b` |

The v3 ledger keeps separate SQL and PG directories and records the
two controller boundaries. The earlier Q and X driver SHA-256 still
refers to the frozen v2 copy, before Y was added.
