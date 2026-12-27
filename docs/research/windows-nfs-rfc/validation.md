# Acceptance plan: native Windows NFS Workspaces

> **Status:** Proposal; acceptance requirements for a future candidate, not a released product contract.

The target is a [first-class native Windows Workspace route](RFC.md#what-equal-support-requires):
daemon-backed read/write, explicit LayerFS Commit, same-mount continuation and
independent Workspaces. Use the existing Workspace controls; a standalone export
is not an alternative. The [observations](evidence.md) qualify neither the
[Workspace lifecycle](workspace.md) nor a release. This is a future test plan,
not a shipped command recipe.

## Public candidate handoff

Provide a pinned public revision and matching native release artifacts. Name
the installation and supported upgrade paths, public CLI/API entry points,
daemon and client prerequisites, mode selection, diagnostics, expected
refusals and a deterministic fixture. Public steps must work from a clean
qualified Windows host: install, prepare a fresh local Store and project/Branch
or open a compatible existing one, then reach the owning daemon. Do not use
a WSL2 worker, private launcher or preseeded research Store to fill a gap.
Read-only policy refuses NFS mutations, not authorized daemon control; test
that an explicit owner-driven install keeps the shared Workspace semantics.
Record the Windows edition, build and architecture, Client for NFS baseline,
native toolchain, integrity level, logon context, filesystem and trust boundary.
Qualify each advertised architecture and the supported Windows/client version
boundaries. Give recipes for direct TCP and any advertised discovery path,
plus daemon-backed status, Commit, normal unmount and explicit discard.
No private checkout or internal commands may be required for review.

Each receipt must distinguish pass, failure, not run and cases outside the
declared scope. A required not-run case blocks qualification of that scope;
a deliberate support exclusion is not a passed test.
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

1. Start from a clean supported Windows environment and install the native
   candidate by the documented product route. Prepare the Store/project/Branch
   through public operations; cover a compatible existing Store separately.
   Verify prerequisite checks and discoverable Workspace status or diagnostics.
2. Through the native daemon and Workspace call path, start a direct TCP export
   in explicit read-only mode. Check known bytes, EOF and changing-procedure
   refusal with an independent wire client. Verify the mount registration but
   no listener on port 111.
3. Start a separate read-write fixture with an authorized control path. Check
   create, write, append, truncate, rename and remove, listing and exact readback.
   Verify that these changes are initially absent from another Workspace.
4. Exercise protocol NFS COMMIT separately from LayerFS Commit: protocol flush
   must not create a Branch Commit. Perform the qualified client preparation,
   request one LayerFS Commit through daemon control and verify its outcome and
   the Branch with the independent reader. Edit and Commit again on that mount.
5. Repeat through the public host mount workflow using the installed Windows
   client and Explorer in the same ordinary logon context. Record actual
   mount success, not only export readiness. [Microsoft's mount syntax][mount] accepts
   an export name in a `\\127.0.0.1\<export-name>` UNC path and an unused drive
   letter, not a TCP port. Anonymous/nolock alone supplies neither access
   control nor a lock service; it does not prove W7 admission.
6. With two independent client mounts on the same eligible Store, edit in both
   without cross-Workspace leakage. Commit one and verify the Branch result
   without moving the other binding. Unmount or explicitly discard one; keep
   the other mounted, writing and able to Commit. Verify independent routing,
   handles and registration, including the advertised discovery mode.
7. Test safe completion choices on separate runs. A dirty normal Workspace
   unmount is refused. Cancellation/EOF of the caller or client disconnect
   must not send Commit/discard or end the daemon-owned Workspace. After a
   successful Commit, request product unmount and confirm client detach. Use
   the documented [Windows unmount procedure][umount] if required by the
   supported flow. Separately exercise explicit discard, force and their
   refusal cases. Abandoned changes must not enter the Branch. Prove client
   quiescence, admission fencing, draining and final dirty state before clean
   cleanup; a pre-admission dirty probe is not completion evidence.
8. Run loss, conflict and failure cases with independent fixtures. Do not infer
   crash recovery from normal stop, or absence of uncommitted data from a
   failed client read. Record what can be lost, what stays protected and which
   operations remain refused while custody is unresolved.

## Review gates

| Gate | Required evidence |
| --- | --- |
| W1. Native entry and client | On each advertised configuration boundary, use public native artifacts and operations for Store/project/Branch setup, ownership checks, daemon startup and Workspace controls. In an ordinary session prove Windows mount, exact bytes, enumeration and reach from an application outside LayerFS Exec. Check diagnostics and explain unsupported names, case, metadata, links and locks. |
| W2. Workspace mutation and isolation | Exact results for create/write/append/truncate/rename/remove and supported attribute/link operations, short writes and errors. Independent Branch view unchanged before Commit; separate Workspaces share no mutable state. Read-only mode refuses every changing procedure without mutation. Retain explicit unsupported-operation results. |
| W3. Commit and installed view | Protocol NFS COMMIT does not publish history. Qualify Windows client preparation and reply-frontier ordering before engine capture; preserve later mutations. Verify Branch contents independently, post-install read/list/attribute visibility and a second successful Commit without rebuilding the Workspace. A detached-client-only preview is not same-mount qualification. |
| W4. Existing Commit outcomes | Unchanged, moved-head merge, merge conflict, live overlap and known publication followed by installation failure keep the shared engine meanings. Exercise lost reply and uncertain custody without automatic replay. Do not turn an unknown publication into a refusal, success or guessed cleanup. |
| W5. Unmount, discard and abrupt loss | Prove client quiescence/flush/detach, request admission/drain and final dirty state, including a write racing the dirty probe. Dirty/Busy refusal retains custody and a usable control path. Exercise normal unmount, explicit discard and supported force/refusal with busy handles and unknown custody. Only the targeted Workspace is affected. After proven daemon death, clear stale mounts/records and rebind committed history without claiming recovery of the disposable overlay. Cancellation/EOF and client disconnect are not Commit or discard. |
| W6. NTFS and GC custody | Check owner/private permissions, path/sidecar identity, redirection/link refusal, writer locks and contention, writable-open fallback rejection and Normal settings. Active bases/captured state stay protected through Commit and failures; known release permits normal reclamation. Unsupported filesystem or cross-kernel access still fails closed. |
| W7. Discovery and trust | Prove loopback-only operation, no export enumeration, external registration or forwarding, and shutdown under incomplete requests. For advertised Portmapper discovery prove default off, both transports, mappings and either-port conflict. Qualify private control and data admission separately, including keeping mount admission private and refusing ungranted access. A trusted-host demo alone is not a pass; prove isolation for any account-level claim. |
| W8. Shared-route regression | Compare the common host workflow and outcomes on the candidate's native Windows NFS, macOS NFS and Linux FUSE paths. Run the affected platform suites on their own hosts, and preserve existing WSL2 behavior where reached. Use identical portable expectations for edits, capture/install/continued use and custody, with named platform-specific checks rather than skipped assertions. |
| W9. Independent Workspaces | With at least two simultaneously attached Windows Workspaces on the same eligible Store, prove independent handle routing, file views and overlays. Commit and then unmount one while the other remains usable and can publish. Qualify Store writer coordination and verify a still-bound reader separately from a fresh reader. An independent Branch reader alone does not prove parallel client use. |
| W10. Release and upgrade | Qualify the actual version-matched artifacts on clean installs and each supported upgrade path. Keep compatible Store/Branch data, after clean close and reopen, and refuse incompatible inputs without a guessed migration. For the first native release, state that no prior native upgrade exists and verify installation and supported existing-Store adoption. The versioned manual, public API/CLI, release record and support inventory must agree on supported rows, limitations, evidence and the owner of ongoing coverage. |

## Continuing qualification

Apply the [release requirements](../../policy/release-policy.md#release-requirements)
and use the [existing check lanes](../../develop/test-speed.md#1-two-kinds-of-run).
Before accepting changes that reach the supported route, run its affected
native and shared-route checks at the final source identity. Before releasing
it or keeping a support claim in a later release, record the applicable
W1–W10 results against that release candidate. A supported row with a failed
or unrun required gate does not pass; a proposed scope change needs explicit
review, not a weaker assertion after a miss. The existing local process
applies; this proposal does not turn CI back on.

Use the [engine check procedure](../../../engine/AGENTS.md#checks-and-completion):
build tests with `--no-run` first, then run each selection with an explicit
wall timeout no greater than 120 seconds. No full pass is inferred from a
guard scan. Normal is not a new power-loss guarantee; Durable is not run.

A ready line or visible drive letter alone passes no writable gate. P1
read-only evidence cannot close P2/P3, and a detached-client or single-Workspace
preview cannot close P4/P5. When a required case is unavailable, report not run
and the missing mechanism.

[mount]: https://learn.microsoft.com/en-us/windows-server/administration/windows-commands/mount
[umount]: https://learn.microsoft.com/en-us/previous-versions/windows/it-pro/windows-server-2012-r2-and-2012/cc753051(v=ws.11)
