# Recovering an interrupted Store move

The home record names the authoritative copy. A move keeps the source
authoritative until the target confirms the byte count, digest, heads and
installation. Publication checks the original binding, machine and intent
under the Store lock and replaces the placement and cleanup entry together.

| Recorded boundary | Possible residue before publication |
| --- | --- |
| `check` | None, even if the caller died while reading the snapshot |
| `send` or legacy `verify` | Only a partial transfer on the named target |
| `install` | A partial transfer or the installed copy with this move's identity |

Snapshot and verification still emit progress. A cooperative stop reports
the phase it reached. A killed caller leaves the recovery boundary.
Legacy uncertain checks may still require staging cleanup. A partial
transfer never gives permission to delete a Store. If staging survives
cleanup, a new move refuses it before recording another owner. Workers
return both presence and byte count so an empty file is visible too.

On Linux with unnamed files, procfs and stable birth times, the first
piece stays unnamed until its identity is recorded. Other filesystems use
exclusive creation. A file without a matching proof (including a crash
during named creation or a write without stable birth times) blocks
automatic cleanup. Recovery never adopts a foreign file based on its name.

A failed write or close leaves the source authoritative. The transfer
uses the existing SQLite Normal profile and assumes the operating system
keeps running. This ordering covers process interruption and reported
I/O failures. It does not promise survival of a kernel crash or power loss.

## Recovery after a second interruption

The authority switch saves the target machine and the source copy ID together.
A later cleanup holds its own operation ID while deleting the original copy.
If cleanup dies, the original ID stays authoritative. Diagnostics and recovery
must never append another source copy under the cleanup ID. Legacy incoming
and unretired transfer hints carry no independent permission to delete.
The copy lock verifies the original physical identity before a destructive step.
