# RFC: Native Windows NFS Workspaces

> **Status:** Proposal for review; no target release selected. Not a released product contract.

## Decision requested

Integrate NFSv3 into the **native Windows LayerFS daemon** to provide read-write
Workspaces over an existing SQLite Store and stored Branch on local NTFS. A
user edits through the Windows client, explicitly Commits through the existing
Workspace control path, and continues using the same Workspace. Keep a read-only
mode for browsing and diagnostics; it is a milestone, not the final boundary.

The daemon is required. Omitting it in a feasibility exercise was a test shortcut,
not a proposed product architecture. This RFC introduces neither a standalone
export product nor a parallel Workspace control protocol.

Approve the lifecycle and qualification requirements below before choosing
command syntax or enabling a supported Windows route. This is not a proposal
to publish file writes directly into a Branch or build a second NFS engine.

## Existing capability and missing proof

The [current NFS route](../../architecture/engine/kernel-routes/nfs.md) already
serves writable macOS Workspaces through the engine mount ports; it also
supports read-only policy. The [Workspace](../../architecture/engine/workspace/README.md)
and [Commit](../../architecture/engine/commit/README.md) supply the mutable view,
frontier, publication and base installation. Reuse those boundaries.

The [Windows observations](evidence.md) establish an independent byte read and
a user-visible mount on one machine. They do **not** qualify file mutation,
client-cache draining, Commit, post-install visibility or dirty shutdown on
Windows. The proposal targets that missing end-to-end workflow.

The [Windows WSL2 guide](../../install/windows-wsl2.md),
[machine support table](../../../control/SUPPORT.json) and existing Unix routes
remain authoritative until an implementation is accepted and qualified.

## Scope

| Area | Proposed boundary |
| --- | --- |
| Unit | The native Windows LayerFS daemon owns each Workspace, NFS export, Store connection and mount registration. First qualification covers one independently bound Workspace; this imposes no daemon-wide Workspace cap or bulk tree materialization. |
| Modes | Explicit read-write or read-only NFS client admission; report the selected mode at readiness and never silently permit client writes in read-only mode. This policy does not freeze the Workspace, change Store custody or revoke authorized daemon control. |
| Writes | NFS mutations publish only into that Workspace. Another Workspace sees them only after successful LayerFS publication. Unsupported operations stay explicitly unsupported. |
| Commit | An operator-controlled local operation uses the existing engine Commit path. No automatic Commit on NFS flush, application close, drive unmount or process exit. |
| Control | Reuse daemon-authorized Workspace status, Commit and unmount calls, including explicit discard. Adapt native startup, records, routing and transport; do not create a second control plane or expose publication through NFS. Exact Windows command syntax needs an implementation, not an invented recipe here. |
| Network | IPv4 loopback TCP data; optional daemon-owned TCP+UDP port 111 discovery. No LAN, UDP NFS or system RPC registration. |
| Storage | Existing private local NTFS SQLite Store, one Windows kernel, Normal profile; separate disposable Workspace backing. |

Native daemon bootstrap and the minimal control/API/record routing needed to
reach it are in scope, not optional future work. General native Windows machine,
worker or Sandbox feature parity is not implied. Do not add PostgreSQL, network
or cross-kernel SQLite access, NFSv4, Network Lock Manager, Kerberos or POSIX
compatibility claims as incidental work. Writable files do not establish network
file-lock semantics.

## Intended operator workflow

1. Use the Workspace call path to select the existing Store and Branch through
   owner-controlled records, choose the mode, and admit private scratch. Do not accept Store authority
   or a database path from an NFS request.
2. Start or reach the native daemon; bind the Workspace, protect its base
   through the mount registration, and start the requested listeners. Publish
   readiness only when the complete requested route is usable.
3. Mount with the installed Windows Client for NFS in the ordinary session
   used by Explorer. LayerFS need not install the feature or issue the mount.
4. Read and edit files. Successful changes are in the live Workspace, not
   automatically in the Branch. Read-only mode refuses changing procedures.
5. In read-write mode, request status and explicitly Commit. Prepare the client
   and export for capture, report the actual outcome, and install the new base
   while retaining later mutations under the shared Commit contract. Keep the
   same export usable.
6. Request normal Workspace unmount through the daemon after qualified client
   preparation/detach. Dirty or uncertain state remains owned on refusal. Use
   the existing explicit discard choice only to abandon changes. A control
   caller ending, being cancelled or losing stdin does not unmount its Workspace.

A Branch head advanced elsewhere does not silently replace the live view.
In either NFS mode, an authorized Workspace Commit follows existing merge and
install rules; read-only client admission does not revoke that control or promise
a frozen snapshot. The detailed operation and failure contract is in
[Workspace contract](workspace.md).

## Integrate the native daemon; reuse the data path

```text
Windows application -> Windows Client for NFS
    -> NFSv3 in the native LayerFS daemon -> mount ports -> Workspace overlay

existing Workspace calls -> daemon control handlers -> engine Commit
    -> Store history publication -> base install, retaining later mutations
```

Reuse the existing NFS decoder, mutation handling, mount services and daemon
composition of bind, status, Commit and teardown. Port the required daemon
hosting, authorized control transport and routing while preserving the layer
boundaries. The daemon opens the Store directly under its normal custody; do
not insert a new host-mediated Store service, standalone exporter or direct
SQLite publication shortcut. Diagnostic foreground execution of the daemon
does not change this ownership model.

**Three different meanings of success must stay separate:** an NFS WRITE
publishes a mutation into the Workspace; protocol NFS COMMIT is not LayerFS
Commit; LayerFS Commit publishes a captured frontier to history. None grants
an additional disk or power-loss guarantee.

**Windows needs a qualified client boundary.** The existing Unix route has
client-flush and post-install refresh integration. Do not assume those native
hooks work on Windows. Define and test a Windows preparation mechanism before
claiming that an application save is included in the Commit. Also qualify
visibility after an installed or merged base changes. If only detached-client
Commit can be proved initially, label that preview restriction explicitly; it
does not qualify the intended same-mount workflow.

Native adaptation also includes existing OS assumptions, not just flush hooks.
The current [refresh path](../../../engine/crates/layerfs-nfs/src/server.rs)
uses a Unix path conversion, and [Commit attempt identity](../../../engine/crates/layerfs-store-service/src/workspace/commit/run.rs)
reads a Unix platform source. Preserve the existing pre-publication failure
contract when adapting these facilities. A reusable engine is not yet a
Windows-ready binary.

## Safety and failure requirements

**Store custody stays writable internally.** Both export modes need the existing
Branch-scoped mount registration, not a separate permanent root-pin service.
Preserve [Normal/WAL and the writer lane](../../architecture/engine/store/sqlite.md);
refuse an unexpectedly read-only SQLite handle instead of skipping GC
protection. NTFS admission must preserve the [one-kernel rule](../../../AGENTS.md#where-calls-run),
private ownership, path and sidecar identity, and coordinated writers. Review
all newly admitted entry points and any new native unsafe boundary separately.

**Private control does not authenticate NFS data.** The proposed anonymous or
AUTH_SYS data route has no Windows account authentication or encryption. Other
local processes can reach loopback. Keep export paths and handles confidential,
but do not present their secrecy as a per-account access check. The initial
trust model is a host whose local processes are trusted with the exported
Workspace; release to a hostile multi-user environment requires stronger data
admission and separate approval. Authorizing Commit alone is insufficient.

**Workspace unmount is not discard.** Qualify client quiescence/flush/detach,
request admission/draining and final dirty state while the export can receive
the required writes. The current dirty probe is only a pre-admission observation,
not a race-free fence: a later write can be lost at terminal close. Windows
qualification must prove the stronger boundary, not relabel that probe. A
refused dirty/Busy unmount retains ownership and a usable daemon control path;
pending merges and publication/install custody also remain significant. Failed
or uncertain Commit triggers no automatic replay or guessed cleanup. Preserve
the existing publication, installation and custody distinctions.

**Disposable is not resumable.** Abrupt daemon termination can lose uncommitted
Workspace state. Do not promise recovery or synchronization of its disposable
backing. A published Branch and an unknown publication outcome have different
custody from that scratch. Retain root protection when safe owner death cannot
be proved; PID disappearance or elapsed time is not a cleanup protocol. Require
a declared abrupt-exit behavior before a preview, not a fabricated durability
or automatic-recovery promise. Caller cancellation/EOF or NFS disconnect sends
no implicit Commit/discard. This is per-Workspace lifecycle integration, not a
daemon-wide graceful drain or an executor supervisor.

## Optional discovery and client compatibility

For the built-in client, propose an explicit opt-in Portmapper v2 subset on
both `127.0.0.1:111` transports. Answer NULL, GETPORT and DUMP with protocol
mappings, not export names; advertise MOUNT v3 and NFSv3 over TCP. No SET,
UNSET or CALLIT. Fail startup if either requested socket conflicts; never take
over a service or silently change mode. Direct TCP remains usable without it.

The wire references are [NFSv3/MOUNT](https://www.rfc-editor.org/rfc/rfc1813.html),
[Portmapper v2, §3](https://www.rfc-editor.org/rfc/rfc1833.html), and
[ONC RPC authentication](https://www.rfc-editor.org/rfc/rfc5531.html). Microsoft
documents [Client for NFS mount syntax](https://learn.microsoft.com/en-us/windows-server/administration/windows-commands/mount).
Record edition, feature, logon context and client behavior rather than claiming
all Windows releases or universal Explorer semantics.

## Implementation and acceptance slices

| Slice | Reviewable result | Required proof |
| --- | --- | --- |
| P1. Native daemon and read path | Port daemon startup/control/routing, admit NTFS, bind an existing Branch and serve direct TCP with an explicit read-only mode. | W1 native build/control portion, W2 read-only cases and W6. Useful feasibility evidence, not completion of writable or Windows-client qualification. |
| P2. Writable Workspace | Reuse daemon-backed NFS mutations and existing control calls; qualify dirty-unmount custody before offering writable use. | W2, W5 and W7 control/trust cases. Do not ship an edit-only path that cannot safely finish its Workspace lifecycle. |
| P3. Explicit Commit | Through daemon control: client preparation, existing engine outcomes, base install/refresh and continuing edits. | W3, W4, W5. This completes the essential data-to-history workflow, subject to platform qualification. |
| P4. Windows client and release | Optional discovery, built-in client checks, trust declaration and Unix non-regression. | W1, W7, W8 and every applicable earlier gate on the public candidate. |

The [acceptance plan](validation.md#review-gates) defines these gates. Build
before running scoped tests; follow the existing bounded test procedure. No
runtime test or compatibility claim is supplied by this documentation change.

## Decisions for reviewers

- **D1 — Goal:** accept read-write plus explicit Commit as the target, with
  read-only as a mode and milestone rather than the endpoint?
- **D2 — Daemon integration:** which native bootstrap, control transport and
  record/Workspace routing changes carry the existing calls on Windows? The
  daemon requirement is fixed; unrelated worker/Sandbox parity is separate.
- **D3 — Client boundary:** what proves capture preparation and post-install
  visibility, and is a detached-client-only preview useful while that is built?
- **D4 — Safe finish:** what client/admission proof makes normal Workspace
  unmount safe, while keeping explicit discard, caller cancellation and abrupt
  daemon death distinct? No daemon-wide graceful drain is proposed.
- **D5 — Trust and storage:** approve local trusted-process access and the exact
  NTFS/unsafe scope, or require stronger data admission before enabling writes?
- **D6 — Qualification:** which Windows edition/client baseline is promised, and
  should direct TCP land before optional discovery? How does the daemon own the
  advertised mapping without one Workspace unmount affecting another export?

Keeping WSL2 alone avoids a native support surface but misses the native edit
goal. Shipping only read-only browsing is smaller but cannot satisfy it. A full
native machine or an unrelated protocol would add a different product decision;
neither is a prerequisite for reusing the existing writable NFS engine.
