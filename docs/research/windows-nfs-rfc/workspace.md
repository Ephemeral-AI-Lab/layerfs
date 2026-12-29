# Workspace, Commit and unmount

> **Status:** Proposal for review; no target release selected. Not a released product contract.

Each native Windows NFSv3 Workspace binds a stored Branch in a private local
NTFS SQLite Store. The [first-class route](RFC.md#what-equal-support-requires)
must qualify independent overlapping Workspaces, not just one mounted view.
The Unix source references here follow `main` at
`9535c01cd6772908c390e4533968efacee393e27` (original source pin:
`cdf1350d20946e99c19ad807dd46ba016e0c7b09`). The
[kernel routes](../../architecture/engine/kernel-routes/README.md#picture)
do not include native Windows. This is not a command recipe.

## Data plane and daemon control

The native Windows [LayerFS daemon](../../architecture/engine/daemon/README.md)
owns the NFS exporter, `BoundWorkspace`, overlay, Store access and mount
registration. Reuse the [NFS mount ports](../../architecture/engine/kernel-routes/README.md#ports-portsrs)
over the committed base and disposable overlay. Ordinary file operations
require no Exec identity. NFS cannot choose a Store or Branch, publish
history, or authorize Workspace teardown.

Use the existing [Workspace API](../../architecture/api/sdk/workspace.md#workspace-family),
daemon registry and [authenticated control channel](../../architecture/engine/bridge/README.md)
for mount, status, Commit and unmount. Windows daemon startup, secure
control transport, record ownership and enough native routing to reach the
owning daemon are in scope. The public route also covers Store/Branch setup,
Workspace listing, change reporting and diagnostics; a private seeded fixture
is not the operator path. No standalone exporter or parallel control protocol.
This contract does not qualify native worker or Sandbox execution.

Select **read/write** or **read-only** explicitly before readiness and make
the intended mode explicit in the client workflow. The export enforces its
wire policy regardless of client settings. Read-only restricts NFS client
mutations, not owner-authorized Workspace control. Neither mode follows a
moving Branch head automatically. A known Workspace install advances the
local base in either mode; a pinned snapshot would be a separate contract.
Both modes require a writable Store for mount registration.

## Which writes a Commit can capture

**Current NFS route.** A publishing mutation carries an in-memory
reply-attempt ticket (pending reply). The connection attempts the reply once
and calls `Tickets::replied` even if the send fails. A lost reply neither
undoes the mutation nor proves delivery. If release fails, custody is
retained, not guessed away. See the [send path](../../../engine/crates/layerfs-nfs/src/server.rs#L459-L485)
and [ticket release](../../../engine/crates/layerfs-nfs/src/kernel/mutation.rs#L42-L64).

Before its NFS Commit path captures, the daemon first asks the host client
to write back buffered changes (on macOS, waited `sync_volume_np` or a
configured helper), then closes eligible implicit export file descriptors.
Failure refuses before capture; some writes may already have reached the
overlay. For an idle export, `Drain` before status and clean unmount
preparation also account for client writes. See [current flush](../../../engine/crates/layerfs-daemon/src/workspace/nfs/flush.rs#L16-L118)
and [host-specific behavior](../../../engine/crates/layerfs-daemon/src/workspace/nfs/flush.rs#L122-L159).

Capture waits for earlier send attempts and an outstanding fold-back to
settle. While waiting on replies, later mutations wait before effect, so
the frontier cannot keep extending. It seals generation G without copying
rows; after that, mutations go into G+1 while the Commit constructs from G.
See [capture readiness](../../../engine/crates/layerfs-overlay/src/generation/capture.rs#L28-L85)
and [owner admission](../../../engine/crates/layerfs-store-service/src/workspace/owner/jobs.rs#L521-L607).

**Windows proposal.** Prove a client write-back boundary before capture,
while NFS can still receive write-out. An application save, close, exit,
quiet socket or NFS COMMIT receipt alone cannot certify that every write
in scope reached the overlay. If the boundary cannot be established, refuse
before capture, not as `UpToDate`. The owner must say what earlier writes
are in scope and what can arrive after the frontier. A proved drain and
detach can qualify a narrower preview, not same-mount Commit. The mechanism
is a Windows review decision; no Windows flush API is selected here.

## Operations and outcomes

The proposal keeps the results below distinct. The current sources are the
[read-only wire dispatch](../../../engine/crates/layerfs-nfs/src/procedures/program.rs#L251-L269),
[WRITE and NFS COMMIT replies](../../../engine/crates/layerfs-nfs/src/procedures/mutation.rs),
and [engine Commit outcomes and install rules](../../architecture/engine/commit/README.md#what-it-does).

| Operation or result | Meaning for this Workspace |
| --- | --- |
| Read/write NFS mutation | An accepted change reaches the Workspace overlay, never the Branch. WRITE can return a short accepted prefix; `FILE_SYNC` acknowledges publication into the overlay, not disk durability. |
| Read-only NFS mutation | Changing procedures, including protocol COMMIT, return `NFS3ERR_ROFS`. Internal mount registration still writes to the Store. |
| NFS protocol COMMIT in read/write | Returns the export verifier and last observed or published attributes on success. It is not a new overlay publication, a LayerFS Commit, a whole-client drain, or a disk durability promise. |
| `workspace.status` | Report the bound view and uncommitted or retained state; distinguish it from the current Branch head. If client-buffered writes have not been accounted for, an empty server report cannot certify clean unmount. |
| LayerFS Commit succeeds (`Committed`, including a clean merge) | Reuse capture, construction and the atomic history transaction, then install the new base. Later writes remain in the live overlay; if a merge would overwrite their assumptions, refuse before publication. |
| `UpToDate` | No new Commit record. A clean unchanged binding can skip capture; a constructed candidate equal to the head can still install the new base. |
| Merge conflict / unresolved markers | This attempt does not publish to the Branch. A merge conflict may install the merged view locally, with markers where applicable, update the history binding to the head it merged with, and keep a pending merge. It is not clean. |
| Definite refusal with no publication | Report its phase and cause. Examples include an inadmissible Commit or a merge whose changed serials overlap later writes (`LiveConflict`). If captured, fold back under later edits; do not abandon them. |
| Known publication; install or later step failed | Preserve known publication separately from local install, visibility or cleanup failure. The daemon can know more than its SDK refusal carries. Do not roll back or resend the Branch write. |
| Outcome unknown or reply lost | Report what is known and keep unsettled custody. A missing reply does not prove a refusal or mean the Branch was unchanged. Another Commit or terminal unmount cannot overtake the original Commit while it runs. |

If a writer moved the Branch, the default Commit merges against the moved
head and rechecks under the publication lane; it does not silently force an
overwrite. An overlapping post-capture change can refuse a merged install
before publication, rather than invalidating later edits. When an earlier
Commit keeps a recoverable record, the current engine makes one
[resolution on a later explicit Commit](https://github.com/Ephemeral-AI-Lab/layerfs/blob/43945559dc2b85749812ae59916b4fac4ec44c1e/docs/architecture/engine/commit/README.md#one-resolution-of-retained-custody):
it checks the original attempt and installs or folds back when known. It
does not replay publication. Preserve that rule and report unresolved
local or history outcomes as such.

## Retention and per-Workspace teardown

**Store ownership.** [Bind registers a Branch-scoped mount intent before
root demand](../../../engine/crates/layerfs-store-service/src/workspace/bind/run.rs#L183-L247).
Keep it through capture, install and later reads: it excludes conflicting
removal and GC, rather than pinning every writable export forever to its
first root. Retain captured readers and operation owners until their actual
disposition. Keep the Store on [Normal/WAL/`synchronous=NORMAL`](../../architecture/engine/store/sqlite.md#session);
refuse a read-only SQLite fallback. No new power-loss guarantee is implied.

**Clean unmount (proposed).** Preserve `Busy`, `Dirty` and `Unknown`
custody distinctions of [Workspace unmount](../../architecture/engine/daemon/control-calls.md#unmount).
An active control step, uncommitted changes or uncertain ownership can
prevent completion. For a clean writable unmount, prove client quiescence
and drain or known clean detach; fence new changes and settle admitted
requests before the final dirty check. Include unpublished changes,
captures, fold-back and pending conflict state, not just active row counts.
The [current dirty observation](https://github.com/Ephemeral-AI-Lab/layerfs/blob/43945559dc2b85749812ae59916b4fac4ec44c1e/engine/crates/layerfs-daemon/src/workspace/status/dirty.rs#L1-L13)
precedes terminal admission and alone does not rule out a racing write.
A conclusive Dirty/Busy refusal has no terminal effect: the same mount
remains usable once reversible preparation ends. If detach or rollback is
uncertain, retain custody and report the uncertain stage without assuming
service or cleanup succeeded. Neither case implies Commit or discard.
Fencing writes without blocking needed client write-out is a Windows review
decision. Read-only wire policy is not a clean-state
test: bind itself can write a [derived whiteout projection](../../../engine/crates/layerfs-store-service/src/history/whiteout.rs#L479-L523)
into the overlay, and the owner still controls the Workspace.

**Explicit discard (proposed).** An owner-authorized Workspace unmount
may deliberately abandon local unpublished changes. This is not a
rollback of any published Commit or a bypass of active or uncertain
custody. If exposing forced relinquishment of an unknown outcome, keep it
distinct from discard and require the existing explicit authorization.
Cancellation, Ctrl+C, CLI EOF and client disconnect send neither Commit nor
discard and do not end daemon ownership. An admitted control job can outlive
its caller. There is no daemon-wide graceful drain in this proposal.

**Terminal sequence.** Once this Workspace is admitted to unmount, stop
admission for this export, drain and join its request work, return descriptors
and lookup references, then revoke its engine mount. Keep any shared listener
available to other Workspaces. Use the
[existing server shutdown](../../../engine/crates/layerfs-nfs/src/server.rs#L335-L377),
[Workspace Close](../../../engine/crates/layerfs-store-service/src/workspace/bind/operation.rs#L74-L121)
and [checked overlay disposal](../../architecture/engine/overlay/lifetimes.md#terminal-disposal):
close the owner and reader custody, release or mark the mount intent, and
require proven identity and released ownership before unlink. Report the exact stage
if drain, revoke, close or cleanup is not proven. A failed bind or abrupt
daemon death can leave an uncertain registration. Preserve it until the
owner’s retirement is proven; a PID or elapsed time alone is not proof.
Killing the daemon is abrupt termination: uncommitted state can be lost,
and leftover backing is not a resumable Workspace.

## Remaining Windows proof

- Start the production daemon natively, and reach its registered Workspace
  through authorized `workspace.mount`, status, Commit and unmount calls.
  Prove NFS access grants no authority for these calls, and that
  closing one caller connection does not tear down the Workspace.
- Qualify buffered writes and open or mapped files at capture, a lost send
  or refused drain, and a subsequent Commit of later writes. Independently
  verify Branch contents; test open-handle reads, attributes, listings and
  appends after a merged install. The current [NFS refresh is best effort](../../architecture/engine/kernel-routes/nfs.md#refresh-after-install-refreshrs-daemon-exportrs-invalidaters)
  and its [path conversion uses Unix `OsStrExt`](../../../engine/crates/layerfs-nfs/src/server.rs#L303-L320).
- Port the [Store guard](../../../engine/crates/layerfs-store-service/src/store/kernel_guard.rs#L74-L118)
  and [cooperative writer lane](../../../engine/crates/layerfs-persistence/src/backend/sqlite/lane/writer_admission.rs#L42-L81)
  for verified one-kernel NTFS, including private paths, sidecar identity
  and writer contention. Adapt the [Commit attempt source](../../../engine/crates/layerfs-store-service/src/workspace/commit/run.rs#L31-L40)
  (`/dev/urandom` today) without changing attempt identity semantics.
- Prove refusal on a racing write or uncertain detach; prove separate clean
  stop, explicit discard and interrupted cleanup. The current [owner token](../../../engine/crates/layerfs-store-service/src/history/gc_admission.rs#L214-L238)
  fallback is PID plus unknown boot. Until Windows can prove a holder gone
  without PID-reuse ambiguity, retain it and report reclamation may be blocked.
- Prove two writable views of one Branch through the same Store daemon. A
  Workspace-local prepare or drain must not stop the other view from doing
  I/O. Publish and close one view without changing the bound view of the
  other. See [W9](validation.md#review-gates) for the client evidence.

See the [acceptance plan](validation.md) for these gates and the separate
public artifact, upgrade and regression checks.
