# Windows native measurements for #1217

## Frozen scope v1

Question for [#1217](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1217).
How much time, host memory and storage does a native mount, a cold tree
read or a write followed by Commit consume on this test system? How much
extra work buys a recoverable copy of unpublished edits?

This is the proposed Windows route. Upstream `1794fe6f1` has no Windows
mount for the reference arm. Compare the last draft `781983682` (A) with
the first complete checkpoint implementation on top of it and that
upstream (B). Pin the candidate LayerFS source Commit, tree and binaries
in a manifest before collecting any sample. No optimization between
arms. The checkpoint has no prior implementation. Compare it with the
same B edit without export, reporting the difference in work explicitly.
This is local experimental evidence, outside the released support matrix.
It establishes neither release admission nor a hardware power guarantee.

## Selection and order

One sample per row per arm. Run the PostgreSQL rows in order, then
the native NTFS SQLite rows. For each provider run M-A, M-B, R-A,
R-B, C-A, C-B. On SQLite add E-B and P-B. No averaging or replacement
of a failed row. Preparation, correctness tests and a probe of the
environment that does not execute a registered row never supply timing.

* M measures native WinFsp mount through readiness.
* R measures a new mount and recursive enumeration of 64 directories of
  256 distinct files each. Read file 000 of every directory, 262,144
  payload bytes total. No cached results from M.
* C measures a new mount, writing one new 1,048,765-byte file, a rename
  in the same directory, and explicit Commit through acknowledgement.
  E measures mount and the same edit without Commit. P adds an explicit
  private checkpoint to E. Discard the live edits in both E and P.
* For every row start just before launching the mount process and stop
  at the last acknowledgement or return above. The Windows public file
  interface consists of System.IO enumeration, WriteAllBytes, Move and
  ReadAllBytes on the drive. The PostgreSQL spike uses the existing
  launcher protocol and the SQLite rows the public Windows CLI. Launch
  and reply parsing are included in these end-to-end numbers. Report
  component splits for diagnosis only. Never give an isolated cold-read
  or cold-Commit verdict to an inner split. One Commit producer.
* Fixture paths follow [fixture.sh](fixture.sh), for 67,108,864 source
  bytes. Each payload repeats the seven ASCII bytes DD/FFF/ to fill
  4096 bytes. The added file cycles through bytes 0 to 250 inclusive.
  It starts at d00/change.tmp and ends at d00/saved.bin. The verifier
  checks the expected tree cardinality and probes, absence of the old
  path, all bytes at the new path for C, unchanged Branch for E and P,
  and restore from the named checkpoint for P. Check exit, clean detach
  and the next independent mount. No verifier cost in the comparison.

## Custody and limits

Prepare the master once per provider outside timing. Independently clone
a closed master per arm, never a mutated sample. Use release builds with
the locked toolchain and lockfile. Hold the exclusive run lock for each
selection. No parallel builds, intentional load, global cache flush,
security setting changes, hidden setup inside a phase or automatic retry.

* PostgreSQL uses a local Linux server in WSL2, an independent database
  copy, fresh native launcher and drive. Verify zero shared buffers and
  zero Linux resident input pages for the measured relations immediately
  before each row. Record the page counts, guest kernel, PostgreSQL and
  image identities, security scanner state and host activity. No claim
  about caches below the guest block device or shared catalogs.
* Native SQLite uses Normal, WAL and synchronous NORMAL. Power off after
  master preparation. Boot a clean independent Windows guest disk per
  row, without restoring RAM, using QEMU KVM and direct host I/O
  (cache=none). No access to Store inputs before launch. Bound the
  cold claim to the guest, document prefetch and antivirus status and
  keep unknown or asymmetrical input cache conditions INCOMPLETE.
* Record raw nanoseconds from the same monotonic clock per arm. Record
  current and lifetime peak working set bytes of the Windows filesystem
  process while mounted, separate from launcher, client, database and
  verifier. Record allocated Store bytes before/after and separate
  Workspace and exported bytes where supported. Show unavailable scopes
  explicitly. No phase-local peak or system-wide memory claim.
* The complete measured command including unmount and process shutdown
  has a 15 s wall. An independent verifier has a 9.5 s wall. VM boot,
  database provisioning, build and ordinary fixture cleanup are separate
  from the Windows command. Record every non-passing row and the reason.
  Missing inputs or unknown cache state preclude qualification.
* For matched rows report B minus A and 100 times that difference divided
  by A. Flag elapsed growth above 20% and 5 ms, or working set and
  allocated storage growth above 20% and 1 MiB. Shared cache totals
  and memory outside the filesystem process cannot pass a resource gate
  on the strength of those observations. For E and P report absolute
  cost and export size. Exact content and isolation are mandatory.
  A speed loss near 50% for storage savings near 5% is unacceptable.
* Publish identities, resource boundaries, results, failures and exact
  commands in the results page. Keep local append-only receipts named
  by provider, row and arm, plus verification and setup records. Do not
  publish a Store, credentials or live endpoints.
