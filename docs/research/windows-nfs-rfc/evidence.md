# Windows NFS feasibility evidence and gaps

> **Status:** Research; informative and not a product contract.

## Evidence boundary

This is a first-party summary of an internal feasibility exercise, not a
published implementation, rerunnable receipt or Windows support qualification.
The standalone foreground exercise omitted the LayerFS daemon only to isolate
NFS feasibility. That omission establishes no product design: the target must
integrate the native Windows daemon and existing Workspace calls. Public
references explain platform behavior and the existing LayerFS design; they do
not independently reproduce the observations. A future public candidate needs
its own [commands and evidence](validation.md).

## What was observed

| Case | Observation | Limit |
| --- | --- | --- |
| Native serving | A non-elevated foreground process on one Windows 11 Pro for Workstations machine served a stored Branch from a local NTFS SQLite Store in an ordinary medium-integrity context. | No claim about other editions, general native Store operations or a Windows Sandbox. |
| Independent client | A wire client mounted the export, looked up a known file, read the expected 41 bytes and reached EOF. | This is not a Windows client byte check or a writable Workspace run. |
| Windows client | The operator mounted with Client for NFS and saw the drive in ordinary Explorer after using non-elevated PowerShell. The elevated mapping was not visible there. | Mount and visibility only; not mutation, Commit, reconnect or name compatibility. |
| Discovery and orderly stop | TCP/UDP port queries directed the client to a TCP service; scoped checks covered default no-discovery operation, a requested bind conflict and orderly Enter/EOF stop. | Those read-only lifecycle observations do not qualify dirty-stop behavior, forced-exit recovery or a writable control plane. |

The mount observation is consistent with [Microsoft's mount reference][mount]
and [logon-session mapping behavior][uac]. [RFC 1813][nfs] describes the wire
operations; [RFC 1833][portmap] explains discovery over TCP and UDP for a TCP
service. They do not prove this candidate or Windows compatibility.

## Existing public implementation to reuse

- [NFS configuration and procedures](../../architecture/engine/kernel-routes/nfs.md)
  already support writable exports over Workspace mount ports. The route is
  currently used by macOS; read-only is a policy, not a protocol limitation.
- [Workspace](../../architecture/engine/workspace/README.md) supplies the
  mutable view and operation ownership. Its writes are not direct Branch
  publication. [Commit](../../architecture/engine/commit/README.md) supplies
  capture, merge/publication and installation while later mutations survive.
- Current NFS WRITE reports publication, not disk durability, and protocol
  COMMIT is separate from LayerFS Commit. The existing Unix route also has
  flush/refresh integration; it is not evidence that those hooks work on Windows.
  The [server refresh path](../../../engine/crates/layerfs-nfs/src/server.rs)
  uses a Unix path API, and [Commit attempt creation](../../../engine/crates/layerfs-store-service/src/workspace/commit/run.rs)
  reads a Unix platform source. Both belong to native adaptation and must
  preserve existing semantics, rather than being bypassed to obtain a build.

These are reasons to reuse the engine, not to implement another writable
filesystem or restrict the final Windows goal to browsing. The proposed
[Workspace contract](workspace.md) identifies the new adaptation boundary.

## Failures examined in the feasibility exercise

- **Process integrity.** Low-integrity build output could not obtain a native
  writable open even though ordinary PowerShell under the same account could.
  SQLite fell back to read-only. A normal-integrity build/output location
  restored writable admission without ACL or UAC changes. [Mandatory Integrity
  Control][mic] adds checks beyond an account's DACL; [SQLite's open API][sqlite-open]
  documents read/write requests that fall back to read-only.
- **Store writer custody.** Even a read-only export needs a root registration.
  Writer-lock admission and refusal of unexpectedly read-only handles were
  checked separately from the integrity problem. [LockFileEx access][lock] and
  the [current writer lane](../../architecture/engine/store/sqlite.md#lane)
  explain why export mode is not a substitute for coordinated Store access.
- **Scratch collision.** An existing artifact caused an exclusive create to
  fail; a fresh private directory avoided the collision. Its original owner
  and safe removal were not established. Fresh scratch cannot repair an
  uncertain Store registration.

## Windows proofs still missing

Native daemon startup, control transport, record/Workspace routing and the full
daemon-backed lifecycle remain unqualified. Controlled wire checks included a
mutation refusal and orderly shutdown, but did not demonstrate Windows writes.
File mutation and exact readback, explicit
Commit, moved-head merge, continuing edits after installation, client-cache
preparation and visibility, dirty-stop refusal and explicit discard all need
new evidence. So do crash/lost-reply custody, the declared client baseline and
relevant macOS/Linux regression.

No observations qualify native product installation or upgrade, public NTFS
Store/Branch setup from a clean installation, or concurrent Windows client
Workspaces. The [platform baseline](support.md) is a comparison, not a substitute
for candidate results on the declared Windows configurations.

No performance or power-loss guarantee is inferred. Normal remains the only
Store profile; Durable execution is not authorized. The [proposal](RFC.md)
makes writable operation the target and the [acceptance plan](validation.md)
keeps missing evidence visible instead of turning it into a permanent non-goal.

[mount]: https://learn.microsoft.com/en-us/windows-server/administration/windows-commands/mount
[uac]: https://learn.microsoft.com/en-us/troubleshoot/windows-client/networking/mapped-drives-not-available-from-elevated-command
[nfs]: https://www.rfc-editor.org/rfc/rfc1813.html
[portmap]: https://www.rfc-editor.org/rfc/rfc1833.html
[mic]: https://learn.microsoft.com/en-us/windows/win32/secauthz/mandatory-integrity-control
[sqlite-open]: https://www.sqlite.org/c3ref/open.html
[lock]: https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-lockfileex
