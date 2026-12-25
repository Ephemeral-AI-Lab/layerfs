# WinFsp on Windows

> **Status:** Experimental local x64 build for [#1217](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1217). The released platform table is unchanged.

[WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos](https://winfsp.dev/)
provides the kernel driver and native SDK. See the [build and CLI guide](../../../../engine/crates/layerfs-winfsp/cli.md).

This page covers the default backend. With [`--backend smb`](../../../../tools/windows-smb/cli.md),
the Windows SMB client reaches Samba over a local encrypted connection.
The Linux [FUSE](README.md) mount supplies the file operations and the Linux
kernel owns the SQLite Store. The WinFsp overlay, DACL callbacks and
pending-data recovery below apply only to WinFsp. SMB has its own
[ACL mode and live reconnect](../../../../tools/windows-smb/cli.md#recover-a-stopped-export).

## Route and ownership

The Windows [CLI entry](../../../../api/crates/layerfs-cli/src/windows.rs)
calls the `layerfs_api::windows` re-export of [native control](../../../../control/crates/layerfs-windows/src).
Each host process owns one Workspace and its private overlay. The launcher
passes only a readiness pipe to the child. The child opens the Store,
binds a Branch through `bind_named` and attaches
[the adapter](../../../../engine/crates/layerfs-winfsp/src) to `Mounted`.
Commit and teardown use the same Store service as the Unix routes.
The driver DLL loads from the machine installation. A missing or old DLL
refuses mounting. No worker or WSL process handles filesystem data.

A mount uses the WinFsp disk device by default. With `--network-volume`
it uses the WinFsp network redirector device and requires a drive letter.
The UNC prefix includes the live owner's process ID so two live hosts
use distinct shares. This only changes the Windows device presentation.
The host serves the requests locally. It creates no SMB listener and
keeps the same Store, overlay and permissions.

The private registration holds a loopback port and two independent random
values for client and owner verification. One connection carries one call.
Losing the reply implies uncertainty. A stale registration blocks name reuse.
The CLI emits one JSON line with `result` or `error`. This subset has no
Sandbox, Exec, Node, MCP or full SDK call table.

## Persistence

Each new Store has a protected current-user directory on a local fixed NTFS
volume. The [Windows primitives](../../../../engine/crates/layerfs-win32/src)
check the owner and DACL, refuse reparse paths, compare the volume and file
IDs of open and named files, and reject multiple links to a backing file.
A byte-range lock in `.layerfs-writer` serializes cooperating writers before
SQLite admission. No busy handler or operation replay is added.
The Store uses Normal, WAL, synchronous NORMAL and automatic checkpointing
off. Power-loss durability has not been qualified. Keep WSL and native Stores
separate. The guard cannot detect every other kernel opening a volume.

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
  moves through the VFS read and write windows. Rename changes the binding.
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
  status, Commit or normal unmount, the host snapshots pending writer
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

## Windows permissions

The private Store, overlay directory and control endpoint stay under the
host account. Only mounted filesystem objects can be delegated. Existing
portable roots without Windows attributes project a protected owner DACL.
[The security callbacks](../../../../engine/crates/layerfs-winfsp/src/security.h)
accept named user and group allow and deny entries. They reject null
DACLs, grants to Everyone or Anonymous, unsupported ACE types, SACL edits
and owner changes. The SDK supplies a checked explicit creator descriptor.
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
It also accepts v2 registrations.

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
uncommitted SQL transactions are replayed. A rejected validation leaves the
old registration in place. A successful recovery keeps the old directory
for inspection and requires an explicit Commit to publish restored edits.

A failed host can also unwind normally after attaching the drive, for
example if the launcher closes its readiness pipe. After the dispatcher
joins, the host revokes the mount and closes the Workspace to release
Store readers and the mount intent. Only this error path asks the overlay
to keep an already valid boundary across a change to the in-memory closed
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
