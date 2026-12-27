# RFC: Native Windows NFS Workspaces

> **Status:** Proposal for review; no target release selected. Not a released product contract.

## Decision requested

Approve **native Windows NFSv3 as a first-class LayerFS Workspace route**,
at the same support level as macOS NFS and Linux FUSE for the shared host
Workspace workflow. The native Windows LayerFS daemon owns the Workspace.
A user installs the supported product, prepares or opens a local NTFS SQLite
Store and stored Branch, edits through the Windows client, explicitly Commits
through the existing Workspace control path, and continues on the same mount.
Keep read-only as a mode and an early milestone, not the delivery target.

The daemon is required. Omitting it in a feasibility exercise was a test shortcut,
not a proposed product architecture. This RFC introduces neither a standalone
export product nor a parallel Workspace control protocol.

Approve the shared behavior and support obligations below before choosing
command syntax or enabling the route. This is not a proposal to publish file
writes directly into a Branch or build a second NFS engine.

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

## What equal support requires

The [platform baseline](support.md) compares the routes the product has today.
Equal support is a release obligation for the declared **native Workspace
route**, not an assertion that every platform has the same kernel, Store kinds,
or execution backends.

- **Same shared workflow and correctness.** From a clean supported host, use
  public LayerFS operations to provision or adopt an eligible Store, prepare a
  project and Branch, and mount and manage Workspaces. Ordinary applications
  can read and write without Exec registration. Qualify public host command
  execution and cancellation separately. Commit, same-mount continuation,
  overlapping Workspaces, normal and forced unmount, discard and stale-mount
  recovery keep the applicable outcomes and failure custody of the
  [shared Workspace calls](../../architecture/api/sdk/workspace.md).
  Read-only use, detached-only Commit and a single-Workspace restriction are
  preview limits, not qualification of the full workflow.
- **Same public delivery and support.** Ship version-matched native artifacts
  through the ordinary release process. Document install, prerequisites,
  supported upgrades, public CLI and API reach, diagnostics and refusals in
  the versioned manual. Declare Windows builds, editions, architectures,
  Client for NFS baseline and trust boundary in the support matrix. Do not
  require WSL2, an internal helper or a manually assembled Store for normal
  use; the existing WSL2 route remains available where documented.
- **Same qualification and upkeep.** Apply the
  [release requirements](../../policy/release-policy.md#release-requirements)
  with the [native Windows gates](validation.md#review-gates) as required
  evidence. Keep the Windows route in the covering regressions and subsequent
  release qualification and use the same correctness, security and
  maintenance standards to triage reports. A failed or unrun required case
  cannot qualify as equal support. Label narrower previews as such; they do
  not complete this RFC.

## Scope

| Area | Proposed boundary |
| --- | --- |
| Unit | The native Windows LayerFS daemon owns each Workspace, NFS export, Store access and mount registration. A Workspace binds one stored Branch; multiple admitted Workspaces remain independent. A single-Workspace bring-up does not qualify the supported route. No bulk tree materialization or new total cap. |
| Modes | Explicit read-write or read-only NFS client admission; report the selected mode at readiness and never silently permit client writes in read-only mode. This policy does not freeze the Workspace, change Store custody or revoke authorized daemon control. |
| Writes | NFS mutations change only that Workspace. An independently bound reader can see an explicitly published Branch result; a previously bound Workspace does not auto-follow the head. Unsupported operations stay explicitly unsupported. |
| Commit | An operator-controlled local operation uses the existing engine Commit path. No automatic Commit on NFS flush, application close, drive unmount or process exit. |
| Control | Reuse public Workspace mount/list/status and change reporting, daemon-authorized Commit and unmount including explicit discard, and supported operator diagnostics. Adapt native startup, records, routing and transport; do not create a second control plane or expose publication through NFS. Exact Windows syntax needs an implementation. |
| Network | IPv4 loopback TCP data; optional daemon-owned TCP+UDP port 111 discovery. No LAN, UDP NFS or system RPC registration. |
| Storage | Public setup and admission of private local NTFS SQLite Stores, under one Windows kernel, Normal profile and separate disposable Workspace backing. Support both a fresh setup and a compatible existing local Store; no new on-disk format. |

Native daemon bootstrap and the minimal control/API/record routing needed to
reach it are in scope, as are the native Store and Branch setup pieces needed
for the public workflow. The first-class designation attaches to this route,
not to every row in the machine support matrix. The comparable Unix host
routes offer `workspace.exec` and `workspace.cancel`; preserve their
applicable host behavior, not their shell or process-control mechanisms.
The control-side executor owns command launch and cancellation, not the
filesystem daemon. Ordinary application access does not qualify Exec.
Native worker and separate Sandbox execution, other Store kinds, and wider
filesystem or protocol compatibility remain separate capabilities. The
published matrix must distinguish supported behavior, reviewed gaps and
platform-specific mechanisms; a missing common capability blocks parity.
Do not add network or cross-kernel SQLite access, LAN NFS, NFSv4, Network
Lock Manager or Kerberos as incidental work. Document Windows name, case,
link, metadata and lock behavior without weakening the common file and
Workspace contract.

## Intended operator workflow

1. Install the native product and satisfy the documented Windows client
   prerequisites. Through public LayerFS operations, prepare or adopt the local
   Store and create or select the project/Branch. Use the Workspace call path
   to choose the mode and admit private scratch. Do not accept Store authority
   or a database path from an NFS request.
2. Start or reach the native daemon; bind the Workspace, protect its base
   through the mount registration, and start the requested listeners. An
   export ready for attachment is not a mounted Workspace.
3. Attach through the supported host mount workflow using Windows Client for
   NFS in the ordinary session used by Explorer. Confirm and track the actual
   mount before reporting success. LayerFS need not install the OS feature;
   any required operator steps belong in the public workflow.
4. Read and edit files. Successful changes are in the live Workspace, not
   automatically in the Branch. Read-only mode refuses changing procedures.
5. In read-write mode, request status and explicitly Commit. Prepare the client
   and export for capture, report the actual outcome, and install the new base
   while retaining later mutations under the shared Commit contract. Keep the
   same export usable.
6. Request normal Workspace unmount through the public workflow. Reversible
   client preparation may precede the decision. A conclusive Dirty/Busy
   refusal leaves the same attached Workspace usable; undo any preparation
   that would otherwise leave it unavailable. If detach or rollback is
   uncertain, report that separately and retain custody. Terminal cleanup
   requires an admitted close. Use explicit discard or force only as
   authorized and with its documented loss behavior. Caller exit,
   cancellation and lost stdin do not unmount a Workspace.
7. Keep a second admitted Workspace usable while the first Commits or unmounts.
   Verify isolation through both Windows client mounts and the Branch reader.
   Shared listeners or discovery must not turn one unmount into global teardown.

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

**Private control does not authenticate NFS data.** Loopback and anonymous
or AUTH_SYS NFS do not authenticate Windows accounts. Qualify private local
admission for the supported route: other processes must not gain access to an
ungranted Workspace merely by reaching the listener. The
[platform baseline](support.md#current-routes-and-evidence) distinguishes
a private per-mount admission path on macOS from Linux FUSE's default UID gate.
Prove that the Windows route protects its admission through attachment and
operation. A trusted-host-only demo with no proven admission is a preview,
not peer support. Prove account isolation separately if claimed.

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
or automatic-recovery promise. The supported route must let an operator
safely clear stale mounts and records after proven owner death and rebind
published history. Caller cancellation/EOF or NFS disconnect sends no
implicit Commit/discard. This is per-Workspace lifecycle integration, not a
daemon-wide graceful drain or an executor supervisor.

## Optional discovery and client compatibility

For the built-in client, propose an explicit opt-in Portmapper v2 subset on
both `127.0.0.1:111` transports. Answer NULL, GETPORT and DUMP with protocol
mappings, not export names; advertise MOUNT v3 and NFSv3 over TCP. No SET,
UNSET or CALLIT. Fail startup if either requested socket conflicts; never take
over a service or silently change mode. Direct TCP remains usable without it.
Discovery is a mechanism choice, not a waiver of built-in client support.
The supported client route must admit independent live Workspace mappings.
GETPORT cannot choose a TCP port by export name; qualify shared routing or
another supported attachment design rather than reserving the host for one
Workspace.

The wire references are [NFSv3/MOUNT](https://www.rfc-editor.org/rfc/rfc1813.html),
[Portmapper v2, §3](https://www.rfc-editor.org/rfc/rfc1833.html), and
[ONC RPC authentication](https://www.rfc-editor.org/rfc/rfc5531.html). Microsoft
documents [Client for NFS mount syntax](https://learn.microsoft.com/en-us/windows-server/administration/windows-commands/mount).
Record edition, feature, logon context and client behavior rather than claiming
all Windows releases or universal Explorer semantics.

## Implementation and acceptance slices

| Slice | Reviewable result | Required proof |
| --- | --- | --- |
| P1. Native daemon and read path | Port daemon startup/control/routing, admit NTFS, bind an existing Branch and serve direct TCP with an explicit read-only mode. | W1 native build/control portion, W2 read-only cases and W6. Early qualification, not supported-route completion. |
| P2. Writable Workspace | Reuse daemon-backed NFS mutations and existing control calls; qualify dirty-unmount custody before offering writable use. | W2, W5 and W7 control/trust cases. Do not ship an edit-only path that cannot safely finish its Workspace lifecycle. |
| P3. Explicit Commit | Through daemon control: client preparation, existing engine outcomes, base install/refresh and continuing edits. | W3, W4, W5. This completes the essential data-to-history workflow, subject to platform qualification. |
| P4. Native client and concurrent Workspaces | Built-in client attachment and verified trust boundary, independent overlapping Workspaces and a public Store/Branch setup path. | W1, W6, W7 and W9, with the core workflow repeated through the Windows client. |
| P5. Supported release and upkeep | Supply the native release artifacts, support inventory, versioned manual and maintenance checks. | W8 and W10, plus every applicable earlier gate on the pinned release candidate. |

The [acceptance plan](validation.md#review-gates) defines these gates. Build
before running scoped tests; follow the existing bounded test procedure. No
runtime test or compatibility claim is supplied by this documentation change.

## Decisions for reviewers

- **D1 — Support level:** accept the first-class native Workspace route and
  its shared workflow, release and upkeep obligations? Preview restrictions
  are milestones only.
- **D2 — Daemon integration:** which native bootstrap, control transport and
  record/Workspace routing changes carry the existing calls on Windows, and
  which public operations provide eligible Store/Branch setup? Daemon ownership
  is fixed; no standalone export is an alternative.
- **D3 — Client boundary:** what proves capture preparation and post-install
  visibility on the same mount? A detached-client preview is not that proof.
- **D4 — Safe finish:** what client/admission proof makes normal Workspace
  unmount safe, while keeping explicit discard, caller cancellation and abrupt
  daemon death distinct? No daemon-wide graceful drain is proposed.
- **D5 — Trust and storage:** what protects an ungranted Workspace through
  Windows client attachment and operation, which limits must be disclosed,
  and what are the exact NTFS and native unsafe boundaries?
- **D6 — Attachment:** how does the daemon map the declared Windows client
  to independently owned Workspaces without one unmount interrupting another?
- **D7 — Release ownership:** which Windows/architecture/client rows and
  upgrade paths will the versioned manual claim, and who runs the native and
  shared-route regressions before acceptance and on later releases?

Keeping WSL2 alone avoids a native support surface but misses the native edit
goal. Shipping only read-only browsing could be a preview but cannot satisfy
peer support. Reuse the existing writable NFS engine; do not require an unrelated
protocol or claim support for a native machine/Sandbox that has not been qualified.
