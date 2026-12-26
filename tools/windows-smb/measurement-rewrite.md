# SMB rewrite and truncation through two names

## Registration

Run **ZS** (share security) then **ZF** (per-file security). New
Windows release [D](../../engine/crates/layerfs-winfsp/measurement-access.md#seals),
same [pinned Linux release, Samba image, WSL2 kernel and controls](measurement.md#registration).
This measures writes **after** creating the link, truncation through the
other name and rename. S and F did not perform those operations. Preserve
the failed S and unrun F, with no speed comparison for that workload.

Follow the [compiler setup](measurement.md) with a separately initialized
16,384-file master and independent copies for ZS and ZF. Before timing,
start `linux-host` on that copy and use `observe.py ready`. A read of
Store data during launch is charged to the timed mount. Refuse a missing
worker, a running target daemon, an occupied mapping, a nonzero resident
input page count, or a changed image, mode, release or input hash. The
three route directories are private to the run and retain their own
image, mode and endpoint. The Linux home and SQLite file seals match on
both copies. Only the file arm selects `--file-acls`.

Run the [driver](measure.ps1) with `-Rewrite` and the documented Perf
and Verify commands. Generate 4,194,441 bytes before timing with
`System.Random(1217)` and use the 524,349-byte patch from
[AppendWorkload](../../engine/crates/layerfs-winfsp/tests/AppendWorkload.cs).
Time an encrypted mount, creation of `d07/second.bin` as a hard link to
`d07/f123.bin`, a full rewrite through the link, a patch through the
original name starting at byte 1,052,669, a truncate to 3,145,787 bytes,
a rename of the link to `published.bin`, then Commit. Keep sequential
opens and closes in the edit interval. Do not issue separate timed warm
operations. Keep worker startup, generation, resource sampling and clean
teardown outside the product interval. Include all driver work and
teardown in command wall.

The separate proof maps a fresh view of the committed Branch. Require
64 directories, 257 exact names in d07, 64 unaffected probes, every
expected byte, no stale name, equal volume and file IDs and digests,
and two links from Linux. Record the redirector link count separately.
Require clean detach on both commands. Run one sample per arm in
the specified order with no overlap, 15 s command and 9.5 s proof
bounds, no replacement. Report ZF minus ZS with the [same joint
flags](../../engine/crates/layerfs-winfsp/measurement.md#custody-and-limits).
Record working set and peak of the Windows owner and Linux daemon,
overlay and template blocks and database blocks before, during and
after. These exclude system caches, image, network and hardware costs.

| Input | ID or SHA-256 |
| --- | --- |
| Initial Commit | `3204dd901d2647948a4860818ae0b8b1a13be763d98a1bdc84550b2e32b57df4cd` |
| Closed home | `4d7cec794ec555432995712efdb5bc3ca1da033a948265d8d2952811e7ca6aac` |
| Database | `7b23624311581b44332b7271d45a5d1689a5748cbe9ffe950a2cb94c1ee06c3c` |
| Driver | `17a9d7b8cd68f75a107b14ad16aa5659c15e9c9f417f6b08c41360df4b37901a` |
| Controller | `b1617135842b76dc1699f9e215c3dda4dc82bf1124682099665b723499fcc82e` |
| Observer | `0f61fa440d1406b4712dd65ae50d9cf3cbe1c86dd11040d100a6bc59d699acbb` |
| ProbeFile.cs | `6196a22b56014371b3200eaf5190c3a44801fc3d112a20f255b9b81d9844f36d` |

## Results on 2026-12-26

Both [raw observations](rewrite-observations.txt) and their independent
proofs passed. The edit interval in ZF grew by **87.44 ms (43.40%)**,
above both thresholds. The rest of the product interval included a
149.36 ms shorter mount and 5.54 ms shorter Commit. The net time to
publish was 67.46 ms lower. One observation per mode cannot show a
repeatable speedup. The per-file mode enables the FUSE ACL path, which
can add access checks and metadata work. This test did not isolate the
cost of individual checks, SMB exchanges or scheduling, so attribution
is open. The mode remains an explicit choice for file-level control.

| Measure | ZS | ZF | ZF − ZS | Change |
| --- | ---: | ---: | ---: | ---: |
| Mount ns | 2765070900 | 2615707700 | -149363200 | -5.40% |
| Rewrite, truncate and rename ns | 201446900 | 288883400 | +87436500 | +43.40% |
| Commit ns | 570778100 | 565242600 | -5535500 | -0.97% |
| Product ns | 3537295900 | 3469833700 | -67462200 | -1.91% |
| Command wall ns | 5647868700 | 5475165200 | -172703500 | -3.06% |
| Independent proof ns | 6652832500 | 6702517400 | +49684900 | +0.75% |
| Windows working set B | 7806976 | 7819264 | +12288 | +0.16% |
| Windows peak B | 7860224 | 7872512 | +12288 | +0.16% |
| Daemon RSS B | 35491840 | 35971072 | +479232 | +1.35% |
| Daemon peak B | 40267776 | 40325120 | +57344 | +0.14% |
| Overlay B | 4345856 | 4345856 | 0 | 0.00% |
| Template B | 81920 | 81920 | 0 | 0.00% |
| Database before B | 3321856 | 3321856 | 0 | 0.00% |
| Database mounted B | 9310208 | 9318400 | +8192 | +0.09% |
| Database detached B | 6029312 | 6029312 | 0 | 0.00% |

Only the edit interval crossed a joint threshold. Both mappings were
encrypted. The two names had the same file ID and the expected bytes,
with Linux reporting two links and Windows one on both mappings. The
old alias was gone. No other names in d07 changed. The final allocation
is the database family at detach, including the WAL and shared-memory
files. Each run had 811 Store pages, zero resident at admission. At
launch the host reported 9% CPU with 6,101,504 KiB free for ZS, 13%
and 6,105,104 KiB for ZF. These runs used Windows 11 build 26300,
PowerShell 7, WSL2 Linux 6.6.87.2 and Docker 29.1.3 with QEMU stopped.
Defender reported antivirus and real-time protection off on the host.
No security scanner settings were changed.

LayerFS registration `123ff383d6ae09c9127a49d3d11517565cf2c15c5602ecbb1661c182fbb76e8bfa`.
Each raw log SHA-256 is followed by the digest with LF line endings
as included in the observation file.

| Row | Original | LF |
| --- | --- | --- |
| ZS | `328ae4406b906d8f1f796786e8bcf30de6d3d743c53b9dad03af240f5854671e` | `85c9bfe3c164e4518447ed6f6e30c1b8d6091aa6ac949177f2926c8a970dd95a` |
| ZF | `57076be0cbdb5931d72adf826473e1865399f179a1509855eee7fdb810e91e82` | `b206a453f6df29f80ec68632547a59f29a4cec2634ed7d80029284c85cabb0cb` |
