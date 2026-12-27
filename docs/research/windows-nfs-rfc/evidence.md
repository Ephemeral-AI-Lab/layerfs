# Windows NFS experiment observations

> **Status:** Research; informative and not a product contract.

## How to read this record

This is a first-party summary of an internal feasibility exercise, not a
published implementation, rerunnable test receipt or support qualification.
The references explain the platform and protocol behavior; they do not
independently reproduce the observations. An implementation submitted for
review must provide its own [public evidence and recipe](validation.md).

## Observed on one Windows machine

| Case | What was observed | What it does not establish |
| --- | --- | --- |
| Native serving | A foreground process running without elevation on Windows 11 Pro for Workstations exported a stored Branch from a local NTFS-backed LayerFS SQLite Store. It used an ordinary medium-integrity context. | It does not qualify other Windows editions, NTFS layouts, native Store operations or a Windows Sandbox. |
| Independent NFS client | A wire client mounted the export, looked up a known file, read the expected 41 bytes and reached EOF. | This was not a test of the built-in Windows client reading those bytes. |
| Windows Client for NFS | The operator mounted the export with `mount.exe` and reported that the drive appeared in ordinary Explorer when mapped from non-elevated PowerShell. An elevated mapping did not provide that visibility in the ordinary session. | This was a one-machine mount and visibility check, not a complete Explorer read, write-refusal, name-compatibility or reconnect campaign. |
| Discovery and stop | Local port queries over TCP and UDP directed the client to the TCP service. The tests exercised operation without discovery and refusal when a requested discovery bind conflicted. Normal Enter or stdin EOF shutdown closed the listener and released the owned export state in the observed cases. | It does not prove crash or reboot recovery, or that an abrupt stop permits reclaiming Store data. |

The built-in client observation is consistent with [Microsoft's mount command
reference][mount] and its [logon-session explanation for drive mapping][uac].
The independent client exercised MOUNT, LOOKUP and READ as described by
[RFC 1813][nfs]. [RFC 1833][portmap] explains why Portmapper can advertise
a TCP service while answering queries itself over TCP and UDP.

## What caused the failures we examined

- **Process integrity, not just account permissions.** The initial build
  output had Low integrity. A native read/write open received access denied
  even though ordinary PowerShell under the same account could open the
  database. SQLite fell back to read-only. Building and serving from an
  ordinary output location restored writable admission without changing
  Windows ACLs or UAC. [Microsoft's Mandatory Integrity Control documentation][mic]
  describes the additional integrity check; [SQLite's open API][sqlite-open]
  describes a read/write request that falls back to read-only.
- **A read-only export still has a writer boundary.** The mounted root
  needs a live Store registration. Writer-lock admission was checked
  independently of the integrity failure. Refusing an unexpectedly read-only
  SQLite handle preserves that boundary; do not report the Store as corrupt
  or serve without a registration. [Microsoft describes LockFileEx access
  requirements][lock], and the [LayerFS SQLite guide](../../architecture/engine/store/sqlite.md#lane)
  describes the current writer lane.
- **Scratch names can collide.** A prior scratch artifact caused an exclusive
  create to fail. A newly prepared private directory avoided the collision.
  The run did not establish who created the old file or that it was safe to
  remove. A fresh directory is not a remedy for a stale Store registration.

## Evidence limits

Controlled wire tests included refusal of a mutating request and orderly
shutdown. They did not establish that the Windows drive refuses every write
operation or that an untrusted local process is isolated. The Windows runs
were scoped: they did not complete the full workspace checks or a separate
macOS/Linux regression run. No performance, power-loss durability, abrupt
exit recovery or released compatibility baseline is claimed.

[mount]: https://learn.microsoft.com/en-us/windows-server/administration/windows-commands/mount
[uac]: https://learn.microsoft.com/en-us/troubleshoot/windows-client/networking/mapped-drives-not-available-from-elevated-command
[nfs]: https://www.rfc-editor.org/rfc/rfc1813.html
[portmap]: https://www.rfc-editor.org/rfc/rfc1833.html
[mic]: https://learn.microsoft.com/en-us/windows/win32/secauthz/mandatory-integrity-control
[sqlite-open]: https://www.sqlite.org/c3ref/open.html
[lock]: https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-lockfileex
