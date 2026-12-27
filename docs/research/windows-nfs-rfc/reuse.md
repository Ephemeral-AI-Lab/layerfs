# Reusing the macOS NFS server on Windows

> **Status:** Research; informative and not a product contract.

The [Windows RFC](RFC.md) can use the same `layerfs-nfs` server as the
[macOS NFS route](../../architecture/engine/kernel-routes/nfs.md). The
boundary is [`Server::start`][server]. It takes a TCP listener, an
`Arc<dyn MountServices>`, a `KernelMount` and an `ExportConfig`. The
native Windows LayerFS daemon supplies those inputs and owns the export,
Workspace, Store access and mount registration.

## Follow one read

1. The [macOS attach path][attach] binds a listener and wraps the bound
   Workspace in [`Mounted`][mounted]. Reuse the [`MountServices`][ports]
   contract in the native Windows daemon, with a live mount registration.
   Keep the serving path demand-loaded.
2. For the read-only milestone, supply a fresh single-component path and set
   `read_only: true` before serving requests. [MOUNT v3][mount] checks the path,
   ignoring trailing slashes, and returns empty DUMP and EXPORT lists.
   Keep the path out of diagnostics. A caller that knows it can request
   the root handle. Loopback and AUTH_SYS provide no account isolation.
3. [RPC and XDR][wire] decode the request. The [NFS dispatcher][dispatch]
   handles LOOKUP and READ, applies the read-only ACCESS policy and
   rejects changes with `NFS3ERR_ROFS`. The [synthetic kernel][kernel]
   keeps descriptors, lookup references and directory positions.
   Keep the same operation and resource limits for both clients.
4. Use daemon-controlled unmount and the [Workspace contract](workspace.md)
   for client detach, request drain and registration release. Keep the
   [existing custody checks][custody] as the reference for partial failure.

## What changes at the platform boundary

| Concern | Work for a Windows candidate |
| --- | --- |
| Client discovery | macOS passes the data port to `mount_nfs`. The [Windows mount syntax][win] takes a share name. For opt-in discovery, answer [Portmapper v2][pmap] on TCP and UDP loopback port 111. Return the **same TCP data port** for programs 100005 and 100003, version 3. Return zero for UDP data mappings. Keep file traffic on the existing TCP listener. |
| Unix source dependencies | [`Server::refresh`][server] constructs Unix paths. [AppleDouble edits][edit] and [spill files][spill] import Unix file extensions. These imports are compiled even when a caller chooses read-only mode. Isolate the host-specific operations and preserve the existing macOS tests. Check a stored `._name` as ordinary Branch data on Windows. |
| Host lifecycle | Keep the Unix [helper][attach] and [volume flush][flush] with their current callers. Adapt native LayerFS daemon startup, control transport and Workspace routing; this does not require installing a Windows Service. Run the client in the same ordinary logon session as Explorer. Exercise stop while an idle connection and a partial RPC record remain open. |
| Store admission | Reading a Branch still requires writable internal registration. The [NTFS and shutdown checks](validation.md) apply before serving an operator's Store. Verify identity checks, writer coordination and crash cleanup independently. |

## Verify the wire client and Windows read paths

Use the same fixture bytes and expected directory entries for both paths
under the [acceptance plan](validation.md). Start with the [wire client][client]
and [read-only cases][tests]. Check a wrong name, empty enumeration, an
exact read through EOF and refused mutations. Then use a fresh export with
discovery enabled. Check both GETPORT transports, mount from the ordinary
Windows session, list the directory and compare the file bytes. Record the
server's MNT, LOOKUP and READ counters separately for the two runs. A drive
letter or cached read alone cannot establish which server answered. This
sequence does not exercise macOS client mounting.

Read-only is an early milestone. This exercise does not qualify the
[supported route](RFC.md#what-equal-support-requires), which needs the
writable lifecycle and independent overlapping Windows Workspaces.

- **Writable Workspace.** The [NFS COMMIT procedure][commit] reports the
  write verifier. It does not publish a LayerFS Commit. Qualify client
  write-back and explicit Commit through daemon control, then verify Branch
  publication independently and continue editing on the same Workspace.
- **Concurrent drives.** GETPORT specifies a program, version and transport.
  It carries no export path. Two exports on the same address cannot select
  different ports by share name in that query. Define how discovery,
  handle ownership and independent shutdown work. The
  [release gate](validation.md#review-gates) needs simultaneous mappings;
  unmapping one must leave the other usable. This is an integration requirement,
  not evidence that the existing one-export server already provides it.

[server]: ../../../engine/crates/layerfs-nfs/src/server.rs
[attach]: ../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs
[mounted]: ../../../engine/crates/layerfs-daemon/src/ports.rs
[ports]: ../../../engine/crates/layerfs-vfs/src/ports/mount.rs
[mount]: ../../../engine/crates/layerfs-nfs/src/procedures/mount.rs
[wire]: ../../../engine/crates/layerfs-nfs/src/protocol/mod.rs
[dispatch]: ../../../engine/crates/layerfs-nfs/src/procedures/program.rs
[kernel]: ../../../engine/crates/layerfs-nfs/src/kernel/mod.rs
[custody]: ../../../engine/crates/layerfs-daemon/src/workspace/nfs/custody.rs
[edit]: ../../../engine/crates/layerfs-nfs/src/apple_double/edit.rs
[spill]: ../../../engine/crates/layerfs-nfs/src/apple_double/spill.rs
[flush]: ../../../engine/crates/layerfs-daemon/src/workspace/nfs/flush.rs
[client]: ../../../engine/crates/layerfs-nfs/tests/support/client.rs
[tests]: ../../../engine/crates/layerfs-nfs/tests/export/read_only.rs
[commit]: ../../../engine/crates/layerfs-nfs/src/procedures/mutation.rs
[win]: https://learn.microsoft.com/en-us/windows-server/administration/windows-commands/mount
[pmap]: https://www.rfc-editor.org/rfc/rfc1833.html
