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
   "LFSC\x05" Call { id, Request }  --> Answer { id, Reply }  "LFSA\x06"
   "LFSI\x01" StoreManifest         --> InstallReply           "LFSR\x01"
              file bytes ... "LFSF\x01" INSTALL_FINISH

 out of band: protected config file  "LFSD\x0a" DaemonSetup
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
Call   = "LFSC\x05" | id u64 BE (nonzero) | [12|21, scope[32]] | tag | fields
Answer = "LFSA\x06" | id u64 BE           | reply kind          | fields
```

The request and answer versions both moved from `LFSC\x04` / `LFSA\x05`
for the Commit diagnostic totals (#1930). A request version change is needed
even though only replies gained fields, so both directions stop at Hello
before any Commit can run. Setup stays at `LFSD\x0a`. The unified
Mount, Commit, Status, Committed and Unmounted records still reject
retired tags. There is no compatibility period. A first record that is a control call of another
version (`LFSC` with another version byte) is answered, before the
connection closes, `Refused { Failed, phase: "hello:version" }` in this
build's form (`version_refusal`). When reopening a Sandbox, the previous
client rejects the `LFSA\x06` magic and reports `Failed` with
`layerfs home doctor` as the fix. It would treat EOF as a busy daemon
and a `Failed` reply encoded in its own format as a temporary refusal.
The current client also reports an unreadable Hello or premature EOF
before sending the requested operation
([`hello.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/hello.rs),
[`pool.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/channel/pool.rs) `hello_failed`).

| Tag | `Request` | Daemon answer on success |
| --- | --- | --- |
| 33 | `Mount { workspace, target, place, options }`, `options` = `{ writeback, name, target, allow_other }`: combined single-request bind + kernel attach (issue #546); `target` is `BindTarget::Id(branch)` (kind 1) or `BindTarget::Named { project, branch }` (kind 2); `place` is one flags byte and the names it marks; attach flags byte carries `writeback` (bit 0), `name` (bit 1), `options.target` (bit 2), and `allow_other` (bit 3). Options the daemon cannot serve are refused before the bind; a failed attach rolls it back inside the daemon | `Mounted { token, binding, ready }` (reply tag 30; `ready` is `None` when the daemon runs without a kernel route); a named bind may answer `SdkRefused` `NoSuchProject` / `NoSuchBranch`, and an unsupported `writeback` or `allow_other` answers `SdkRefused` `Unsupported` |
| 1, 9, 31 | Retired (`Bind`-only `Mount`, separate `Attach`, and `ReleaseUnattached`; replaced by combined tag 33 in #546) | Reply tags 1 (`Bound`) and 10 (`Ready`) are retired too; never reuse. The daemon record's `mount_protocol: 2` describes Mount only. A mismatch prevents sending Mount. Existing Workspaces remain usable only with a compatible control protocol. A control version mismatch stops every exchange at Hello, including Commit and unmount, even if the Mount versions match |
| 2 | `Commit(CommitControl, Option<CommitAttempt>)`: one presence byte, the 16-byte caller attempt when present, then the control | `Committed { outcome, merged, folded }` or `Conflict`. The caller never resends a Commit without its attempt. |
| 3 | `Status(token)` | `Status(WorkspaceStatus)` |
| 10 | Retired `Locate` | Reply tag 11 (`Located`) is retired too. Reject both tags. |
| 19 | `Drain(token)` | `Drained(token)` |
| 30 | `RevokeForUnmount(token)` | `Revoked(token, ticket)` |
| 29 | `DetachRevoked(token, ticket)` | `ForceUnmounted` for a mount, `UnmountPending` (28) for deferred logical cleanup |
| 31 | Retired `ReleaseUnattached` (rolled back inside daemon during tag 33 `Mount`) | Rejected as unknown |
| 32 | `ResumeRelease(token)` | The retained detach receipt for the same generation |
| 4, 11, 27 | Retired teardown requests | Reject these tags. Reply tag 4 still means `Unmounted`. |
| 7 | `Hello(HelloRequest)` | `Hello(DaemonStatus)` |
| 8 | `EndSession` | `SessionEnded` |
| 20 | `Sdk(SdkCall { method, args })` | `Sdk(value)` or `SdkRefused` |
| 12 / 21 | `Observed { scope, request, traced }` | the inner reply; traced (21) wraps it in `Observed { reply, telemetry }` |
| 5, 6, 14 | retired (`Fork`, `History`, `Branches`; removed 2026-12-28) | refused as unknown; their reply kinds 5, 6 and 17 are retired too; never reuse either |
| 15 to 18, 22 to 26 | retired (`MountNamed`, `MountPlaced`, `MountNamedPlaced`, `AttachNamed`, `AttachWith` kinds, `CommitAttempt`; folded into 1, 9 and 2 by #469) | refused as unknown; never reuse |

Any operation can answer `Refused(ControlRefusal)`. Reply tags 12 and 15,
13 (Status with a mount block), 18, 26 and 27 (the merged and folded
Commit replies) and 25 (`UnmountedWithCommit`), the last ones folded into
tags 3, 2 and 4 by #469, and the mount phase tags 2 to 7 (the byte is now
the `mounted` boolean) are retired. A stale reply using them fails
decoding. `ForcedCleanup` has no gap since #469: the value of the retired
`Queued` now names `Gone`, which only a peer of this version reads. See
[`reply.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/reply.rs),
[`request.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/request.rs).

| Value | Shape | Source |
| --- | --- | --- |
| `WorkspaceToken` | `WorkspaceId` + daemon-local `namespace`; a stale token is refused, never redirected | [`request.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/request.rs) |
| `ControlRefusal` | `ControlCode` (`Busy`, `HeadMoved`, `Missing`, `Capacity`, `Invalid`, `Failed`, `Unknown`), phase, `moved`, `published`, detail. The code decides; detail is never parsed | [`request.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/request.rs) |
| `WorkspaceStatus` | token, last acknowledged binding, `Activity` (`Idle`, `Committing`, `Closing`, `Uncertain`, `LocalFailure`, `Attaching`), `published`, `LocalObservation` (`base_root`, `dirty_inodes`, `dirty_directory_entries`; absent when the engine refused the observation), `broken` (the cause, when the Workspace is broken), then one optional `MountStatus` block | [`request.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/request.rs) |
| `MountStatus`, `ReadyMount`, `MountReceipt` | `mounted` reports a ready FUSE session still held in the registry or an NFS export before shutdown. FUSE clears it while attempting detach and restores it on confirmed refusal. NFS keeps it set during the client helper call. `ready` and `detached` are absent and false both while unattached and during an Attach, which only `Activity` (`Attaching`) tells apart. The retired phase tags 2 to 7 fail decoding as a boolean. The detached bit records confirmed detach; mount directory at most `MOUNT_DIRECTORY_LIMIT` 1 024 bytes; the receipt names its `KernelRoute` (`Fuse` 0, `Nfs` 1, `FuseUser` 2; `holds_writes` is writeback or `Nfs`), then the negotiated kernel facts (all zero but the window on NFS) | [`mount.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/mount.rs) |
| `ForceUnmounted` | one flat record: token, `abort`, `commit` (`CommitKnowledge`), `ForcedCleanup` (`Held` 1, `Gone` 2, `Unobserved` 3, renumbered by #469). The teardown's counters are not here: a FUSE observation carries them in sections 24 (receive loops), 25 (requests), 26 (opcodes) and 27 (abort); for an NFS Workspace those sections are `unavailable` | [`forced.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/forced.rs) |
| `ConflictReport`, `MergedCommit` | `MergedCommit` holds the merge decisions only (`from`, `head`, `lww`, `lww_count`); its publication is the `Committed` reply's `outcome`. Text fields carry up to `TEXT_FIELD_LIMIT` (4,096 bytes). The conflict report always fits one control record: it keeps the leading conflicts whose headers fit, then each one's leading hunks, whole, while they fit beside the headers still to come. It sets `truncated` when conflicts or hunks are omitted or a path or hunk line is clipped. The merged record ends with the original decision count. The conflict record ends with the original distinct path count and the number of paths given markers by this attempt (zero for remaining markers). These unsigned 64-bit big-endian totals use reserved trailer space. The decoder reads only the bounded lists and checks the totals without allocating from them. | [`commit.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/commit.rs) |
| `HelloRequest`, `DaemonStatus` | `expected_instance` (never zero), `wait_for_store`; status = instance, `DaemonPhase` (`InstallPending` 1, `Installing` 2, `Retained` 3, `ControlReady` 4, `Recovery` 5: ready, on the reserved slot), then one `StoreSession` byte (`Unknown` 0, `NotOpen` 1, `Open` 2, `Quarantined` 3, `Uncertain` 4, `Stale` 5; only the byte 0 reads `Unknown`, and an answer without the byte or with a larger one is refused; [Daemon](../daemon/README.md#phases-and-hello)), then the `build` it runs, which the answer must carry | [`hello.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/hello.rs) |

### SDK values

| Item | Rule | Source |
| --- | --- | --- |
| `SdkValue` | `Null`, `Bool`, `Int`, `Text`, `Bytes`, `List`, `Map` (unique names, in order); depth at most `MAXIMUM_VALUE_DEPTH` 16 | [`sdk.rs`](../../../../engine/crates/layerfs-protocol/src/sdk.rs) |
| `SdkCall`, `SdkRefusal` | method or refusal code at most `MAXIMUM_NAME_BYTES` 64; a refusal is `code` (decides), `message`, `detail` | [`sdk.rs`](../../../../engine/crates/layerfs-protocol/src/sdk.rs) |
| History values | Commits and Layers as lowercase hex of their tagged identity; `commit_value`, `layer_value` shared by the daemon and the internal API | [`sdk.rs`](../../../../engine/crates/layerfs-protocol/src/sdk.rs) |
| Merge diagnostics | conflicts, last-writer-wins decisions and unit reports bounded to a 16 KiB window, with `*_truncated`; omitted detail never changes merge semantics | [`sdk.rs`](../../../../engine/crates/layerfs-protocol/src/sdk.rs) |
| Capacity read model | `CapacityModel { open, limit }` for ordinary connections, answered by `backend.daemon.connection_failures`; a missing field reads as zero so versions can differ | [`capacity.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/capacity.rs) |

### Daemon setup

`DaemonSetup` is a private config record (`LFSD\x0a`), never sent on a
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
| [`duplex.rs`](../../../../engine/crates/layerfs-protocol/tests/wire/duplex.rs) | `cargo +1.85.1 test --locked -p layerfs-protocol --test wire duplex` | Any (loopback TCP; ARMv8 AEAD flags on aarch64) | Records beyond one window with fixed buffers, wrong peer refused, corrupted records quarantine, EOF and fence outcomes |
| [`admission.rs`](../../../../engine/crates/layerfs-protocol/tests/wire/admission.rs) | `cargo +1.85.1 test --locked -p layerfs-protocol --test wire admission` | Any | The 24-byte notice round-trips; any other record is never a notice |
| [`control_records.rs`](../../../../engine/crates/layerfs-protocol/tests/wire/control_records.rs) | `cargo +1.85.1 test --locked -p layerfs-protocol --test wire control_records` | Any | Records keep exact identities and failure knowledge |
| [`observed_records.rs`](../../../../engine/crates/layerfs-protocol/tests/wire/observed_records.rs) | `cargo +1.85.1 test --locked -p layerfs-protocol --test wire observed_records` | Any | Observation wrappers keep old bytes and refuse nesting |
| [`network_deadline.rs`](../../../../engine/crates/layerfs-os/tests/facts/network_deadline.rs) | `cargo +1.85.1 test --locked -p layerfs-os --test facts network_deadline` | macOS, Linux | System resolver use and an expired budget with no resolver thread |
| [`process_identity.rs`](../../../../engine/crates/layerfs-os/tests/facts/process_identity.rs) | `cargo +1.85.1 test --locked -p layerfs-os --test facts process_identity` | macOS, Linux | Start time and boot distinguish processes; a record without a boot is never signalled |
