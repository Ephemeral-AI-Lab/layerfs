# NFS

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

The loopback NFSv3 route of [Kernel routes](README.md), used by the macOS `host` platform.

| | |
| --- | --- |
| Source | [`layerfs-nfs/src`](../../../../engine/crates/layerfs-nfs/src), daemon side [`nfs/export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs) |

`layerfs-nfs` serves one mounted Workspace as an NFSv3 export on a loopback
TCP port, over the same mount ports FUSE uses. XDR, RPC record marking, NFS
and MOUNT are written over `std::net` with no third-party dependency and no
platform `cfg` ([`lib.rs`](../../../../engine/crates/layerfs-nfs/src/lib.rs)).
The daemon starts it and has the host's own NFS client mount it.

## Server (`server.rs`, `kernel.rs`, `read.rs`, `block.rs`)

```text
 host NFS client (mount_nfs on macOS)
      | TCP 127.0.0.1:<port>   MOUNT 100005 v3, NFS 100003 v3
 +----v-----------------------------------------------------------+
 | Server                                                         |
 |  thread layerfs-nfs-accept                                     |
 |  thread layerfs-nfs-connection (one per TCP connection)        |
 |    Records::read -> answer(call) -> one reply send attempt     |
 |      -> Tickets::replied; a panic in any of them fences the    |
 |      export and answers the call NFS3ERR_IO once               |
 |  Kernel (synthetic kernel, shared by all connections)          |
 |    lookups, parents, files, directories, silly names,          |
 |    verifiers, names, refreshing;  Companions (AppleDouble)     |
 +----+-----------------------------------------------------------+
      | MountServices::request(&Fence) -> RequestServices
      | MountServices::request_retained(): a call that panicked, or a
      |   retained ticket still owed its reply attempt
 daemon Mounted -> Workspace owner jobs, Store readers
```

| Item | Meaning | Source |
| --- | --- | --- |
| `Server::start` | Starts the accept thread; one connection serves one call at a time, in arrival order | [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs) |
| `ExportConfig` | `path` (normally `/`), `uid`/`gid` shown on every inode, `read_only`, `refuse_apple_double`, `lookups_held`, `companion_spill_dir`, `companion_resident_bytes`, `companions_held`, `drain_wait`; `writable(uid, gid)` is the default | [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs) |
| `Server::try_shutdown` | Stops the export: no connection is accepted or served any more and every connection's socket is shut down, wakes the accept loop (never skipped even if the drain budget already reached zero), then waits up to `drain_wait`. Once none is left, only the claiming caller joins them, sets `joined`, and runs `Kernel::release`: descriptors first, then lookup references. Returns `ShutdownError::Unjoined` if threads remain or `ShutdownError::ReleasePanicked` if `Kernel::release` panicked | [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs) |
| `Server::shutdown`, `Server::stop` | `try_shutdown` for an export that must not outlive its stop: panics when a thread is still serving (`Unjoined`) or `Kernel::release` panicked (`ReleasePanicked`). `stop` takes the export itself | [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs) |
| `Server::try_stop` | `try_shutdown` on an owned export that may stay: answers `Unstopped { server, error }` with `ShutdownError`, its kernel still held | [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs) |
| A dropped `Server` | Makes the stop itself when none was asked for (or if accept was not woken yet), with the same wait. A thread still serving a call is not joined: the export lets go of its threads, and the last one to leave releases the kernel | [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs) |
| `Kernel` | What a FUSE kernel would hold for a stateless client: one lookup reference per handed-out serial, implicit file and directory descriptors with the facts last published through them, a parent index for `..` | [`references.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/references.rs) |
| Verifier | One WRITE/COMMIT verifier per export, from the clock and process id under a random key | [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs) |
| Futures | Run to completion on the connection thread; not ready parks the thread until woken | [`wait.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/wait.rs) |

Every NFSv3 procedure is served; MKNOD answers `NFS3ERR_NOTSUPP`, and a
read-only export answers each changing procedure `NFS3ERR_ROFS`
([`program.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/program.rs)). FSINFO declares
`TRANSFER_WINDOW` = 256 KiB, asserted equal to the overlay `WRITE_WINDOW`.

### A panicked call and the drain (`server.rs`)

| Rule | Source |
| --- | --- |
| A panic in `answer`, or in the release of one of the call's tickets, fences the export, once per call: `terminal` is set, `panicked_calls` counts it and the mount's fence is stopped (the last drain rule below). A panicking ticket release fences the export on the first panic, before the rest of the call's tickets are released. The fence, the telling of the mount and the composition of the failure reply are each contained, so a step of them that panics itself keeps neither the reply nor the ticket releases from running. `Server::terminal` and `Server::panicked_calls` read it; `Released::panicked_calls` carries it | [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs), [`state.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/state.rs), [`mutation.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/mutation.rs) |
| A call that panicked in `answer` is answered `NFS3ERR_IO` once, in the failure shape below, and the mount is told through `MountServices::request_retained`: the call may still hold a ticket whose reply attempt it owed, so a Commit waiting for that attempt is refused (`OwnerError::KernelRequestRetained`) instead of waiting. One that panicked in a ticket's release had its reply written; no second reply follows | [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs), [`program.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/program.rs), [`jobs.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/jobs.rs) |
| Every ticket of a call gets its release after the reply attempt, whatever an earlier release did. One that fails is retained with its remaining custody; one that panics fences the export at that panic, is retained with its ticket, and the rest are still released | [`mutation.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/mutation.rs), [`mutation.rs`](../../../../engine/crates/layerfs-vfs/src/requests/mutation.rs) |
| The connection stays open while its writes succeed and answers each later call without the kernel. A reply that could not be written ends the connection, once its tickets are released | [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs) |
| `Kernel::retain` keeps a failed mutation's custody. Only a failure that still owes its ticket's reply attempt tells the mount (`MountServices::request_retained`, contained so a panicking hook does not abort the caller or drop remaining tickets): one that owes nothing holds no Capture up, and leaves the export serving and Commit available. `Server::retained_mutations` and `Server::owed_tickets` read the two counts without the kernel's lock; `Server::commit_refused` is a fenced export or an owed ticket | [`state.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/state.rs), [`mutation.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/mutation.rs), [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs) |

| Call on a fenced export | Reply | Source |
| --- | --- | --- |
| `GETATTR` | `NFS3ERR_IO` alone: RFC 1813 gives its failure no attributes | [`program.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/program.rs) |
| `LOOKUP`, `ACCESS`, `READLINK`, `READ`, `READDIR`, `READDIRPLUS`, `FSSTAT`, `FSINFO`, `PATHCONF` | `NFS3ERR_IO`, one absent `post_op_attr` | [`program.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/program.rs) |
| `SETATTR`, `WRITE`, `CREATE`, `MKDIR`, `SYMLINK`, `MKNOD`, `REMOVE`, `RMDIR`, `COMMIT` | `NFS3ERR_IO`, one absent `wcc_data` | [`program.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/program.rs) |
| `LINK` | `NFS3ERR_IO`, an absent `post_op_attr`, then an absent `wcc_data` | [`program.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/program.rs) |
| `RENAME` | `NFS3ERR_IO`, two absent `wcc_data` | [`program.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/program.rs) |
| `NULL`, an unknown NFS procedure, MOUNT 0..5 | No procedure bytes: `SYSTEM_ERR`, `PROC_UNAVAIL`, `SYSTEM_ERR` | [`program.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/program.rs), [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs) |

| Drain rule | Source |
| --- | --- |
| One `drain_wait` bounds the drain from the call that made it, for the accept loop and every connection thread together (the accept-wake connection below can add up to `WAKE_ACCEPT_WAIT` when less of the budget is left); a wait too long for the clock has no deadline. A later call on an export that did not drain does not wait again: once the last thread left it joins and releases at once; until then it answers `Unjoined { threads, active }` again | [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs) |
| The lifecycle lock is a leaf: no thread is joined, no connection is made and nothing of the kernel is released while it is held. The accept loop is woken by one connection to the export's own port, bounded by `WAKE_ACCEPT_WAIT` rather than the drain budget: an idle listener connects at once, and a full backlog is already draining. A zero budget still makes the attempt | [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs) |
| A connection thread is counted before it is asked for, so a stop that comes in between waits for it too. Threads that already ended are joined by the accept loop or by the stop, never under the lock | [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs) |
| `Kernel::release` runs once, outside the lock, from the thread that claimed it. One that panics on an unwinding thread's way out is caught without I/O (`finish_release_no_abort`) and reported cleanly (`ReleasePanicked`) to explicit callers so `teardown_export` retains `ExportKept` at `Lane` without revoking or closing | [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs), [`teardown.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/teardown.rs) |
| `joined` is set once no thread is left, only by the thread that claimed and finished `reap` before releasing the kernel | [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs) |
| A stop also stops the mount's fence. A call still on its connection thread is then refused (`Fenced`) at its next acquiring step, before any attempt: owner admission, a Store reader or `reserve_serial`. Giving back never consults the fence, so the kernel's release still closes and forgets what the export held | [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs), [`state.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/state.rs), [`ports.rs`](../../../../engine/crates/layerfs-daemon/src/ports.rs) |

| Bound | Value | Source |
| --- | --- | --- |
| `DEFAULT_DRAIN_WAIT` | 5 s, the `drain_wait` of `ExportConfig::writable` | [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs) |
| `ACCEPT_REST` | 10 ms: the accept loop's wait after an `accept` error it does not classify (`Interrupted` and `ConnectionAborted` retry at once); a stop wakes it early | [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs) |
| `WAKE_ACCEPT_WAIT` | 20 ms: the connect timeout of the stop's wake-up connection | [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs) |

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
| `NULL`, or a MOUNT procedure, on a fenced export | `SYSTEM_ERR` 5 | [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs), [`rpc.rs`](../../../../engine/crates/layerfs-nfs/src/protocol/rpc.rs) |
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
`fileid` in every `fattr3` is the serial
([`attributes.rs`](../../../../engine/crates/layerfs-nfs/src/protocol/attributes.rs)).

| Synthetic-kernel bound | Value | On reaching it | Source |
| --- | --- | --- | --- |
| `LOOKUPS_HELD` (default `lookups_held`) | 65,536 | Least recently used references forgotten down to three quarters; a serial with a descriptor, silly name or held child is skipped; names kept | [`references.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/references.rs) |
| `RECENT_KEPT` | 64 most recent uses | Never collected | [`references.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/references.rs) |
| `FILES_HELD`, `DIRECTORIES_HELD` | 1,024 files, 256 directories | Least recently used descriptor retired. A file descriptor in use closes after the final claim | [`descriptors.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/descriptors.rs) |
| `VERIFIERS_HELD` | 1,024 | EXCLUSIVE CREATE verifiers kept for retransmission | [`references.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/references.rs) |
| `NAMES_HELD` | 4 Mi names | No new name remembered. A collected directory with no name is stale | [`references.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/references.rs) |

## Directories (`directory.rs`)

```text
 READDIR / READDIRPLUS (handle, cookie, cookieverf, maxcount)
   cookie 0  -> open_directory: fresh descriptor; verifier = its id
   cookie >0 -> descriptor (serial, verifier) still open? no: BAD_COOKIE
   cookies: 1 = ".", 2 = "..", then engine-published offsets
   one reply = at most one engine window; entries that fit maxcount
   -> publish_cookies(those names); eof only when the window ended and fit
```

| Rule | Source |
| --- | --- |
| The cookie is the engine's kernel offset on one implicit directory descriptor named by `cookieverf`; a retired offset or a listing continued after an install is `NFS3ERR_BAD_COOKIE`, and the client lists again | [`directory.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/directory.rs), [`references.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/references.rs) |
| READDIRPLUS reports the effective inode attributes, including overlay edits to names inherited from the base. A resident page reads missing overrides by serial in the listing visit. A cold page with possible overrides checks its reply prefix in a bounded local visit after returning the Store reader, and checks those bindings if publication intervened. An unverified entry can carry its name and cookie with both optional fields absent | [`directory.rs`](../../../../engine/crates/layerfs-vfs/src/operations/kernel/directory.rs), [`directory_attrs.rs`](../../../../engine/crates/layerfs-overlay/src/kernel/directory_attrs.rs) |
| Each handle sent in READDIRPLUS takes its lookup reference when its cookie is published. Reused offsets take no new references | [`directory.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/directory.rs), [`cookie.rs`](../../../../engine/crates/layerfs-overlay/src/kernel/cookie.rs) |
| A window's inherited inode values cost one batch inode demand for each level of the inode tree the cache does not already answer (`lookup_many` reads a level's pages in one `read_canonical_batch`, resident levels cost none) and its ordinary file lengths one batch length demand (`provide_lengths`) while the cache can remember them (too small for one entry remembers nothing, so each file asks for its own length); entries memory already answers cost no Store reader. Names and kinds come first, the offer then truncates the window to the names the reply publishes, and only those names' facts are read, so a re-sent reply reads nothing for a name it does not send. Test counts where earlier visits warmed upper levels are not a fresh mount's first window | [`directory.rs`](../../../../engine/crates/layerfs-vfs/src/operations/kernel/directory.rs), [`fetch.rs`](../../../../engine/crates/layerfs-vfs/src/base/fetch.rs) |
| Those batches are not everything an entry costs, and this route changes none of the rest: an inherited inode whose metadata is not inline reports one portable-metadata demand per distinct metadata root, a listed subdirectory one listing of that subdirectory for its child-directory count, and a symlink entry one read of its target; only ordinary files with inline metadata pay only those batches (when the cache remembers lengths) | [`directory.rs`](../../../../engine/crates/layerfs-vfs/src/operations/kernel/directory.rs), [`read.rs`](../../../../engine/crates/layerfs-vfs/src/base/read.rs), [`link_counts.rs`](../../../../engine/crates/layerfs-vfs/src/base/link_counts.rs) |
| READDIR has one count, which bounds the whole reply; READDIRPLUS sends `dircount` before it, and only `maxcount` bounds this reply | [`program.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/program.rs), [`directory.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/directory.rs) |
| A reply's `dir_attributes` are the facts of the listed directory its window read — a local row, fresh from that visit, costing no extra read. An inherited directory has no local row, so its window reads none and the reply carries no attributes; the client then falls back to its own `actimeo` rather than restarting it on facts nothing refreshes | [`directory.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/directory.rs), [`directory.rs`](../../../../engine/crates/layerfs-vfs/src/operations/kernel/directory.rs) |
| `.` and `..` carry no attributes; `..` comes from the parent recorded at lookup, create, move or listing | [`references.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/references.rs) |
| Plain READDIR refreshes parent records for already known children only. A new child directory parent is recorded when an operation first hands out its handle | [`directory.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/directory.rs), [`references.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/references.rs) |
| Silly names and AppleDouble companions are never listed | [`names.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/names.rs), [`companions.rs`](../../../../engine/crates/layerfs-nfs/src/apple_double/companions.rs) |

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
REMOVE and RENAME of a `._` name ask the view first (one engine LOOKUP, also
for a name that turns out to be a companion's or absent); only a name the view
does not hold uses the companions.

| Case | Answer |
| --- | --- |
| CREATE of a `._` name the view holds | The ordinary CREATE of that file: UNCHECKED opens it (applying a requested size), GUARDED and EXCLUSIVE answer `NFS3ERR_EXIST`. No companion is made, so nothing shadows it; the attributes a macOS client then stores there go into the Workspace file and a Commit captures them, as on any NFSv3 server |
| RENAME onto a `._` name the view holds | An ordinary RENAME that replaces it; onto a `._` name the view lacks it stays `NFS3ERR_ACCES` |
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
neither did), the companion serial a reply carries as its fileid, and the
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
Sandbox: a trace run there needs `machine update macos-host --daemon` pointed at a
wrapper that exports the variable and `exec`s the real daemon (measured on
macOS 27.2 for #636, where the plain variable gave 0 trace lines and the wrapper
55 and 77 on the two matrices). Other routes start the daemon through a worker
or container, where the environment is passed differently.

## Mount (`mount.rs`, daemon `export.rs`)

```text
 Attach:       bind 127.0.0.1:0 -> Server::start -> port P
               helper mount_nfs -o vers=3,tcp,port=P,mountport=P,... <dir>
               client MOUNT MNT "/" -> root handle, AUTH_UNIX
               read host mount table once -> tracked: is <dir> listed?
 Commit:       flush helper (else the export volume's own flush: sync_volume_np
               on macOS, sync(2) elsewhere), close_files, Commit
 Unmount:      unmount helper (busy is reversible); failure or deadline
               settled by the mount table; Server::stop, revoke, Close
 ForceUnmount: one forced client unmount (umount -f, or umount -f -l on
               Linux), then the same teardown
```

| Mount-table and helper rule | Source |
| --- | --- |
| Every step above is one attempt; the mount table is the only witness for a failed or timed-out unmount helper. | [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs), [`teardown.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/teardown.rs) |
| A helper that exits non-zero saying `busy` is `Busy`; any other non-zero exit is a failure. Its answer keeps its exit status and what it printed, except that a line ending in macOS `umount`'s advice ` -- try 'diskutil unmount'` loses that suffix: `diskutil` would unmount around the daemon. Other text is kept, ` -- try ` included; a helper that ran out of time is reported as it printed. A busy unmount leaves the export serving and the Workspace Ready (`Busy` at `unmount:kernel`); the caller's `fix` is the forced unmount with `--discard`. | `without_advice` in [`helper.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/helper.rs), `unmount_export` in [`teardown.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/teardown.rs) |
| Attach reads the host's mount table once after the mount helper returns: one `/sbin/mount` run (macOS) or `/proc/self/mountinfo` read (Linux) per Attach; unmount timing is unaffected. The macOS run is bounded (500 ms, then killed and read as an unreadable table) by the listing the driver's inspection reads share, [`process::mount_table`](../../../../engine/crates/layerfs-os/src/mount_table.rs). | `Exported::tracked` in [`custody.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/custody.rs) |
| The mount point itself is never resolved (a lookup through a wedged mount can block or fail); `listed` compares the configured path and the same name below the canonical mount home. | [`helper.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/helper.rs) `listed` |
| A failed or timed-out unmount helper completes teardown only when Attach saw it listed, the helper has ended, and the table no longer lists it; a still-listed mount, an unreadable table, a helper that detaches lazily (`-l`), or a killed helper whose exit was not observed keeps `Retained(Detach)` and the export serving. A plain Linux `umount` drops the table entry before the superblock's shutdown, which flushes the client's writes through this export, so only an ended helper lets the table witness the end (`Ran::ended`). | `detached_export` in [`teardown.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/teardown.rs) |
| A helper past `KILL` and `REAP_WAIT` is reaped in the background by the shared retained queue, with nothing waiting for it or signalling twice. | [`process/retained.rs`](../../../../engine/crates/layerfs-os/src/process/retained.rs) |

| MOUNT procedure | Answer |
| --- | --- |
| 0 `NULL`, 4 `UMNTALL` | Empty success |
| 1 `MNT` | The configured path (trailing slashes ignored): `MNT3_OK`, root handle, `AUTH_UNIX`; else `MNT3ERR_NOENT` |
| 2 `DUMP`; 3 `UMNT`; 5 `EXPORT` | Empty list; success; one export with no groups |

Client options are the daemon's `Mounter::host`. macOS:
`vers=3,tcp,port={port},mountport={port},locallocks,nfc,noatime,actimeo=60,rsize=262144,wsize=262144,soft,intr,dumbtimer,timeo=300,retrans=6,mutejukebox,nobrowse`
(`rsize`/`wsize` are `TRANSFER_WINDOW`); elsewhere
`vers=3,proto=tcp,port={port},mountport={port},mountproto=tcp,nolock,actimeo=60`
([`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs)).
An NFS ready receipt has `abi_major == 0` and its `mount_id` is the port.
Forced teardown on this route is in
[Daemon: Control calls](../daemon/control-calls.md#force).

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
