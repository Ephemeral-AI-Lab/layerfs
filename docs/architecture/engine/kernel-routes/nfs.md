# NFS

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

The loopback NFSv3 route of [Kernel routes](README.md), used by the macOS `host` platform.

| | |
| --- | --- |
| Source | [`layerfs-nfs/src`](../../../../engine/crates/layerfs-nfs/src), daemon side [`nfs/export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs) |

`layerfs-nfs` serves one mounted Workspace as an NFSv3 export on a loopback
TCP port, over the same mount ports FUSE uses. XDR, RPC record marking, NFS
and MOUNT share one implementation over `std::net`
([`lib.rs`](../../../../engine/crates/layerfs-nfs/src/lib.rs)).
On macOS the daemon starts it and has the host's own NFS client mount it.

## Windows library checks

The same library builds for `x86_64-pc-windows-msvc` with the
[Overlay build settings](../overlay/README.md#database). Unix keeps its
mode-preserving refresh and AppleDouble spill operations. On Windows,
`Server::refresh` is absent and `ExportConfig::writable` leaves names such
as `._notes` to the Workspace. `Server::start` calls
[`ExportConfig::check_host`](../../../../engine/crates/layerfs-nfs/src/server.rs)
before creating the kernel. On a non-Unix host, selecting AppleDouble
companions or supplying a spill directory returns `Unsupported`, even for a
read-only export. The server never takes custody of that directory.

From the root, first build the test targets with
`cargo +1.85.1 test --locked --workspace --test nfs_host --test export --test apple_double --test directory_link_count_cases --no-run`.
Run the same selection without `--no-run` within the repository test
timeout. On Windows these targets check the export policy, wire format,
handles, directory link counts and the AppleDouble codec without a Store.
The [attribute tests](../../../../engine/crates/layerfs-nfs/tests/directory_link_count_cases.rs)
check the live root, removed directories and exact hard-link counts both
directly and on the wire. The Unix integration
fixtures stay in their original targets. The two Store examples exit with
an explanation on other hosts.

### Windows TCP export

A Windows seal closes admission under the same connection lock that
publishes each worker. The accept thread owns shutdown, peer joins and
the final kernel release. A timed shutdown can leave this work running.
Later observers see the original result. An interrupted client is
different. The controller stops discovery and transfers the worker
handle and kernel to the binding. The accept thread wakes the peers
and leaves the kernel there. A dispatch or ticket release panic fences
that export and revokes the Workspace publication lane. Further calls
get an I/O failure and no successful client grant.
The [Windows admission tests](../../../../engine/crates/layerfs-nfs/tests/windows_export/admission.rs)
check panic isolation, release after timeout and interrupted custody.
The [service test](../../../../engine/crates/layerfs-service/tests/windows_service/process.rs)
interrupts a record after a successful UNC write. A second authenticated
connection checks the retained binding, the unchanged head and the
refused Commit. This exercises the RPC transport and service without
requiring a mapped drive.

The Windows daemon can also serve the [direct client stage](../daemon/control-calls.md#windows-direct-nfs)
of a bound Workspace. It uses this same server and the existing mount ports.
The Windows [accept loop](../../../../engine/crates/layerfs-nfs/src/server/windows.rs)
holds the connection table lock from a nonblocking accept through socket
setup, worker creation and registration. It releases the lock before
parking for up to 4 ms on an empty queue or 50 ms on error. The workers
never take it. The Unix listener keeps its blocking accept. A Windows
listener error other than WouldBlock, a refused connection, a setup
failure or a worker panic prevents a clean release for this export.

The [connection reader](../../../../engine/crates/layerfs-nfs/src/windows_stream.rs)
can stop even during a partial RPC record. A named connection cannot be
evicted to claim successful completion. The controller closes its direct
clients first. After the workers finish, direct and drive drains probe the
same listener under the table lock. They register any queued connection
and wait for it within the original drain budget. Only an empty probe
(WouldBlock) can close admission. They also require healthy workers and
complete records, including those of departed clients. A later connection
cannot dispatch. Neither mode accepts the UNC acknowledgement.

The server library can explicitly publish a loopback
[Portmapper v2 service](../../../../engine/crates/layerfs-nfs/src/discovery.rs)
over UDP and TCP on the same port. It advertises the TCP port for MOUNT3
and NFSv3 only. It cannot register other services, forward calls or return
the export path. An occupied socket refuses publication. Discovery is off
by default. The [daemon's opt-in discovery stage](../daemon/control-calls.md#optional-discovery-for-the-controller)
keeps the advertised export separate from direct completion. A private
MNT or an exact private child LOOKUP can grant the Workspace root. The
controller can enter a drain during that reply. The worker counts each
pending grant until its send fails or the record completes. Only a
successful write publishes the grant required for a clean release.
A listening socket alone proves neither a Windows mapping nor client flush.
A temporary socket error during discovery drops just that UDP datagram or
pending TCP connection. The mapper never resends a reply. A failed listener
still prevents a clean detach.

For a writable Windows UNC, the redirector needs a listed share to
recognize two ordinary paths on the same volume. On the tested client,
an empty MOUNT EXPORT list let reads succeed but a path rename returned
Windows error 17 before the server received RENAME. The
[Windows directory](../../../../engine/crates/layerfs-nfs/src/procedures/unc.rs)
provides a fixed `/layerfs` parent. MOUNT EXPORT lists only this name.
DUMP stays empty. No Workspace name, path component or handle appears in
the list. Other export modes keep empty lists for both procedures.

MNT of the public parent returns a constant, read-only directory handle,
distinct from every Workspace handle. READDIR and READDIRPLUS have no
entries. ACCESS admits only read and lookup. Attempts to change the
directory fail with `NFS3ERR_ROFS`. Only the exact private child name in
a complete LOOKUP or the entire private path in MNT can return the
Workspace root. A public MNT cannot qualify a drain. The
[wire tests](../../../../engine/crates/layerfs-nfs/tests/windows_export/unc.rs)
compare the public replies across distinct private names. Anyone who
obtains the private path can use it on this host. Loopback and AUTH_SYS
do not establish Windows account isolation.

On read-only Windows UNC and drive exports, fattr3 masks all three write
bits so the redirector sees a read-only object. The NFS procedures still
enforce read-only policy. Direct clients and stored inode modes are unchanged.

The [per-record grant observation](../../../../engine/crates/layerfs-nfs/src/procedures/mount.rs)
compiles only on Windows. Unix retains the shared server's original
MOUNT call arguments and result. Its UMNT handler decodes the path
without copying and comparing it to track a Windows client.

On Windows, MNT requires a complete path argument without trailing data.
An export counts successful replies to complete UMNT calls naming its
private path, using the same trailing slash rule as MNT. Once the server
has sent the Workspace root, it also counts the Windows redirector's UMNT
for the fixed parent of that writable UNC. UMNTALL and other paths do not
count. The worker publishes both observations
after completing that record. A sampled change locates publication of the
count, which may follow the send. Buffered successors still prevent a seal.
Neither a probe nor a later increment identifies the client or proves the
last handle has closed.

After a [prepared Windows Commit](../../api/sdk/windows-nfs.md#commit-on-a-live-writable-export)
installs a different tree, Windows may still serve stale content and both
positive and negative name lookups. Listing the directory can leave old
attributes for a removed name. The Windows service closes the implicit
server descriptors and observes one client idle cycle. It opens and closes
the private root, samples completed UMNT replies and waits for an increase.
It then samples completed private grants and opens the same private root
once. A later successful private MNT or child LOOKUP must be observed.
The two waits share a 23-second observation budget. They hold neither
the Workspace registry nor a Store writer. This uses no directory scan,
synthetic edit or platform settings change.

The trusted controller owns all access and must keep other clients out
through the answer. The counters alone cannot establish who sent a request.
The engine mount, export, path and Workspace token stay in place.
A failed observation blocks further live Commit and controller rename on
the offer. It never authorizes a detach, retry, discard or deletion.

A separate [UNC controller](../daemon/control-calls.md#letterless-unc)
can close after checking its writers even when the Windows redirector keeps
idle TCP sockets. Before an idle stream attempts a nonblocking read it
reserves one poll. Under the record lock it converts a positive read to
an active record or releases the poll on EOF, error or WouldBlock. Idle
readiness waits hold nothing. Admission spans any buffered successors,
the last reply and its publication ticket.

UNC closing sets one two-second deadline before taking the connection
table lock. It takes both the table lock and the record lock with
nonblocking probes. Only the closing controller waits between probes,
requesting a sleep of at most 1 ms, limited by the remaining time. It
keeps the table locked while it waits for reserved polls and final
replies. It drops the record lock before each wait. No record lock spans
socket I/O or kernel work. Only complete requests with a reply being
sent and no read-ahead qualify for the reply wait.

While waiting for records the controller pauses new first reads. The
pause expires at the same deadline even if the controller cannot take
the record lock again. An earlier refusal clears it under that lock.
The final decision checks the loss flag, zero active records, successful
MNT and the original deadline under the record lock. A late wake cannot
turn a timeout into success. Only a server opened for UNC accepts this
release.

The Windows [registration regression](../../../../engine/crates/layerfs-nfs/tests/windows_admission.rs)
holds a connection during worker setup in an isolated test executable.
It checks that closing refuses before registration resumes and that
the established peer can still use the export. The fixture pauses a
thread-name allocation and fails at setup if that allocation changes.
The release build has no allocation gate.

A successful seal prevents new dispatch. On shutdown, the acceptor closes
the peer sockets and wakes their workers. The caller joins them and releases
the kernel. A refused library seal leaves admission open. After an admitted
drain fails, the daemon instead interrupts the export. This signals the
acceptor and leaves the kernel and thread handles with the retained binding.
It neither joins a blocked filesystem procedure nor revokes its mount.
The procedure may still finish. Its outcome stays uncertain.

[Server::start_windows_unc](../../../../engine/crates/layerfs-nfs/src/server.rs)
selects no replacement for same-directory RENAME requests.
NFSv3 does not carry the Windows no-replace flag. Every client of this
UNC export therefore gets the same rule, including a direct NFS client.
The [kernel mutation](../../../../engine/crates/layerfs-nfs/src/kernel/mutation.rs)
sets the existing VFS no-replace flag inside the operation. It does not
check the destination in a separate lookup. A collision returns NFS3ERR_EXIST
(17) with both entries intact. Windows error 17 in a path-based rename is
a different failure. Drive and ordinary direct exports keep their
replacement policy. Windows exports treat both Unix `.nfs` temporary-name
patterns as ordinary filenames, so a successful rename persists across
Commit and restart. Unix clients on Unix servers keep their open-file
temporary-name handling.

The Windows socket worker checks cancellation before each transfer of
the remaining bytes. When a nonblocking transfer would wait, the worker
yields for the first 200 microseconds. For the remainder of the first
32 ms it requests sleeps starting at 250 microseconds and doubling up to
1 ms. This gives an active reader time to consume a directory reply.
Thereafter the worker parks for up to 16 ms per wait. Cancellation wakes
a parked worker. Scheduling can extend the requested intervals.

The opt-in Rust SDK case
`system_unc_sdk_lists_every_directory_across_restart` creates 311 named
directories through Windows, spanning several directory replies. It
requires every expected name and directory type exactly once in both
the writable view and the reopened read-only view. It also checks the
original SDK file, the independent protocol read, path-specific UMNT
replies, explicit close and the committed version in a fresh process.

The Windows tests in [windows_export.rs](../../../../engine/crates/layerfs-nfs/tests/windows_export.rs)
exercise a real KernelMount, including a caller-owned spill sentinel and
listener shutdown. The [admission tests](../../../../engine/crates/layerfs-nfs/tests/windows_export/admission.rs)
cover a half-closed queued request, a full connection table and an interrupted
GETATTR that can finish only after the controller receives custody.
The [daemon tests](../../../../engine/crates/layerfs-daemon/tests/windows_nfs.rs)
cover NFSv3 and PostgreSQL over loopback. The [service tests](../../../../engine/crates/layerfs-service/tests/windows_service.rs)
own process startup and the [system client cases](../../../../engine/crates/layerfs-service/tests/windows_service/system.rs).
Run the opt-in tests serially. When transferring the tests, verify the
binaries and set `LAYERFS_TEST_DAEMON` to the absolute path of the matching
`layerfs-service.exe`. A local service test uses Cargo's own executable.
Both discovery cases require exclusive loopback TCP and UDP port
111 on 127.0.0.1 and 127.0.0.2. The concurrent view test uses the same
address selection as the controller and checks that each transport releases
its socket before reopening a committed version. Host drive support, same-mount
Commit and the public Windows API remain outside this stage.

The opt-in test `process::system::system_unc_writes_and_reopens_the_committed_version`
requires a private PostgreSQL database and a non-elevated Windows session
with Client for NFS running and both anonymous IDs at their defaults. Only
on such a host, set `LAYERFS_TEST_WINDOWS_UNC=default-ids` for this test.
It uses port 111 on 127.0.87.87 and 127.0.88.88, no drive letters. It checks
the original file, Windows writes, directory operations and an independent
server read before close and Commit. A new daemon must observe the Commit
and a read-only Windows view. Cleanup failures retain the overlay files.
The companion `system_unc_parallel_commit_and_loss_of_the_dirty_peer` test
uses the same preconditions and port 111 on 127.0.91.91, 127.0.92.92 and
127.0.93.93. It compares different bytes under one filename in two live
views, then interrupts the daemon while the second view is dirty. The
fresh view must recover only the published version. Both tests require
fresh fixtures and check that the test's own listeners go away.

Two more opt-in tests separate nested Windows filesystem renames (addresses
127.0.97.97 and 127.0.98.98) from explicit NFSv3 RENAME operations on
different fixtures (127.0.99.99 and 127.0.100.100). Each compares handles
and verifies the published namespace after a daemon restart. A failed
Windows rename must fail that test even when the original name survives
Commit. No failed operation is repeated or translated into copy and delete.
`system_unc_root_renames_without_a_direct_mount` uses 127.0.121.121 and
127.0.122.122 for a file and a nonempty directory at the root. It uses
only the system client for data access. An independent MNT would mask a
missing grant on Windows LOOKUP. It checks the exact Commit, bytes, new
names and absence of the old names after restarting the service.
The [Windows controller tests](../../api/sdk/windows-nfs.md#checks-and-limits)
separately exercise an explicit handle-based rename on a fresh export.

The opt-in `system_unc_idle_requests_after_last_read` observation uses
127.0.104.104 and the same client and Store prerequisites. The export
stays available while the test observes requests after the Windows file
closes, up to 55 seconds. An UMNT already counted at close can be from
the initial mount probe. Only additional requests count during idle.
A late UMNT or its absence grants no authority to drop dirty data.

### After loss of a Windows UNC daemon

When the foreground process dies with an active UNC client, the redirector
can keep connecting to the retired NFS port and to port 111 before sending
its idle unmount for a different export. The old connection attempts can
outlast the new client's entire normal observation window.

The [controller](../../api/sdk/windows-nfs.md#if-the-foreground-daemon-dies)
can supply the original child handle and private offer to
[`LostUnc`](../../../../engine/crates/layerfs-nfs/src/discovery/lost.rs).
The controller owns the association. The helper checks for an unsuccessful
exit on that handle and binds only the former high TCP port on its exact
UNC loopback address. No portmapper, NFS server, mount grant, Store or
Workspace is created. A bind conflict is final.

For a standalone Windows CLI mount the
[private owner](../../../../control/crates/layerfs-workspace/src/route/windows/owner.rs)
waits on the actual service. After abnormal exit and a confirmed
[registration release](../store/sqlite.md#lost-windows-mount-registrations)
it takes the UNC path and NFS port from the verified offer and calls this
same helper once. The service image pin ends before the observer waits.

If the owning process is also gone, the next same-Branch CLI mount or
an unavailable local CLI unmount of that Workspace can settle the old
registration. New standalone offers permit one [private handoff](../../control/home/README.md#native-windows-cli-controller-records)
after a **confirmed** conditional release. The receiving process verifies
the grant and the original guard. It derives the host from the original
Workspace id, checks it against the private path and binds the original
high port once. `LostUnc::on_retired_socket` requires a matching bound
socket and can only observe the two unmount procedures below. A guard
still held, a legacy offer without consent, missing proof or a busy
socket gives no observation. No process recreates the old service.

The controller supplies the complete original UNC path. For a writable
`\\host\layerfs\<private>` offer the redirector unmounts `/layerfs`.
For a single-component offer it unmounts that component. Only a complete
MOUNT v3 UMNT for the expected name on that socket followed by an
argument-free UMNTALL from the same loopback IP completes the observer.
Windows can use different connections for them. The latter has no name,
so on its own it is never evidence of a specific release. The old observer
has no mount table to clear. It cannot affect a live export's state or its
reply counts. See [RFC 1813 sections 5.2.3–4](https://www.rfc-editor.org/rfc/rfc1813#section-5.2.3).

The worker has one 23-second window. Failure, cancellation and timeout
carry no release authority. The two replies do not authenticate a caller
or decide the fate of dirty writes. The tests require a new post-close
count on the fresh export as well as both old replies and rebind the old
socket to check that the worker has stopped.

## Server (`server.rs`, `kernel.rs`, `read.rs`, `block.rs`)

```text
 host NFS client (mount_nfs on macOS)
      | TCP 127.0.0.1:<port>   MOUNT 100005 v3, NFS 100003 v3
 +----v-----------------------------------------------------------+
 | Server                                                         |
 |  thread layerfs-nfs-accept                                     |
 |  thread layerfs-nfs-connection (one per TCP connection, <= 16) |
 |    Records::read -> answer(call) -> write_record -> Tickets::replied
 |      (each of answer and Tickets::replied under catch_unwind)
 |  Kernel (synthetic kernel, shared by all connections)          |
 |    lookups, parents, files, directories, silly names,          |
 |    verifiers, names, refreshing;  Companions (AppleDouble)     |
 +----+-----------------------------------------------------------+
      | MountServices::request(&Fence) -> RequestServices
 daemon Mounted -> Workspace owner jobs, Store readers
```

| Item | Meaning | Source |
| --- | --- | --- |
| `Server::start` | Starts the accept thread; one connection serves one call at a time, in arrival order | [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs) |
| `ExportConfig` | `path` (what MNT accepts: [Who can reach an export](#who-can-reach-an-export)), `uid`/`gid` shown on every inode, `read_only`, `refuse_apple_double`, `lookups_held`, `companion_spill_dir`, `companion_resident_bytes`, `companions_held`, `on_fence` ([A call that panics](#a-call-that-panics)); `writable(path, uid, gid)` is the default. It has no `Debug`, which would print the path | [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs) |
| `Server::stop` | Stop accepting, shut down and join every connection, then `Kernel::release`: descriptors first, then lookup references. The engine mount stays with the caller. The accept thread is woken by a connection of the export's own, for which it keeps one spare descriptor; the wake is repeated until that thread has ended, so a connect that fails for a moment does not leave the stop waiting | [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs) |
| `Server::try_shutdown(wait)` | The accept thread owns the connection list, closes and joins the connections, then releases descriptors and references. The deadline covers the whole wait, including release. A timeout returns `None` without transferring ownership. Shutdown callers share one join result, including after timeout. An overflowing deadline has no limit. | [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs) |
| `CONNECTIONS_HELD` | 16 connections at once, counted after the ended ones are forgotten. With all of them taken, a new one takes the place of the oldest that has not named the export: sent MNT or UMNT for its private path, a Windows LOOKUP of the exact private child, or an NFS call on a Workspace handle. When every one has, the new one is closed as soon as it is accepted, with no thread. The host's client keeps one for NFS, opens a short one for MNT and UMNT, and may leave an old one behind for a moment when it reconnects. When an accept or the copy of a connection's descriptor fails (the process is out of descriptors), the ended connections are forgotten too, and the next accept waits 50 ms | `accept_loop` in [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs) |
| `Kernel` | What a FUSE kernel would hold for a stateless client: one lookup reference per handed-out serial, implicit file and directory descriptors with the facts last published through them, a parent index for `..` | [`references.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/references.rs) |
| Verifier | One WRITE/COMMIT verifier per export, from the clock and process id under a random key | [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs) |
| Futures | Run to completion on the connection thread; not ready parks the thread until woken | [`wait.rs`](../../../../engine/crates/layerfs-vfs/src/ports/wait.rs) |

Every NFSv3 procedure is served; MKNOD answers `NFS3ERR_NOTSUPP`, and a
read-only export answers each changing procedure `NFS3ERR_ROFS`
([`program.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/program.rs)). FSINFO declares
`TRANSFER_WINDOW` = 256 KiB, asserted equal to the overlay `WRITE_WINDOW`.

### A call that panics

```text
 answer(call) panics      -> tickets it decided: retained (Kernel::retain), none released
                          -> fence: Server::fenced = cause (set once), engine Fence::stop,
                             one stderr line, ExportConfig::on_fence once
                          -> reply NFS3ERR_IO with the procedure's failure body
 Tickets::replied panics  -> fence and retain the current and later tickets
 any later call           -> NFS3ERR_IO at once, no engine request
                             (SYSTEM_ERR for a call with no status: NULL, MOUNT)
```

| Rule | Source |
| --- | --- |
| A panic ends no connection thread and no other export: the call is answered, the connection goes on, and every later call of any connection to that export is answered `NFS3ERR_IO` (`program::failed`: the status with every optional field of the procedure's failure body absent). The first cause is kept; nothing clears it | `answer`, `settle`, `Shared::fence` in [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs) |
| A publication ticket the panicking call decided is never released on a guess: its mutation's custody joins the export's retained failures. A Commit parked behind it is woken by the daemon's `on_fence`, which revokes the Workspace's publication (`BoundWorkspace::revoke_publication`); it then fails `Stopped` instead of waiting | `Tickets::retain` in [`mutation.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/mutation.rs), `export_admitted` in [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs) |
| The daemon reads the fence as the entry's stop cause (`Kernel::stopped_by`), so that Workspace alone is broken: Commit, Attach and Drain are refused `workspace:broken`, and its unmount runs the one terminal path. Every other Workspace of the daemon serves on | [`kernel.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/kernel.rs) |

## RPC and XDR (`rpc.rs`, `xdr.rs`)

```text
 record: [4 bytes: last-bit 31 | len][len bytes] ... total <= RECORD_LIMIT
 call:   xid | CALL | rpcvers | prog | vers | proc | cred | verf | args
```

| Case | Answer | Source |
| --- | --- | --- |
| Not a call, or undecodable header | No reply | [`rpc.rs`](../../../../engine/crates/layerfs-nfs/src/protocol/rpc.rs) |
| `rpcvers != 2` | `MSG_DENIED` / `RPC_MISMATCH` 2..2 | [`rpc.rs`](../../../../engine/crates/layerfs-nfs/src/protocol/rpc.rs) |
| Flavor not `AUTH_NONE`/`AUTH_UNIX`, bad body, or more than 16 groups | `MSG_DENIED` / `AUTH_ERROR` `AUTH_TOOWEAK` | [`rpc.rs`](../../../../engine/crates/layerfs-nfs/src/protocol/rpc.rs) |
| Unknown program; wrong version | `PROG_UNAVAIL`; `PROG_MISMATCH` 3..3 | [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs) |
| Unknown procedure; bad arguments | `PROC_UNAVAIL`; `GARBAGE_ARGS` | [`program.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/program.rs) |
| Record over `RECORD_LIMIT` (2 MiB) | Read error; the connection ends | [`rpc.rs`](../../../../engine/crates/layerfs-nfs/src/protocol/rpc.rs) |

`Reader` bounds-checks every read and declared length; `Writer` pads opaque
data to four bytes. A reply is written as one last fragment.

A call is framed from the bytes one `read` delivered: the connection keeps them
in [`rpc::Records`](../../../../engine/crates/layerfs-nfs/src/protocol/rpc.rs), so a call
whose fragments arrived together costs one socket read. A record larger than
the 8 KiB read-ahead (a WRITE of a transfer window) is read into a buffer of its
own, so its bytes are not copied twice. Those counts are the case's own and are
reproducible on any platform
([`export/protocol.rs`](../../../../engine/crates/layerfs-nfs/tests/export/protocol.rs)):
one read per call that arrived in one piece, two for a record past the
read-ahead. A blocking read a signal interrupts is retried, as `read_exact`
does, and the bytes already received stay buffered.

## Handles (`handle.rs`)

```text
 byte 0     1 ......... 8  9 ........ 16  17 ........ 24
     | ver | mount owner  |   serial     | tag = SipHash(ver,owner,serial)
     |  1  |   u64 BE     |   u64 BE     |   u64 BE
                    HANDLE_BYTES = 25   (NFSv3 limit 64)
```

| Decode result | When | Status |
| --- | --- | --- |
| serial | length 25, version 1, owner matches, serial non-zero, tag matches | — |
| `HandleError::Bad` | wrong length, version or tag; serial 0 | `NFS3ERR_BADHANDLE` |
| `HandleError::Stale` | owner of an earlier engine mount | `NFS3ERR_STALE` |
| collected regular file or symlink | The validated serial is reacquired against the current view if it still has a namespace link. A removed serial is stale | `NFS3ERR_STALE` |
| collected directory | Its remembered name is looked up again, parent first. A different serial or an absent entry is stale | `NFS3ERR_STALE` |

The same serial always encodes to the same bytes for one mount. The tag key is
drawn once per export; it makes guessing costly and does not authenticate.
`fileid` in every `fattr3`, READDIR entry, `.` and `..` is the inode number
the FUSE route shows for the same serial: 1 for the mount's root, the serial
plus one for any other ([`number.rs`](../../../../core/crates/layerfs-content/src/filesystem/name/number.rs),
[`attributes.rs`](../../../../engine/crates/layerfs-nfs/src/protocol/attributes.rs)).
A git index written through a host mount therefore matches a Sandbox's FUSE
mount (#1254). Handles still carry the serial.

| Synthetic-kernel bound | Value | On reaching it | Source |
| --- | --- | --- | --- |
| `LOOKUPS_HELD` (default `lookups_held`) | 65,536 | Least recently used references forgotten down to three quarters; a serial with a descriptor, silly name or held child is skipped; names kept | [`references.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/references.rs) |
| `RECENT_KEPT` | 64 most recent uses | Never collected | [`references.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/references.rs) |
| `FILES_HELD`, `DIRECTORIES_HELD` | 1,024 files, 256 directories | Least recently used descriptor retired. A file descriptor in use closes after the final claim. A directory descriptor a READDIR claims (from choosing it to recording its reply's cookies) is passed over; while all are claimed, none is retired and the table grows past 256, and the next open that finds unclaimed descriptors retires the least recently used until the table is back below 256 | [`descriptors.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/descriptors.rs) |
| `COOKIES_HELD` (`cookies_held`) | 65,536 listed names | When the table exceeds twice its size after the last pruning (first at 131,072), names are forgotten unless an open descriptor published them, a hash collision pinned them, or this export removed them since the last pruning. The `COOKIES_HELD`-th removal since the last pruning prunes at once, so a pruning keeps at most that many removed names. A cookie is its name's hash, so forgetting renumbers nothing, and a forgotten cookie is found again by listing the directory. Each name is stored once, about 100 B plus the name (about 160 B for a 60-byte name), so about 21 MB at the first pruning; afterwards the table stays at most twice the larger of `COOKIES_HELD` and what a pruning keeps (pinned names, the names the open descriptors published, at most `COOKIES_HELD` removed names) | [`descriptors.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/descriptors.rs) |
| `REFUSED_HELD` | 1,024 cookies | Cookies a listing of their whole directory found no name for, refused again without a listing. A cookie another reply gave a name while the listing ran is not refused; a reply that gives a name such a cookie lifts it; a name made in the directory through this export (CREATE, MKDIR, SYMLINK, LINK, RENAME's destination) lifts the cookies its probe chain can take; an install (`close_directories`) and a full set clear it | [`descriptors.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/descriptors.rs) |
| `VERIFIERS_HELD` | 1,024 | EXCLUSIVE CREATE verifiers kept for retransmission | [`references.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/references.rs) |
| `NAMES_HELD` | 4 Mi names | No new name remembered. A collected directory with no name is stale | [`references.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/references.rs) |

## Directories (`directory.rs`)

```text
 READDIR / READDIRPLUS (handle, cookie, cookieverf, maxcount)
   cookie 0    -> open_directory: fresh descriptor; verifier = its id
   cookie 1, 2 -> the verifier's descriptor if open for serial, else fresh
   cookie >= 2^62 -> BAD_COOKIE (never issued), no listing
   cookie >2   -> the name it stands for, whatever the verifier:
                    its latest publisher open   -> that descriptor, its offset
                    publisher closed            -> fresh descriptor after the name
                                                   (also a name since removed)
                    name forgotten (pruned)     -> fresh descriptor lists from
                                                   the start until a name has it
                                                   or the directory ends
                    no listed name has it       -> BAD_COOKIE, remembered: the
                                                   same cookie lists nothing again
   the descriptor chosen stays claimed until the reply's cookies are recorded
   entry cookie: keyed hash of (directory serial, name), 3 <= c < 2^62,
                 the same in every enumeration, reply and install
   one reply = at most one engine window; entries that fit maxcount
   -> publish those names; one table lock: cookies + latest publisher,
      written into the reply before it is sent
```

| Rule | Source |
| --- | --- |
| A listing reads the engine's kernel offsets on one implicit directory descriptor. A cookie that no name of the directory has, or a forgotten cookie whose name is gone, is `NFS3ERR_BAD_COOKIE` (a retired engine offset would be too, but cookie 0 always opens a fresh descriptor, so the export never reads one). The macOS client ends the reader's listing there without an error. A Linux client (as read from `fs/nfs/dir.c`, v6.12, not tested here) drops its cached listing and searches it again, and ends the listing silently when an uncached retry at the same cookie is refused too. So a name this export removes keeps its cookie resumable: its entry survives the next pruning, and an entry already pruned is recorded again at the name's hash, with no publisher. A continuation at it resumes after the gone name on a fresh descriptor, which the engine's byte-order cursor allows | [`directory.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/directory.rs), [`descriptors.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/descriptors.rs), [`mutation.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/mutation.rs) |
| A listed name's client cookie is a keyed hash of (directory serial, name), drawn once per export, between 3 and 2^62. If another name of the directory already holds that hash, the name takes the next free value, and both names are pinned. A cookie resumes after its name whatever `cookieverf` says: on the latest open descriptor that published it; when that descriptor was closed (LRU, an unlink, an install), on a fresh descriptor whose first visit starts after the name (`DirectoryStream::prepare_after`); and when the name was forgotten, after the name a fresh listing finds with that cookie. The macOS client needs this. It keeps one verifier per directory node, the last any reply carried, zeroed when it drops its listing cache, so a process resumes its listing with another enumeration's verifier or with 0. It caches listing blocks by their first cookie and finds a reader's position by searching them for its cookie, so a block read again must carry the same cookies. Otherwise it skips the rest of the block, and on `NFS3ERR_BAD_COOKIE` it ends the listing, both without an error. Answering by verifier, or numbering names per enumeration, let rustc reading a large `deps` folder under parallel cargo miss crates (E0463) | [`descriptors.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/descriptors.rs), [`directory.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/directory.rs), [`directory.rs`](../../../../engine/crates/layerfs-vfs/src/requests/directory.rs) |
| A reply takes the kernel table lock once for its names' cookies: hashing, collision probing and recording the publisher (O(names), at most one engine window), after the publishing visit and before the reply is sent; no engine call runs under it. A continuation takes it once to read its cookie's name and publisher and to claim the publisher, or a fresh descriptor's open takes it once to insert and claim it; the end of the reply takes it once more to give the claim back. A removal through this export takes it once to mark or record the removed name (a probe-chain walk, normally one lookup); a name made through it takes it once when some cookie is refused, to lift its chain's values; a search that found no name takes it once to record the refusal. A pruning (`retain`) runs under it and costs O(table entries). A growth pruning comes once the table has doubled since the last one, so it is amortized O(1) per name recorded; a forced pruning comes at the `COOKIES_HELD`-th removal, so it is amortized O(entries / `COOKIES_HELD`) per removal, O(1) while the table stays within a small multiple of `COOKIES_HELD` (it holds more only while the 256 open descriptors' published names outnumber it) | [`descriptors.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/descriptors.rs) |
| READDIRPLUS reports the effective inode attributes, including overlay edits to names inherited from the base. A resident page reads missing overrides by serial in the listing visit. A cold page with possible overrides checks its reply prefix in a bounded local visit after returning the Store reader, and checks those bindings if publication intervened. An unverified entry can carry its name and cookie with both optional fields absent | [`directory.rs`](../../../../engine/crates/layerfs-vfs/src/operations/kernel/directory.rs), [`directory_attrs.rs`](../../../../engine/crates/layerfs-overlay/src/kernel/directory_attrs.rs) |
| Each handle sent in READDIRPLUS takes its lookup reference when its cookie is published. Reused offsets take no new references | [`directory.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/directory.rs), [`cookie.rs`](../../../../engine/crates/layerfs-overlay/src/kernel/cookie.rs) |
| A window's inherited inode values cost one batch inode demand for each level of the inode tree the cache does not already answer (`lookup_many` reads a level's pages in one `read_canonical_batch`, resident levels cost none) and its ordinary file lengths one batch length demand (`provide_lengths`) while the cache can remember them (too small for one entry remembers nothing, so each file asks for its own length); entries memory already answers cost no Store reader. Names and kinds come first, the offer then truncates the window to the names the reply publishes, and only those names' facts are read, so a re-sent reply reads nothing for a name it does not send. Test counts where earlier visits warmed upper levels are not a fresh mount's first window | [`directory.rs`](../../../../engine/crates/layerfs-vfs/src/operations/kernel/directory.rs), [`fetch.rs`](../../../../engine/crates/layerfs-vfs/src/base/fetch.rs) |
| Those batches are not everything an entry costs, and this route changes none of the rest: an inherited inode whose metadata is not inline reports one portable-metadata demand per distinct metadata root, and a symlink entry one read of its target; directories project `st_nlink = 1` without listing subdirectories, so ordinary files and directories with inline metadata pay only those batches (when the cache remembers lengths) | [`directory.rs`](../../../../engine/crates/layerfs-vfs/src/operations/kernel/directory.rs), [`read.rs`](../../../../engine/crates/layerfs-vfs/src/base/read.rs) |
| READDIR has one count, which bounds the whole reply; READDIRPLUS sends `dircount` before it, and only `maxcount` bounds this reply | [`program.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/program.rs), [`directory.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/directory.rs) |
| A reply's `dir_attributes` are the facts of the listed directory its window read — a local row, fresh from that visit, costing no extra read. An inherited directory has no local row, so its window reads none and the reply carries no attributes; the client then falls back to its own `actimeo` rather than restarting it on facts nothing refreshes | [`directory.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/directory.rs), [`directory.rs`](../../../../engine/crates/layerfs-vfs/src/operations/kernel/directory.rs) |
| `.` and `..` carry no attributes; `..` comes from the parent recorded at lookup, create, move or listing | [`references.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/references.rs) |
| Plain READDIR refreshes parent records for already known children only. A new child directory parent is recorded when an operation first hands out its handle | [`directory.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/directory.rs), [`references.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/references.rs) |
| Silly names and AppleDouble companions are never listed | [`names.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/names.rs), [`companions.rs`](../../../../engine/crates/layerfs-nfs/src/apple_double/companions.rs) |

Known residual, not fixed by the export:

| Residual | Why |
| --- | --- |
| A forgotten cookie whose name went without this export removing it (another route, an install that dropped it), or a removed name's cookie used after the second pruning following the removal (the first keeps it), is `NFS3ERR_BAD_COOKIE`, a silent end of a macOS listing | Its name is unknown: the cookie is a keyed hash, and the table is bounded |
| Two names of one directory with the same 62-bit hash keep distinct, stable cookies only if the first is still in the table when the second is numbered: if it was forgotten unpinned, the second takes its value and the first, listed again, the next one | Pinning needs both names seen together; remembering forgotten values would make the table unbounded. About n²/2^63 per directory of n names (5×10^-10 for 100,000 names), and a pruning must fall between |
| A READDIR whose descriptor an install (`close_directories`) or the directory's own removal closes mid-request can fail with `NFS3ERR_STALE` or `NFS3ERR_IO` | A claim stops only the least recently used eviction |
| Under heavy churn in one folder (names created, renamed and removed while other processes list it), the macOS client can drop a few names from a listing and fail one with `EIO`, though every reply is in order and successful (2026-12-09: up to 10 short and 8 `EIO` of about 20,000 listings per 60 s `grow.py` run; zero non-OK READDIR or READDIRPLUS status in 53,665 traced replies across two runs with 11 `EIO`) | The `EIO` is the client's own: every traced reply took at most 220 ms (the soft mount's `timeo` is 30 s) and none failed. The client keeps directory blocks keyed by cookie and finds a reader's cookie by searching the block a refill gave. A refilled block without the cookie (a name removed in between) likely skips the rest of the block silently; a refill that leaves the cookie as the block's last entry would end in `nfs_vnop_readdir`'s "cookie didn't change" check, its only `EIO` of its own (not confirmed: that message did not appear in `log show`). The Linux client is clean on the same load |

## Changes (`change.rs`, `changing.rs`)

```text
 changing procedure -> Kernel::mutate -> KernelMutation::perform
   Declined::Contended -> NFS3ERR_JUKEBOX (client retries later)
   decided             -> ticket pushed to this call's Tickets
   failure             -> fenced/base demand: relinquish; else retained
 reply (wcc_data pre/post from the job) -> write_record -> Tickets::replied
```

| Rule | Source |
| --- | --- |
| A publication ticket is released only after the reply's one send attempt, whether or not it reached the client | [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs) |
| A WRITE is split into `WRITE_WINDOW` (256 KiB) windows, each one publication; a failure after the first is a short write of the windows already published. WRITE answers `FILE_SYNC`: published, not durable | [`mutation.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/mutation.rs), [`mutation.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/mutation.rs) |
| `wcc_data` pre- and post-op attributes come from the publishing job's own inode state, RENAME included; no reply reads an attribute outside the job. An AppleDouble companion's CREATE, REMOVE or RENAME publishes no engine job and answers both halves from `Table::directory_stats` (or absent when unseen) | [`mutation.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/mutation.rs), [`visit.rs`](../../../../engine/crates/layerfs-vfs/src/operations/kernel/visit.rs), [`references.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/references.rs) |
| RENAME looks nothing up first; a detached (`nlink == 0`) destination's reference and descriptor are retired inside that job | [`mutation.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/mutation.rs) |
| COMMIT answers the attributes last published or observed through the implicit descriptor, so `fsync` costs no owner job | [`mutation.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/mutation.rs) |
| A client silly rename (`.nfs` + 24 hex on Linux; `.nfs.` + 8 hex + `.` + 4 hex on macOS) is served as an UNLINK. The export reserves the file against descriptor retirement while publishing the silly name and keeps the inode until the final REMOVE | [`names.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/names.rs) |
| A serial whose last name this export removed gives back its reference and descriptor at once | [`references.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/references.rs) |
| SETATTR's guard compares a fresh GETATTR ctime, not atomic with the change; access time is dropped | [`mutation.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/mutation.rs) |
| ACCESS grants owner bits to the inode's uid or uid 0, group bits to its group, else other bits; a read-only export grants no change | [`attributes.rs`](../../../../engine/crates/layerfs-nfs/src/protocol/attributes.rs) |

## LOOKUP and GETATTR (`nfs.rs`, `kernel.rs`)

| Rule | Source |
| --- | --- |
| One owner visit answers a LOOKUP: the job that resolves a name has already read the directory's own row, so the reply's `dir_attributes` cost no second visit | [`program.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/program.rs), [`references.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/references.rs), [`lookup.rs`](../../../../engine/crates/layerfs-vfs/src/operations/kernel/lookup.rs) |
| A LOOKUP that fails answers the directory's own fresh facts whenever the job that failed read its row, which is every name this export looks up: a name that binds nothing still read its parent's row in the same visit. `.`, `..`, a silly name, an AppleDouble companion (whose LOOKUP asks the view first, and answers the companion only after the view had no such name) and a refusal decided before any visit send no `dir_attributes`, so the client falls back to its own `actimeo`; RFC 1813 makes both fields optional. No LOOKUP answer repeats the export's last observation of the directory, which nothing ages. A failed LOOKUP's directory row is kept as the export's observation, as a successful one's is | [`program.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/program.rs), [`references.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/references.rs), [`lookup.rs`](../../../../engine/crates/layerfs-vfs/src/operations/kernel/lookup.rs) |
| `read.rs` holds what a read answers: the entry, its directory and its descriptors, and the refusal with its status (`NFS3ERR_STALE` for an engine `Stale`, else `NFS3ERR_IO`) and the directory row the job read | [`read.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/read.rs) |
| READ decides EOF using the file length from the same window as the returned bytes. An out-of-range read checks the file in the engine before returning EOF. A short reply after a later window fails carries false EOF | [`read.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/read.rs), [`read.rs`](../../../../engine/crates/layerfs-vfs/src/requests/read.rs), [`program.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/program.rs) |
| READ claims its descriptor only through the engine's local read visit. Retirement removes the descriptor from the cache and the last claim closes it. Commit preparation drains its selected file closes before capture, without holding the table lock across owner work or waiting for READ's Store or socket work. The export keeps the first close failure and refuses capture if it cannot certify the drain | [`file_claim.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/file_claim.rs), [`descriptors.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/descriptors.rs), [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs) |
| An export remembers the facts it last published or observed for a directory (LOOKUP, GETATTR, OPENDIR, a publishing change) and answers from them only where no job reads that directory: an AppleDouble companion's `wcc_data`, whose change never touches it. A directory listing is not such a place: its reply says only what its own window read | [`references.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/references.rs), [`companions.rs`](../../../../engine/crates/layerfs-nfs/src/apple_double/companions.rs) |

## Refresh after install (`refresh.rs`, daemon `export.rs`, `invalidate.rs`)

```text
 Commit installed R' while the export showed R  (R' != R)
   Server::installed(): close file and directory descriptors
   stale_after_install(R, R') -> serials (at most REFRESHED = 4096)
   Server::refresh(serials): (serial, path) of each the export knows
   Commit reply sent; thread layerfs-nfs-refresh, per path in order:
     lstat through the mount (skip a symlink, a vanished path, another inode)
     Refresher::arm(serial, mode the client shows)   -- one mark, that mode
     chmod(path, that mode)
       client SETATTR -> mode-only, marked, asking the marked mode?
         answer current attrs, change nothing, take the mark
         -> new post-op attrs -> client drops its cache
       any other SETATTR (another mode included) -> applied as always
```

| Rule | Source |
| --- | --- |
| One inode is marked right before its own refresh chmod, with the exact mode that chmod asks (the one the client shows through the mount point). A mark is taken by one mode-only SETATTR asking that mode and ends after `MARK_LIFE` (30 s); a serial the client never saw is left out; symlinks, vanished paths and paths that now name another inode are skipped; the thread stops once the export is gone or stopping | [`refresh.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/refresh.rs), [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs), [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs) |
| The refresh never writes into the Workspace and never reverts a mode the install changed | [`refresh.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/refresh.rs) |
| The mark suppresses only the refresh's own chmod. A client SETATTR asking another mode is applied even on a marked inode, and the refresh chmod still on its way is then answered without a change, so it never overwrites the newer mode. The one request the export cannot tell from the refresh's is a client chmod to the very mode just marked, sent in the microseconds between the mark and the refresh's chmod: it is answered unchanged and the refresh's chmod that follows applies that same mode | [`refresh.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/refresh.rs) |
| Best effort: the refresh runs after the Commit reply, so a client may still serve its cached attributes and listings for a moment after it; the walk stops at `REFRESHED` (4,096) stale inodes, and a failed walk, a failed chmod or one the client never sends leaves the rest to `actimeo` and close-to-open | [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs) |
| `LAYERFS_NFS_REFRESH=0` leaves the client to `actimeo` and close-to-open | [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs) |

## AppleDouble files (`apple_double.rs`, `apple_double/edit.rs`, `apple_double/index.rs`, `apple_double/reclaim.rs`, `apple_double_codec.rs`, `apple_double_spill.rs`)

On NFSv3 the macOS client keeps extended attributes and resource forks in
`._<name>` files (at least one byte after `._`). With `refuse_apple_double`, a
regular `._` file the client creates under a name the Workspace view does not
hold lives in export state only (`Companions`, serials `SERIALS` = 2^62 and
above): LOOKUP, GETATTR, ACCESS, READ, WRITE, SETATTR, COMMIT, REMOVE and
RENAME to another `._` name are served there, READDIR never lists it and no
engine mutation is made for it. Any other new kind under a `._` name is
`NFS3ERR_ACCES`. `cp`, `copyfile`, `ditto` and `tar` succeed while nothing
reaches the Workspace, SQLite overlay or a Commit; everything is dropped with
the export.

A `._` name the view holds (a file committed under that name, or made in the
view by another route) is an ordinary Workspace file, never hidden: READDIR
lists it, and LOOKUP, GETATTR, READ, WRITE, SETATTR, REMOVE and RENAME reach
the engine as for any other name, so the two agree. To decide, LOOKUP, CREATE,
REMOVE, RENAME and a companion's LINK of a `._` name ask the view first (one
engine LOOKUP, also for a name that turns out to be a companion's or absent);
only a name the view does not hold uses the companions.

| Case | Answer |
| --- | --- |
| CREATE of a `._` name the view holds | The ordinary CREATE of that file: UNCHECKED opens it (applying a requested size), GUARDED and EXCLUSIVE answer `NFS3ERR_EXIST`. No companion is made, so nothing shadows it; the attributes a macOS client then stores there go into the Workspace file and a Commit captures them, as on any NFSv3 server |
| RENAME onto a `._` name the view holds | An ordinary RENAME that replaces it; onto a `._` name the view lacks it stays `NFS3ERR_ACCES` |
| LINK of a companion onto a `._` name the view holds | `NFS3ERR_ACCES`; no companion name is added, so nothing shadows it |
| EXCLUSIVE CREATE of a `._` name the view lacks | A new companion remembers its verifier in `Table::verifiers` under `(directory, name)` as for an ordinary CREATE (bounded by `VERIFIERS_HELD`); a retransmission with the same verifier returns that companion unchanged while the name still reaches it, while GUARDED or a different verifier answers `NFS3ERR_EXIST` |
| A companion whose name the view gains later (an install, another route) | The real file answers that name; the companion is unreachable by it and goes with the export or orphan reclamation |

| Bound | Value | Over the bound | Source |
| --- | --- | --- | --- |
| `HELD` | 65,536 slotted companion entries | `Companions::admits` decides the bound in one place, before anything is committed: CREATE, and a WRITE, SETATTR or RENAME that needs a new slot, first reclaim the orphan slotted companions outside the companion lock, once, and then answer the whole operation `NFS3ERR_NOSPC` with the body, its length and its name as they were (CREATE also increments `names_refused` and logs at most once per 60 s per export). A call whose commit needs I/O in between (`Companions::reserve`) holds the slot from the decision, so the bound holds when calls race for the last one | [`companions.rs`](../../../../engine/crates/layerfs-nfs/src/apple_double/companions.rs) |
| `FILE_BYTES` | 1 MiB per companion | WRITE / SETATTR `NFS3ERR_FBIG` | [`companions.rs`](../../../../engine/crates/layerfs-nfs/src/apple_double/companions.rs) |
| `RESIDENT_BYTES` | 32 MiB of companion bodies in all: a body kept as written at its length, a decoded one as `Image::cost`; an edit that leaves a body whole decodes it as it records it, so the count may stand one decoded body over until the next edit needs room | Spill the least recently touched bodies, decoded ones included, to `companion_spill_dir` (`<daemon directory>/appledouble/<namespace>/<serial>`); host disk I/O errors map to `NFS3ERR_NOSPC` (`ENOSPC`/`EDQUOT`), `NFS3ERR_FBIG` (`EFBIG`), `NFS3ERR_ACCES` (`EACCES`), `NFS3ERR_PERM` (`EPERM`), `NFS3ERR_ROFS` (`EROFS`) or `NFS3ERR_IO` | [`companions.rs`](../../../../engine/crates/layerfs-nfs/src/apple_double/companions.rs), [`spill.rs`](../../../../engine/crates/layerfs-nfs/src/apple_double/spill.rs), [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs) |
| `DECODED_ENTRY_BYTES` | 128 KiB counted for one decoded companion: a cap on what one decoded body is charged, not on what a companion may store | A whole image costing more, or costing at least its own length (many small attributes), keeps its bytes as written, is charged at their length and still takes no `HELD` slot | [`companions.rs`](../../../../engine/crates/layerfs-nfs/src/apple_double/companions.rs) |

A companion whose main inode the export knows belongs to that inode rather than
to one name: hard links share it, main-file RENAME keeps it under the new name
and existing aliases, and only the inode's last name (or its silly rename)
drops it. A name of the inode that goes does not take its `._` name with it:
after `rm a` of a file that `b` still names, `._a` still answers the inode's
companion, because the `._` name key stays until the inode's last name (a
client whose `actimeo` expired may ask either name). A new file that takes the
freed name reaches the old companion nowhere: `Companions::resolve` takes a
name key only for the inode its companion belongs to, so `._a` answers that new
inode's companion, or `NFS3ERR_NOENT` while it has none. It can hold several of
the inode's `._` names at once: a LINK of a
companion name (`._a` to `._b`, which a client that carries the attributes to
a new name sends) adds one, answering `NFS3ERR_EXIST` for a name already held
and `NFS3ERR_ACCES` for a name of the Workspace, and a REMOVE of one of those
names drops only that name while the companion holds another or its inode has
another name the export knows, and a RENAME of one of them moves only that
name. The REMOVE of the last name of an inode with one
name is the client clearing the attributes, which takes the companion with it,
as does any name of a companion no main inode owns.

When a write leaves an inode-bound companion holding a complete
AppleDouble image that encodes back to the exact bytes written
([`codec.rs`](../../../../engine/crates/layerfs-nfs/src/apple_double/codec.rs)),
it is marked whole and takes no `HELD` slot: decoded in memory (counted as
`Image::cost` against `RESIDENT_BYTES`, at most `DECODED_ENTRY_BYTES` each), or
kept as written bytes, which take the same budget at their length; partial
writes, resource forks, other layouts and unknown-main companions stay as
written bytes and occupy a slot. `companion_rename` re-classifies under the
destination so moving onto an unknown main name takes a slot (a spilled body
keeps its prior class); a decoded body that would be the client's bytes again
and does not fit `RESIDENT_BYTES` is written out first, under the companion's
edit gate and outside the companion lock, so the rename never exceeds the
budget and only records the new name and class.

`HELD` is the admission limit of this export-local shim, not a Workspace or
Sandbox capacity: the companions live for one mount, are deleted at release and
never reach the Workspace, the SQLite overlay or a Commit (owner decision,
2026-11-14, option C, a scoped waiver). Option A, a per-export SQLite index, is
deferred until `NFS3ERR_NOSPC` shows up in real use; it would add a `rusqlite`
dependency edge to `layerfs-nfs`, which the workspace already pins.

`Table::names` and `Table::aliases` index each serial's names so unlink,
`entry_taken` (when `nlink <= 1`), `renamed` (keeping an overwritten recalled
name as an alias) and retirement drop only that serial's keys from `by_name`
without scanning it. At the `HELD` bound, CREATE releases the companion lock to
collect orphans from `Companions::slots` (walking only slotted entries under
the table and companion locks, never whole images or `by_name`), then re-acquires
the lock and re-reads the companion name and main file before inserting, so
concurrent GUARDED creates of one name yield one serial and one
`NFS3ERR_EXIST`. The name index is lossy (its own bound, a name never looked
up, a client-side rename), so a candidate whose main inode the export does not
know costs one read-only lookup of its main file in the engine, outside both
locks - and a companion it holds several names of is reached by any of them, so
one whose name the index holds is no candidate at all: a file that is there binds the companion back to that inode and keeps
its attributes, `NFS3ERR_NOENT` - or `NFS3ERR_STALE`/`NFS3ERR_NOTDIR`, a main
file whose directory the engine no longer has, which cannot hold it either -
makes it an orphan, and a lookup that cannot answer any other way leaves it
alone. The lookup that finds the main file took one
engine reference on it, and the export keeps exactly one per serial, so the
visit registers the name it found the file under (`Kernel::entry_taken`, as
`Kernel::lookup` does) before the companion is bound: that name is what makes
the bound companion live for the next reclamation, and its reference is the one
the export later gives back.

Bodies kept as written and decoded bodies alike, exceeding `RESIDENT_BYTES`
together, are written to `<serial>.<n>.tmp` (`create_new`, dir `0700`, file
`0600`) and renamed to `<serial>`, all of it outside the companion lock; the
body is committed as spilled under the lock afterwards, so a reader reads the
body in memory until its file is whole. One writer per companion is the edit
gate (`Companion::editing`): an edit holds it, and an eviction takes it with
`try_lock`, skipping a companion someone is editing, one another call removed
and one whose file cannot be written out; only a call that finds no room and
then cannot write out its own body answers its own error. A rename is dropped when
the body changed since the snapshot (`used` tick), and a spilled body is opened
by path per `pread`/`pwrite`/`set_len` and never held open; a `pread` shorter
than the length the lock saw is a short read, not `NFS3ERR_IO`.

One edit per companion runs under that gate
([`edit.rs`](../../../../engine/crates/layerfs-nfs/src/apple_double/edit.rs)),
recording length and bytes together and spilling its own body rather than
failing with `NFS3ERR_IO`. A SETATTR is one such edit from its guard to its
mode and time, and a WRITE reads its pre-op attributes under the gate, so a
guarded SETATTR checks the very body its size change applies to. A body is written out at the length it has and the
edit grows its file itself; the recorded length moves only once the edit's bytes
are in the file, so no GETATTR or READ sees a length whose bytes are not there,
and a refused write leaves the length it had. A spill never replaces a body that
is already on disk. With no spill directory, a body that does not fit evicts
nothing. Eviction follows `Companions::by_use`, the
`(used tick, serial)` order kept on attach, detach and every use: the victim is
the first entry (O(log n) per round, no walk of the index), and the rounds end
when no companion holding memory is left. `ExportServing::reclaim` (at daemon
start) and release delete the spill root, `appledouble` in the daemon's own
directory (beside its `overlay/` folder). It never lives in the mount home,
which several daemons may share (D5).

Release logs one line per export that still holds companions:
`held= slotted= decoded= resident_bytes= unreachable=`. `unreachable` counts the
companions no name reaches - neither the name a companion records nor another
name of its inode finds it - which is the shape a lost attribute takes when the
body is still held but a client cannot ask for it; a zero beside a client that
lost attributes says the loss was a missing companion rather than a lost name.
The same count is in the holdings a status read reports
(`Released::companions_unreachable`), so the two never disagree; it walks the
companion index, like the release line and the reclamation walk, and only those
diagnostics read it.

The requests one real client makes can be read from an optional trace
([`trace.rs`](../../../../engine/crates/layerfs-nfs/src/apple_double/trace.rs)): with
`LAYERFS_NFS_TRACE=1` the export prints, to the daemon's standard error, one
line for each request that names an AppleDouble companion - the `._` names
themselves and the main file names of the inodes that hold one - carrying the
directory serial, the name, the main inode the export's name index gave the
name, which part of the companion index answered it (`route=name` for the
companion's own name key, `route=inode` for the main inode, `route=none` when
neither did), the companion serial (a reply's fileid is that serial plus one), and the
status the client is answered. A CREATE that finds the companion already held
says whether it would truncate it (`existing-truncate`), a SETATTR of a `._`
file is traced by handle, `BIND` shows a main name the kernel table
re-attributed to an inode that has a companion (`alias` while that inode keeps
several names, `unbound` when the one it held is all it has), and `UNPAIR`
shows what a main name that went left behind: `name-kept` when the companion
belongs to its inode and keeps the `._` name, `companion-dropped` when the
companion goes with it. It is off unless
the variable is exactly `1`, is read once per process, and changes no state;
the lines are written under the lock the request already holds.

On the `macos-host` route the daemon is started with `env_clear` and an empty
environment (`control/crates/layerfs-sandbox/src/spawn/daemon.rs`), so
it does not inherit `LAYERFS_NFS_TRACE=1` from the shell that created the
Sandbox: a trace run there needs the host daemon (`layerfs-daemon` beside the
`layerfs` run, or `bin/layerfs-daemon` of the build folder the internal
`LAYERFS_BUILD` names) to be a
wrapper that exports the variable and `exec`s the real daemon (measured on
macOS 27.2 for #636, where the plain variable gave 0 trace lines and the wrapper
55 and 77 on the two matrices). Other routes start the daemon through a worker
or container, where the environment is passed differently.

## Mount (`mount.rs`, daemon `export.rs`)

```text
 Attach:       draw path X = /<32 hex>; bind 127.0.0.1:0 -> Server::start -> port P
               helper mount_nfs -o vers=3,tcp,port=P,mountport=P,... 127.0.0.1:X <dir>
               client MOUNT MNT X -> root handle, AUTH_UNIX
               read host mount table once -> tracked: is <dir> listed?
 Commit:       flush helper (else the export volume's own flush: sync_volume_np
               on macOS, sync(2) elsewhere), close_files, Commit
 Drain:        on an idle Workspace the same flush alone, on macOS ended after 60 s
               (a status sends it first)
 Unmount:      revoke admission, attempt forced client unmount
               (umount -f, or umount -f -l on Linux), verify the mount table
               and settle commands of the revoked generation. Stop the server
               (inline waits up to drain_wait, otherwise retirement waits),
               revoke the export and close when safe. Not detached: the entry
               keeps its Exported, revoked; unmount:still_mounted.
```

| Mount-table and helper rule | Source |
| --- | --- |
| Every step above is one attempt; the mount table is the only witness for a failed or timed-out unmount helper. | [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs) |
| A helper that exits non-zero saying `busy` is `Busy`; any other non-zero exit is a failure. Its answer keeps its exit status and what it printed, except that a line ending in macOS `umount`'s advice ` -- try 'diskutil unmount'` loses that suffix: `diskutil` would unmount around the daemon. Other text is kept, ` -- try ` included, except the export's path, which reads `<hidden>`; a helper that ran out of time is reported as it printed, its path hidden the same way. After a confirmed refusal, the revoked Workspace stays closed to new work. A later unmount may retry the detach if the helper has definitively exited. A failure with a line ending in macOS `umount`'s kernel refusal, `unmount(<path>): Operation not permitted`, also says where its cause is: a macOS policy that refused the unmount is named in the kernel log (`log show --last 1h --predicate 'sender == "Sandbox" AND eventMessage CONTAINS "file-unmount"'`), and a `System Policy` refusal judges the helper as the app that started the daemon (#1243, below). | `without_path`, `without_advice`, `refused_cause` in [`helper.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/helper.rs), `force_export`, `detach_helper` in [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs) |
| Attach reads the host's mount table once after the mount helper returns: one `/sbin/mount` run (macOS) or `/proc/self/mountinfo` read (Linux) per Attach; an unmount helper that exits successfully also requires a fresh listing. A still-listed mount keeps the export for another explicit unmount. If verification fails after a successful forced helper, the daemon keeps the export and refuses to repeat that helper. A mount helper killed at its deadline keeps the export serving (`Exported::settled` false, the Workspace `Uncertain`): its unmount is refused `Unknown` before any helper runs. The macOS run is bounded (500 ms, then killed and read as an unreadable table) by the listing the driver's inspection reads share, [`process::mount_table`](../../../../engine/crates/layerfs-os/src/mount_table.rs). | `Exported::tracked` in [`custody.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/custody.rs) |
| The mount point itself is never resolved (a lookup through a wedged mount can block or fail); `listed` compares the configured path and the same name below the canonical mount home. | [`mounter.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/mounter.rs) `listed` |
| A failed or timed-out unmount helper completes teardown only when Attach saw it listed, the helper has ended, and the table no longer lists it; a still-listed mount, an unreadable table, a helper that detaches lazily (`-l`), or a killed helper whose exit was not observed keeps the export in the entry, serving, and answers `unmount:still_mounted`. A non-lazy Linux `umount` drops the table entry before the superblock's shutdown flushes the client's writes through this export, so only an ended helper lets the table witness the end (`Ran::ended`). | `detach_helper` in [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs) |
| A forced client unmount (`umount -f`) that did not detach while the mount is still listed, answered `busy` (#538) or failed otherwise (#1230), keeps the export in the entry, revoked, marks the entry `Uncertain` and answers `unmount:still_mounted` (the same set `detach_helper` keeps: a listed mount, an unreadable table, an untracked mount or a lazy helper). When that helper answered with its own exit status the code is `Failed` and the generation records `Retirement::retry`: each later explicit unmount (a fresh ticket of the same generation) runs it once more, and a success finishes the teardown. A helper killed at its deadline is never asked again, reaped or not, nor one another process ended by a signal (an OOM kill, an external `kill`; `Ran::Signaled`, #1242): it, or the `umount.nfs` child a Linux `umount` starts, may still be unmounting, so the code is `Unknown` and a later unmount is refused `Unknown` at `force:admission`. Every such refusal's message is `forced client unmount: ` and what the helper printed. | `still_mounted` in [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs), `stage_unmount` in [`forced.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/teardown/forced.rs) |
| On macOS every helper is the daemon's child, and macOS judges a process's access to a network volume (an NFS mount is one) by its responsible process, which the daemon inherits from the process that started it: the first host mount of its Store, made by whichever agent or terminal ran it. So the caller of an unmount does not decide whether macOS lets the daemon's `umount` through, and a caller's own `umount` of the same path can pass where the daemon's is refused. On 2026-12-13 the System Policy refused `file-unmount` to one daemon's `umount` for about 20 minutes without asking TCC, while the callers' own `umount` passed; its Workspaces stayed mounted (then `Retained(Detach)`, now `unmount:still_mounted`) until a later unmount asked again (#1230). The daemon is started with the starter's responsibility; nothing in LayerFS changes it (#1243). | `Mounter::host` in [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs), the process backend's [`create.rs`](../../../../control/crates/layerfs-sandbox/src/backend/process/instance/create.rs) |
| A helper past `KILL` and `REAP_WAIT` is reaped in the background by the shared retained queue, with nothing waiting for it or signalling twice. | [`process/retained.rs`](../../../../engine/crates/layerfs-os/src/process/retained.rs) |

| Unix MOUNT procedure | Answer |
| --- | --- |
| 0 `NULL`, 4 `UMNTALL` | Empty success |
| 1 `MNT` | The export's path (trailing slashes ignored): `MNT3_OK`, root handle, `AUTH_UNIX`; else `MNT3ERR_NOENT` |
| 2 `DUMP`, 5 `EXPORT`; 3 `UMNT` | Empty list; success |

The client mounts `127.0.0.1:{export}` with the options of the daemon's
`Mounter::host`. macOS:
`vers=3,tcp,port={port},mountport={port},locallocks,nfc,noatime,actimeo=60,rsize=262144,wsize=262144,soft,intr,dumbtimer,timeo=300,retrans=6,mutejukebox,nobrowse`
(`rsize`/`wsize` are `TRANSFER_WINDOW`); elsewhere
`vers=3,proto=tcp,port={port},mountport={port},mountproto=tcp,nolock,actimeo=60`
([`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs)).
An NFS ready receipt has `abi_major == 0` and its `mount_id` is the port.
Forced teardown on this route is in
[Daemon: Control calls](../daemon/control-calls.md#force).

### Who can reach an export

For the [Windows TCP export](#windows-tcp-export), the client needs the
private path to reach Workspace data. The following rules cover the Unix
host export on `127.0.0.1`.

| Rule | Source |
| --- | --- |
| Each Attach draws 128 bits from [the OS random source](../../shared-parts.md#operating-system-randomness); the export's path is `/` and those bits as 32 hexadecimal digits. MNT of anything else, `/` included, answers `MNT3ERR_NOENT`, no MOUNT procedure tells the path, and every NFS procedure that reads or changes a file needs a [handle](#handles-handlers), which only MNT and the answers to an admitted client give | `export_path` in [`mounter.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/mounter.rs), [`mount.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/mount.rs) |
| The path goes to the helpers as `{export}`, beside `{port}` and `{dir}`. LayerFS writes it to no log, record, receipt, status or error; a helper's reported output has `<hidden>` in its place | [`helper.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/helper.rs) |
| A `LAYERFS_NFS_MOUNT` override must mount `127.0.0.1:{export}`. One that mounts `127.0.0.1:/` is refused by the export, and the Attach fails at `attach:mount` | [`startup/serving.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/serving.rs) |

The path admits a client; it does not identify the user behind it.

## Application SQLite databases on the NFS route

```text
 local APFS: app.db (WAL, closed) --import--> Workspace (bytes kept)
 macOS SQLite in the NFS mount: VFS picks nfsIoMethods (no xShmMap)
   first query -> SQLITE_CANTOPEN (14)       open alone may succeed
```

| Case in an NFS Workspace | Result |
| --- | --- |
| A WAL database imported closed (no `-wal`/`-shm` needed) | First query fails `SQLITE_CANTOPEN` (14); not POSIX errno 14 |
| The same database converted to rollback journal before import | Works |
| A new database asking `journal_mode=WAL` | SQLite answers `delete`; simple reads and writes work |

macOS system SQLite selects an NFS I/O method table without a shared-memory
WAL index callback for an `nfs` filesystem; `locallocks` on the mount and the
export's handling of `-shm` files cannot supply it. Import preserves
application bytes and converts nothing. Before import, with every process
using the database stopped and a backup kept, run on the original local
filesystem and check that it reports no busy readers or writers and returns
`delete`:

```sh
sqlite3 -bail /absolute/local/path/application.db \
  'PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode=DELETE;'
```

Never delete a `-wal` file or edit the header by hand. This concerns
application databases inside the Workspace only; the Store stays on its
supported local filesystem ([Store](../store/README.md)).

## Related

- [Kernel routes](README.md): ports, operations and coherence rules.
- [Daemon: Control calls](../daemon/control-calls.md): Attach, Commit and Unmount on the NFS route.
- [Control: Machines](../../control/machines/README.md): which platform uses this route.
