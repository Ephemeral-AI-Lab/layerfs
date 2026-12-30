# Bridge

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

The wire contract between a controller and a Workspace daemon: the authenticated channel, every record they exchange, the daemon's private setup and the Store install records.

| | |
| --- | --- |
| Layer | [Engine](../README.md) |
| Crates | `layerfs-protocol` (the wire), `layerfs-os` (process identity, host-name resolution) |
| Source | [`engine/crates/layerfs-protocol/src`](../../../../engine/crates/layerfs-protocol/src), [`duplex/`](../../../../engine/crates/layerfs-protocol/src/duplex), [`layerfs-os/src`](../../../../engine/crates/layerfs-os/src), [`process/`](../../../../engine/crates/layerfs-os/src/process) |
| Uses | [Core: History](../../core/history/README.md) (ids, Branch and Commit records), [Core: Objects](../../core/objects/README.md) (node ids) |
| Used by | [Daemon](../daemon/README.md) (responder), [Project Init](../project-init/README.md) (installer), [Store calls](../store-calls/README.md) (values, record window), [Control: Sandboxes](../../control/sandboxes/README.md) (initiator, `DaemonSetup`), [Store](../store/README.md) (process identity of GC intent owners), [Control: Home](../../control/home/README.md) (keys, process identity), [Control: Stores and projects](../../control/stores-and-projects/README.md) (manifest, resolver), [Control: Doctor](../../control/doctor/README.md) (channel probe, capacity model) |
| Flows | [A call, end to end](../../flows/call.md), [A Workspace session](../../flows/workspace.md), [Project Init](../../flows/init.md) |

This is the only page that defines the controller–daemon wire. The machine
worker protocol (`{ secret }`, `{ op, args }`) is a different protocol owned
by [Control: Machines](../../control/machines/workers-and-reach.md).

## Picture

```text
 controller (initiator)                        daemon (responder)
 layerfs-sandbox daemon pool                   layerfs-daemon listener
   TcpStream::connect ------------------------>  accept: free slot?
                                                  no: AdmissionNotice
   <-------------- 24-byte "LAYERFS-CAPACITY" ---    (unauthenticated)
   Noise_KK handshake (2 messages, no payload)    yes: worker thread
   <=========== Connection { Sender, Receiver } ===========>
     record = u16 BE length | AEAD(plaintext <= 65 519) | 16-byte tag

 first record (InitialRecord::decode, by magic)
   "LFSC\x03" Call { id, Request }  --> Answer { id, Reply }  "LFSA\x04"
   "LFSI\x01" StoreManifest         --> InstallReply           "LFSR\x01"
              file bytes ... "LFSF\x01" INSTALL_FINISH

 out of band: protected config file  "LFSD\x09" DaemonSetup
```

## What it does

| Behaviour | Detail | Source |
| --- | --- | --- |
| Authenticates both ends | `Noise_KK`: each side knows the other's static public key in advance; prologue `layerfs/cluster-two/native-channel/v1\0`; two handshake messages with empty payloads; a wrong remote static key is `Invalid("authenticated peer")` | [`duplex/handshake.rs`](../../../../engine/crates/layerfs-protocol/src/duplex/handshake.rs), [`duplex/profile.rs`](../../../../engine/crates/layerfs-protocol/src/duplex/profile.rs) |
| Picks one cipher suite per architecture | `Noise_KK_25519_AESGCM_SHA256` on x86, x86_64, aarch64; `Noise_KK_25519_ChaChaPoly_BLAKE2s` elsewhere. aarch64 refuses to compile without the ARMv8 AEAD flags. No runtime fallback | [`duplex/profile.rs`](../../../../engine/crates/layerfs-protocol/src/duplex/profile.rs) |
| Frames records | `u16` big-endian length, then sealed bytes; plaintext at most `MAX_PLAINTEXT_BYTES` = 65 519. Larger flows are several records | [`duplex/io.rs`](../../../../engine/crates/layerfs-protocol/src/duplex/io.rs), [`duplex/channel.rs`](../../../../engine/crates/layerfs-protocol/src/duplex/channel.rs) |
| Splits a connection | `Connection { send, receive, peer }`: each direction has its own explicit nonce from 0 and its own buffers; both share one `failed` flag. `TCP_NODELAY` is set | [`duplex/channel.rs`](../../../../engine/crates/layerfs-protocol/src/duplex/channel.rs) |
| Fences from outside | `CloseHandle::close` shuts both directions once, so an accept loop can end a parked worker | [`duplex/channel.rs`](../../../../engine/crates/layerfs-protocol/src/duplex/channel.rs) |
| Ends cleanly | `wait_peer_end` reads once for the peer's EOF after the final reply, then fences; a trailing byte or read error is reported with `PeerEndPhase` (`Admit`, `Read`, `Fence`). macOS answers the fence `NotConnected` once the peer has ended: that is the socket already closed, so the write side is closed and no failure is reported | [`duplex/ending.rs`](../../../../engine/crates/layerfs-protocol/src/duplex/ending.rs) |
| Counts its work | `ChannelWork`: calls, records, bytes, I/O and crypto attempts, buffer capacity | [`duplex/peer.rs`](../../../../engine/crates/layerfs-protocol/src/duplex/peer.rs) |
| Says why a socket was refused | `AdmissionNotice`: magic `LAYERFS-CAPACITY`, version 1, reason `NoPoolSlot` or `Starting`, retained-failure count and vacant pool/reserved slots (each saturating at 255). The initiator turns it into `ChannelError::Admission` | [`duplex/admission.rs`](../../../../engine/crates/layerfs-protocol/src/duplex/admission.rs) |
| Encodes fields one way | fixed bytes (ids, keys, big-endian integers); blob = `u16` length + bytes; text = UTF-8 blob; record = magic + fields, at most `LIMIT` = 65 519, no trailing bytes | [`wire.rs`](../../../../engine/crates/layerfs-protocol/src/wire.rs) |
| Routes the first record | `InitialRecord::decode` chooses `Control(Call)` or `Install(StoreManifest)` by magic; anything else is refused with no fallback | [`initial_record.rs`](../../../../engine/crates/layerfs-protocol/src/initial_record.rs) |
| Resolves names with a deadline | `resolve_within` / `resolve_all_within`: numeric IPs directly; otherwise one `getent ahosts` (Linux; in a Sandbox with the runtime layer, `LAYERFS_SANDBOX_RUNTIME`, the bundle's `getent` run by the bundle's loader) or `dscacheutil` (macOS) child, output at most 64 KiB, killed and reaped on every exit; `TimedOut` at the deadline; no shell, no retry, no resolver thread | [`network.rs`](../../../../engine/crates/layerfs-os/src/network.rs) |
| Names a local process | `LocalProcess { pid, start, boot }` (Linux, macOS) | [`process/identity.rs`](../../../../engine/crates/layerfs-os/src/process/identity.rs) |

### Control records

```text
Call   = "LFSC\x03" | id u64 BE (nonzero) | [12|21, scope[32]] | tag | fields
Answer = "LFSA\x04" | id u64 BE           | reply kind          | fields
```

The versions moved from `LFSC\x02` / `LFSA\x03` to reject older peers
at Hello before sending a caller-identified Commit (#470). There
is no compatibility period. A first record that is a control call of another
version (`LFSC` with another version byte) is answered, before the
connection closes, `Refused { Failed, phase: "hello:version" }` in this
build's form (`version_refusal`). When reopening a Sandbox, the previous
client rejects the `LFSA\x04` magic and reports `Failed` with
`layerfs home doctor` as the fix. It would treat EOF as a busy daemon
and a `Failed` reply encoded in its own format as a temporary refusal.
The current client also reports an unreadable Hello or premature EOF
before sending the requested operation
([`hello.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/hello.rs),
[`pool.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/channel/pool.rs) `hello_failed`).

| Tag | `Request` | Daemon answer on success |
| --- | --- | --- |
| 1 | `Mount { workspace, branch }` | `Bound { token, binding }` |
| 15 | `MountNamed { workspace, project, branch }` | `Bound`, or `SdkRefused` `NoSuchProject` / `NoSuchBranch` |
| 9 | `Attach(token)` | `Ready(ReadyMount)` |
| 2 | `Commit(CommitControl)` (legacy, service assigns the attempt) | `Committed`, `MergeCommitted` or `Conflict` |
| 26 | 16-byte caller attempt followed by the tag 2 fields | Same replies. An older daemon rejects this tag before admission. The caller never retries it as tag 2. |
| 3 | `Status(token)` | `Status(WorkspaceStatus)` |
| 10 | `Locate(workspace)` | `Located(WorkspaceStatus)` |
| 19 | `Drain(token)` | `Drained(token)` |
| 30 | `RevokeForUnmount(token)` | `Revoked(token, ticket)` |
| 29 | `DetachRevoked(token, ticket)` | `ForceUnmounted` for a mount, `UnmountPending` for deferred logical cleanup |
| 31 | `ReleaseUnattached(token)` | `Unmounted(token)` after Close |
| 32 | `ResumeRelease(token)` | The retained detach receipt for the same generation |
| 4, 11, 27 | Retired teardown requests | Reject these tags. Reply tag 4 still means `Unmounted`. |
| 7 | `Hello(HelloRequest)` | `Hello(DaemonStatus)` |
| 8 | `EndSession` | `SessionEnded` |
| 20 | `Sdk(SdkCall { method, args })` | `Sdk(value)` or `SdkRefused` |
| 12 / 21 | `Observed { scope, request, traced }` | the inner reply; traced (21) wraps it in `Observed { reply, telemetry }` |
| 5, 6, 14 | retired (`Fork`, `History`, `Branches`; removed 2026-12-28) | refused as unknown; their reply kinds 5, 6 and 17 are retired too; never reuse either |

Any operation can answer `Refused(ControlRefusal)`. Reply tags 12 and 15 and
mount phase 6 are retired. A stale reply using them fails decoding. See
[`reply.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/reply.rs),
[`request.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/request.rs).

| Value | Shape | Source |
| --- | --- | --- |
| `WorkspaceToken` | `WorkspaceId` + daemon-local `namespace`; a stale token is refused, never redirected | [`request.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/request.rs) |
| `ControlRefusal` | `ControlCode` (`Busy`, `HeadMoved`, `Missing`, `Capacity`, `Invalid`, `Failed`, `Unknown`), phase, `moved`, `published`, detail. The code decides; detail is never parsed | [`request.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/request.rs) |
| `WorkspaceStatus` | token, last acknowledged binding, `Activity` (`Idle`, `Committing`, `Closing`, `Uncertain`, `LocalFailure`, `Attaching`), epoch, `published`, `LocalObservation`, `local_failure`, `broken` (the cause, when the Workspace is broken), `MountStatus` | [`request.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/request.rs) |
| `MountStatus`, `ReadyMount`, `MountReceipt` | `MountPhase` 1–3 and 7 (`Unattached`, `Attaching`, `Ready`, `Unmounting`). Legacy tag 5 also reads as Unmounting. The detached bit records confirmed detach; mount directory at most `MOUNT_DIRECTORY_LIMIT` 1 024 bytes; negotiated kernel facts | [`mount.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/mount.rs) |
| `ForceUnmounted` | `ForcedFacts { abort, detach, commit, fenced }`, `MountWork`, `ForcedCleanup` (`Held`, `Queued`, `Gone`, `Unobserved`) | [`forced.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/forced.rs) |
| `ConflictReport`, `MergedCommit` | Text fields carry up to `TEXT_FIELD_LIMIT` (4,096 bytes). The conflict report always fits one control record: it keeps the leading conflicts whose headers fit, then each one's leading hunks, whole, while they fit beside the headers still to come. It sets `truncated` when conflicts or hunks are omitted or a hunk line is clipped. | [`commit.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/commit.rs) |
| `HelloRequest`, `DaemonStatus` | `expected_instance` (never zero), `wait_for_store`; status = instance, `DaemonPhase` (`InstallPending` 1, `Installing` 2, `Retained` 3, `ControlReady` 4, `Recovery` 5: ready, on the reserved slot), overlay and Store SQLite versions (both required at `ControlReady` and `Recovery`), then one trailing `StoreSession` byte (`Unknown` 0, `NotOpen` 1, `Open` 2, `Quarantined` 3, `Uncertain` 4, `Stale` 5; an answer that ends before it reads `Unknown`, a larger byte is refused; [Daemon](../daemon/README.md#phases-and-hello)) | [`hello.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/hello.rs) |

### SDK values

| Item | Rule | Source |
| --- | --- | --- |
| `SdkValue` | `Null`, `Bool`, `Int`, `Text`, `Bytes`, `List`, `Map` (unique names, in order); depth at most `MAXIMUM_VALUE_DEPTH` 16 | [`sdk.rs`](../../../../engine/crates/layerfs-protocol/src/sdk.rs) |
| `SdkCall`, `SdkRefusal` | method or refusal code at most `MAXIMUM_NAME_BYTES` 64; a refusal is `code` (decides), `message`, `detail` | [`sdk.rs`](../../../../engine/crates/layerfs-protocol/src/sdk.rs) |
| History values | Commits and Layers as lowercase hex of their tagged identity; `commit_value`, `layer_value` shared by the daemon and the internal API | [`sdk.rs`](../../../../engine/crates/layerfs-protocol/src/sdk.rs) |
| Merge diagnostics | conflicts, last-writer-wins decisions and unit reports bounded to a 16 KiB window, with `*_truncated`; omitted detail never changes merge semantics | [`sdk.rs`](../../../../engine/crates/layerfs-protocol/src/sdk.rs) |
| Capacity read model | `CapacityModel { open, limit }` for ordinary connections, answered by `backend.daemon.connection_failures`; a missing field reads as zero so versions can differ | [`capacity.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/capacity.rs) |

### Daemon setup

`DaemonSetup` is a private config record (`LFSD\x09`), never sent on a
channel and never in env or argv.

| Field | Meaning |
| --- | --- |
| `listen` | TCP listen address |
| `private_key`, `control_peer` | Daemon Noise secret; the one authorized controller's public key |
| `route` | `KernelRoute::Fuse`, `Nfs` or `FuseUser` (`fuse-user`, wire byte 2: host mode on Linux, an ordinary user's mounts through `fusermount3`; `command_uid`/`command_gid` must be the daemon's own) |
| `overlay` | Overlay template path; Workspace files go beside it |
| `mounts` | Mount home; each Workspace mount is a new child |
| `command_uid`, `command_gid` | Identity presented as every inode's owner |
| `limits.connections` | Maximum simultaneous ordinary control connections. One additional socket serves installation or recovery |
| `limits.handshake_ms` | I/O wait during authentication and the first record |
| `limits.idle_ttl_ms` | Retained for the `LFSD\x09` layout; unused (no idle eviction) |
| `limits.request_deadline_ms` | Retained for the `LFSD\x09` layout; unused (no request expiry) |
| `limits.cache_bytes`, `namespaces`, `pager_kib` | Shared immutable cache allowance; admitted Workspaces; overlay pager suggestion |
| `limits.serial_low_water` | Unconsumed inode serials below which a create reserves early |
| `store` | `Sqlite { locator, install }` or `Postgres { url, schema, synchronous_commit, authority }` |
| `idle_exit` | `None` (the daemon never ends by itself), or `Some(IdleExit { after_ms, guard })` for host mode: end after `after_ms` with no bound Workspace once the non-blocking `flock` of the launcher's guard file `guard` succeeds ([Daemon](../daemon/README.md#idle-ending)). An optional trailing section: absent, the record has the bytes it had before the field |

`listen` must parse as a socket address; keys, `command_uid` and
`command_gid` must be nonzero (never root); `overlay`, `mounts` and an idle
exit's `guard` must be absolute with no `.` or `..`, at most 4 096 bytes; every limit except
`cache_bytes` and `serial_low_water` must be nonzero, and so must `after_ms`.
`Sqlite { install: None }` waits for the one-time install; `Some(manifest)`
opens the installed Store at startup. A PostgreSQL URL and the cursor key
are redacted from `Debug`. Source:
[`daemon_setup.rs`](../../../../engine/crates/layerfs-protocol/src/provision/daemon_setup.rs),
[`store.rs`](../../../../engine/crates/layerfs-protocol/src/provision/store.rs),
[`daemon_setup.rs`](../../../../engine/crates/layerfs-protocol/src/provision/daemon_setup.rs).

### Provisioning

```text
installer (Project Init)                 daemon (one install per process)
  StoreManifest "LFSI\x01" ----------->  Request: Normal, locator ==
                                          configured path, no daemon_sqlite
                                         Claim: create_new temp, target absent
              <------------- InstallReply::Ready
  file bytes in records -------------->  Transfer: count == manifest.bytes
  INSTALL_FINISH "LFSF\x01" ---------->  Publish: one rename
                                         Open: check initial Branch and root
              <------------- Installed(manifest + daemon_sqlite)
                             or Refused(InstallRefusal)
```

| `StoreManifest` field | Rule | Source |
| --- | --- | --- |
| `provider` | `Sqlite`; `Postgres` has no sealed file and is refused by `check` | [`manifest.rs`](../../../../engine/crates/layerfs-protocol/src/provision/manifest.rs) |
| `locator` | Absolute path in the daemon's filesystem, at most 4 096 bytes, no NUL, no trailing `/` | same |
| `profile` | `StoreProfile::Normal` (wire byte 2, formerly named `Disposable`); the daemon accepts only it. Durable execution is `NOT_RUN — disabled by owner until explicit reauthorization` | [`receive.rs`](../../../../engine/crates/layerfs-daemon/src/install/receive.rs) |
| `binding`, `cursor_key` | Catalog authority: binding 1–128 bytes, nonzero key; only on the authenticated channel | [`manifest.rs`](../../../../engine/crates/layerfs-protocol/src/provision/manifest.rs) |
| `stack`, `branch`, `root` | The Init's LayerStack, first Branch and complete root | same |
| `bytes`, `host_sqlite`, `daemon_sqlite` | Nonzero sealed length; SQLite versions on each side (the daemon's filled only on success) | same |

A refusal carries `InstallPhase` (`Request`, `Claim`, `Transfer`, `Publish`,
`Open`, `Reply`), `RefusalKind` (`Invalid`, `Exists`, `Busy`, `Failed`,
`Unknown`), `claim_acknowledged`, `written`, `published`, an OS code and a
detail of at most 2 048 bytes. Neither is a retry instruction; retained
files are not removed. Source:
[`install.rs`](../../../../engine/crates/layerfs-protocol/src/provision/install.rs),
[`manifest.rs`](../../../../engine/crates/layerfs-protocol/src/provision/manifest.rs).

### Process identity

| Item | Rule | Source |
| --- | --- | --- |
| `LocalProcess` | `observe` reads pid, kernel start time and boot once; `alive` needs all three to match and the process not a zombie; `gone` is true only on proof (another boot, no process under the id, or another start or an ended one; a start of 0 is unknown, so only absence or an end proves it); `signal` sends once, only to an observed live process, never to one recorded without a boot | [`process/identity.rs`](../../../../engine/crates/layerfs-os/src/process/identity.rs) |
| Linux | `/proc/<pid>/stat`, `/proc/sys/kernel/random/boot_id`, the `/proc` table | [`process/linux.rs`](../../../../engine/crates/layerfs-os/src/process/linux.rs) |
| macOS | `proc_pidinfo` and `proc_listallpids` (not `ps`, which Seatbelt may refuse); `kern.bootsessionuuid`, else `kern.boottime`, read with `sysctlbyname` (no `sysctl` process is started); `kern.boottime` moves when the clock is set, so `boots_comparable` compares only two `kern.bootsessionuuid` ids and a boot time never proves another boot. One of the crate's two `unsafe` files | [`process/darwin.rs`](../../../../engine/crates/layerfs-os/src/process/darwin.rs), [`lib.rs`](../../../../engine/crates/layerfs-os/src/lib.rs) |
| `close_inherited` | marks every descriptor above stderr close-on-exec in a spawned child between fork and exec (Linux `close_range(3, ~0, CLOSE_RANGE_CLOEXEC)`, else `fcntl` over the descriptors `/proc/self/fd` or `/dev/fd` listed before the fork), so a long-lived host worker keeps no pipe its starter was given (#833). The crate's other `unsafe` file | [`process/inherit.rs`](../../../../engine/crates/layerfs-os/src/process/inherit.rs) |

It lives here so `layerfs-home` and the Sandbox driver share it without
either reaching the other.

## Invariants

| Rule | Enforced by |
| --- | --- |
| No data service: the wire carries control, SDK values and the one install stream, never a Save or object upload | [`request.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/request.rs), [`initial_record.rs`](../../../../engine/crates/layerfs-protocol/src/initial_record.rs) |
| One attempt: any failed send or receive quarantines both directions; later calls are `Quarantined`. No retry, reconnect or replay | [`duplex/channel.rs`](../../../../engine/crates/layerfs-protocol/src/duplex/channel.rs), [`duplex/error.rs`](../../../../engine/crates/layerfs-protocol/src/duplex/error.rs) |
| A too-large record is `RecordLimit` with nothing sent and no nonce used | [`duplex/channel.rs`](../../../../engine/crates/layerfs-protocol/src/duplex/channel.rs) |
| The capacity notice admits nothing: it precedes the handshake, carries no secret, and every operation still needs authentication | [`duplex/admission.rs`](../../../../engine/crates/layerfs-protocol/src/duplex/admission.rs) |
| Exactly one decoder per record; unknown magic, tag, boolean or trailing byte is refused | [`wire.rs`](../../../../engine/crates/layerfs-protocol/src/wire.rs), [`request.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/request.rs) |
| At most one observation layer; it may not wrap `Hello`, `EndSession` or another observation; a zero scope is invalid | [`request.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/request.rs) |
| A call id is nonzero and is echoed by its answer; a lost answer does not undo the effect | [`request.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/request.rs), [`request.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/request.rs) |
| Secrets stay out of `Debug`: daemon private key, cursor key, PostgreSQL URL | [`daemon_setup.rs`](../../../../engine/crates/layerfs-protocol/src/provision/daemon_setup.rs), [`store.rs`](../../../../engine/crates/layerfs-protocol/src/provision/store.rs), [`manifest.rs`](../../../../engine/crates/layerfs-protocol/src/provision/manifest.rs) |

### Windows attachment records

The standalone [Windows CLI](../../../../api/crates/layerfs-cli/src/run.rs)
owns its standard streams. Just before a local mount it calls the
[stream boundary](../../../../engine/crates/layerfs-os/src/process/windows_stdio.rs).
It clears only `HANDLE_FLAG_INHERIT` with [SetHandleInformation](https://learn.microsoft.com/en-us/windows/win32/api/handleapi/nf-handleapi-sethandleinformation)
on the CLI's existing standard handles. The service gets its own startup
pipes. This lets a parent observe CLI exit and the end of both output
streams while the Workspace remains live. A failure stops the launch.
An unavailable standalone unmount uses the same boundary only when it
has released its own lost registration and is about to pass a protected
grant to a [late observer](../kernel-routes/nfs.md#after-loss-of-a-windows-unc-daemon).
If isolation fails, the observer stays off. The release stands and the
unmount remains unconfirmed. A normal unmount never calls this boundary.
This changes no parent handles and does not cover other inheritable
handles. SDK hosts control their own inheritance. An external controller
also owns its own service startup.

The [credential boundary](../../../../engine/crates/layerfs-os/src/windows_credential.rs)
uses [CryptProtectData](https://learn.microsoft.com/en-us/windows/win32/api/dpapi/nf-dpapi-cryptprotectdata)
and [CryptUnprotectData](https://learn.microsoft.com/en-us/windows/win32/api/dpapi/nf-dpapi-cryptunprotectdata)
for the current user with UI disabled. It releases each returned buffer
with [LocalFree](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-localfree).
This protects the [local controller records](../../control/home/README.md#native-windows-cli-controller-records)
at rest. The normal private control protocol still authenticates the
daemon instance and checks the installed build. Credential protection
does not isolate another process running as the same trusted user.

The [Windows Shell owner](../../api/front-ends/README.md#windows-shell-view)
uses [process observation](../../../../engine/crates/layerfs-os/src/process/wait.rs)
for child exit. A completed observation wins over the deadline. An error
stops the wait immediately. The controller retains the original process
handle and decides how to close it. Waiting never submits a file operation.

The Windows controller uses numeric IPv4 loopback addresses. The [bounded
resolver](../../../../engine/crates/layerfs-os/src/network.rs) accepts an
IP literal before the deadline. It reports Unsupported for a host name
on Windows. Its resolver child and pipe reader are Unix-only.

[OS drive lookup](../../../../engine/crates/layerfs-os/src/windows_drive.rs)
uses one read-only QueryDosDeviceW call for a selected uppercase letter D
through Z. Only an explicit missing device means the slot is vacant. Only
the first returned name describes the current mapping. The raw target stays
private to the controller and can contain an export capability. The query
cannot reserve a slot or pin it across a later filesystem operation.

For an existing DOS alias, the rename controller admits only the exact
offered root with at most one final separator. A writable offer for
`\??\UNC\<host>\layerfs\<private>` requires all three components.
An alias to the listed parent alone cannot select a Workspace. After the
controller opens the source by UNC and checks the live attachment, it
queries the same letter again and compares the original target including
its spelling. An unknown or changed target prevents the rename. This
check cannot detect a transient change between observations. The caller
holds the letter exclusively and no file is opened through the alias.

The Windows daemon reuses the authenticated duplex channel. Both the
attachment request and reply use outer tag `0xe0` on Windows. Its diagnostic
operation code is also `0xe0`. This keeps request 26 and reply 25 free for
the upstream Commit attempt and unmount result. Earlier Windows builds
used those two tags for attachments. Use matching builds throughout the
lifetime of a binding. An unknown tag fails decoding without another send.

The [private attachment record](../../../../engine/crates/layerfs-protocol/src/daemon/windows_nfs.rs)
carries a Workspace token and an explicit access mode or a nonzero mount
number to finish. Discover and Detached also carry the same uppercase
drive slot. The codec rejects other slots, unknown stages and incomplete
frames. The initial offer and a matching ForRename reply (step 11)
carry the loopback TCP port and a private path. Reply tag 12 carries the
41 bytes of `/layerfs/<private>` for a writable UNC. The final component
is 32 lowercase hexadecimal digits. Read-only UNC (7), earlier writable
UNC (8), direct and drive records keep their 33-byte single-component
paths. Unknown reply tags fail decoding. Deploy the controller and service
together. Debug formatting omits the path. Status and ObserveUnc omit the endpoint.
The controller checks the token, mount, UNC mode and writable access.

Windows request `0xe1` carries the shared Commit settings, exact mount
number and a counted list of private relative file names. Its reply uses
the ordinary Commit result. Windows request `0xe2` prefixes the same
body with the 16-byte publication attempt. After export closure,
Commit uses the shared control records. Attachment step 9 drains a
specific UNC export. Step 12 releases only that closed generation.
A mismatched generation on either operation returns `InvalidInput`.
One request owns one answer. The [codec](../../../../engine/crates/layerfs-protocol/src/daemon/windows_nfs.rs)
rejects a forced request, zero identity, empty list or invalid framing.
Debug output omits the names. No earlier record authorizes a live Commit.

The [Windows file operations](../../../../engine/crates/layerfs-os/src/windows_nfs.rs)
validate components and pin parents without delete sharing. They reject
reparse points. For [live Commit](../../api/sdk/windows-nfs.md#commit-on-a-live-writable-export)
the service opens each existing file for writing with read sharing only.
It calls `File::sync_all` on each Windows NFS file while holding all listed
opens, then releases the handles. A failed open or sync stops preparation.
The controller keeps applications paused separately. A server-side overlay database never receives this call.

[The audited rename operation](../../../../engine/crates/layerfs-os/src/windows_rename.rs)
opens a synchronous file or directory on that exact share under the current
user. It holds every parent below the share, including the private
directory of a writable offer, rejects reparse points and rechecks
the attachment before using NtSetInformationFile with FileRenameInformation
once. The counted destination is one ASCII name. RootDirectory and the
replace flags are zero. The [controller](../../control/sandboxes/daemon-channel-and-exec.md)
checks any destination parent before opening the source. No destination
path or caller-supplied handle reaches the native rename. It never
substitutes a copy or an unlink.
The NFS server also enforces [no replacement](../kernel-routes/nfs.md#windows-tcp-export).

Setup, controller and client require a trusted local environment.
This stage makes no isolation claim
against other host accounts. Existing Unix records retain their encodings.

The NFS export name and Commit attempt identifier each use 16 bytes
from [the OS random source](../../shared-parts.md#operating-system-randomness).
Failure ends the operation before the identifier is used. The duplex
protocol no longer supplies a Windows-specific nonce helper.

## Windows Store queries and locks

[Native Store admission](../../../../engine/crates/layerfs-os/src/windows_store.rs)
is independent of the drive query and rename helpers.
[The audited ABI](../../../../engine/crates/layerfs-os/src/windows_store/native.rs)
checks the drive type before walking a path. It opens each component
without following a reparse point. Read data or directory list access
makes the [deny-delete sharing rule](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-createfilew)
effective. It requires a normalized local volume GUID path with the
original suffix, NTFS and single-link file identities.

The read-only [Init adapter](../../../../engine/crates/layerfs-os/src/windows_store/import.rs)
uses the same handle queries on the Store drive. It keeps ancestor
directories open during each read and admits file handles for read
sharing only. It neither requires source files to be private Store
records nor changes their permissions.

[Workspace retirement](../../../../engine/crates/layerfs-os/src/windows_store/workspace.rs)
checks a fresh positive numeric namespace name under a private local
directory. The original handle prevents identity reuse across SQLite
close. On terminal retirement, recheck the directory and original, then
open the named file without sharing or reparse traversal. Validate its
private access, volume, file index and single link on that same handle
before one `SetFileInformationByHandle(FileDispositionInfo)`. Close the
handles and require file-not-found at the still-pinned parent. No other
disposition class, path removal, ACL change or retry is allowed.

The standalone NFS controller uses the same checks on an empty
`runtime.guard`. The foreground service holds a reader for its entire
lifetime. After loss, [`Record::exclusive_guard`](../../../../engine/crates/layerfs-os/src/windows_store.rs)
requires a read handle with no sharing and checks the file identity,
single link, empty length and permissions on that handle. It keeps the
handle open across [registration settlement](../store/sqlite.md#lost-windows-mount-registrations).
The caller cannot infer loss from a missing file, a sharing violation,
a timeout or an absent drive.

A [descriptor check](../../../../engine/crates/layerfs-os/src/windows_store/security.rs)
reads the file's owner and DACL and the current process's TokenUser.
It parses offsets within copied buffers and rejects ACL forms outside
the documented subset. It has no interface for changing access controls,
opening another process or obtaining a privileged token.

The [SQLite writer](../store/sqlite.md#native-windows-store-admission)
uses [LockFileEx](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-lockfileex)
and [UnlockFileEx](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-unlockfileex)
on one byte at offset 2^60. That lies beyond
[SQLite's maximum database](https://www.sqlite.org/fileformat2.html)
and its lock-byte page. The handle is synchronous and each contender
opens it independently. After admission the writer owns that file handle
and the pinned parent directory chain. It releases the lock on the same
handle and returns the guard for quarantine if release fails. The writer
can discard the admission path and file ID. The lock does not extend the
file. A non-cooperating application can bypass it.

## Limits and failures

| Limit or failure | Value or error | Source |
| --- | --- | --- |
| Plaintext per record | 65 519 bytes (`u16::MAX − 16`) | [`duplex/profile.rs`](../../../../engine/crates/layerfs-protocol/src/duplex/profile.rs) |
| Handshake message | 256-byte buffers | [`duplex/handshake.rs`](../../../../engine/crates/layerfs-protocol/src/duplex/handshake.rs) |
| Channel errors | `Io`, `Noise`, `Invalid`, `RecordLimit`, `NonceExhausted`, `Admission(notice)`, `Quarantined`, `CloseFailed` | [`duplex/error.rs`](../../../../engine/crates/layerfs-protocol/src/duplex/error.rs) |
| Invalid record | `ControlError(<field>)`; failure before send has no remote effect | [`install.rs`](../../../../engine/crates/layerfs-protocol/src/provision/install.rs) |
| Named-mount names | each up to 65 535 bytes, sent as given; the daemon refuses invalid names | [`request.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/request.rs) |
| Resolver | `TimedOut` at the deadline; `NotFound` with no address; `Unsupported` off macOS/Linux | [`network.rs`](../../../../engine/crates/layerfs-os/src/network.rs) |

## Demonstration

| Test or example | Command | Platform | Shows |
| --- | --- | --- | --- |
| [`windows_wait.rs`](../../../../engine/crates/layerfs-os/tests/windows_wait.rs) | `cargo +1.85.1 test --locked -p layerfs-os --test windows_wait` | Windows | Final observation, error propagation and an expired deadline |
| [`duplex.rs`](../../../../engine/crates/layerfs-protocol/tests/wire/duplex.rs) | `cargo +1.85.1 test --locked -p layerfs-protocol --test wire duplex` | Any (loopback TCP; ARMv8 AEAD flags on aarch64) | Records beyond one window with fixed buffers, wrong peer refused, corrupted records quarantine, EOF and fence outcomes |
| [`admission.rs`](../../../../engine/crates/layerfs-protocol/tests/wire/admission.rs) | `cargo +1.85.1 test --locked -p layerfs-protocol --test wire admission` | Any | The 24-byte notice round-trips; any other record is never a notice |
| [`control_records.rs`](../../../../engine/crates/layerfs-protocol/tests/wire/control_records.rs) | `cargo +1.85.1 test --locked -p layerfs-protocol --test wire control_records` | Any | Records keep exact identities and failure knowledge |
| [`observed_records.rs`](../../../../engine/crates/layerfs-protocol/tests/wire/observed_records.rs) | `cargo +1.85.1 test --locked -p layerfs-protocol --test wire observed_records` | Any | Observation wrappers keep old bytes and refuse nesting |
| [`network_deadline.rs`](../../../../engine/crates/layerfs-os/tests/facts/network_deadline.rs) | `cargo +1.85.1 test --locked -p layerfs-os --test facts network_deadline` | macOS, Linux | System resolver use and an expired budget with no resolver thread |
| [`process_identity.rs`](../../../../engine/crates/layerfs-os/tests/facts/process_identity.rs) | `cargo +1.85.1 test --locked -p layerfs-os --test facts process_identity` | macOS, Linux | Start time and boot distinguish processes; a record without a boot is never signalled |
