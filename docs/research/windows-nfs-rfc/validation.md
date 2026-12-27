# Acceptance plan: native Windows NFS Workspaces

> **Status:** Proposal; acceptance requirements for a future candidate, not a released product contract.

The target is daemon-backed read-write file access **and explicit LayerFS Commit**,
with a read-only mode. The native Windows LayerFS daemon and existing Workspace
control calls are required; a standalone export is not an alternative. The
[observations](evidence.md) qualify neither that workflow nor the
[Workspace lifecycle](workspace.md). This is a test plan, not a shipped command recipe.

## Public candidate handoff

Provide a public source revision, artifact provenance, build and command
syntax, daemon startup/control transport and record/Workspace routing, mode
selection, authorization, and a deterministic fixture.
Read-only policy refuses NFS mutations, not authorized daemon control; test
that an explicit owner-driven install keeps the shared Workspace semantics.
Record Windows edition/build, Client for NFS feature/client version, native
toolchain, integrity level and logon context. Give separate recipes for direct
TCP and opt-in discovery, plus daemon-backed status, Commit, normal Workspace
unmount and explicit discard through the existing control surface.
No private checkout or internal commands may be required for review.

Each receipt must distinguish observed pass, failed and not-run selections.
State the client-flush/detach and post-install visibility mechanism actually
used. If Commit requires a detached client, record that restriction rather
than claiming the full same-mount workflow. Treat a lost publication reply
as an uncertain outcome; do not rerun it to obtain a cleaner receipt.

Use new disposable owner-controlled **local NTFS** fixtures, separate backing
per Workspace, and known files with exact bytes or digests. A second Workspace
or independent Store reader should verify Branch publication rather than
reading only through a warm client cache. Negative cases use their own inputs.
Never change system ACLs/UAC/firewall to obtain a pass, stop another service
to free a port, or delete unknown locks, sidecars or backing files.

## End-to-end operator sequence

1. Through the native daemon and Workspace call path, start a direct TCP export
   in explicit read-only mode. Check the known bytes/EOF and
   changing-procedure refusal through an independent wire client. Verify that
   the owner has a root registration but no listener on port 111.
2. Start a separate read-write fixture with an authorized control path. Check
   create, write, append, truncate, rename and remove, listing and exact readback.
   Verify that these changes are initially absent from another Workspace.
3. Exercise protocol NFS COMMIT separately from LayerFS Commit: protocol flush
   must not create a Branch Commit. Perform the qualified client preparation,
   request one LayerFS Commit through daemon control, verify its outcome and the Branch from the
   independent reader, then keep editing and Commit again on the same Workspace.
4. Repeat with the installed Windows client and Explorer in the same ordinary
   logon context. [Microsoft's mount syntax][mount] accepts the announced
   export name in a `\\127.0.0.1\<export-name>` UNC path and an unused drive
   letter, not a TCP port. The anonymous/nolock recipe is eligible only for
   the declared trusted-local-process boundary; it supplies no lock service.
5. Test safe completion choices on separate runs. A dirty normal Workspace
   unmount is refused. Cancellation/EOF of the caller or client disconnect
   must not send Commit/discard or end the daemon-owned Workspace. After a
   successful Commit, prepare/detach with [Microsoft's unmount command][umount]
   for that test drive and request normal Workspace unmount. Separately authorize
   discard and verify abandoned changes did not enter the Branch. Prove client
   quiescence, admission fencing, draining and final dirty state before cleanup;
   a passing pre-admission dirty probe alone does not prove this boundary.
6. Run loss, conflict and failure cases with independent fixtures. Do not infer
   crash recovery from normal stop, or absence of uncommitted data from a
   failed client read. Record what can be lost, what stays protected and which
   operations remain refused while custody is unresolved.

## Review gates

| Gate | Required evidence |
| --- | --- |
| W1. Platform and client | Public reproducible native daemon build/startup, authorized control transport and record/Workspace routing; declared Windows edition, feature and oldest supported client; ordinary-session Explorer mount, enumeration and exact byte read. Record unsupported names, case, metadata, links and lock expectations. |
| W2. Workspace mutation and isolation | Exact results for create/write/append/truncate/rename/remove and supported attribute/link operations, short writes and errors. Independent Branch view unchanged before Commit; separate Workspaces share no mutable state. Read-only mode refuses every changing procedure without mutation. Retain explicit unsupported-operation results. |
| W3. Commit and installed view | Protocol NFS COMMIT does not publish history. Qualify Windows client preparation and reply-frontier ordering before engine capture; preserve later mutations. Verify Branch contents independently, post-install read/list/attribute visibility and a second successful Commit without rebuilding the Workspace. A detached-client-only preview is not same-mount qualification. |
| W4. Existing Commit outcomes | Unchanged, moved-head merge, merge conflict, live overlap and known publication followed by installation failure keep the shared engine meanings. Exercise lost reply and uncertain custody without automatic replay. Do not turn an unknown publication into a refusal, success or guessed cleanup. |
| W5. Unmount, discard and abrupt loss | Prove client quiescence/flush/detach, request admission/drain and final dirty state, including a write racing the dirty probe. Dirty/Busy unmount retains a usable daemon-owned Workspace. Caller cancellation/EOF and client disconnect are not Commit/discard. Explicit discard abandons only the selected Workspace. Abrupt daemon death has declared uncommitted-loss and conservative-root-custody behavior, not promised resumption; no daemon-wide graceful drain is required. |
| W6. NTFS and GC custody | Check owner/private permissions, path/sidecar identity, redirection/link refusal, writer locks and contention, writable-open fallback rejection and Normal settings. Active bases/captured state stay protected through Commit and failures; known release permits normal reclamation. Unsupported filesystem or cross-kernel access still fails closed. |
| W7. Discovery and trust | Default no-discovery behavior; optional TCP+UDP 111 queries with fixed and OS-selected TCP data ports; either-port conflict; loopback only; no export enumeration, update or forwarding. Bound malformed/partial requests and stop. Verify authorized existing daemon control with native transport/routing, and separately declare or prove data-plane admission: an owner-only control endpoint does not isolate anonymous NFS from other local accounts. |
| W8. Shared-route regression | Scoped Windows tests plus the reached macOS and Linux suites on their own hosts. Preserve Unix mutation, Commit, install/refresh and shutdown semantics, feature defaults and platform refusals. Update support and public commands only for the qualified accepted scope. |

Use the [engine check procedure](../../../engine/AGENTS.md#checks-and-completion):
build tests with `--no-run` first, then run each selection with an explicit
wall timeout no greater than 120 seconds. No full pass is inferred from a
guard scan. Normal is not a new power-loss guarantee; Durable is not run.

A ready line or visible drive letter alone passes no writable gate. P1
read-only evidence cannot close P2/P3. When a required case is unavailable,
report not run and the missing mechanism; do not weaken the assertion.

[mount]: https://learn.microsoft.com/en-us/windows-server/administration/windows-commands/mount
[umount]: https://learn.microsoft.com/en-us/previous-versions/windows/it-pro/windows-server-2012-r2-and-2012/cc753051(v=ws.11)
