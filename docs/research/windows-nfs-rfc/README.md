# Native Windows NFS Workspace RFC

> **Status:** Proposal package for review; no target release selected. Not a released product contract.

The target is a **first-class native Windows NFSv3 Workspace route**, at the
same support level as macOS NFS and Linux FUSE for the shared host workflow.
The native LayerFS daemon owns the writable Workspace over a local NTFS SQLite
Store and stored Branch. Use the existing control path for explicit LayerFS
Commit, same-mount continuation and safe unmount. Read-only is an early
milestone and mode, not the endpoint.

Equal support includes native installation and public Store/Branch setup,
independent overlapping Workspaces, named release configurations and ongoing
regression coverage. It does not imply that every host has the same machine,
worker, Sandbox or Store capabilities. Windows feasibility observations only
establish an independent read and a client mount. This proposal does not change
the current support matrix or the existing WSL2 route.

| Read | Purpose |
| --- | --- |
| [RFC](RFC.md) | Equal-support objective, scope, reusable architecture, risks, implementation slices and decisions. |
| [Platform baseline](support.md) | What macOS, Linux and WSL2 ship, what has been verified, and which comparisons apply to the Windows route. |
| [Workspace contract](workspace.md) | File writes versus Branch publication, control operations, Commit preparation and failure/stop custody. |
| [NFS server reuse](reuse.md) | Shared server boundary and Windows adaptation. |
| [Evidence](evidence.md) | Observed feasibility, existing public capabilities and the Windows proofs still missing. |
| [Acceptance plan](validation.md) | Repeatable, release-blocking checks for the native workflow, artifacts and shared-route regressions. |

**Review the lifecycle before enabling writes.** A successful file save is not
a LayerFS Commit; a clean-looking server is not proof that the client has
flushed its writes; a control caller exiting is not permission to discard a dirty Workspace.

This package is documentation only. It cites public specifications, vendor
documentation and LayerFS contracts in this tree. A reviewer does not need
unpublished material; a future implementation must bring its own public
source pin, commands and evidence.
