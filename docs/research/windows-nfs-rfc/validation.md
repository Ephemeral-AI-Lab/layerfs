# Acceptance plan: Windows NFSv3 Branch export

> **Status:** Proposal; acceptance requirements for a future candidate, not a released product contract.

This is a test plan, not an install or build recipe. No exporter ships with
this RFC. Start validation only when a public implementation under review
provides a source pin, documented build and command syntax, and a deterministic
fixture. The [experiment observations](evidence.md) are not a substitute for
any required row below.

## Candidate handoff

Supply enough information for a reviewer to repeat the run from the public
candidate: full source revision and artifact provenance, supported Windows
edition/build and Client for NFS prerequisite, native toolchain and build
flags, explicit exporter arguments, fixture contents or digest, and separate
instructions for direct TCP and discovery. Record whether the serving and
mounting processes are non-elevated, in the expected integrity context, and
in the same logon context as Explorer. Record pass, fail, and not-run
separately; keep raw local paths, credentials, export names and file handles
out of the receipt.

Use a newly created **disposable, owner-controlled, local NTFS fixture** with
one stored Branch, a known file and representative directory entries. Use
separate scratch and database inputs for negative tests. Do not change ACLs,
registry or firewall on an operator's system to get a pass, touch another
export, or delete unknown scratch, locks or SQLite sidecars.

## Windows client walkthrough

1. Serve the recorded fixture under an ordinary account, first using direct
   TCP. Use a separate NFSv3 wire client to query the supplied TCP port, mount
   the advertised path, read the fixture and check EOF. Confirm discovery is
   off and the program owns no socket on port 111.
2. After an orderly stop, start a second run with explicit discovery if both
   loopback sockets on port 111 are free. Do not stop or reconfigure an
   existing service to make those ports available. From ordinary PowerShell,
   use the installed [Microsoft mount command][mount], with `-o anon -o nolock`,
   the announced export name in a `\\127.0.0.1\<export-name>` UNC path
   and an unused drive letter. Do not put a TCP port in the UNC path.
3. Open that drive in ordinary Explorer. Verify it lists the intended
   directory and that `hello.txt` (or the candidate's equivalent fixture)
   can be read with the expected bytes. Record this separately from wire
   client results. A visible drive letter alone is not a content check.
4. Use [Microsoft's unmount command][umount] for only the drive created by
   the test. Then stop the exporter normally. Check process status, closure
   of the data listener and both discovery sockets, and release of the
   recorded root registration and owned backing. For alternate failure
   outcomes report exactly what is retained; do not guess or manually clear it.

## Review gates

| Gate | Required proof |
| --- | --- |
| W1. Native client | Reproduce ordinary-session mount, Explorer enumeration and an exact byte read on the declared Windows and Client for NFS build; repeat on the oldest proposed baseline before advertising it. Record any case, name or symlink and reconnect limitations. |
| W2. Read-only, stable root | With the independent client, check exact bytes/EOF, a wrong export name, and refusal of `WRITE`, create, rename, remove and attribute changes. Verify the stored Branch is unchanged by the client. Advance only the test Branch through a separately authorized path and verify the running export keeps the original root. |
| W3. Discovery | Check TCP and UDP `GETPORT` results using both an explicit and an OS-selected data port, plus default no-discovery behavior. Prove IPv4 loopback only, TCP data mappings only, no export enumeration, no update or forwarding, and refusal when either requested port 111 socket is occupied. Check bounded stop with a partial TCP record and readiness/error reporting if discovery dies. |
| W4. NTFS/SQLite custody | On disposable fixtures check wrong owner, non-private permissions, redirected paths, additional links, main/sidecar identity, existing versus absent writer locks, and two-process contention. Verify writable admission rejects SQLite fallback and the Store profile stays Normal. Verify unsupported filesystems/routes still fail closed. |
| W5. Root and shutdown custody | Prove an active export prevents GC of its root, and Enter or EOF releases it after draining connections. Exercise repeat launch, scratch collision, bind/announce/close failure and forced exit separately. Demonstrate how an unknown owner is retained without unsafe cleanup. To claim automatic recovery, prove safe owner identity across PID reuse and restart. |
| W6. Regression and support | Test the declared Windows toolchain and baseline, and the reached macOS and Linux routes on their own platforms. Keep Unix behavior, opt-in defaults and the support matrix unchanged until approval. Follow the [bounded engine test procedure](../../../engine/AGENTS.md#checks-and-completion). Normal is not a power-loss guarantee; Durable is out of scope. |

A successful TCP connection or a ready line does not meet W1. A normal stop
does not meet W5's forced-exit requirement. If a gate cannot be run, mark it
not run and name the missing proof in the review.

[mount]: https://learn.microsoft.com/en-us/windows-server/administration/windows-commands/mount
[umount]: https://learn.microsoft.com/en-us/previous-versions/windows/it-pro/windows-server-2012-r2-and-2012/cc753051(v=ws.11)
