# Native Windows NFS Workspace RFC

> **Status:** Proposal package for review; no target release selected. Not a released product contract.

The target is a **native Windows read-write NFSv3 Workspace hosted by the
LayerFS daemon**, backed by an existing local SQLite Store and stored Branch.
Use the existing Workspace control path for explicit LayerFS Commit and
unmount. Read-only remains a mode and early milestone, not the endpoint.
Native daemon startup, control transport and the necessary Workspace routing
are part of this proposal; broad machine/worker/Sandbox parity is separate.

The existing NFS route already serves daemon-owned writable Workspaces on macOS. Windows
feasibility observations establish only an independent read and a client mount,
not a writable or committed Windows workflow. Nothing in this package changes
the current support matrix or install route.

| Read | Purpose |
| --- | --- |
| [RFC](RFC.md) | Goal, scope, reusable architecture, risks, implementation slices and decisions requested. |
| [Workspace contract](workspace.md) | File writes versus Branch publication, control operations, Commit preparation and failure/stop custody. |
| [NFS server reuse](reuse.md) | Shared server boundary and Windows adaptation. |
| [Evidence](evidence.md) | Observed feasibility, existing public capabilities and the Windows proofs still missing. |
| [Acceptance plan](validation.md) | Repeatable public candidate requirements and gates for writable operation, Commit and client compatibility. |

**Review the lifecycle before enabling writes.** A successful file save is not
a LayerFS Commit; a clean-looking server is not proof that the client has
flushed its writes; a control caller exiting is not permission to discard a dirty Workspace.

This package is documentation only. It cites public specifications, vendor
documentation and LayerFS contracts in this tree. A reviewer does not need
unpublished material; a future implementation must bring its own public
source pin, commands and evidence.
