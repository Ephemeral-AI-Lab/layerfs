# Windows follow-up verification

This is a follow-up to [the earlier draft](verification.md).
See [timings and failures](measurement-optimization.md),
[operands, flags and SHA-256 pins](optimization-observations.txt)
and the [automatic checkpoint faults](automatic-results.md).
All measurements use private fixtures. No CI, release gate, owner
approval, platform expansion or power-loss qualification is implied.

## Checks after integrating #1615

This series uses the [release pair](../../../perf/layerfs-1217/result.json)
after #1589, #1617 and #1615. The main revision is `ee0a1a32d`.
The LayerFS Commit IDs and binary hashes are in the
[observations](optimization-observations.txt). Use the same release
recipe and fresh servers as in the earlier comparison below.
The same-build script writes its table to standard output only.
The collector first expected a JSON file as well. We kept the original
76.0 s transcript. The main vs change run took 76.5 s. Both sets
of 18 proofs passed. The independent 1 GiB pair matched both
digests. Do not pool these results with #1611 or the Windows cases.

### Client compatibility

Run `layerfs help --json` on both Linux releases and compare the
complete replies. Each listed 92 commands and had SHA-256
`2ba60d85ad60371735dabb228e0018a6c1f1d841bebb61b4cd3e3f7b14fe7588`.
For each direction, put just that CLI at `bin/layerfs` and the
other release's daemon at `bundle/linux-x86_64/layerfs-daemon`
in a new directory on ext4. With a private home, use a 72 s limit.
Create a local SQLite Store, initialize a one-file project, fork
main, mount on the host, write the file and add a second name
with `ln`. Check two links, Commit, unmount and remount. Both
pairings preserved the data and shared inode. The seed was unchanged.
This checks the local Linux host route only.

Windows has no upstream native client to pair. In PowerShell check
`help` and `--help` (exit 0), then `help --json`, zero and 4294967296
seconds, a timer with SMB, an unknown backend and checkpoint with
pending recovery (all exit 2). See the
[Windows command reference](../../../docs/architecture/api/README.md#windows-command-reference).
Use the private Linux bundle with the matching SMB feature for
the Windows tests. The public support matrix stays unchanged.

### Coverage on the integrated tree

Use the Windows and Linux commands below, sealed against one source
export. Two read-only WSL status queries timed out during compilation.
The builds continued independently. No mutation was sent again.

- Windows x64 release passed 77 tests across custody, SMB, NTFS and
  capacity. The first audit launch omitted the required `-Exe`
  argument and did not start a test. With that argument, disk and
  network WinFsp passed the audit, refusal and manual and automatic
  recovery exercises. The encrypted SMB checks covered share and
  file ACLs, owner death and server death. Two ordinary Windows
  logons exercised inherited and explicit DACLs, hard links and
  remounted rights. Both temporary accounts were removed.
- JsonCpp 1.9.6 built on WinFsp disk and encrypted SMB with file
  ACLs. The Visual Studio 2022 build produced seven objects. Only
  `json_writer.obj` changed on the incremental build. Each build
  passed all three CTest checks. Commit and remount retained the
  products. The guest power and bugcheck evidence remains specific
  to the earlier build in [automatic results](automatic-results.md).
- The 19 direct Linux executables now include content `compare`.
  They passed 1,001 tests with the same two exclusions below.
  All 44 FUSE groups passed (123 tests), with both real device
  cases passing separately. Private and shared xattr checks passed.
- The Store, Project and Persistence selection covers 23 executables.
  Include `change`, `removal`, `compare` and `write_round_trips`
  alongside the tests below. Match the selections against each
  executable's `--list --format terse` and `--ignored --list` inventories.
  There are 601 distinct tests. The 82 groups schedule 602 ordinary
  executions of 586 tests. Four fault sweeps each have five turns.
  For the stopped backend, only stop and continue the test server's
  own PostgreSQL process in its private namespace.
- All 15 ignored selections in those executables passed separately.
  Follow the four preparation, six scale and three replay cases
  below. Use the same synthetic history for the two extra checks.
  Run `cost::write_cost` (200 small writes and a 64 MiB write) and
  [`diff_replay::diff_replay`](../layerfs-store-service/tests/compare/diff_replay.rs)
  on separate copies. The latter used the before and after Commits
  of a clean relink. An external guard expected seven pages at a
  limit of 1,000. The limit is an upper bound. Checking those same
  replies found 23 pages of 257 and one of 233, the 6,144 expected
  paths once each in order and a null last cursor. Only identity
  changed. The separate two-round relink test used 31 pages.
  The three merge comparisons checked 6,247 paths each with only
  incoming modification times restamped. These are correctness
  checks. No replay timings enter the comparison.

### SMB disconnect and WSL errors

Build Windows release as above with Rust 1.85.1. For the final Windows
run, prepare custody separately from the other three test programs with
`--no-run`, then execute all four together on one test thread. Use the
paired Linux CLI and daemon from the SMB build. The Windows CLI SHA-256
for the checks below is `959206c4600387fba0311fe1652b1a66224cc38877a4530513a161c3ba24d1b1`.

- Run [verify-cli.ps1](../../../tools/windows-smb/verify-cli.ps1)
  in both ACL modes. A random absent distribution made wsl.exe return
  0xffffffff and 116 bytes of UTF-16LE on stdout on this Windows 11
  host. The old CLI lost the cause in a UTF-8 conversion error.
  The new one returned 125 with `Wsl/Service/WSL_E_DISTRO_NOT_FOUND`.
  An absent Linux CLI separately returned the UTF-8 bridge diagnostic.
  Both left only the pending Store record. A clean open reader blocked
  normal unmount. With a dirty alias open, normal unmount reported
  changes, while Commit and unmount with discard reported busy. Both
  readers remained usable.
- To control the race, set the Store's `--cli-dir` to a private Linux
  directory with a forwarder called `layerfs`. Keep the matching bundle
  next to the bin directory. Forward every command once to the real CLI.
  After mount, arm one `workspace status`. Save its successful response
  and signal the Windows test before returning it. The signal and release
  files are outside the mount. Bound the wait at 18 seconds. In another
  process request normal unmount of a clean encrypted file-ACL share.
  On the signal, open the seed file for read/write with WriteThrough.
  Write `after-clean-snapshot`, set length, flush and read it back on
  the same handle. Release the saved status response.
- With the handle still open, the previous order disconnected the
  drive before Linux refused with Dirty. The new order refused busy,
  kept the drive connected and reported one dirty change. In a separate
  run closing the writer before release, the final Linux unmount refused
  with Dirty **after** disconnection. Both returned 125. In each case
  the live owner could explicitly Commit, unmount and remount, and
  the full bytes matched. This check narrows a race. It does not
  prevent new opens. Close writers before unmount.
- Earlier setup attempts lacked a paired bundle, lost the exact reply
  to a harness sharing/logging error, or failed at WSL startup during
  an independent whole-workspace build. Those attempts do not supply
  the comparison. The ambiguous run retained one dirty change and
  passed a separate Commit and remount check. The independent build
  was stopped under memory pressure. It did not complete its test build.

### Concurrent views on the two Stores

For an additional functional check use the Linux change release from
the #1615 comparison. Use a fresh local ext4 SQLite Normal Store and
a separate PostgreSQL 17.12 test database without added delay. Run once
per backend under 110 seconds. Seed Python Random with 121715529.
Create four directories with 24 files each, cycling twice through
lengths 0, 1, 2, 31, 1023, 1024, 4095, 4096, 4097, 65535, 65536
and 65537. Keep a dictionary of paths, bytes, modes and link groups.
Mount four independent Branches from main together. Release all four
workers at one barrier. In each worker edit only its own directory,
cycling through chmod, truncate, append, zero extension, append through
a hard link and rename while open followed by append. Commit from that
worker. Read each view back before unmount. Merge the first pair in
both directions, then the second pair in both directions. Merge those
disjoint results in both orders into new Branches. Mount each result
and compare with the dictionary, including inode equivalence, link
counts, size, modes, names and bytes. All 96 operations and six merges
per Store passed. The source and a fresh fork of main were unchanged.
This is author coverage, separate from reviewer tests.

## Reproduction

Use Windows x64, Rust 1.85.1 locked release builds and the
[Windows guide](cli.md). The host was Windows 11 Pro for Workstations
build 26300 on a Ryzen 9 7940HX with 32 logical processors and
15,954,408 KiB visible RAM. Ubuntu 24.04.4 used the WSL2
6.6.87.2-microsoft-standard-WSL2 kernel. No CPU isolation. Timed commands
did not overlap another performance command. The observer controls
input residency only. It cannot reset Windows, hardware, redirected
filesystem, scheduling or antivirus caches. Preconditioning and
verification are outside product timing. Do not add nested intervals.

Each Windows case uses a private, writable clone of a sealed setup in an
exclusive run, a fresh mount and one sample. Build once per arm in
a private target. One producer per Commit. Check binary hashes before
each command. Each independent proof starts in a separate process.
The 64 by 256 source has 4,096 bytes per file. See the
[fixture and oracle](tests/NativeWorkload.cs). Confirm the 16,384 names
and one content probe per directory on native runs. Verify all changed
DACLs on access runs, the saved bytes and namespace on write runs
and the untouched base before recovering pending edits. Watch for a
failed detach, stale owner or incomplete proof.

### PostgreSQL

Use PostgreSQL 17.12 in WSL Docker, image
`postgres@sha256:b05ed042e6779f57c6a9b67eb475035c254a7ac8b6dfb1280491aa5bd83da3b8`,
one server per arm. The original PG7 data seal is
`09b002cbafa68b470b9e668cdea8b40cd8517bc06d4f9d692544550b7a2970b8`.
The sealed master was copied and checked before first use. After a
host restart the ephemeral login was rotated in each isolated clone
through its local administrative connection. This changes the global
catalog outside timing. No user database, schema, pg_hba rule or
synchronization setting was changed. K, L, the exact-window probes,
extra observer controls and extent comparisons ran in that later
environment. PostgreSQL has no SQLite profile.

The common diagnostic overlay records monotonic client-side spans and
differences in existing SQL counters for the [Windows example](../layerfs-daemon/examples/winfsp_spike.rs).
It is lab instrumentation, excluded from the shipped CLI. Use the
existing [access workload](measurement-access.md) with the diagnostic
selection below. A file's DACL is protected, with explicit grants for
the current SID and SYSTEM. Check identities, masks, ACE type,
inheritance and propagation. For index i use directory i modulo 64
and file (floor(i / 64) + 13) modulo 256. A changes only security.
W also writes the protected payload. X is A at 4,096. The driver
sends one Commit and waits for the reply. The proof mounts again.

- Source arms C and D are the [access comparison](measurement-access.md#seals)
  under matching instrumentation. E uses `40aa92213c`, F the signed
  change, I through K the integration experiment and L the combined
  Windows change. The automatic export path cannot run here.
- Protocol arguments for the private PowerShell 7 driver are
  `run.ps1 -Id <case> -Arm <arm> -Shape <W|A> -N <count> -Expected <sha256>`.
  The children run `measure.ps1 -Phase Perf` then `-Phase Verify`
  with the same executable and input. One demo schema per isolated
  database. Only a disposable secret on stdin, never on a command line.
- After server readiness, evict shared buffers for the target database,
  advise eviction on its files and require zero managed resident pages
  and zero target buffers. Reset statement statistics. Record
  top-level `pg_stat_statements` and cgroup CPU, memory, task and I/O
  counters before verification. The second observer also enables
  statement planning and WAL I/O timing. WAL counters cover the
  isolated instance and can include background activity.
- In C and D take W25. In E, F, I, J, K and L take W25 and
  A1/10/100/1000/10000. Then X on E/F/L/I/K.
  Supplemental W32 runs C/D/L/E. At 512 and 1,024 use E/F. At 513
  and 1,025 use F/E. Complete command <14.90 s, verifier <9.75 s.
  No phase gets warm-start credit. Report workload bounds and
  admission failures as registered.

### SMB

Use the [SMB measurement](../../../tools/windows-smb/measurement.md)
and private WSL worker. One Samba image
`sha256:83e4a43d94b4d67be2cefe7ce9f068863a1f1492cac68a2a4ebe083cf9857457`
per mounted test server, network namespace isolated, encrypted and
signed. The seeded Commit is
`328f4c4cb4c4ec01b532a558440bdf4a47c0b18f897ac63c768a3bac629a3f7ad5`.
Home seal `15ec1e80369d5a59dfb5c16be7e0eba227900ea0c57b3956adfca0e9529ecbce`
and input seal `4c434ae7b76f598633488a4e217312a627d64fc9fd36732c10cc2b32631d1db9`.
Start a new worker on a fresh clone. Require zero resident database
pages, absent WAL, a clean mount point and the expected CLI identity.
Use the [append and rewrite driver](../../../tools/windows-smb/measure.ps1)
with `run.ps1 -Slot <id> -Mode <share|nt> -Shape <append|rewrite|build|acl> -N <count> -Exe <cli> -Expected <sha> -Observer <path>`
in the lab. The ACL selection uses the same FileInfo.SetAccessControl
pattern as A. C uses directory 00 and consecutive files starting at
013. K cycles through parents. The counter probe uses only a private
server with an already established mapping. Run one 14.75 s command
and one 9.25 s proof. Verify changed bytes, both names of the
native hard link, incremental markers and binaries or each protected
DACL, as appropriate. Measure the daemon and native CLI separately.

### Extents and receipts

For PostgreSQL A/B and NTFS A/B use [the historical executables](measurement-run.md)
with the new `-Extents` observer. For SQLite add the corrected H CLI.
Run [measure.ps1](tests/measure.ps1) in the same private harness with
`-Action Perf<case>` then `-Action Verify<case>`. The PostgreSQL
selection M, R, C takes A then B for each. NTFS takes those six
and then B E/P, H E/P/U. The Windows process limits are 14.75 and
9.25 s. The virtual serial controller also enforces 15 and 9.5 s.
Keep guest startup and shutdown outside those intervals.

[Guest configuration](automatic-results.md#reproduction-and-oracles).
Create a dedicated 1 GiB raw NTFS volume at partition offset 16 MiB,
cluster size 4 KiB. After import collect every database extent and
power off cleanly. The sealed Store used 3,366,912 bytes including
the shared-memory file. Use a fresh child and a separate raw copy
per case, direct I/O and a new boot. Match the block trace stream by
read count and bytes, accounting for a possible initial geometry probe.
Require zero reads intersecting those extents before each command
and a positive count afterwards. The [allocation probe](tests/AppendWorkload.cs)
cross-checks NTFS retrieval pointers against file information.
The guest reports allocation for the Store after detach, and for
the live overlay and completed export before detach. Normal SQLite,
WAL, synchronous NORMAL, busy timeout zero, wal_autocheckpoint zero.
Durable execution is NOT_RUN — disabled by owner until explicit reauthorization.

### Paired check on 2.0.1

Reference checkout `32b5e1439f52c06e23378cee9d6a4645803abb4b`.
The candidate product before adding the results is tree
`5fcffb470a7b7d03a2f3084c140737a42a59243d`. M uses tree
`25736cea7629c5c017de01c0f8c62e777c69d57d`. To construct M, undo just this round's
production changes to the following five files. Leave the Windows
port and every upstream change in place.

- [Logical size](../../../core/crates/layerfs-content/src/filesystem/construction/statistics.rs)
- [Reading base metadata](../layerfs-vfs/src/base/read.rs)
- [Namespace construction](../layerfs-vfs/src/construction/namespace/inodes.rs)
- [Captured field API](../layerfs-vfs/src/ports/captured_namespace.rs)
- [Owner job](../layerfs-store-service/src/workspace/owner/ports/captured_namespace.rs)

The instrumented Windows example adds monotonic marks and differences
of the existing reader and writer SQL counters around one
`commit_captured`. No secret, input or SQL text is included in the
observer. See the [seals](optimization-observations.txt) for the M
and N trees after adding that observer and the exact executables.
These two trees differ only at the five paths above. The Linux daemon
uses the repository's optimized test profile and the Windows example
and client use release builds. Separate locked targets. Both arms use
the same release Windows CLI for SMB. The workload driver, seals,
cache contract, failure handling and command and proof deadlines are
those above, including the second PostgreSQL observer on both arms.

Each pair runs once. Alternate the leading arm starting with M.
PostgreSQL takes W25 and A with 1, 10, 100, 1,000, 1,024, 4,096 and
10,000 DACLs, in that order. Stop growing an arm at failure, a jump
over 20 times the previous decade or a projection over 13.5 s for
edit plus internal Commit. Fit separate log slopes to the previous
decade points. For 10,000 take 1,000 and 4,096. SMB takes ZS, ZF,
K1, K10, C10, K64 and C64. Check K64 against K1 and K10 by log
slope and C64 against C10 by linear growth, adding fixed time from
the last command. Skip the point if that projects 14.75 s or more.
Unrun selections on prior builds remain unrun.

### SMB release pair

For this separate comparison the common source was based on #1611.
Apply the same five-file subtraction as above for M. Before subtraction
the five files matched the optimized versions. Keep the release x64
Windows CLI identical. In separate Linux targets use Rust 1.85.1 and
`cargo build --locked --release -p layerfs-cli --bin layerfs -p layerfs-daemon --bin layerfs-daemon --features layerfs-daemon/smb-acl`.
Use the SQLite clone and driver described above. Check all 811 Store
pages absent and no WAL or SHM at admission. Alternate the leading
arm from M for ZS, ZF, K1, K10, C10, K64, C64, BS, BF. The C slots
begin with `c-` and the proof must report contiguous edits. The
last two use MSBuild on the same small project, first with share
access then file ACLs. Each command has 14.75 s and its independent
verifier has 9.25 s. Preserve the K and C growth rules above.
Projected K64 commands were 11.29 / 10.84 s and C64 were 7.93 /
7.89 s. No larger ACL size was admitted. The
[observations](optimization-observations.txt) include the LayerFS
source pins, build and harness hashes and one row per command. For
the B rows the four splits are setup, full build, source edit with
artifact copy, and incremental build. This check predates the
WinFsp-only Overwrite correction. It exercised the encrypted SMB
mount, not the local WinFsp callbacks.

### Server timing

Run W1, A2, W10, A16, W128 and A128 with the M and N release
examples, alternating the leading arm from M. These inputs use
new writable clones, the same prior admission, limits and
independent proof. After the host restart a new per-run login
was used for these private copies. Add `log_duration=on` to
the second PostgreSQL observer. Keep SQL statement and parameter
logging off. Filter to duration, command tag, backend, line
number, virtual and real transaction and server time for the
target database before Verify. The diagnostic is excluded from
the release CLI. The [observations](optimization-observations.txt)
record times, totals and seals, without SQL, logins or host paths.

For each case there was exactly one writing transaction with this
sequence in the [fused protocol](../layerfs-persistence/src/backend/postgresql/history/fused.rs).
It starts with the simple setup, has one or two Bind/Insert pairs
for packs and hints, the simple lane check, six Bind/Select
pairs and a final COMMIT. The second of the last six pairs is
Rows, after Head. Check contiguous records for one backend,
one nonzero transaction ID among assigned IDs and the client
statement count excluding Bind records. A took ten requests,
W eleven. The client span uses the existing monotonic marks.
As a cross-check, subtract the first end time from the last
on the server and add the first duration. This window uses
millisecond-resolution timestamps and includes the gaps.
The breakdown uses the higher-resolution server durations.
There is one sample per case, with no substitution for M/N
or the earlier draft. All twelve independent proofs passed.


### Integrated release check on #1611

The [mini benchmark](../../../perf/layerfs-1217/README.md) records
the base at #1611 and the exact product export. The five optimization
hunks in M and N were compared on #1600. Do not combine either
experiment with the other. For this Linux comparison, the main
export has no Windows changes. Both binaries were built with the
same locked Rust 1.85.1 release profile. The sealed test build for
the SMB integration checks is separate.

The first main vs main run stopped before the ninth sample with
resident database pages. There is no file-level breakdown from
that failure. A later inspection found zero pages, too late to
admit it. The next harness flushed each database file in the
private fixture before eviction and reported any retained bytes.
All 12 completed samples met the cold condition, but serially
exporting each database over the delayed link made the script hit
its 112 s alarm during preparation of the last group. The outside
115 s limit returned 124. **HANG**. No comparison ran on either
harness. The last harness separates the full exports from timing.
It uses the same three setup workers for the detached proofs after
each group. Every measured run remains serial. Workload, delay,
cache limits, build hashes, three pairs, time and proof checks
are unchanged. Main vs main took 77.0 s, main vs change 76.2 s.
All 36 proofs matched. No failed sample contributes to either table.

For the 1 GiB pair use the same fixture by hand, a fresh server
per arm, main first. Each of the 64 source files repeats the same
four-byte index 4,194,304 times. Time the ordinary metadata-only
step after cold admission. Keep a 14.9 s outer limit around the
whole measurement including preparation of counters and unmount.
Export on a separate 9.85 s deadline. Require exactly the ordered
names `f0000.bin` through `f0063.bin`, regular files, 0600 modes,
16,777,216 bytes each and matching bytes in every 1 MiB block.
For each file feed its UTF-8 name, the literal `:0600` and its bytes
to SHA-256 in that order. Both proof digests matched.

## Windows and Linux checks for the integrated code

The first integrated comparison used 2.0.1 at #1611, including
the Windows private FUSE attribute checks on the draft side.
The typed read errors keep the actual entry path. The Windows host still rejects reparse points outside
its link rules and uses file identities from opened handles. The
only new package entries in the lockfile are workspace members.
The optional timer uses the workspace's existing Mio version and
Windows readiness support. The public support table is unchanged.

### Store and format compatibility

There is no SQLite schema upgrade, PostgreSQL schema change, new wire
version or core object encoding change. The logical counter changes
the number of terms in one private computation. The one-file transition
and the backed path still reject missing or overflowing data.
The metadata fixture has the same committed root across the old and
new counts, SQLite and PostgreSQL. The old 2.0.0 fixture opens under
the paired builds. The Windows recovery file is still `LFSWCP01`.
A timer receipt names a rotating file and an exact version. A manual
receipt still names an individual export. Old clients do not know
the automatic option. This says nothing about supporting a mixture
of arbitrary daemon and client builds. Use a matching CLI and worker.

The timer takes the existing idle guard before saving. It neither
moves publication into the timer nor forces an application to close
a file. Replacement checks identity and stays on the private NTFS
volume. A failed operation preserves the failure and stops future
timer work. Terminal unmount remains explicit. See the
[platform audit](../../../docs/architecture/engine/kernel-routes/winfsp-audit.md)
for custody and the proposed review boundary.

### Windows x64 on 2.0.1

Build with Rust 1.85.1, the repository SQLite flags, WinFsp development
headers and the VC x64 toolchain. The Linux client and daemon are
from the same source as the release Windows CLI. Source and SHA-256
seals are in [the observations](optimization-observations.txt).
Windows still emitted platform-specific warnings, including 149 in
persistence and one in Store service. The Linux lint result does not
clear Windows warnings.

~~~powershell
cargo +1.85.1 build --locked --release -p layerfs-cli --bin layerfs -p layerfs-daemon --example winfsp_spike
cargo +1.85.1 test --locked --release --workspace --test ntfs --test smb --test winfsp_capacity --no-run
cargo +1.85.1 test --locked --release --workspace --test ntfs --test smb --test winfsp_capacity -- --test-threads=1
~~~

Each mounted selection below had its own 112–116 s limit. Use PowerShell 7
from the root. WinFsp scripts are in this folder and SMB scripts in
[tools/windows-smb](../../../tools/windows-smb/). Each test creates
its own home and Store. `-Child` here means the test runs under the
external process-tree deadline.

- `verify-cli.ps1 -Child` passed on disk and network volumes, including
  mapped I/O, unlink, case-only renames, notifications and remount.
- `verify-host-error.ps1` and `verify-audit.ps1 -Exe <release-cli>`,
  each with and without `-NetworkVolume`, passed. They checked
  pending ownership after an attachment error, recovery, unchanged
  DACLs on audit refusal and DACL-only publication.
- `verify-checkpoint.ps1 -Child`, also with `-Automatic`, in both
  volume modes passed. Busy work, unchanged edits, slot rotation,
  refusal of an obsolete version, failure to replace a locked export,
  no later timer attempt, manual backup, forced termination, recovery,
  publication and a clean remount were checked. Guest fault tests
  cover the earlier H build separately.
- `verify-msbuild.ps1 -Child` passed across links and remounted
  products. `verify-jsoncpp.ps1 -Child -Source <JsonCpp-1.9.6>`
  used CMake's Visual Studio 17 2022 generator on x64. Seven object
  files were built. Only `json_writer.obj` was rebuilt. Both CTest
  runs passed 3/3. The committed products matched after remount.

- The eight Windows tests passed. In both directions between H and
  the integrated build, a cross-build LFSWCP01 check verified
  the negative case, unchanged recovery artifacts, restored
  bytes, Commit and remount. The two checks
  reported the same digest
  `3add269897f3bb59842bdcd806b672335722f87e1defe0ee7f4f49d7ac24dd46`.
- SMB `verify-cli.ps1 -Child`, with and without `-FileAcls`,
  passed the native alias and MSBuild checks. The two
  `verify-recovery.ps1` cases killed the client-side owner and
  the Samba server separately, with a fresh key on recovery.
  Both refused a live owner and checked unpublished edits, the
  alias, ACL and subsequent Commit. This recovery requires
  the surviving Linux state.
- `verify-users.ps1 -TemporaryAccounts -CheckWinFspCheckpoint`
  passed with distinct ordinary Windows logons. Read and write
  grants, explicit and inherited ACLs, alias access and remount
  agreed. Neither account could use the owner's private endpoint,
  Store, Commit or WinFsp checkpoint file. Both accounts were removed.
- On the encrypted SMB route repeat the JsonCpp check with
  `-Smb -FileAcls -CliDirectory <linux-bin>` and one fresh shared
  test fixture through the nine bounded stages from Setup through
  Publish. Seven objects on the full build, only `json_writer.obj`
  on the incremental build. CTest passed 1 + 2 after each. The final
  Commit and remount preserved the products. Both WinFsp and SMB
  tests use the same JsonCpp 1.9.6 input.
- At 2026-12-26 16:54:54 UTC the host reported a stopped WinDefend
  service with antivirus and real-time protection off. Querying the
  exclusions failed with 0x800106ba. No settings were changed. This is
  one host observation. There was no per-case Defender sampling and
  no qualification with active real-time scanning.

### Overwrite through an open WinFsp handle

An independent review found that CREATE_ALWAYS truncated an existing
file but silently dropped Hidden. The overwrite callback used only
the resize request. With the older CLI, 12 of 18 NTFS comparisons
differed. The six expected access refusals kept
their preexisting lengths and flags.

On the corrected build we checked CREATE_ALWAYS and FILE_SUPERSEDE.
For each disposition the (initial, requested) masks were (128, 2),
(8192, 2), (128, 3), (8192, 4), (128, 8192), (2, 128), (4, 128),
(1, 2), (128, 128). All 18 agreed with NTFS on success or refusal,
length and supported attributes. The original data was four bytes.
The six refusals kept the original lengths. This is a comparison of those
fields only. See [the implemented subset](../../../docs/architecture/engine/kernel-routes/winfsp.md).

[The CLI test](verify-cli.ps1) now runs [the two dispositions](tests/Overwrite.cs)
on native NTFS and WinFsp and checks read-only refusal. It overwrites
through an alias, checks both names for the same flags, zero length and
unchanged ACL, kills the owner, recovers and commits on a network
volume and checks again on a disk mount. Run it with `-Child` under
an external 116 s deadline. This passed on the corrected x64 CLI.
The eight Rust tests, host-error and audit controls, manual and automatic
checkpoint checks on both device modes, MSBuild and JsonCpp on WinFsp
also passed. Full JsonCpp built seven objects, the incremental build
rebuilt only `json_writer.obj`, and each CTest run passed 3/3.

A separate review questioned the end-of-body check. In Rust `[0]`
contains one byte. A direct test of the release build of WindowsImport
with six context lengths (1, 8106, 8107, 8108, 16300, 65536) accepted
all six complete fixtures. It rejected 48 authenticated fixtures with
trailing input, including a zero byte and data crossing the BufReader
boundary. No format change was needed.

### Rechecking recovery and I/O errors

On the corrected WinFsp build, both SMB CLI modes passed, as did the
two-account check and encrypted JsonCpp builds above. The initial
Windows owner interruption test reported a timeout in the 16 s
Samba readiness wait on reconnect. Docker recorded destruction of
the old test server and no second creation by that deadline.
During this test the WSL kernel logged two order-7 page allocation
failures in `vmbus_alloc_ring` under `hvs_probe`. The same stack
occurred ten minutes later during an unrelated WSL command, which
failed with `Wsl/Service/0x8007274c` and a session leader
`UtilAcceptVsock` timeout. The evidence points to WSL socket setup.
The first failed reconnect has no per-stage trace to establish the
exact blocking call.

The failed call preserved the endpoint. We found the same live
Linux mount, unchanged Branch, pending bytes, two names on one
inode and the ACL attribute. With no old server running, a separate
explicit recovery attached that Workspace with a fresh key. It took
4.09 s. Both names had the expected contents and the same protected
DACL granting full access only to the owner. Commit, detach and a
new mount preserved contents, SDDL and the link count of two.
With new fixtures, both the owner and server interruption scripts
passed with their original timeouts. The initial timeout remains
a failure. No write was replayed.

Build and run `cargo +1.85.1 test --locked --release -p layerfs-overlay --test custody`
with `--no-run` first. On Windows use `-- --test-threads=1 --nocapture`.
An initial test assumed a Unix shell and failed to launch it.
Keep RLIMIT_FSIZE on Unix. On Windows an independent handle
now locks byte zero of a private test database. SQLite failed a
page write in both a one-row job and a transaction with multiple
rows. In both cases the engine classified the outcome as uncertain
and quarantined itself. The [test](../layerfs-overlay/tests/custody/size_limit.rs)
does not classify an I/O error as a known no-space refusal.
The [checkpoint test](../layerfs-overlay/tests/custody/windows_checkpoint.rs)
covers the complete and trailing inputs above. Windows passed 69/69
in 9.74 s. The Linux custody run passed 71 with one ignored, counted
in the Linux totals below. The corrected Windows build emitted
149 warnings in Persistence, four in OS and one in Store service.

### Refused mounts and startup cleanup

A fresh WinFsp attempt with a 158-character home reached a
261-character overlay path. SQLite returned `CannotOpen` and the
previous owner left a private directory and a file. With the
[owner startup check](verify-host-error.ps1) the same refusal left
zero overlays and zero endpoints. Both volume modes also passed the
post-attachment failure and pending recovery checks.

A missing SMB project or Branch previously left the Workspace name
in use. An initial fix looked for exit 1 and kept the name because
the Linux CLI exits 125 on these errors. The [reply tests](../../../tools/test_windows_smb.py)
exercise two exact refusals, ten ambiguous outcomes and a nonempty
directory. Run `python3 -B -m unittest tools.test_windows_smb`.
The [live test](../../../tools/windows-smb/verify-recovery.ps1)
reused the name immediately for an existing Branch. Both interruption
cases retained edits, the alias and the ACL through recovery and Commit.

Windows production tree `ac9a82681a5ab7407ebf081102ad60e3ad2310cb`,
release CLI SHA-256
`aaa36d4ea38df4838bb8a438f75d8f46b9a6ae3bb940f22ff7783fefefd4567b`.
The Linux CLI and daemon were unchanged. On this build the four
Windows libtests passed 77/77, including 69 custody cases. The two
WinFsp timer checks and the WinFsp JsonCpp build passed again.
The first standard user could not start PowerShell with the owner's
private checkout as its working directory. Both accounts were removed.
With byte-identical scripts and CLI in an administrator-controlled
readable directory the two logons passed before and after Commit.
Cleanup left zero test accounts. No Store access was granted.

### Additional VFS read check

Run the ignored [read-ahead probe](../layerfs-vfs/tests/file/read_ahead.rs)
with default features in a private Linux target per arm. Build
`cargo +1.85.1 test --locked --workspace --test file --no-run`,
then use the VFS file executable with
`--exact read_ahead::p4a_probe --ignored --nocapture --test-threads=1`.
Upstream `6bb16a1e5` refused a first setup requesting the draft-only
SMB feature. No test ran in that setup. Compare that upstream to
tree `3de130f3570798cce9f80258c77529be17ddf3d5` with matching
default features. Run one process per arm per delay, 14.80 s limit.
With `P4A_DELAY_MS=0` run upstream first. For `10` reverse the order.
Each case has a new canonical cache. All four runs passed the byte
oracle and independent row checks. In order the five cases made
256, 16, 128, 512 and 512 reads, with 10, 32, 19, 69 and 69 demands.
No temporary files remained. The source is an in-memory fixture.
Host caches were uncontrolled. This check gives no database, SMB
or physical read performance credit.

### Additional Store selections

In the Store service, Project and Persistence groups, 74 PostgreSQL
selections covered 418 distinct passing tests, including the SQLite
paths in those executables. Count each fault-sweep test once across
its turns. Exclude a nominal pass that printed NOT_RUN when the server
container was unavailable and count the separate stopped-backend
check. Of the 13 originally ignored cases, four preparation cases
and six scale cases passed on isolated ext4 fixtures, including a move
of 135,000 files, deep moves and edits on both sides of a merge.
The first root form fixture used umask 077. Its requested mode 0600
was already in place, so the expected mutation was unchanged. Keep
the outer directory private (0700) and use umask 022 inside it.

The other three libtests ran on a new SQLite replay Store. No original
#355 or #364 history was available. For a functional check, initialize
a project named `dsh` with 96 directories under `node_modules`,
64 distinct regular files per directory and four top-level text files.
Record three non-fast-forward merges with distinct left and right edits
at top level, in different packages and in the same package. Use
`--ignored --exact --test-threads=1` with the environment documented
in each test and separate temporary directories. The three tests
passed. There were 431 distinct passing tests across the two sets.
No replay time is used in the performance comparison.

- `refresh_lookups::refresh_lookups` performed 6,000 lookups.
  `relink_commit::clean_relink_commit` relinked 6,144 files. Before
  relink a saved database checksum changed as the prior worker closed.
  The guard stopped before executing relink. For that check we sealed
  a read-only copy after verifying closure, SQLite integrity and each
  recorded parent pair and root. A two-round run then exposed a
  test helper that formatted Commit IDs in uppercase. The SDK
  rejected its diff request. The [test](../layerfs-store-service/tests/commit/relink_commit.rs)
  now calls `node_text` for both IDs. Two full rounds and the diff
  passed, with 6,144 entries on 31 pages.
- `replay_merges::recorded_branch_merges_merge_again` merged all
  three parent pairs. None of the roots matched the original. On a
  separate copy the CLI merged each pair again. Each `commit diff`
  against its original reported only the incoming file's mtime, with
  no identity or content change. These independently timed merges
  also have different roots from the libtest. The
  [merge clock](../../../core/crates/layerfs-content/src/merge/branch_time.rs)
  stamps incoming content relative to the destination. This exercises
  nonempty merges and does not show root equality. With the view
  comparison enabled, we checked 6,247 paths on each merge. Only
  the incoming file was restamped. The separate cold lookup case
  also completed 6,000 operations.

### Linux checks on the integrated tree

Rust 1.85.1, locked builds in an isolated Linux Sandbox, feature
`layerfs-daemon/smb-acl`. Build the selected tests with `--no-run`
before executing them. Use fresh homes and writable Stores for
each run. Keep the product binaries identical between integration
checks and the final build. [The observations](optimization-observations.txt)
pin the source tree and Windows, SMB and microbenchmark executables.

- Run the direct libtest executables with `LAYERFS_TEST_TURN=all`,
  `--test-threads=3`, a private ext4 temporary directory, and 107 s
  for each. Content covered file, filesystem, filesystem_state,
  filesystem_pages_localized, filesystem_topology and merge_walk_side.
  VFS covered file, captured_namespace, captured_file, cache_tables,
  kernel and namespace. Overlay covered custody, kernel_memory,
  operation_record and payload. Also run FUSE request and Sandbox
  mount. **938 passed, two ignored**. The ignored tests require a
  filesystem of magic 0x6a656a63 or a separate read-ahead measurement.
- Use `tools/ci_tests.py executables` on the build JSON and run
  the 44 mount selections in separate Docker containers without
  network, with /dev/fuse, SYS_ADMIN, private ext4 storage and
  one test thread. Limit each selection to 100 s. **123 passed,
  two ignored**. The first run of the final user-mount group
  lacked `fusermount3` and failed four cases. With the 3.14 helper
  in the test image all three affected groups passed. For the
  two device-only cases, follow the
  [device fixture](../layerfs-overlay/tests/support/device_fixture.sh)
  with the built `mounted` executable and the two exact
  `sqlite_full::real_device_full_reports_enospc_and_…` names.
  Supply a separate 512 MiB ext4 loop image to each, check the image
  and device identity from both sides before filling it, and use
  `--ignored --exact --test-threads=1` under 90 s. **Both passed**.
  Normal and forced drain saw zero blocks available, errno 28 and
  zero acknowledged bytes. No host device was filled.
- Run [verify-xattrs.sh](../../../tools/windows-smb/verify-xattrs.sh)
  with the paired Linux CLI directory, once each for `private` and
  `shared`. Use a private mount namespace for `user_allow_other`.
  Both passed, preserving the host FUSE configuration. Three earlier
  failures on private FUSE mounts exposed EACCES on unrelated keys.
  The callback now identifies unrelated keys before checking the
  caller for SMB keys. The multi-user route keeps SMB keys disabled.
- For Store service use PostgreSQL 17.12 in an isolated test
  container per selection and an ephemeral password. Put the test
  container in the server's private network namespace. Use ext4 for
  TMPDIR and Cargo's test temp directory, one test thread, a 106 s
  inner and a 111 s outer limit. Run the service Commit and mount
  tests, Project Init and acquisition and Persistence acquisition.
  In the initial subset **157 passed, two ignored**. The additional
  Store checks above used their own replay fixture. A previous mount fixture used overlayfs and failed
  the kernel guard. The ext4 fixture exercises the supported path.
  A competing external SQLite test writer also encountered a locked
  database in an earlier check. Its isolated selection and the later
  covering run passed. No product retry or busy handler was added.
  The pull request reports the extra fault, publication, model,
  merge and writer-reopen selections. Slow sweeps either set
  `LAYERFS_TEST_TURN=all` or take turns 1 to 5 in separate bounded
  commands. No other run is counted as the result of a failed check.
- SQLite Stores used Normal, WAL, synchronous NORMAL.
  Durable execution is **NOT_RUN — disabled by owner until explicit
  reauthorization**. There is no CI gate.
