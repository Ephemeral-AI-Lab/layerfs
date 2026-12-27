# WinFsp on Windows

> **Status:** Experimental local x64 build for [#1217](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1217). The released platform table is unchanged.

[WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos](https://winfsp.dev/)
provides the kernel driver and native SDK. See the [build and CLI guide](../../../../engine/crates/layerfs-winfsp/cli.md).

The [local results](../../../../engine/crates/layerfs-winfsp/measurement-results.md)
cover native mount, tree reads, Commit and checkpoint export.

This page covers the default backend. With [`--backend smb`](../../../../tools/windows-smb/cli.md),
the Windows SMB client reaches Samba over a local encrypted connection.
The Linux [FUSE](README.md) mount supplies the file operations and the Linux
kernel owns the SQLite Store. The WinFsp overlay, DACL callbacks and
pending-data recovery below apply only to WinFsp. SMB has its own
[ACL mode and live reconnect](../../../../tools/windows-smb/cli.md#recover-a-stopped-export).

The [native interface review](winfsp-audit.md) lists the proposed unsafe
boundary and the checks needed before owner approval.

## Route and ownership

The Windows [CLI entry](../../../../api/crates/layerfs-cli/src/windows.rs)
calls the `layerfs_api::windows` re-export of [native control](../../../../control/crates/layerfs-windows/src).
The CLI starts its sibling `layerfs-daemon.exe`. One [native daemon](../../../../engine/crates/layerfs-daemon/src/windows/entry.rs)
owns one WinFsp Workspace. The pair uses a trusted installation directory.
The launcher refuses a missing or reparse-point binary and never searches
the current directory or PATH. The daemon loads the registered WinFsp
installation on demand. A missing or old DLL refuses the request.
`machine doctor native` checks the same pair with a probe that opens no Store.

The child inherits just the read end of a private setup pipe and the
write end of a readiness pipe. It sends a protocol, package and build
greeting. Only after an exact match does the caller send one
[WindowsSetup](../../../../engine/crates/layerfs-protocol/src/provision/windows.rs)
and close the writer. The greeting detects incompatible builds. It cannot
authenticate software in a directory an attacker can replace. Each
unlabelled build reports `unknown`. A mismatched, mixed, oversized or
trailing setup fails before any Store open. Sending setup and receiving
readiness share a 60-second deadline. Loss after dispatch can leave the
outcome unknown. Inspect the mount before another operation.

The [caller](../../../../control/crates/layerfs-windows/src/store.rs)
selects the Store once. SQLite uses the original private 64-byte
authority, absolute NTFS file and Normal WAL profile. PostgreSQL uses
the resolved URL, `layerfs` schema, binding, local cursor key and
recorded `synchronous_commit`. The daemon checks the provider and
authority against the directory again before opening. The PostgreSQL
login never enters arguments, environment, endpoints or checkpoints.
Both use the same [opening decision](../../../../engine/crates/layerfs-daemon/src/windows/store.rs),
[bind and teardown](../../../../engine/crates/layerfs-daemon/src/windows/session.rs).
The daemon runs `open_store_observed`, `prepare_mounts` and `bind_named`
and attaches [WinFsp](../../../../engine/crates/layerfs-winfsp/src) to
`Mounted`. Commit uses the shared Store service. No Windows worker,
WSL process or example binary serves this mount.

A mount uses the WinFsp disk device by default. With `--network-volume`
it uses the WinFsp network redirector device and requires a drive letter.
The UNC prefix includes the live owner's process ID so two live hosts
use distinct shares. This only changes the Windows device presentation.
The host serves the requests locally. It creates no SMB listener and
keeps the same Store, overlay and permissions.

The private registration holds a loopback port and two independent random
values for client and owner verification. One connection carries one call.
Losing the reply implies uncertainty. A stale registration blocks name reuse.
On a fresh WinFsp attempt a failed template open can leave a newly
created file. Remove that file and the private directory, reporting any
cleanup error with the original failure. After bind, acquiring the
operation, preparing serials, starting a kernel mount and obtaining its
lease all share the close path. Revoke only an acquired mount. Close the
Workspace and retire the fresh namespace before deleting its files.
After attachment or publication of a pending recovery, an error still
preserves the registration and the recoverable backing.
The CLI emits one JSON line with `result` or `error`. This subset has no
Sandbox, Exec, Node, MCP or full SDK call table.

## Persistence

Each new Store has a protected current-user directory on a local fixed NTFS
volume. The [Windows primitives](../../../../engine/crates/layerfs-win32/src)
check the owner and DACL, refuse reparse paths, compare the volume and file
IDs of open and named files, and reject multiple links to a backing file.
A byte-range lock in `.layerfs-writer` serializes cooperating writers before
SQLite admission. No busy handler or operation replay is added.
Local SQLite uses Normal, WAL, synchronous NORMAL and automatic WAL
checkpointing off. Power-loss durability has not been qualified. Keep
native and WSL SQLite databases separate. The guard cannot detect every
other kernel opening a volume.

A [PostgreSQL registration](../../control/README.md) has no SQLite profile.
It opens the shared database directly. Each Windows mount still needs its
own private local NTFS overlay. Another home can attach to that database,
including Linux, with its own login and cursor key. Checkpoints and
abandoned overlay recovery belong to the original Windows home. A remote
Commit does not make subsequent uncommitted Windows edits durable.

Project Init reads UTF-8 names, file identities and NTFS change times.
Regular files project to 0644 or 0444 and directories to 0755. Source
symlinks are opened without traversal and checked for the symlink tag and
stable identity. Junctions and other reparse tags are refused. Git indexes
are imported as bytes without Unix stat cache adjustment.

## Filesystem semantics and boundaries

* The default lookup is case-sensitive and spelling is preserved. With
  `--ignore-case`, [ordinal comparison](../../../../engine/crates/layerfs-winfsp/src/kernel/spelling.rs)
  resolves the stored spelling and reports it to WinFsp. A lookup with
  multiple matches fails. Directory mutations invalidate the affected
  sets of names. The cache holds up to 64 directories with at most 256
  names each. Larger directories are searched in pages. Normalization
  carries the current parent lookup forward one component at a time. For
  a case-only rename, the destination parent retains its stored spelling
  and the leaf takes the requested spelling after checking ambiguity.
  Serial numbers supply file IDs. A path walk releases
  intermediate lookups, and an open context owns the last lookup until Close.
  Listing resumes by name and accepts only the entries that fit.
* The SDK's coarse guard serializes callbacks and reply settlement. Data
  moves through the VFS read and write windows. A single Write can publish
  multiple windows. Only an explicit VFS refusal after confirmed windows
  produces a short success with their exact metadata and byte count.
  [WinFsp's write dispatch](https://github.com/winfsp/winfsp/blob/v2.2/src/dll/fsop.c#L960-L979)
  passes that count to Windows only on success. A refusal before any
  accepted window returns its error. An uncertain owner failure retains
  its custody, returns an I/O error and fences the drive, even after a
  confirmed prefix. An error cannot establish how many bytes are visible.
  Do not replay the write.
  The [capacity test](../../../../control/crates/layerfs-windows/tests/winfsp_capacity.rs)
  checks offset writes and append under known capacity refusal and
  withheld replies after publication, including the first window.
* Rename changes the binding.
  The volume accepts explicit POSIX delete and replace requests through
  `SupportsPosixUnlinkRename`. When sharing checks allow the change, other
  open descriptors keep the old VFS inode while the name is reused. Ordinary
  Windows sharing and mapped-section restrictions still apply.
  CanDelete checks identity and emptiness. Cleanup performs deletion and
  fences on a failure it cannot return. Close releases the VFS descriptor.
* Relative file and directory symlinks use the SDK's reparse helpers. A
  trailing slash in the portable target denotes a directory. The
  [link grammar](../../../../engine/crates/layerfs-win32/src/links.rs)
  refuses parent traversal, rooted paths, device names and streams. For
  SET_REPARSE_POINT, the [VFS job](../../../../engine/crates/layerfs-vfs/src/operations/namespace/create.rs)
  checks the just-created placeholder's serial, kind, emptiness and link
  count. A single publication replaces that binding, detaches the old inode
  and installs a fresh link inode. The context releases its old ownership.
* Source hard links and CLI-created hard links share an inode. The CLI
  issues the VFS Link operation while holding the guard with no open
  contexts. Alias opens request disabled caching so two names cannot retain
  independent dirty pages. [WinFsp 2.2 dispatch](https://github.com/winfsp/winfsp/blob/v2.2/src/sys/fileinfo.c#L1885-L1886)
  rejects `FileLinkInformation` in the driver. There is no user-mode
  creation callback to register. The adapter leaves `FILE_SUPPORTS_HARD_LINKS`
  clear. The [two-volume probe](../../../../engine/crates/layerfs-winfsp/tests/hardlinks.ps1)
  checks the flag, Win32 error and absence of a new name. Native link
  enumeration is also outside this route.
* The read-only flag maps to mode write bits and mtime to Windows ticks.
  Creation, access and change times project mtime. The SDK checks access
  using the inode descriptor. Alternate streams and audit rules remain
  outside this subset.
* SetBasicInfo accepts Hidden, System, Archive and NotContentIndexed on
  regular files and directories. At creation, NotContentIndexed follows
  the parent directory and new files get Archive. The WinFsp
  `FspCleanupSetArchiveBit` signal sets Archive on surviving files without
  changing permissions or timestamps. A failed Cleanup mutation fences
  the mount. Queries and listings use the same
  inode flags. A bounded 512-entry cache follows the mount guard. Creation
  seeds the entry, flag edits invalidate it before publication and the
  guarded management boundary clears it. A handle never supplies its
  original flags for later I/O. Normal is synthesized only when a regular
  file has no other reported bits. Project Init still projects only portable
  mode and time.
* File, directory and security cache timeouts are zero. Cleanup requests
  flush and purge. A writable view may outlive its file handle. Before
  status, checkpoint, Commit or normal unmount, the host snapshots pending writer
  paths under the operation guard and releases it for one read-only open
  and close per pending context on its own volume. Rename prepares new
  drain paths before publication, including affected descendants, and
  installs them only on success. This gives the driver
  a cleanup after view disposal. Under the guard it still requires zero
  live handles and zero writable contexts. A missed purge returns busy.
  A refusal with nonzero counts includes the opening PID and inode of
  one blocking context. The current holder can differ after duplication.
  Commit enables the engine's writeback conflict check. Application
  read-ahead buffers remain under the application's control.
* Normal unmount also refuses uncommitted work. After sealing, dispatcher
  shutdown joins callbacks before outstanding contexts are released.
  Kernel revocation and namespace retirement precede overlay removal.
  Forced discard explicitly gives up live changes.

## Reading Windows attributes

WinFsp checks flags and descriptors in the live overlay first. The SMB
route checks its DOS and NT attributes there too. Only an absent field
falls through to the immutable base. If a lookup already verified that
inode in the same inode table, the existing cache can supply its metadata
root. A miss walks the table and a missing inode has no base field. Both
routes still read the selected attribute and enforce its length. No live
authorization decision or negative result is retained.

## Windows permissions

The private Store, overlay directory and control endpoint stay under the
host account. Only mounted filesystem objects can be delegated. Existing
portable roots without Windows attributes project a protected owner DACL.
[The security callbacks](../../../../engine/crates/layerfs-winfsp/src/security.h)
accept named user and group allow and deny entries. They reject null
DACLs, grants to Everyone or Anonymous, unsupported ACE types, SACL edits
and owner changes. The adapter rejects a mixed DACL and SACL update as
a unit, including a request to clear or unprotect the SACL. On create it
checks the bounded original request header as well as the descriptor
derived by the SDK. Merging with the parent can hide a NULL SACL.
Use a [DACL-only edit](../../../../engine/crates/layerfs-winfsp/cli.md#grant-access-on-the-mount)
to delegate access.
For inheritance, Windows derives the child DACL from the actual creator
token and parent using `CreatePrivateObjectSecurityEx` with automatic
inheritance. Without an inheritable ACE or an explicit descriptor, creation
keeps the private default. Windows can propagate a parent change through
SetSecurity calls on existing inheriting children. Protected children do
not inherit. Symlink security editing is unsupported.

The [overlay](../../../../engine/crates/layerfs-overlay/src/backing/windows.rs)
stores UTF-16 SDDL (owner, group and DACL, at most 65,536 bytes) by inode
and generation. The inode change and descriptor share a transaction. A
captured reader sees only its generation, and retirement removes the
descriptor with its row. [Construction](../../../../engine/crates/layerfs-vfs/src/construction/namespace/inodes.rs)
publishes the opaque `windows/security.v1` attribute together with portable
mode and mtime. Hard links share the descriptor. Other platforms do not
enforce this attribute. This is neither a conversion of NTFS source ACLs
during Init nor a substitute for host isolation.

The overlay stores explicit file flags in `win_flags` with the same
inode and generation key as `win_acl`. Zero clears the inherited bits.
A basic information change publishes flags, mode and mtime together.
On overwrite the SDK supplies a mask and a replacement flag. The
WinFsp guard protects the lookup of the current inode flags. One VFS
job revalidates the writable handle and publishes the zero length,
mtime, mode and changed flags together. CREATE_ALWAYS merges Hidden
and System into the existing flags. FILE_SUPERSEDE replaces them.
Both mark Archive and honor ReadOnly. As on the tested NTFS host,
the incoming NotContentIndexed bit is ignored. Merge keeps the old
bit and replacement clears it. This models attributes on the existing
inode and makes no promise of a new file identity or security descriptor.
A captured reader resolves the two Windows fields independently. Failed
capture consolidation retains the newest version of each field. Commit
patches `windows/attributes.v1` as a four-byte little-endian mask
(`0x2026` allowed bits) while preserving any existing descriptor.
Aliases share both fields.

## Process crash recovery

The registration binds the owner to a private overlay, project, Branch,
mount point, device type and lookup mode. A handle denies other writers and deletion.
[Explicit recovery](../../../../control/crates/layerfs-windows/src/recovery.rs)
requires the lease, the same registration and a free mount point. A PID or
a lost reply alone proves nothing. Plain recovery mounts the committed head.
It also accepts v2 registrations. The caller keeps the original endpoint
in place while opening credentials and starting the daemon. For either
recovery the daemon holds the old lease until it can publish a replacement.
Only `--pending` imports the previous overlay. A failed login, missing daemon
or failed Branch bind leaves the old registration in place.

The v3 family records the device and case mode. Disk registrations use
`v3` or `v3i` and network registrations use `v3n` or `v3ni`. The `i`
suffix enables case folding. Recovery preserves both options, including
when the drive letter changes. The lease carries a checked record of the backing file
identity, immutable base root, generation, installed floor, revision and
dirty counts. The owner invalidates it before SQLite writes, and publishes
it after settlement. `LFSWIN03` includes the flags table in salvage.
Older records predate that table. Both `LFSWIN02` and `LFSWIN03` require an exact match
with the single `win_revision` row in that Workspace's SQLite overlay.
Each publishing job updates the row in its own transaction, including a
job that would otherwise issue just one deferred inode write. Import seeds
the new row in the same transaction as the restored edits. This detects a
stale record paired with a different SQL revision even when the number of
dirty rows stays unchanged. It does not checksum the payload or detect a
rollback of both files together. Legacy `LFSWIN01` records retain their
original checks. A capture, consolidation, quarantine or interrupted
write may leave no usable record. With `--pending`, the new host opens the
abandoned database read-only, verifies its identity, format, integrity and
base, and copies the active generation into its freshly bound overlay in
one transaction. It checks dirty counts before publication and starts with
conservative lookup hints. No handles, orphans, operation records or
uncommitted SQL transactions are replayed.

While holding both leases, the new owner stages a complete endpoint in
its private directory and copies the exact prior registration into the
abandoned directory. A single same-volume NTFS rename replaces the live
name before exposing the drive. Validation, staging, archival or replacement
failure leaves the previous registration in place. A fresh mount still
uses exclusive creation. Failed writes clean up only records created by
the current attempt. After replacement, a mount-point refusal preserves
the replacement registration and its recovery boundary. The caller can
choose another path with `--pending --path S:`. A successful recovery
keeps the old directory for inspection and requires an explicit Commit
to publish restored edits. These namespace operations provide no
machine-reset guarantee.

A failed host can also unwind normally after attaching the drive, for
example if the launcher closes its readiness pipe. After the dispatcher
joins, the host revokes the mount and closes the Workspace to release
Store readers and the mount intent. This path and an attachment failure
after pending registration replacement ask the overlay to keep an already
valid boundary across a change to the in-memory closed
flag. A write still invalidates the record. Stopping the owner without
terminal retirement leaves the numbered database, lease file and endpoint
for explicit recovery. A successful unmount or discard retires the namespace
and removes the live registration. Failure to acknowledge readiness does
not imply that the drive was never attached.

The overlay remains MEMORY/OFF/EXCLUSIVE. Recovery is for a host process
exit at a completed boundary. Application buffers, kernel pages that have
not reached LayerFS, in-flight operations, machine resets and power loss
are outside that guarantee.
In the [Windows guest checks](../../../../engine/crates/layerfs-winfsp/guest-results.md),
separate interactive and batch logons enforced the remounted DACLs. Two
virtual power interruptions and one bugcheck all lost pending edits. A
failed salvage must remain visible to the operator. Older registrations
need manual inspection.

## Private checkpoints of unpublished edits

[Native daemon](../../../../engine/crates/layerfs-daemon/src/windows/checkpoint.rs)
runs an explicit `workspace checkpoint` under the same quiescence guard
as Commit. The guard excludes active requests, open files and lingering
writable sections. It pauses this drive for the export. The normal write
path is unchanged. The operation changes neither the Branch nor the
Workspace revision. It does not invoke a SQLite WAL checkpoint.

[The encoder](../../../../engine/crates/layerfs-overlay/src/backing/windows/checkpoint.rs)
requires a completed boundary with no capture, consolidation, quarantine
or base reader. It checks the Workspace state for each short job. Indexed
keyset windows carry at most 128 rows, targeting 256 KiB plus the last row.
The caller writes and authenticates batches outside the database job.
Version `LFSWCP01` holds a length-prefixed mode, project, Branch and
unique ID, the committed root, active and installed generations, revision,
dirty counts and typed values from a fixed seven-table list. This includes
links, directory tombstones, byte ranges and references, truncate state,
DACLs and attributes. No SQL, handles, caches or operation queue come from
the file. The trailer covers the entire body using keyed BLAKE3 with a
checkpoint-specific key derived from the private Store authority.

This is the first proposed retained version. Unknown magic or version
fails closed. There is no migration from an earlier release. The
[format test](../../../../engine/crates/layerfs-winfsp/tests/format.ps1)
writes with each of two compatible builds and reads with the other.
It also checks that the CLI from before this feature refuses the request,
leaving the artifact and registration alone. Version and failure tests
are part of the [native review](winfsp-audit.md).

The host creates a new named file in the protected native home and
flushes only that retained user export before replying. This file
contains plaintext user data. The side record and disposable overlay
stay unsynchronized. An error or lost acknowledgement gives no permission
to replay, publish or remove anything. Keep the external ID. Only a
successful reply is a checkpoint receipt.

Recovery requires a fresh explicit Workspace name and mount point.
The bounded header is a locator. Before opening the Store the new host
authenticates the entire file, including the requested ID and original
mode. A checked single-link file handle excludes concurrent writers and
deletion. Decoding verifies the bytes again before activation. Restoration
loads a fresh, unpublished overlay in bounded batches against the same
base root and verifies the generation and counts. A failed import never
takes over a previous registration. The operator reviews the restored
view before any Commit. Multiple restores are independent mutable copies.

This is a separate, opt-in recovery point. It needs the original private
authority, surviving artifact, unchanged Branch base and usable Store.
It covers the acknowledged frontier only. Changes after it, dirty pages
outside LayerFS, loss of the underlying volume and a device that ignores
flushes are outside the contract. The mode provides no general physical
power-loss claim for Normal SQLite or the overlay. See the
[operator procedure](../../../../engine/crates/layerfs-winfsp/cli.md#save-pending-edits-before-an-interruption)
and [guest results](../../../../engine/crates/layerfs-winfsp/checkpoint-results.md).

### Automatic exports

On fresh local WinFsp mounts only, `--auto-checkpoint SECONDS` selects an
[optional timer](../../../../engine/crates/layerfs-daemon/src/windows/automatic.rs).
The default owner still uses blocking accept. The timed owner waits on
the same loopback listener with the already pinned mio poller. It checks a
monotonic deadline before each accept, including during sustained control
traffic, and starts the next interval after the tick. It adds no timer
thread, background Commit or SQLite checkpoint. A long control request or
export can delay the next tick.

A clean view and an unchanged (base root, revision) return before the
native guard. A busy guard skips the tick without submitting an export.
The owner checks the generation again while paused. All export jobs use
the manual codec. An error stops scheduling and stays visible in
`workspace status` alongside the last successful receipt. The owner
never repeats an attempted export. The timer state lives only for the
mount, including when a later Commit has made the saved base obsolete.

Each timer has one random slot. Each export has a distinct random version
in the authenticated ID. It writes a fresh private temporary file, flushes
that export, checks the previous destination identity if present and
moves it within the same directory using `MoveFileExW` with
`MOVEFILE_WRITE_THROUGH`. Replacement is allowed only after the first
installation. It opens the final name without following reparse points,
checks the same single-link file identity and flushes the installed
file before exposing a receipt. A failure after the move leaves publication
uncertain. Inspect the slot before relying on any earlier receipt. A
missing or changed prior file, a failed write or a sharing conflict
stops the timer. Manual exports
use independent files. No slot search, fallback to an arbitrary file,
cleanup or restore runs at startup. Selecting a slot reads the bounded
locator and passes the exact version to the child. A racing replacement
then fails authentication against that version. Only a full version can
pin the user's choice across calls. The original Store authority and
unchanged base remain mandatory. The private home assumes a trusted
owner. Same-account tampering, a lost rename during a power failure or
a drive that loses acknowledged writes have no recovery guarantee.
See [automatic recovery](../../../../engine/crates/layerfs-winfsp/cli.md#save-changed-work-automatically).
