# Windows UNC controller

> Experimental MSVC build for a provisioned Windows host.
> This page describes the Windows Rust call table and its CLI. The controller
> uses an existing Windows Client for NFS installation.

The CLI and Rust SDK select the same [Windows call table](../../../../api/crates/layerfs-api/src/families/windows/mod.rs)
at compile time. The two [Home calls](../../../../api/crates/layerfs-api/src/families/windows/home/mod.rs)
share their implementations with Unix. The table also exposes `project.init`,
`branch.fork`, `commit.get`, `store.create` and five
[Workspace calls](../../../../api/crates/layerfs-api/src/families/windows/workspace).
The [table tests](../../../../api/crates/layerfs-api/tests/support/windows_table.rs)
check the Windows files on both platforms and the live call order on Windows.

Windows supports `home.init` and the short and detailed forms of `home.get`.
It rejects `--with tree` and `--with platforms`, even after a Store is created.
The [Home contract tests](../../../../api/crates/layerfs-api/tests/calls/contract.rs)
also verify that `home.log` and `home.clear_log` are absent on Windows.

Each CLI process can use a private local controller or accept an explicit
controller on stdin. Start with [a local Store](#prepare-a-new-local-store)
and [separate CLI processes](#separate-cli-processes). Windows Client for NFS opens
a letterless UNC share on the same host. It uses the existing
[NFSv3 server](../../engine/kernel-routes/nfs.md) over loopback. There is no
WSL, drive letter, Sandbox runtime, host worker or WinFsp in this path.

## Reproduce with the public SDK

The [Windows example](../../../../api/crates/layerfs-api/examples/windows_nfs_example.rs)
is a single-use caller of the public Rust SDK. It needs no test harness,
database seed, worker, system service registration or interactive desktop.
Use the same clean source revision, MSVC target and build stamps as the
[service build](../../engine/daemon/README.md#windows-foreground-startup).
Build its example with
`cargo build --release --locked -p layerfs-api --example windows_nfs_example`.
Put the executable from the release `examples` directory beside
`layerfs-service.exe` in a trusted package directory. The same package
can contain `layerfs.exe` for the individual calls below.

On the test machine use an ordinary user on a trusted private host with
the built-in Client for NFS running and default anonymous UID and GID.
Select an existing private NTFS parent as described below and two unused
loopback addresses for TCP and UDP port 111. The following command uses
example names. The caller must reserve both addresses for the duration.

```powershell
.\windows_nfs_example.exe D:\private\proof 127.0.20.9 127.0.20.10
```

The example creates a fresh `review` directory. It prepares an empty
project and task Branch, opens a writable UNC, writes and enumerates
`receipt.txt`, commits on the live mount and checks the installed
view. It then drains its only client, closes the export and Workspace,
waits for confirmed service exit, starts a new service and mounts
read-only. It compares the exact Commit and all 70,169 deterministic
bytes, drains and closes again. Exit zero requires both clean service
exits and two verified `CLEANED` receipts. Keep the remaining directories
and records on every outcome. A missing answer never authorizes another
attempt or deletion. This single-user example cannot demonstrate
isolation from a second local account.

## Prepare a new local Store

Use a new private root on a fixed NTFS disk and a stable, existing
source folder outside it on that same disk. The root and descendants
must grant inheritable full access only to this user and optionally
SYSTEM. Never change a shared directory to meet this precondition.
[Store admission](../../engine/store/sqlite.md) checks identity and
permissions without changing them. A new project refuses a source that
contains the controller root or is inside it, including the session
directory beside Home. [The CLI test](../../../../api/crates/layerfs-api/tests/windows_workspace/local.rs)
also accepts a sibling with a common name prefix.

With both paths prepared, use a non-elevated PowerShell session. These
sample paths must be replaced with the caller's own private locations.

```powershell
$env:LAYERFS_ROOT = 'D:\private\sample'
$env:LAYERFS_CALLER = 'example'
.\layerfs.exe home init --detail --json
.\layerfs.exe store create shop --detail --json
.\layerfs.exe project init shop/web D:\private\source --detail --json
.\layerfs.exe branch fork shop/web work --detail --json
```

Stop at the first error. The matching Rust calls use `name` for Store
creation, `project` and `folder` for Init, and `project` and `name` for
fork. The optional Init timeout is positive milliseconds. A fork starts
from main by default and accepts `from` and `at`. Supply `detail=true`
to inspect the Normal profile. The [native call-table tests](../../../../api/crates/layerfs-api/tests/windows_workspace/local.rs)
check refusals and the installed history in an isolated root. Keep an
unresolved home or Store intact. Remote Stores remain unsupported.

The [Windows importer](../../engine/project-init/README.md#native-windows-import)
includes regular files, hidden or ignored entries and empty subdirectories.
Close writers first. Use a source with no reparse points or hard links.
Repeating Init with the same name and folder verifies the existing project.
It does not rescan that folder. Changes under the mounted Workspace leave
the original source untouched. The [standalone CLI test](../../../../api/crates/layerfs-api/tests/windows_workspace/direct_cli.rs)
imports a populated root, edits a mounted file, commits, starts a new
service and checks the fresh mount and the original bytes.

## Separate CLI processes

A private installation can run the five Workspace calls without a
controller program. Use the local project and task Branch from the previous
section. Keep `layerfs.exe` and the matching `layerfs-service.exe` together.
Use the same non-elevated account and `LAYERFS_ROOT` for every command.
The client, Home and Store must satisfy the requirements above. Close other
writers and keep the detailed answer out of shared terminals and logs.

Run each step once, stop on error and retain the Workspace handle. The
example assumes the only writer belongs to this client. Use an unused
file name. The private mount path is in the detailed answer.

```powershell
$offer = .\layerfs.exe workspace mount shop/web work --host --writable --detail --json | ConvertFrom-Json
if ($LASTEXITCODE -ne 0) { throw 'Mount was not confirmed' }
$ws = $offer.workspace
$path = Join-Path $offer.path 'note.txt'
$file = [IO.File]::Open($path, 'CreateNew', 'Write', 'None')
try {
    $data = [Text.Encoding]::UTF8.GetBytes('native write')
    $file.Write($data, 0, $data.Length)
    $file.Flush($true)
} finally { $file.Dispose() }
.\layerfs.exe workspace status $ws --detail --json
```

For a live Commit, quiesce every writer and provide the complete JSON list
of regular files needing write-out on standard input. See the
[live client conditions](#commit-on-a-live-writable-export). Save the
attempt key before issuing the single request.

```powershell
$key = [guid]::NewGuid().ToString('N')
'["note.txt"]' | .\layerfs.exe workspace commit $ws --attempt $key --flush-files-stdin --detail --json
```

In a fresh process use `layerfs commit get shop/web --attempt $key --detail --json`.
The result comes from the local Store even after the service exits. The
[miss rules](#find-a-commit-after-a-lost-answer) also apply here.

To close the export, finish all file access and verify delivery. Use
`layerfs workspace status $ws --observe-unc --json` to observe the UMNT
count. After the last client handle closes, wait for a later UMNT reply
as described in [the closure procedure](#one-write-and-commit). An
observation failure or lack of delivery proof leaves the Workspace in
custody. Issue `layerfs workspace unmount $ws --confirm-unc-closed --json`
once. Only `export_closed` confirms a drain. A Commit after this drain
takes no writer list. To preserve additional edits, Commit and check the
outcome before finally running `layerfs workspace unmount $ws --detail --json`.
**That final command destroys the closed Workspace and loses uncommitted
changes.** A live export stays protected by `Dirty` or `Busy`.

For readback, omit `--writable` on a new mount of the same Branch. Check
the returned Commit and read the file through the new private path. Drain
and release that Workspace independently. Each mount starts its own
foreground service at one generated loopback address. A port conflict
stops that attempt. The service owns its bindings after the launcher exits.
After the last one closes, the service can retire on its quiet timer.
Terminal unmount confirms logical Close. Its separate cleanup field
reports evidence for the numeric overlay alone. Neither field confirms
process exit.

The [private local records](../../control/home/README.md#native-windows-cli-controller-records)
bind a controller to this Home and Workspace. The service setup key stays
on its setup pipe. `--controller-stdin` explicitly selects the external
controller route below. Do not combine the two stdin options. Missing,
invalid or stale authority cannot start a replacement service for a follow-up
call. No command takes a control key on its command line. Preserve the
whole runtime after an uncertain result, including a partial launch or
missing receipt. Missing evidence leaves cleanup unknown.

## Setup and authority

This procedure covers an external controller. It keeps the existing
stdin route available to Rust and other trusted owners.

Use a non-elevated process on a trusted test host with Windows Client for NFS
enabled. Supply a [private home](../../control/home/README.md#windows-record-checks),
a separate state directory, a PostgreSQL or installed private NTFS SQLite
Normal Store and an existing project with a task Branch.

For the local Store use [`layerfs_api::WindowsNfsSession`](../../../../control/crates/layerfs-workspace/src/route/windows/session.rs).
Install the [matching service](../../engine/daemon/README.md#windows-foreground-startup)
beside the Rust caller as well as the CLI. Choose an existing private,
stable, local NTFS runtime parent disjoint from the home. The caller is
responsible for its privacy and disk placement. The state directory, its
sibling with suffix `.guard` and the reserved sibling `unused-mounts` must
be absent. Use an ordinary absolute drive path with backslash separators.

1. Call `WindowsNfsSession::start(root, "shop/web", state)` once. It checks
   the installed project, starts the sibling service, supplies a private
   [setup](../../engine/daemon/control-calls.md#windows-direct-nfs) on stdin
   and verifies Hello. No key is written to disk by the session.
2. For each Workspace, reserve a distinct `127.0.x.y` address with both
   final octets in 1 through 254 and both TCP and UDP port 111 available.
   `session.controller(address)` creates the initial private map with a
   fresh Workspace ID. This call makes no network reservation. Serialize
   the value with `layerfs_api::json::print`. Use the fields described below.
3. Keep the owner alive. After verified client drains and terminal closes
   for **all** Workspaces, call `session.finish()` once. This releases
   the guard and waits up to six seconds for that child to exit, then up to
   one second for its idle marker. Confirmation releases the private
   Store, record and runtime pins even while the closed session object
   remains alive. A missing confirmation is unresolved.
   Dropping the owner never requests unmount or discard. Retain runtime
   files, including the empty guard, on all outcomes. Use fresh names,
   authority and discovery addresses for a restart.

The raw foreground protocol is also used by the PostgreSQL fixture.
The Windows SDK session only accepts local installed projects.

For each call set a caller through `--caller` or `LAYERFS_CALLER`, select
the same private `LAYERFS_ROOT` and send one UTF-8 JSON object through a pipe
to `--controller-stdin`. In a direct Rust call, pass that JSON as the
`controller` text argument. Keep the object, setup and detailed mount answer
out of process arguments and logs. Neither `--controller` nor
`--controller-from` accepts a credential. Do not capture stdout in a shared
transcript. The call trace records the stdin switch and byte count.

| JSON field | Value |
| --- | --- |
| `store` | Local Store alias in `<store>/<project>`. The daemon setup selects the actual Store. |
| `port` | Integer from 1 through 65535 for the control listener on 127.0.0.1. Keep this value when the mount returns a different NFS port. |
| `client`, `server` | Client private key and daemon public key for this control channel. |
| `instance` | Daemon incarnation from the first authenticated Hello. |
| `workspace` | Controller-generated fresh Workspace ID, without the `host:` prefix. Keep it for the lifetime of this binding. |
| `namespace` | Omit for mount. Then supply the positive integer returned by Bind. |
| `mount` | Omit for mount. Keep the returned nonzero decimal **string** for observation, rename, live Commit and closure. |
| `flush_files` | Optional on Commit alone. The [live procedure](#commit-on-a-live-writable-export) requires the complete nonempty list of quiesced files. |

Each key, instance and Workspace ID is 32 bytes encoded as 64 lower-case
hex digits, excluding all-zero values. Unknown or duplicate fields are
refused. Each call opens one connection and checks the expected instance
before dispatch. Never substitute a new instance in an old receipt.

## Matching installations

Use the [versioned build procedure](../../engine/daemon/README.md#windows-foreground-startup).
Keep the original pair together in a trusted directory. Each CLI or Rust
call-table process needs the corresponding `layerfs-service.exe` beside
its own executable. The controller checks the instance, source revision,
dirty flag and digest of the service on each new authenticated connection.
These checks cannot establish package provenance. An operator must still
verify the distribution. A raw control-channel user owns its own pairing.

If the companion is absent, unmarked, unreadable or different, expect
`Unavailable` before the Workspace operation. Use the original installation
to finish active Workspaces. Verify client closure, unmount and retain
the reported backing files. End that service only after all Workspaces
are closed. Start a new service with a fresh state directory and credentials
and reopen the compatible Store with a fresh Workspace. Check its committed
head and bytes. A changed controller never forces an upgrade of a live offer.

The five Windows Workspace calls can be refused before the service
confirms its build. During dispatch they validate a recognized earlier
[Home layout](../../control/home/README.md#opening-a-home) and keep its
marker and id. They skip built-in machine creation for that earlier
layout. The redacted call log still records the outcome. A new empty
home is initialized as usual. A foreign marker is still refused.

Only use the original installation for other calls while its service is
active. An ordinary Home open can adopt an earlier compatible layout,
which the older owner may then refuse. Close all Workspaces and finish
that owner before using the newer installation for ordinary calls.
No request is sent a second time with an older protocol.

## One write and Commit

The following fragments show the CLI words under `layerfs workspace`.
Every row takes the stdin option and the same caller. Use `--json`.
The controller must capture the first answer with `--detail` privately.

1. Run `mount shop/web work --host --writable --controller-stdin --detail --json`.
   The project must belong to the named Store. Use a task Branch such as
   `work`. The published line `main` is reserved. Omitting `--writable`
   gives a read-only export. The short answer includes `workspace`,
   `namespace`, `mount`, `outcome` and `read_only`. The long answer includes
   the private `path`, NFS `port` and starting `commit`. Preserve the returned
   `host:<id>` as `$ws`. Do not replace the raw Workspace ID in the envelope.
2. Open the entire returned UNC path in the Windows client. A writable
   mount uses `\\host\layerfs\<private>`. Keep the last component private.
   The listed `layerfs` directory by itself has no visible children.
   Use matching controller and service builds. Verify actual file access.
   `offered` and `Attaching` describe the server. They say nothing about OS
   readiness or client writes. A port conflict fails this request. After a
   successful Bind followed by a refused export, retain the returned
   binding information and investigate before taking any further action.
3. Write files. Ordinary path renames use Windows Client for NFS directly.
   For the explicit same-directory controller operation use
   `rename $ws stage/note receipt.txt --controller-stdin --json`. It needs
   the exact live, writable UNC attachment. Both arguments can be ASCII
   paths relative to the mount. Use a slash or backslash between names.
   Both can also use an [existing, verified drive alias](#renaming-through-windows).
   The destination may also be a single free leaf in the source directory.
   The parent spelling must match exactly, apart from the separators.
   Devices, traversal, reparse points, case-only
   changes, existing targets and cross-directory moves are refused.
   [The native operation](../../engine/bridge/README.md#windows-attachment-records)
   sends one handle-relative request. Neither path replays a failure or
   substitutes a copy and delete.
4. Flush all writers, close clients and independently check the server view.
   `status $ws --observe-unc --controller-stdin --json` samples UMNT reply
   counts. A probe can change them. They cannot prove delivery or closure.
   On a private Windows Client for NFS export, record the count after
   the last file access. Keep serving until a later reply before releasing
   the export. Otherwise the redirector can still be trying to reach its old
   port when the next share opens, even on a different loopback address.
   The native tests allow 23 seconds for either a normal release or the
   recovery sequence below. A lost observation,
   uncertain closure or missing delivery proof means stop and keep the
   binding. Never resend a mutation or the close request.
5. Run `unmount $ws --confirm-unc-closed --controller-stdin --json`.
   This drains only the [export](../../engine/daemon/control-calls.md#letterless-unc).
   Expect `outcome=export_closed` and `unmounted=false`. Without explicit
   [client preparation](#commit-on-a-live-writable-export) an earlier Commit returns `Busy`.
6. Run `commit $ws --controller-stdin --detail --json`. A message is
   optional. Keep the returned Commit ID. The call publishes the Workspace
   frontier to its Branch. A lost reply leaves publication uncertain.
7. Run `unmount $ws --controller-stdin --detail --json`. The terminal call
   permanently destroys that closed Workspace, including uncommitted edits.
   Commit first to keep changes. A successful release reports
   `unmounted=true`. Only the matching
[terminal receipt](../../engine/daemon/control-calls.md#letterless-unc)
can report `cleanup=CLEANED` after the last owner closed SQLite and
verified that the new overlay is gone. This never includes the Store,
template, controller records or files from earlier runs. An occupied,
linked or replaced file prevents disposal. `cleanup=NOT_CLEANED` means
that cleanup was unconfirmed. Keep any remaining files. Do not replay
the successful unmount. Closing a client or losing the service never
supplies that proof.
8. To read back after a daemon restart, use fresh startup authority, a new
   Workspace ID and the same Store and Branch. Mount read-only, compare
   the exact Commit and bytes, then verify client closure, drain and unmount.
   A dead endpoint or a different instance reports `Unavailable`. Local
   overlays retained after a crash are evidence. They are never replayed.

An ordinary `unmount` while the writable UNC export is still active
reports `Dirty` for edits visible to the service. A clean live export
reports `Busy`. Both leave the export open. Neither establishes whether
Windows has buffered more writes. Follow the closure steps above.

## Find a Commit after a lost answer

Choose a fresh 32-hex attempt before each publication and save it before
sending the command. Omit `--attempt` to let the caller generate a key.
The commit progress event and detailed answer report the attempt. Keep
the project name and key even if the service stops. An attempt identifies
one publication. It never authorizes a retry.

```powershell
$attempt = [guid]::NewGuid().ToString('N')
layerfs workspace commit $ws --attempt $attempt --controller-stdin --detail --json
layerfs commit get shop/web --attempt $attempt --branch work --detail --json
layerfs commit get shop/web $id --detail --json
```

The first command uses the private controller input described above.
The queries read the installed local Store directly and need no live
daemon or controller. The shared [Commit lookup](commit.md#commitget)
accepts a full ID, a prefix of at least eight hexadecimal digits, or
an attempt. Select exactly one. Use `--detail` for the full ID and
`--branch` to check membership of a Branch history. `NotFound` means
there is no matching publication visible in that project and selected
history at read time. A running Commit can still publish. An unchanged
answer returns the existing head and creates no new attempt row.
Verify the project, message, ancestry and root before relying on a result.
For the first Commit on a new Branch the fork point is in `base` and
there is no `parent` yet. A later Commit points at its predecessor in
`parent`.

## Commit on a live writable export

Use this experimental procedure only when one trusted controller owns the
entire client and writer set. The service and the client must run in the same local
Windows logon, on the same Windows Client for NFS. Establish actual access
through the returned UNC root before starting.

1. Pause access through the answer. Finish application writes, close all
   writable handles and account for each file that may have buffered bytes.
   Close readers too when a peer may advance the Branch. A replacement
   needs the Windows client to go idle. Exclude memory mappings, other
   clients, untracked writers and changes with no live file path. If the scope is uncertain, keep custody and do
   not request a live Commit. The daemon cannot discover omitted writers.
2. Add `"flush_files":["report.txt","sub/notes.txt"]` to a copy of the private
   envelope, naming **all** such files. Use an array of distinct, existing
   regular files relative to the original writable offer, with ASCII names
   and slash separators. The manifest must fit one control record. File
   bytes never travel in that record. Do not put the manifest on argv.
3. Run `commit $ws --controller-stdin --detail --json` once. The daemon
   [opens and flushes](../../engine/bridge/README.md#windows-attachment-records)
   the listed files through Windows while NFS is still serving. An invalid
   mount or name, conflicting writer or failed flush refuses this Commit
   before capture. This list defines client preparation only. Commit
   captures the entire published Workspace frontier, including metadata.
4. Keep the same token, mount and path. Inspect the answer and installed
   head before allowing further edits. The next Commit requires its own
   complete writer set. A lost answer leaves the outcome unknown.
   Never replay the operation. Continue using the original envelope
   without `flush_files` for status and the separate verified drain and
   clean unmount in steps 4, 5 and 7 above.

The [control channel](../../../../control/crates/layerfs-sandbox/src/route/daemon/channel/exchange.rs)
checks both ordinary and Windows Commit replies against the same set of
outcomes. An unrelated reply fails the exchange.

A `Folded` or `MergeFolded` reply preserves the known Branch outcome
and a `warning`. The Workspace still has its previous base and local
edits. Inspect the Branch separately before deciding what to do with the
Workspace. Do not send the Commit again.

This boundary covers the named files under those ownership assumptions.
It gives no volume-wide flush or power-loss guarantee. An ordinary
unchanged Commit can return the existing head. If a merge installs a
different tree, Windows can still answer from its old name and data caches.
The [service](../../engine/kernel-routes/nfs.md#windows-tcp-export) waits for
a later UMNT and a new private grant on this same UNC. Only replacements
have this extra wait. Allow for client I/O and up to 23 seconds of
observation, including for a conflicting merge that installs markers.
This requires the original trusted, single-client setup.

A refusal while resolving a previous Commit can include
`previous_publication` and `previous_commit`. Those fields identify only
the earlier operation. A failure after publication can include `publication=committed` and the
known `commit` even though the call failed. Inspect that head with an
independent reader. A failed observation keeps live Commit and controller
rename blocked on the affected offer. Keep applications paused, verify
closure and drain before opening another view. A lost answer remains
unknown. An independently observed head cannot settle the original reply.

## If the foreground daemon dies

For a new standalone Windows CLI mount, one private `layerfs.exe`
remains after the command returns. It waits for its own
`layerfs-service.exe` to exit. On abnormal exit it checks the original
service, Workspace and [sealed admission record](../../control/home/README.md#native-windows-cli-controller-records).
It can then release that one dead mount's protection from garbage
collection without another command. After that release, the private
owner uses its child handle and the original offer to answer
[late Windows unmounts](../../engine/kernel-routes/nfs.md#after-loss-of-a-windows-unc-daemon)
for up to 23 seconds. This can let another export drain while Windows
retires the old one. A new export needs its own closure evidence.
A normal exit requires neither a loss write nor an observer.

If the owner dies too, the next standalone mount of the same project and
Branch checks earlier registrations. A standalone unmount that cannot
reach its service also checks its own registration. The unmount still
fails. A reported release applies only to the Store registration.

For a new standalone offer, whichever of these commands releases the
lost registration can pass a one-use [protected grant](../../control/home/README.md#native-windows-cli-controller-records)
to a short-lived copy of the installed CLI. It can answer the old
unmount sequence for up to 23 seconds without delaying the new mount.
It cannot grant new access, close the new client or change any files
in the old Workspace. The attempt marker is no evidence of a reply.
If the observer cannot start or the port is occupied, Windows can still
delay a later unmount. Keep custody until the new client's own
closure is verified.

Only an unavailable standalone unmount with a confirmed release and a
grant [isolates its three standard streams](../../engine/bridge/README.md#windows-attachment-records)
just before it starts the observer. Callers can read the refusal and
reach EOF without waiting for a late Windows notification. Failure to
isolate skips that observer. The command still returns `Unavailable`
and never repeats the release. Successful unmount and SDK calls do
not use this handoff path.

`workspace status` and `commit get` stay read-only. A missing file,
different file identity, old credential, uncertain operation or a
still-held guard cannot authorize release. A recorded attempt with a
lost result is never replayed automatically. See the
[exact checks](../../engine/store/sqlite.md#lost-windows-mount-registrations).

Stop using the lost Workspace. Keep its runtime, private files and Store.
Registration release cannot disconnect Windows or remove the overlay.
It cannot restore pending edits, publish them or prove a Commit outcome. Use the original attempt to look up a publication.
Mount the Branch afresh to read published content.

The trusted Rust controller owns the original process and the private mount
answer. Stop calls and close clients. Keep every original offer and
all paths private and stable. Use `finish` for normal idle shutdown.

1. While the original `WindowsNfsSession` still owns the child and Store
   pins, the operator may call `session.release_lost_mount(branch, workspace)`
   once per affected local Workspace. Use the exact Branch and `workspace`
   handle (`host:<id>`) from the original call. A running child gives
   `Busy` and a clean exit gives `InvalidInput`. Only a proven abnormal
   exit and a [matching
   registration](../../engine/store/sqlite.md#lost-windows-mount-registrations)
   can release the old GC protection. Keep unresolved results and
   retained files. Never infer a Commit, discard, client detach or cleanup.
2. Use `let mut child = session.into_service_process();` to transfer that
   same child once. This consumes the session and releases its guard and
   directory and Store pins, ending access to the settlement operation.
   It neither kills the child nor proves a loss. Without the controller,
   original instance and child there is no automatic adoption.

For each affected Rust SDK offer verify an abnormal exit with
[`layerfs_nfs::LostUnc::after_exit`](../../../../engine/crates/layerfs-nfs/src/discovery/lost.rs)
with `&mut child`, the original UNC root as a `&Path` and the original NFS
port. This is a Windows library operation in the parent. A later command cannot
reconstruct the process handle or the association from a Workspace ID.
Never use the control port, credentials from a log or a guessed address.
If the process handle is unavailable, the exit uncertain, the child still
running or the port busy, retain the failure. Do not take over the address.

Keep the returned guard while a fresh daemon and Workspace reopen the
published Commit. Verify its bytes, close the new clients and drain the
new export independently. Then call `guard.wait()` to join the observer.
It reports the [old client's two unmount calls](../../engine/kernel-routes/nfs.md#after-loss-of-a-windows-unc-daemon)
on the old socket only. A failure to observe them cannot undo a new
Commit or establish the state of a previous one. Dropping the guard
cancels and joins the worker. No operation reattaches the lost Workspace,
publishes pending writes, removes its overlay or proves a client flush.

The opt-in [two-Workspace test](../../../../api/crates/layerfs-api/tests/windows_workspace/session_loss.rs)
uses a private NTFS Store and three reserved loopback addresses. A
[test-only PowerShell actor](../../../../api/crates/layerfs-api/tests/windows_workspace/session_loss.ps1)
pins the test and sibling service processes and checks their images,
start order and login session. The test controller verifies both live
Workspaces over authenticated channels before authorizing the interruption
through its private pipe. The SDK retains its original process handle.
The test checks both GC registrations after loss, the
surviving registration after one release and the empty set after both.
It verifies the committed bytes after restart and retains both old overlays.
Only the test harness uses PowerShell for process interruption.

## Renaming through Windows

On a writable UNC, use the full returned root for ordinary filesystem
calls. For example, a controller holding the private root in `$root` can
rename an existing file to a free sibling name in PowerShell.

```powershell
Rename-Item -LiteralPath (Join-Path $root 'reports\draft\item.txt') -NewName 'final report.txt'
```

The [NFS server](../../engine/kernel-routes/nfs.md#windows-tcp-export)
advertises a fixed parent so the Windows redirector can resolve the
source and destination on the same share. The Workspace root itself
stays private. The service tests cover a file and a nonempty directory
at the root, in a subdirectory and between directories on the same
attachment. A same-directory rename cannot replace an existing entry.
Shell path resolution and interactive Explorer require separate checks.

The [desktop opener](../../../../api/crates/layerfs-shell/README.md#open-the-unc-root-in-file-explorer)
accepts the private root from a trusted controller. It can supply the
directory attributes to the Shell when parsing the text alone returns
`0x80070057`. It does not install a handler for pasted paths. Choose this
only when Explorer may see and remember the root. The caller still owns
the attachment through client closure.

Choose the operation before attempting a change. To use the explicit
same-directory CLI request on a separate file, pass two relative paths.
Write the private JSON to its input pipe exactly as for the other calls.

```powershell
layerfs workspace rename $ws 'ordinary\draft\budget.txt' 'ordinary\draft\forecast report.txt' --controller-stdin --json
```

A Rust controller holding the two full UNC paths can pass them directly
to the [Windows Workspace API](../../../../control/crates/layerfs-sandbox/src/route/daemon/workspace/windows.rs).
Here `root` is the private path from this exact mount.

```rust
let dir = root.join("reports").join("draft");
api.rename_unc_paths(token, mount, &dir.join("item.txt"), &dir.join("final report.txt"))?;
```

Both paths can also use the same uppercase drive alias to that exact
writable UNC root. The controller that supplied the alias must hold the
letter exclusively until the call returns. For example, with an existing
`Y:` alias, the CLI accepts either a new name or a full sibling path.

```powershell
layerfs workspace rename $ws 'Y:\reports\draft\item.txt' 'Y:\reports\draft\final report.txt' --controller-stdin --json
```

The CLI never needs an absolute UNC path. Keep the full private path in
the typed call. A [drive check](../../engine/bridge/README.md#windows-attachment-records)
reads the current target before opening the source and again before the
rename. Neither command creates or releases a mapping. A network drive
created with `mount.exe`, a local disk and an alias to a subdirectory are
outside this contract. The controller opens through its original UNC
root, and sends just the new leaf on the opened handle. This command
installs no Shell extension.

An older writable export with an empty MOUNT EXPORT list can trigger
[ERROR_NOT_SAME_DEVICE (17)](https://learn.microsoft.com/en-us/windows/win32/debug/system-error-codes--0-499-)
even within one UNC root. A controller cannot infer from that code
whether a particular request reached the server. Inspect the original
and destination names and keep custody on an uncertain outcome. Do not
repeat the operation through another route.

Before any mutation, the trusted controller can open a
[Windows Shell view](../front-ends/README.md#windows-shell-view) on one
quiescent directory. Call `Directory::with_windows_view()` to request the
Windows default folder view inside the companion. The controller chooses
the view before opening and never switches on error. Both views start with
no selection. Windows handles label editing. The component checks that
the completed name belongs to the single selected item.
Bind its callback to the original Workspace, mount
and parent. Map a confirmed rename to `Decision::Renamed`, a definite
`Exists` to `Occupied` and every uncertain answer to `Unconfirmed`.
After an uncertain result close the view and inspect the attachment.
The [companion](../../../../api/crates/layerfs-shell/README.md) is an
explicit build. Neither Explorer nor the standard CLI starts it by default.

For the [desktop route](../../../../api/crates/layerfs-shell/README.md#open-in-desktop-file-explorer),
call `Directory::explore_listing` with the same listing, a local lifetime
check and that rename callback. The registered component must bind to the
controller's fresh marker. Only an activated view in this user's desktop
Shell can admit an edit. Session 0 and a separate Explorer process are
unsupported for this route. An unconfirmed close can follow a successful
rename. Inspect the original directory before considering a new operation.
The controller never installs a folder class or redirects ordinary UNC paths.

The native command opens the source and sends just the new leaf name in
[FILE_RENAME_INFORMATION](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/ntifs/ns-ntifs-_file_rename_information).
It does not change Explorer or other Windows programs. The separately
reported [NFS collision](../../engine/kernel-routes/nfs.md#windows-tcp-export)
preserves both names.

## Checks and limits

The [independent CLI test](../../../../api/crates/layerfs-api/tests/windows_workspace/direct_cli.rs)
starts a different executable process per call. It provisions a private
Normal Store on NTFS, verifies native file access, Commit by attempt,
drain, terminal release, independent service startup and byte-for-byte
readback. It checks that a damaged credential and a receipt from another
Home cannot select the live service. A separate case discards the Commit
output, looks up the publication, mounts a second view in a different
process, and checks the peer still reads its snapshot after the first
view discards later changes. The CLI tests check both process exit and
end of output on the pipe. The [Store lookup case](../../../../api/crates/layerfs-api/tests/windows_workspace/local_live.rs)
covers both Commit paths, visible ancestry, an unchanged result and
rejection of a different project or Branch.

Use the locked MSVC build with a separate target directory. First run
`cargo test --locked --workspace --test windows_workspace --test windows_service --test windows_channel --no-run`.
The default cases check inputs, logs and the short response without a
Store. For a system case set `LAYERFS_TEST_CLI` and `LAYERFS_TEST_DAEMON`
to verified absolute paths for `layerfs.exe` and `layerfs-service.exe`.
Use a fresh private temporary directory and a separate isolated fixture.
For each `direct_cli` case put both executables in the same private
directory and set `LAYERFS_TEST_NTFS_ROOT` to a fresh private NTFS parent.
Use the default anonymous IDs. Each mount selects a single random loopback
address and requires TCP and UDP 111 there. Run the cases separately with
`--ignored --exact direct_cli::<case> --test-threads=1` and a hard timeout
below 120 seconds. No controller key or server address is provided.

The [CLI loss cases](../../../../api/crates/layerfs-api/tests/windows_workspace/direct_loss.rs)
use `direct_cli::loss::<case>`. Keep the test image name from Cargo and
the matching service in the isolated kit for the PowerShell actor.
The active-client case checks the Store before another CLI invocation,
reopens the Branch, writes through the new UNC export and observes that
export's own late UMNT. Both handoff tests hold the old guard through
the original owner's exit without first draining the client. In one
case the next mount settles the old registration. In the other, an
unavailable unmount releases it before that mount. The CLI test bounds
process exit and pipe EOF separately. Each fresh client must observe
its own UMNT and complete a separate unmount.
Other cases replace the guard, leave a
live peer on the Branch, settle two lost registrations or change the
catalog between the read and the conditional write. The compatibility
case loads a legacy two-field binding and leaves an unanswered release
claim untouched. Missing or ambiguous evidence keeps protection intact.

For all `local_live` cases and `online::public_peer_io_during_drain` set
`LAYERFS_TEST_NTFS_ROOT` to a fresh
private NTFS folder. Put the test caller beside the matching service.
Those cases use the public CLI to create the Store, project and Branch.
The SDK starts each service. The local restart checks all eleven
changing NFSv3 procedures against real handles on a read-only export,
then verifies the original names, attributes, bytes and Windows refusal
of a writable open. The peer case exercises two writable
views on one Branch, a new reader, an installed merge and a restart
using the same assertions as the prepared Store case.
The public peer and missing-reply tests inspect actual Branch mount
registrations from an independent read-only catalog. They check separate
ownership, stable protection across Busy, Commit and export drain,
and release after terminal close. They do not request a GC sweep.
The missing-reply case deliberately loses the
only unmount reply. It keeps the outcome unknown and checks process
exit and published bytes independently. For a PostgreSQL case
supply `LAYERFS_TEST_POSTGRES_URL` privately instead.
Require the default anonymous IDs, then set
`LAYERFS_TEST_WINDOWS_UNC=default-ids`. Run a single named case with
`--ignored --exact live::<case> --test-threads=1` inside an owned job with
a hard timeout below 120 seconds. Never reuse a mutated fixture.

| Case | Required loopback slots for TCP and UDP port 111 |
| --- | --- |
| `cli_unc_commit_restart` | 143, 144 |
| `local_live::lookup_by_attempt_and_id` | 205 |
| `local_live::public_store_restart` | 189, 190 |
| `local_live::missing_terminal_reply` | 191, 192 |
| `local_live::public_service_loss` | 193, 194 |
| `online::two_commits_one_unc` | 177 through 180 |
| `online::peer_io_during_drain` | 181 through 184 |
| `online::public_peer_io_during_drain` | 181 through 184 |
| `online::client_after_merged_install` | 185, 186 |
| `online::merged_nested_directory_and_attributes` | 187, 188 |
| `online::outcomes::published_but_client_still_in_use` | 189 through 191 |
| `online::outcomes::conflict_then_resolution` | 192 through 195 |
| `online::outcomes::lost_live_reply_stays_unknown` | 196 through 198 |
| `online::outcomes::ordinary_unmount_discards_only_the_confirmed_generation` | 201, 202 |
| `online::outcomes::explicit_discard_only_after_close` | 199, 200 |
| `upgrade::mixed_build_refuses_without_takeover` | 201, 202 |
| `cli_unc_shell_binding` | 143, 144 |
| `cli_unc_rename_restart` | 145, 146 |
| `cli_unc_concurrent` | 147, 148, 149 |
| `cli_unc_crash` | 150, 151, 152, 153 |
| `cli_unc_loss_before_idle_unmount` | 154, 155, 156 |

For `cli_unc_shell_binding`, also build the [Shell test hosts](../../../../api/crates/layerfs-shell/README.md#build-the-windows-components)
and set `LAYERFS_TEST_UNC_VIEW` to the trusted absolute path of
`checks/registered-view.exe`. Its `--unc-binding` check uses the system
filesystem folder without a LayerFS class registration. In a private
non-elevated session 0 it checks the writable root, then the new read-only
root after Commit and service restart. It never calls the desktop opener.
Record interactive Explorer acceptance separately.

A slot `n` defaults to `127.0.n.n`. The test owner may select a fresh
address range with `LAYERFS_TEST_UNC_OCTET=m`, a decimal from 1 through 254.
In that case check every `127.0.m.n` on both transports before starting.
The test reserves two bytes of each new random Workspace ID for its
preflighted address. A collision fails the case. No other address is tried.
This input belongs to the test harness alone.

The [mixed-build case](../../../../api/crates/layerfs-api/tests/windows_workspace/upgrade.rs)
also needs `LAYERFS_TEST_PREVIOUS_CLI` and `LAYERFS_TEST_PREVIOUS_DAEMON`
pointing to verified earlier native binaries. It uses only fresh copies of
the two packages. With the NTFS fixture the earlier CLI provisions the
Store, project and Branch. After the older owner closes the Workspace
the test interrupts that process, verifies its exit and starts the
current public SDK session on the existing home. The PostgreSQL case
uses the prepared Store. Both verify refusal, continued edits by the old owner,
normal Workspace closure and readback from the same history after restart.
This is a compatibility test between experimental builds. There is no
previous qualified native Windows release.

The [same-export cases](../../../../api/crates/layerfs-api/tests/windows_workspace/online.rs)
check refused preparation, two separate Commit IDs and one unchanged
answer on the same mount. They also check peer I/O between the post-close
UMNT sample and its later increase, the independent reader and a moved
head. The first two compare the published bytes again after a service
restart. The client checks include a cached miss and a multi-page directory
with additions, removals and new bytes. The [outcome cases](../../../../api/crates/layerfs-api/tests/windows_workspace/windows_outcomes.rs)
check conflict resolution, known publication with a retained reader,
interrupted receipt of the SDK answer and explicit SDK discard after
closure. The CLI never discards implicitly.

The [native cases](../../../../api/crates/layerfs-api/tests/windows_workspace/live.rs)
use one new Store per case. Set exactly one of
`LAYERFS_TEST_POSTGRES_URL` (fresh schema) and
`LAYERFS_TEST_NTFS_ROOT` (private empty local NTFS folder, explicitly
Normal). The fixture publishes a known empty project for the test.
This does not verify end-user provisioning. Each case owns a daemon and uses the built-in
Windows client. They compare file data with a separate NFSv3 client.
Two simultaneous mounts use different discovery addresses. Their overlays
remain independent. Disjoint changes publish in sequence on one Branch.
The three-overlay crash case leaves the export active with a connected
NFS reader after observing Windows idle. It checks published and dirty
state, including the three exact overlay images after restart. A separate
case kills the daemon immediately after Windows writes, without awaiting
a late UMNT. It verifies committed bytes and the lost overlay before
observing recovery cleanup. Each case has an external bounded process owner.

The [cross-chunk regression](../../../../engine/crates/layerfs-service/tests/windows_service/system.rs)
in `windows_service` uses slot 162 at `127.0.162.162`. Select
`process::system::carried_write::nfs_write_boundary_survives_commit`
with the same opt-in and job limits. The service and CLI use the
[same Store fixture](../../../../engine/crates/layerfs-daemon/tests/windows_nfs/test_store.rs).
Select exactly one private NTFS directory or PostgreSQL schema as above.
The test sends
individual NFSv3 writes at the forward and backward boundaries from
[#1682](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1682). It checks
the affected file after each request and stops before publishing any mismatch.
A new service process then checks the exact Commit. Windows Client for NFS
and a separate NFSv3 client read both files through the read-only export.
The [daemon port test](../../../../engine/crates/layerfs-daemon/tests/store/port_call.rs)
separately exercises same-range concurrent writes and delayed publication
through the shared recognizer from [#1755](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1755).

These calls do not provide a drive mapping, a standalone installation,
a general machine or Sandbox backend, an OS-wide rename fix or automatic
recovery of unpublished edits. They do not change Unix call availability.

### Windows test builds

Use `cargo +1.85.1 check --locked --workspace --all-targets` to check
the default MSVC target graph. Build the tests with `--no-run` before
running a selection. Use `--list` to check which cases the host can
actually run. A Unix-only test target may contain no cases on Windows.
If the CLI tests are moved to another host, set `LAYERFS_TEST_CLI` to the
verified absolute path of the matching executable. The Windows controller
argument tests create their message files in `LAYERFS_TEST_TMPDIR` or the
system temporary directory. They do not require a checkout on the test host.

The [request tests](../../../../engine/crates/layerfs-daemon/tests/store/port_call.rs)
and [registry test](../../../../engine/crates/layerfs-daemon/tests/workspace/doctor_registry.rs)
are opt-in on Windows. Build with
`cargo +1.85.1 test --locked -p layerfs-daemon --test store --test workspace --no-run`.
Use a fresh private local NTFS directory for `LAYERFS_TEST_NTFS_ROOT`
per invocation and leave `LAYERFS_TEST_POSTGRES_URL` unset. Run only the
`port_call::` and `doctor_registry::` selections with `--ignored`.
The [fixture](../../../../engine/crates/layerfs-daemon/tests/support/windows_store.rs)
creates a Normal SQLite Store. Both tests of mount requests seed the
input bytes through `file.apply` before the request. The registry starts
empty. The requests check disposal of the private seed and retention of
the second file on owner stop without retirement. The registry checks
that both terminal releases removed their files.

The [empty namespace test](../../../../engine/crates/layerfs-store-service/tests/history/saved_namespace_pages.rs)
uses the same private NTFS prerequisite. Select `history` in
`layerfs-store-service` and run `saved_namespace_pages::deep_empty_directory`
with `--ignored`. Windows adds an empty project through `ProjectApi` and
reopens it before checking list, glob and grep at page 10,001.
This does not exercise nonempty Unix source imports.

The frozen `resource_prepare`, `resource_growth`, `store_accounting`
and `publication_counters` examples require Unix host import or Unix
allocation counters. On Windows they report that prerequisite and exit
with code 1 before acquiring any data directory. The MSVC build provides
no measurements for these examples. The separate `storage_gate_bench`
B7 row reports both process RSS fields as `NA` on Windows.

### Optional drive checks

The ignored `cli_unc_alias_rename_restart` and `system_unc_sdk_alias_rename_restart`
cases require the same isolated Windows fixtures as their UNC counterparts.
In addition, reserve an unused `Y:` exclusively in the non-elevated logon,
exclude local, network and persistent assignments and explicitly set
`LAYERFS_TEST_WINDOWS_ALIAS=isolated-Y` in that test process. The test
checks temporary DOS aliases to its own export, including a refusal
for an alias to a subdirectory and another for a released letter. It
checks each target before removal and confirms slot release. Run each case
on a fresh Store. Check the release evidence even after a failure.
