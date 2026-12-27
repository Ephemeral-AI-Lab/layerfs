# RFC: Native read-only NFSv3 Branch export on Windows

> **Status:** Proposal for review; no target release selected. Not a released product contract.

## Decision requested

Should LayerFS offer an opt-in export that lets a user browse one stored Branch
in Windows Explorer without running the LayerFS daemon or serving through WSL2?
Start with **one read-only export, on IPv4 loopback, from an existing SQLite
Store on local NTFS**. The first candidate would target Windows x64. Decide on
the Store, lifetime and local trust boundaries before choosing implementation
patches or declaring a supported Windows baseline.

One Windows machine demonstrated the basic path; see the [experiment
observations](evidence.md). This RFC does not change the [Windows WSL2 install
route](../../install/windows-wsl2.md), the [machine support table](../../../control/SUPPORT.json),
or the [macOS NFS daemon route](../../architecture/engine/kernel-routes/nfs.md).

## Scope

- A foreground exporter selects one existing project and stored Branch by
  name. It captures the committed root at bind time. Advancing the Branch
  later does not change that export; browsing never creates a Commit.
- Reuse LayerFS mount and Store boundaries rather than materializing the
  filesystem. Windows owns the optional drive mapping; LayerFS does not
  install Client for NFS, start a system service, or run the mount command.
- No writable NFS or native Windows host/worker/Sandbox support. No new
  installer, SDK or default route. No LAN, IPv6, UDP NFS, NFSv4, Network Lock
  Manager or Kerberos support in this scope.
- No PostgreSQL or network, cloud/reparse-backed, or cross-kernel SQLite
  access. No schema, persistence-profile, firewall, registry or UAC changes.

## Proposed lifecycle

| Stage | Behavior to review |
| --- | --- |
| Admit | Check the explicit existing Store, project, Branch and per-run private scratch location. Obtain Store authority from an owner-controlled record, not from the network or command-line secret arguments. Refuse unsupported backing or custody before serving. |
| Hold | Take a Store registration that protects the selected immutable root from reclamation. Prepare disposable Workspace backing separately from the Store. Never reuse, adopt or delete an unrelated file after a name collision. |
| Serve | Listen on one TCP endpoint bound only to `127.0.0.1`. An explicit data port is used as requested; otherwise the OS selects a free port. MOUNT v3 and NFSv3 share the endpoint. Require the exact announced export path for MOUNT; leave MOUNT enumeration empty. Mutating NFS requests return `NFS3ERR_ROFS`, with no Store or published Branch change caused by those requests. |
| Discover (optional) | With explicit consent, bind both TCP and UDP on `127.0.0.1:111`. Serve only Portmapper v2 `NULL`, `GETPORT` and `DUMP`; advertise MOUNT v3 and NFSv3 over TCP and no export names. Do not accept mapping updates or proxy calls. If either socket cannot bind, fail rather than silently falling back. Default operation does not own port 111. |
| Report ready | The Store registration and requested listeners must be usable before the operator receives the endpoint and a fresh, non-enumerable export path. A successful TCP bind alone is not readiness. Loss of requested discovery while serving must be visible, not reported as healthy. |
| Stop | On an orderly foreground stop, stop discovery, cancel and drain NFS work, revoke the mount, close the Workspace and release the registration. Remove only backing within proven ownership. The operator should unmount their drive before stopping. Do not retry a failed operation or guess whether an uncertain cleanup succeeded. |

The relevant wire protocols are [NFSv3 and MOUNT](https://www.rfc-editor.org/rfc/rfc1813.html)
and [Portmapper v2 (RFC 1833, §3)](https://www.rfc-editor.org/rfc/rfc1833.html).
Windows can use its installed [Client for NFS mount command](https://learn.microsoft.com/en-us/windows-server/administration/windows-commands/mount)
from the same ordinary logon context as Explorer. The UNC name carries the
server and export name, not a port. An explicit-port client remains useful
for independent tests with discovery off.

## Safety and ownership

**A read-only client does not mean a read-only Store.** Local LayerFS custody
must be able to write the internal mounted-root registration and release
it on shutdown. Do not replace that lifecycle with a read-only connection
that cannot participate in GC. Keep [Normal/WAL/`synchronous=NORMAL`](../../architecture/engine/store/sqlite.md#session)
and existing publication rules. Refuse an actual read-only SQLite open when
a writer was required. This is neither filesystem mutation by the NFS client
nor a new power-loss guarantee.

**Native NTFS admission is a separate decision.** Retain the [one-kernel
rule](../../../AGENTS.md#where-calls-run). The new filesystem admission needs
a private Store owned by the serving account, local NTFS backing, identity
checks that rule out path or link substitution, checked SQLite sidecars, and
a coordinated writer lane that preserves existing SQLite locking. List the
entry points that gain admission; do not infer support for all Store calls
from a successful export. Any new Windows-only unsafe boundary needs separate
owner approval and guard coverage.

**Loopback is not account authentication.** Other local processes can query
discovery. A process given the export path can request access. Keep the path
and file handles out of logs and receipts. The proposed anonymous/AUTH_SYS
route does not authenticate a Windows account or encrypt traffic; the
[ONC RPC specification](https://www.rfc-editor.org/rfc/rfc5531.html) treats
AUTH_SYS credentials separately from stronger mechanisms. If access must be
isolated from untrusted local users or processes, require stronger admission
before releasing to that audience. Bound discovery framing and connection
lifetime; no RPC request should select a Store path or change mappings.

**Forced exit has different custody from orderly stop.** A process can die
after it protects a root and before it releases it. Retain the registration
when owner death cannot be proved; a missing PID, a restart or elapsed time
alone is not proof. This can leave reclamation blocked. Require an explicit,
PID-reuse-safe recovery and cleanup contract before production adoption, or
accept a deliberately constrained preview that reports retention and refuses
to guess. Startup failures must distinguish resources known to be released
from those whose ownership remains uncertain.

## Alternatives

| Option | Trade-off |
| --- | --- |
| Keep WSL2 as the only Windows route | No new native custody or product surface. Keep it as the general LayerFS workflow regardless of this RFC, but it does not deliver direct native Branch browsing in Explorer. |
| Adopt direct TCP first | Keeps the export useful to explicit-port clients and lowers the initial review burden. It does not demonstrate the built-in Windows mount route, whose documented syntax has no MOUNT/NFS port override. |
| Use a general system portmapper or only a fixed NFS port | A shared mapper adds registration, installation and cross-process lifetime decisions; a fixed NFS port alone does not provide the MOUNT mapping. Neither fits a process-owned, opt-in discovery endpoint. |
| Implement a native writable route now | Requires significantly broader Workspace, cache coherence, Commit and failure proofs. Defer it to a separate proposal. |

## Review order and outstanding decisions

1. **Platform and Store owners:** Is a standalone read-only route useful?
   Approve the NTFS custody scope, local trust boundary and any native API
   allowances. Keep defaults and Unix admission unchanged.
2. **Store and engine owners:** Review direct TCP export and its binding
   lifecycle. Decide whether known retention after abrupt stop can be accepted
   for a preview, and whether the exporter or operator creates each private
   scratch directory. Require evidence of exact ownership and cleanup.
3. **Windows client reviewers:** Decide whether opt-in ownership of TCP+UDP
   port 111 is acceptable or whether to land direct TCP alone. Verify Windows
   editions, client behavior and Unix non-regression under the
   [acceptance plan](validation.md).
4. **Release owners:** Decide separately whether to ship the command and what
   to support. Update the public architecture, CLI and support matrix only
   for the accepted, qualified route.
