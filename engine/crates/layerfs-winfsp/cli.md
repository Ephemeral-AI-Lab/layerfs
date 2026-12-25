# Experimental Windows CLI (#1217)

The native Windows x64 CLI uses its own local SQLite Store. The PostgreSQL
example in this directory uses a separate fixture. The released platform
table is unchanged.

WinFsp is the default. For a separate WSL Store, native Windows hard
link creation over SMB and explicit reader or writer accounts, see the
[SMB CLI guide](../../../tools/windows-smb/cli.md). The WinFsp
`--network-volume` option keeps the local WinFsp backend.

## Build and verify

Install [WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos](https://winfsp.dev/)
2.2 with its developer component separately. No driver, SDK or DLL is bundled.
Use PowerShell 7.4+, Git for Windows, the repository's x64 MSVC Rust toolchain,
Visual C++ and the Windows SDK. From a Git checkout run

~~~powershell
.\engine\crates\layerfs-winfsp\build.ps1 -Cli
.\engine\crates\layerfs-winfsp\verify-cli.ps1 -Drive R:
.\engine\crates\layerfs-winfsp\verify-msbuild.ps1 -Drive R:
~~~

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

Objects start private. Use `Set-Acl` or `icacls` on a mounted directory
to grant a specific Windows user or group access. For example, to grant
the local Users group read/execute on a test directory and its children,
run the following only on a directory you intend to share.

~~~powershell
icacls.exe R:\team /grant '*S-1-5-32-545:(OI)(CI)RX'
~~~

Inheritance applies to new children. Protected children keep their own
DACL. Users still need the mount to be visible in their login session.
The CLI does not import NTFS ACLs, change the host Store permissions, or
manage accounts. Null DACLs, Everyone or Anonymous grants, audit edits
and owner transfers are refused. Close handles and writable views before
Commit.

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

Inspect the restored files, then Commit when ready. A live owner, changed
base root, incomplete record, failed integrity check or mismatched SQL
revision on a new overlay blocks recovery. Keep the abandoned directory
for inspection. Without `--pending`,
`workspace recover host:task` starts from the current committed Branch head
and archives the old registration. That choice leaves pending edits behind.
Both forms accept `--path S:` for an alternate mount point. The original
overlay is retained. Only a completed process-crash boundary is eligible.
Data still in application or kernel buffers and power-loss recovery are
outside this mode. All three [virtual power and blue-screen trials](guest-results.md)
lost pending edits while the committed controls remained readable.

See the [kernel route and limitations](../../../docs/architecture/engine/kernel-routes/winfsp.md)
and the [open release decisions](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1217).
