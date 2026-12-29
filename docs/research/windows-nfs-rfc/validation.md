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
6. Attach the same Branch twice under the same Store daemon. Write different
   files in both views and prove the second can do I/O while the first is
   blocked in its own prepare or drain. Commit and unmount the first. A fresh
   reader sees the result, the second keeps its binding, and the second can
   still Commit. Verify independent routing, handles and registration with the
   advertised discovery mode.
7. Exercise normal unmount with dirty writes and a busy client. After a
   conclusive Dirty/Busy refusal, read and write through the same client mount,
   then Commit normally. Exercise uncertain detach separately and check custody.
   On clean close, request product unmount and confirm actual detach. Follow
   the documented [Windows unmount procedure][umount] where the public flow
   calls for it. Prove client quiescence, request fencing, draining and final
   dirty state; a pre-admission dirty probe is not enough. Test explicit discard,
   force and their refusals; discarded edits must not enter the Branch.
8. Run loss, conflict and failure cases with independent fixtures. Do not infer
   crash recovery from normal stop, or absence of uncommitted data from a
   failed client read. Record what can be lost, what stays protected and which
   operations remain refused while custody is unresolved.

### Abrupt loss around unmount (W5 and W6)

Use separate private fixtures for each position below. Record the original
daemon identity, the Workspace, any client mapping and an independently
verified Branch head. Stop only the test daemon and verify its exit. A
failed connection or a reused PID or drive letter proves no ownership.
Run the direct TCP and Windows client cases separately.

| Point of interruption | Evidence to retain |
| --- | --- |
| After acknowledged terminal unmount, before daemon shutdown | Confirm the original mapping and Workspace have gone. Exercise explicit cleanup. Account for every remaining runtime file. Where the runtime is reclaimed, verify that only the idle instance disappeared and a sibling instance stayed usable. |
| With an acknowledged Commit followed by an unpublished edit | Record the lost Workspace and any remaining mapping. Verify the head and committed bytes through a fresh daemon and Workspace. The later edit must be absent from the Branch. Report what happened to its backing separately, without promising recovery. |
| With an unmount in flight or its result missing | Preserve the uncertain outcome. Check that cleanup cannot replay the request, infer discard or detach a replacement mapping. Resolve client and server ownership independently before reclamation. |

Also interrupt cleanup with an open file, changed backing or an unexpected
entry. Check which files survived, what the caller was told and whether the
published Branch is still readable. Distinguish clean release, partial cleanup
and retained state in the evidence.

## Review gates

| Gate | Required evidence |
| --- | --- |
| W1. Native entry and client | On each advertised configuration boundary, use public native artifacts and operations for Store/project/Branch setup, ownership checks, daemon startup and Workspace controls. In an ordinary session prove Windows mount, exact bytes, enumeration and reach from an application outside LayerFS Exec. Check diagnostics and explain unsupported names, case, metadata, links and locks. |
| W2. Workspace mutation and isolation | Exact results for create/write/append/truncate/rename/remove and supported attribute/link operations, short writes and errors. Independent Branch view unchanged before Commit; separate Workspaces share no mutable state. Read-only mode refuses every changing procedure without mutation. Retain explicit unsupported-operation results. |
| W3. Commit and installed view | Protocol NFS COMMIT does not publish history. Qualify Windows client preparation and reply-frontier ordering before engine capture; preserve later mutations. Verify Branch contents independently, post-install read/list/attribute visibility and a second successful Commit without rebuilding the Workspace. A detached-client-only preview is not same-mount qualification. |
| W4. Existing Commit outcomes | Unchanged, moved-head merge, merge conflict, live overlap and known publication followed by installation failure keep the shared engine meanings. Exercise lost reply and uncertain custody without automatic replay. Do not turn an unknown publication into a refusal, success or guessed cleanup. |
| W5. Unmount, discard and abrupt loss | Prove client preparation, flush, detach, fencing and final dirty state, including a write racing the dirty probe. A conclusive Dirty/Busy refusal has no terminal effect: prove I/O on the same attached mount and a subsequent Commit. Report uncertain or partial detach separately and retain custody. Exercise normal close, discard and force/refusal. After proven daemon death, clear stale mounts/records and rebind published history without claiming overlay recovery. Cancellation, EOF and client disconnect are not Commit or discard. |
| W6. NTFS and GC custody | Check owner/private permissions, path/sidecar identity, redirection/link refusal, writer locks and contention, writable-open fallback rejection and Normal settings. Active bases/captured state stay protected through Commit and failures; known release permits normal reclamation. Unsupported filesystem or cross-kernel access still fails closed. |
| W7. Discovery and trust | Prove loopback-only operation, no export enumeration, external registration or forwarding, and shutdown under incomplete requests. For advertised Portmapper discovery prove default off, both transports, mappings and either-port conflict. Qualify private control and data admission separately, including keeping mount admission private and refusing ungranted access. A trusted-host demo alone is not a pass; prove isolation for any account-level claim. |
| W8. Shared-route regression | Compare the common workflow on native Windows NFS, macOS NFS and Linux FUSE and keep affected WSL2 behavior. Prove the public host `workspace.exec` result and `workspace.cancel` targeting, isolation and continued mount use, separately from external application access. Use the same portable assertions for files, capture/install, custody and [resource behavior](#resource-qualification), with named platform-specific checks rather than skipped assertions. |
| W9. Independent Workspaces | Attach two writable Windows Workspaces to the same Branch of one Store under the same daemon. Write distinguishable changes. While one waits in its own non-publication client preparation or drain, prove the other still does file I/O. Commit and close the first; the still-bound second keeps its own view while a fresh reader sees publication, and the second can still Commit. Test the existing Store writer coordination separately; overlapping clients do not imply concurrent Store writers. |
| W10. Release and upgrade | Qualify version-matched artifacts on clean installs and supported upgrades. With an older daemon holding an active Workspace, unsupported mixed-build use must refuse safely: no silent takeover, force detach or state change, and the old mount remains usable. Online upgrade is not required. After clean close, qualify upgrade and reopen of compatible history; refuse incompatible inputs without guessed migration. For the first native release, verify installation and supported existing-Store adoption and record that there is no prior native upgrade. Align the manual, public API/CLI, release record and support inventory with qualified rows and an upkeep owner. |

## Resource qualification

Pin the public workflow, timer boundaries, builds, hosts, cache state and
sample plan under the [measurement policy](../../policy/agent-measurement-policy.md)
before running. Check fresh mounts and sustained same-mount edits and Commits.
Keep the edit fixed and grow the untouched tree: use two sizes at least 10×
apart above relevant thresholds and report growth per doubling. Vary changed
bytes and active Workspaces separately. Check exact results and count the work
performed, not just latency. No full-tree materialization, hidden total cap
or route-wide wait for one Workspace outside the existing Store writer boundary.

Record raw and relative wall time, peak/retained RAM, stored/written bytes,
cache size/lifetime, CPU time and threads. State limits and behavior beyond
them. Agree applicable budgets before running; missing metrics are unknown,
not zero, and unrun required cases do not pass. Compare equivalent work and
scaling, not equal milliseconds on different OSes. A resource trade-off
requires quantified owner review; this RFC makes no speedup claim.

## Continuing qualification

Apply the [release requirements](../../policy/release-policy.md#release-requirements)
and use the [existing check lanes](https://github.com/Ephemeral-AI-Lab/layerfs/blob/43945559dc2b85749812ae59916b4fac4ec44c1e/docs/develop/test-speed.md#1-two-kinds-of-run).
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
