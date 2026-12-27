# Experimental Windows CLI (#1217)

The experimental Windows x64 CLI mounts a native SQLite Store on NTFS
or connects to a PostgreSQL Store. Use the same project, Branch, mount,
Commit and recovery commands for both. Each WinFsp mount has its own
`layerfs-daemon.exe`. The [original PostgreSQL example](README.md)
uses a separate fixture. The released platform table is unchanged.

WinFsp is the default. For a separate WSL Store, native Windows hard
link creation over SMB and explicit reader or writer accounts, see the
[SMB CLI guide](../../../tools/windows-smb/cli.md). The WinFsp
`--network-volume` option keeps the local WinFsp backend.

The [Windows measurements](measurement-results.md) include the cost
of saving pending edits and the limits of the comparison. The
[multi-window results](measurement-append-results.md) cover append,
overwrite, Commit and checkpoint. For an SMB build with per-file ACLs
see [the MSBuild observations](../../../tools/windows-smb/measurement.md#compiler-results).

## Build and verify

Install [WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos](https://winfsp.dev/)
2.2 with its developer component separately. No driver, SDK or DLL is bundled.
Use PowerShell 7.4+, Git for Windows, the repository's x64 MSVC Rust toolchain,
Visual C++ and the Windows SDK. From a Git checkout run

~~~powershell
.\engine\crates\layerfs-winfsp\build.ps1 -Cli
.\engine\crates\layerfs-winfsp\verify-cli.ps1 -Drive R:
.\engine\crates\layerfs-winfsp\verify-daemon.ps1 -Drive R:
.\engine\crates\layerfs-winfsp\verify-msbuild.ps1 -Drive R:
~~~

Keep the resulting `layerfs.exe` and `layerfs-daemon.exe` together in
a trusted directory. Both use the WinFsp machine installation. You do
not need a WinFsp entry on PATH to run them. `machine doctor native`
checks the pair, the driver and the private home.

To test short writes, use the same x64 Windows toolchain, WinFsp DLL
search path and SQLite flags as [the build script](build.ps1). Compile
the test before running it under a 120 s wall limit.

~~~powershell
cargo +1.85.1 test --locked --workspace --release --test winfsp_capacity --no-run
cargo +1.85.1 test --locked --workspace --release --test winfsp_capacity -- --test-threads=1
~~~

The test caps a private overlay and issues a single write spanning two
windows. An explicit capacity refusal after the first window must
produce a short write for the confirmed prefix. A refusal on the first
window must leave the file unchanged. The test also withholds replies
after actual publication, on the first and second window, for positional
and append writes. Both cases must fail with an I/O error and block
further access. Never assume that a failed write changed zero bytes.
Only the overlay is capacity limited. The test requires a free drive
letter and never fills the host disk.

The build restores PATH and the caller's SQLite flags. Verification uses a
free drive, an absent directory and a fresh temporary home. It retains the
test Store and Branches at the printed path and stops after 110 seconds
per script. Link tests need Windows symlink creation privileges. The crash
test terminates only the test's own mount process and retains its abandoned
overlay. The MSBuild check uses VS 2022 C++ Build Tools, v143 and the Windows
SDK to compile an x64 static library. The compiler reads a hard link through
a directory symlink. The test edits the original name, runs the same Build
target without a clean, and checks that the new string appears in both the
object and the library. It compares their SHA-256 hashes across Commit,
unmount and a fresh mount.

The [open-file tests](tests/production.ps1) compare explicit POSIX delete
and replace with an NTFS control. They keep an old descriptor open through
name reuse. They also check a writable mapping across rename, case changes,
a rename notification and replacement with a backup. The
[concurrent test](tests/concurrent.ps1) uses four independent processes,
a byte-range lock, disjoint writes to one file and replacement of separate
paths. It compares a deterministic hash again after remount. These are
bounded functional checks on disk and network devices. They do not
qualify sustained load. The [attribute test](tests/attributes.ps1) also
restores a terminated network mount with pending edits and checks the
committed flags and ACLs on a fresh disk mount. See also the
[ovnfs Windows study](../../../docs/research/ovnfs-windows.md).

### Build a real Visual Studio project

With CMake, Python 3 and a clean checkout of [JsonCpp 1.9.6](https://github.com/open-source-parsers/jsoncpp/tree/89e2973c754a9c02a49974d839779b151e95afd6),
run the following from LayerFS.

~~~powershell
.\engine\crates\layerfs-winfsp\verify-jsoncpp.ps1 -Source D:\src\jsoncpp -Drive R:
~~~

For separate 115-second limits on configure, each build and each CTest run,
start with a new, empty `-Fixture` directory. Invoke the script once per
`-Stage` in order, keeping the same drive, device type, source and fixture.
Use `Setup`, `Configure`, `Full`, `TestFull`, `Incremental`, `TestIncremental`
and `Publish`. The script keeps the same mount until publication. Stop on
the first failure. If a timeout interrupts cleanup, inspect `host:cpp`
with `LAYERFS_ROOT` set to this test fixture.

The script verifies the revision, archives the tracked files into a fresh
fixture and configures the Visual Studio 17 2022 generator on the mount.
MSBuild builds ALL_BUILD in Release x64. The second Build changes only
the timestamp of `json_writer.cpp`. It must rebuild exactly that object.
CTest runs after both builds. The static library and two executable hashes
must survive Commit, unmount and remount. Logs stay under the printed
fixture path. The test stops at 115 seconds. Add `-NetworkVolume` to
exercise the WinFsp network device on both mounts. The script checks
the Windows drive type each time.

## Connect PostgreSQL

Choose one setup per Store name. For SQLite, use `store create` as in
[the local walkthrough](#work-on-a-private-copy). For PostgreSQL, replace
that command with `store connect`. Use an existing database and a role
allowed to create the `layerfs` schema, or a role with the required
privileges on an existing LayerFS Store. No driver or daemon runs on
the database server.

~~~powershell
$env:LAYERFS_CALLER = 'windows-dev'
$layer = (Resolve-Path .\target\release\layerfs.exe).Path
$url = 'postgresql://127.0.0.1:5432/lab?sslmode=disable'
$login = Get-Credential -UserName 'layerfs' -Message 'PostgreSQL test role'
$login.GetNetworkCredential().Password | & $layer store connect lab $url --user $login.UserName --password-stdin --dry-run
if ($LASTEXITCODE) { throw 'PostgreSQL preflight failed' }
$login.GetNetworkCredential().Password | & $layer store connect lab $url --user $login.UserName --password-stdin
if ($LASTEXITCODE) { throw 'Store registration failed' }
& $layer store doctor lab
~~~

Use a single `postgresql://HOST[:PORT]/DATABASE` or `postgres://` address.
Outside loopback TLS is required. Loopback also accepts `?sslmode=disable`.
The only other query setting accepted is `?sslmode=require`. Provide a
single UTF-8 password line on stdin. Never put credentials in the URL,
arguments or environment. The resolved URL is limited to 4096 bytes.
The private home holds a login protected with [Windows DPAPI](https://learn.microsoft.com/en-us/windows/win32/api/dpapi/nf-dpapi-cryptprotectdata)
under this user and bound to this registration. Keep the same Windows
account and home to reuse it. A changed address or role requires a new
piped password. A reconnect cannot switch the Store binding or register
the same binding twice in one home.

`--dry-run` reports `schema=absent` or `schema=existing`. It does not
create a schema or save the login. A real connect creates a missing
schema once for a new Store. A failed local publication can leave that
remote schema in place. Inspect the result before a new attempt.
`--synchronous-commit` accepts `off`, `local`, `remote_write`, `on` and
`remote_apply`. New connections default to `local` and reconnects keep
the recorded choice unless changed. Existing daemon processes keep
their original selection until unmount. SQLite keeps its Normal profile.

Continue with `project init` for a new project, or mount an existing
project and Branch directly. `workspace status` reports the selected
`store` and `daemon_pid`. The CLI returns after the daemon attaches
the volume. Terminal unmount drains the Workspace and exits that daemon.

### Verify both providers

Use `verify-daemon.ps1` without database options for SQLite. To exercise
PostgreSQL, provide a **dedicated empty test database** and a test
password of at least 12 characters. Require password authentication.
The test creates a schema, commits and retains its Branches. It refuses
an existing Store. It kills only its own verified test daemon to check
pending recovery, restores manual and automatic checkpoints and uses a second
private home to read the PostgreSQL Commit.

~~~powershell
$test = 'postgresql://127.0.0.1:5432/mount_test?sslmode=disable'
$login.GetNetworkCredential().Password | pwsh -NoProfile -File .\engine\crates\layerfs-winfsp\verify-daemon.ps1 -Drive R: -PgUrl $test -PgUser $login.UserName
~~~

For the [JsonCpp build](#build-a-real-visual-studio-project) pass
`-PgUrl` and `-PgUser` the same way, with another empty test database.
For staged builds keep both arguments on every stage and pipe the
password only on `Setup`. The remaining stages reuse the protected login.

## Work on a private copy

`LAYERFS_ROOT` selects an existing local NTFS folder. It defaults to
`LOCALAPPDATA`. Keep the native home, its `LayerFS-native` child, outside
the source. Init captures ignored files and `.git` too.

~~~powershell
$env:LAYERFS_CALLER = 'windows-dev'
$layer = (Resolve-Path .\target\release\layerfs.exe).Path
& $layer machine doctor native
& $layer store create lab --machine native
& $layer store doctor lab
& $layer project init lab/demo D:\src\demo
& $layer branch fork lab/demo task main
& $layer workspace mount lab/demo task --host --path R: --name task
Get-ChildItem R:\
# Edit files on R: and close editors and mapped files before Commit.
& $layer workspace status host:task
& $layer workspace commit host:task -m 'Windows edit'
& $layer workspace unmount host:task
~~~

Check the exit code after each command. Init creates `work` by default.
A long home path can let Windows create the private directory while
SQLite refuses to open the deeper template. A fresh attempt cleans
up that template on refusal. Keep the original home on a recovery
error. A cleanup failure or a lost reply requires inspection.
If you omit `--name`, use `workspace status lab/demo task` and the same
two arguments for Commit or unmount. For a directory mount pass an **absent**
absolute path such as `D:\work\demo` with an existing NTFS parent. WinFsp
creates and removes that directory. Use the same Windows logon and elevation
level across terminals. Git initialized at a drive root can record an absolute
`core.worktree`. Prefer a repository subdirectory when changing mount points.

Pass `--ignore-case` to `workspace mount` for MSBuild and other programs
that change the case of dependency paths. Lookup preserves the stored
spelling and rejects ambiguous matches. The default remains case-sensitive.

Pass `--network-volume` to present a drive as a Windows network drive.
This requires a drive letter. The default disk device also accepts a
directory. The network drive is local to the host and needs no SMB server.
Both recovery modes keep the original device and lookup settings.

~~~powershell
& $layer workspace mount lab/demo task --host --path R: --name task --ignore-case --network-volume
[IO.DriveInfo]::new('R:').DriveType
~~~

On the mount, explicit Hidden, System, Archive and NotContentIndexed
flags follow the inode through rename, hard links, Commit and remount.
Use Normal to clear them on a file. New files start with Archive.
New files and directories inherit NotContentIndexed from their parent.
A write that signals an archive change at Cleanup sets Archive again.
Init does not import these four flags from NTFS.

An open handle or a live writable mapping can block management calls.
A busy response with counts includes a sample opening process ID and
inode. This identifies the original open, even if the handle was later
duplicated. Close tools and release mapped views before unmounting.

Unmount refuses a dirty Workspace. `--discard` explicitly abandons changes.
`--force --discard` also invalidates live handles. A lost reply leaves the
outcome unknown. Inspect the registration and host process before further
action.

## Links, permissions and recovery

For a mounted host named `task` with `src\main.cpp` and `src`, use

~~~powershell
& $layer workspace hardlink host:task src/main.cpp alias.cpp
& $layer workspace symlink host:task src/main.cpp current.cpp
& $layer workspace symlink host:task src/ source
~~~

Hard-link paths are relative to the Workspace root. Windows applications
can open either name. The [WinFsp 2.2 driver](https://github.com/winfsp/winfsp/blob/v2.2/src/sys/fileinfo.c#L1885-L1886)
rejects native `CreateHardLinkW` with Win32 error 50. If your build
controls link creation, run `workspace hardlink` with the mount's handles
closed. A program that requires native creation still needs a different
volume for that step.
Symlink targets are relative to the new link's parent. Use a trailing slash
for directories. Windows relative symlink creation is also supported.
Absolute targets, `..` and junctions are refused.

### Grant access on the mount

Objects start private. Use `icacls.exe` on a mounted directory
to grant a specific Windows user or group access. For example, to grant
the local Users group read/execute on a test directory and its children,
run the following only on a directory you intend to share.

~~~powershell
icacls.exe R:\team /grant '*S-1-5-32-545:(OI)(CI)RX'
~~~

Request only the DACL. [PowerShell 7.6.9's provider](https://github.com/PowerShell/PowerShell/blob/v7.6.9/src/System.Management.Automation/namespaces/FileSystemSecurity.cs#L150-L183)
can request audit fields through `Set-Acl`, even for an access-only edit.
This can produce Access Denied on an elevated shell. Use the command
above or call `[IO.FileSystemAclExtensions]::SetAccessControl($item,$acl)`
on a FileInfo or DirectoryInfo with only access rules modified. Requests
to clear an audit list or change its inheritance also fail. See the
[audit tests](verify-audit.ps1) for separate NTFS and mounted controls.

~~~powershell
# Run from this crate with the release CLI path and a free drive letter.
.\verify-audit.ps1 -Exe ..\..\..\target\release\layerfs.exe -Drive R:
.\verify-audit.ps1 -Exe ..\..\..\target\release\layerfs.exe -Drive R: -NetworkVolume
~~~

Inheritance applies to new children. Protected children keep their own
DACL. Users still need the mount to be visible in their login session.
The CLI does not import NTFS ACLs, change the host Store permissions, or
manage accounts. Null DACLs, Everyone or Anonymous grants, audit edits
and owner transfers are refused. Close handles and writable views before
Commit.

### Save pending edits before an interruption

Close files, writable mappings and editors first. This opt-in WinFsp
operation pauses the drive while it saves the pending state. It leaves
your Branch unchanged. Record the returned ID separately.

~~~powershell
$answer = & $layer workspace checkpoint host:task
if ($LASTEXITCODE) { throw 'Checkpoint was not acknowledged' }
$receipt = ($answer | ConvertFrom-Json).result
if ($receipt -cnotmatch '^checkpoint ([a-f0-9]{32})$') { throw 'No checkpoint ID' }
$id = $Matches[1]
$id
~~~

After a restart, use that ID with the same native home and Store, a new
name and a free drive. The device and case options come from the export.
You can also do this after a normal discard. The original registration
and any later pending changes remain separate. Never combine
`--checkpoint` with `--pending`.

~~~powershell
& $layer workspace recover host:rescued --checkpoint $id --path S:
if ($LASTEXITCODE) { throw 'Keep the original files for inspection' }
& $layer workspace status host:rescued
# Review S: before deciding to publish it.
& $layer workspace commit host:rescued -m 'Publish the reviewed checkpoint'
if ($LASTEXITCODE) { throw 'Inspect the live workspace before unmounting' }
& $layer workspace unmount host:rescued
~~~

The private home retains `checkpoint-<id>.lfc` across unmount, Commit
and discard. It contains plaintext edits, can consume as much space as
the pending state plus framing, and needs the original authority and
committed root. Keep this directory private. Remove individual exports
only after deciding you no longer need them. An unreadable or incomplete
file, a failed authenticity check and a changed base all block recovery.
No subsequent changes are included. A missing reply leaves the outcome
unknown. No physical power-loss guarantee applies to the Store or disk.
See the [guest restart results](checkpoint-results.md) for the precise
faults tested. If a later export is interrupted, keep the earlier
receipt. A filename alone does not indicate a completed checkpoint.
[The interrupted export test](checkpoint-results.md#interruption-procedure)
covers this case.

Run `verify-checkpoint.ps1` and its `-NetworkVolume` variant against the
release build to check the interface. For format changes also use
[the cross-build test](tests/format.ps1) with two builds that support
the same version and an older build without checkpoint support.

### Save changed work automatically

On a **fresh local WinFsp mount**, choose a positive whole number of
seconds. The default has no timer. This also works with
`--network-volume` and with either native Store. SMB and the standalone
PostgreSQL example have no private Windows overlay export.

~~~powershell
$mount = & $layer workspace mount lab/demo task --host --path R: --name task --auto-checkpoint 60
if ($LASTEXITCODE) { throw 'Mount failed' }
$description = ($mount | ConvertFrom-Json).result
if ($description -cnotmatch ' auto_slot=(auto-[a-f0-9]{32}) ') { throw 'Missing checkpoint slot' }
$slot = $Matches[1]
$slot  # Record this outside the mounted drive.
# Edit and close the files. After a tick, inspect the saved revision.
& $layer workspace status host:task
~~~

A slot by itself only identifies the mount. Wait for
`auto_state=enabled`, `auto_checkpoint=auto-<slot>-<version>` and
`auto_revision` equal to the revision you need. Save the full version
ID outside the mount to require that exact snapshot. A later successful
export replaces the file in this slot. An older version ID then fails.
The timer flushes the export, requests a write-through move, checks the
installed file identity and flushes it before reporting the new ID. An
error after the move can leave the slot changed without a new receipt.
Manual checkpoint IDs keep their own files.

A tick skips a clean or unchanged view and skips busy intervals. Close
files, mappings and editors. A checkpoint pauses filesystem requests while
it streams the **whole pending overlay** to the protected home. Allow room
for the previous export and a new one. A busy drive or a long export can
exceed the interval. There is no promised recovery window. On
`auto_state=failed`, read `auto_error`. The timer stops. Check any
previous receipt before relying on it. You can still request a manual
checkpoint on a healthy drive. Do not rename a `.tmp` file into place.

After an interruption, mount the latest complete export from that slot
under a fresh name, or supply the full ID to pin a version.

~~~powershell
& $layer workspace recover host:rescued --checkpoint $slot --path S:
if ($LASTEXITCODE) { throw 'Check the artifact and the original Branch' }
& $layer workspace status host:rescued
~~~

Inspect the result and explicitly Commit or discard as in the manual
procedure. Recovery has no timer. Commit, unmount and process exit do
not request a final export. A changed base blocks restoration. A slot
is retained across unmount under `LayerFS-native\checkpoint-<slot>.lfc`.
These exports contain plaintext. Keep or remove them as you would a
manual export. No SQLite WAL settings change. Run
`verify-checkpoint.ps1 -Automatic` and add `-NetworkVolume` for the
second presentation.

### Recover after a host process exits

A host that exits with an error after attachment keeps its registration
even if the launcher lost the readiness reply. Check the original mount
name before launching a new Workspace. For a stopped owner with a valid
recovery record, use the same procedure as for an abrupt process exit.
The release test `verify-host-error.ps1` exercises this case with a free
drive, with optional `-NetworkVolume`.

To recover **uncommitted** edits, try this explicit operation first.

~~~powershell
& $layer workspace recover host:task --pending
& $layer workspace status host:task
~~~

If the host cannot write or install the replacement registration, the
original name still identifies the abandoned overlay. If WinFsp refuses
the mount point after replacement, the name identifies a new copy of the
pending edits. After inspecting the failure and checking that the host
has exited, choose an available drive with
`workspace recover host:task --pending --path S:`. Neither failure
publishes a Commit.

Inspect the restored files, then Commit when ready. A live owner, changed
base root, incomplete record, failed integrity check or mismatched SQL
revision on a new overlay blocks recovery. Keep the abandoned directory
for inspection. Without `--pending`,
`workspace recover host:task` starts from the current committed Branch head
and archives the old registration. That choice leaves pending edits behind.
Both forms accept `--path S:` for an alternate mount point. The original
overlay is retained. Only a completed process-crash boundary is eligible.
Data still in application or kernel buffers and power-loss recovery are
outside this mode. All three original [unprotected guest trials](guest-results.md)
lost pending edits while the committed controls remained readable.

See the [kernel route and limitations](../../../docs/architecture/engine/kernel-routes/winfsp.md)
and the [open release decisions](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1217).
