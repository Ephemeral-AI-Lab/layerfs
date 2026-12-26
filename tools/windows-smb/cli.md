# Windows SMB CLI for #1217

This experimental Windows x64 build defaults to [WinFsp](../../engine/crates/layerfs-winfsp/cli.md).
Use SMB when a program must create its own hard links or when another
local Windows account needs explicit access to the mounted files.
`workspace symlink` and `workspace checkpoint` are WinFsp-only operations.
The SMB owner refuses them before path resolution or mutation. The
Windows CLI also rejects `--auto-checkpoint` on an SMB mount. SMB
`recover --pending` requires the Linux Workspace to remain live.
See the [ACL measurements](../../engine/crates/layerfs-winfsp/measurement-optimization.md#smb-per-file-access-control)
for directory traversal costs.

| Operation | WinFsp (default) | `--backend smb` |
| --- | --- | --- |
| Store and overlay | Windows, local NTFS | Linux in WSL2, local Linux filesystem |
| Presentation | Disk, or WinFsp network device with `--network-volume` | Windows SMB3 client on a drive letter |
| Access | WinFsp security callbacks | Owner, optional reader and writer SIDs, optional per-file DACLs |
| Link creation | `workspace hardlink` | `CreateHardLinkW` and `workspace hardlink` |
| Hard link count and names | Driver limitations | Owner CLI queries Linux metadata, guests can scan readable names |
| Pending overlay recovery | `workspace recover --pending` under the WinFsp recovery contract | Reconnect to the original live Linux Workspace |

## Setup

1. Build the Windows [CLI](../../engine/crates/layerfs-winfsp/cli.md#build-and-verify).
   Use PowerShell 7.4+ installed under Program Files, and a Windows client
   with [alternative SMB TCP ports](https://learn.microsoft.com/en-us/windows-server/storage/file-server/smb-ports)
   and `New-SmbMapping` support for credentials, integrity and privacy.
   Keep existing security policies. The client needs to allow local SMB3
   authentication to the temporary Samba account.
2. Use the [WSL prerequisites and image build](README.md#reproduce).
   The CLI defaults to Ubuntu, user `layerfs-dev`, Linux CLI directory
   `$HOME/layerfs/target/debug` and local image `lfs-smb-p1:trial`.
   Use a trusted image and the corresponding Linux x64 CLI and daemon.
   The daemon lives in `../bundle/linux-x86_64/layerfs-daemon` relative
   to the CLI directory. The Docker engine in that distribution must see
   the host FUSE mount. A Docker engine running in another VM is untested.
3. Use one loopback SMB mapping at a time per Windows logon. Choose a free
   drive letter. Existing loopback mappings can conflict. The CLI refuses
   a detected conflict and does not remove other connections.

## Optional file ACLs

Use `store create team --backend smb --file-acls` when the Store needs
Windows DACLs. This selects a separate Linux CLI directory
`$HOME/.local/lib/layerfs-smb/bin` and image `lfs-smb-acl:trial` by default.
The ordinary SMB build retains share-level access. Keep each Store on
its recorded route. There is no implicit conversion of old Stores.

For the ACL route build the following in the corresponding Linux checkout.
Use a new installation directory and keep the CLI and daemon paired.
Select an alternate installation with `--cli-dir` and `--image`.

~~~sh
docker build --force-rm -t lfs-smb-acl:trial - < tools/windows-smb/Dockerfile
cargo build --locked -p layerfs-daemon --bin layerfs-daemon --features smb-acl -p layerfs-cli --bin layerfs
prefix="$HOME/.local/lib/layerfs-smb"
install -Dm700 target/debug/layerfs "$prefix/bin/layerfs"
install -Dm700 target/debug/layerfs-daemon "$prefix/bundle/linux-x86_64/layerfs-daemon"
~~~

The ACL image requires Samba's `acl_xattr` module. The Linux daemon must
support the matching FUSE capability on a private user mount. Direct mounts
and mounts with `allow_other` do not expose these extended attributes.
The ACL route refuses a missing capability instead of exporting the files
under share permissions alone.

Test the FUSE boundary in WSL as the ordinary mount owner. The
[probe](verify-xattrs.sh) uses a new local home and test Branch. It
refuses an unknown attribute first and checks both keys through a hard
link. The optional shared test needs an isolated Linux environment
already configured for `--allow-other`. It checks that even the mount
owner gets no SMB capability on that route.

~~~sh
timeout -k 1s 82s bash tools/windows-smb/verify-xattrs.sh "$prefix/bin" private
timeout -k 1s 82s bash tools/windows-smb/verify-xattrs.sh "$prefix/bin" shared
~~~

## Work with a private Store

Run in the Windows checkout. Use an existing local NTFS source directory
outside the Windows home. This example creates a fresh home. Keep its
printed path for future shells and set `LAYERFS_ROOT` to that path again.

~~~powershell
$exe = (Resolve-Path .\target\release\layerfs.exe).Path
$env:LAYERFS_CALLER = 'windows_dev'
$env:LAYERFS_ROOT = [IO.Directory]::CreateTempSubdirectory('layerfs-home-').FullName
$env:LAYERFS_ROOT
& $exe store create team --backend smb --file-acls
& $exe store doctor team
& $exe project init team/app D:\src\app
& $exe workspace mount team/app work --host --name dev --path R: --backend smb --ignore-case
& $exe workspace status host:dev
~~~

Each command returns a JSON result or an error. Stop on any nonzero exit.
Store creation also accepts `--distro`, `--linux-user`, `--cli-dir`
(an absolute WSL path) and `--image`. The private NTFS Store registration
selects a new Linux home under `~/.layerfs-smb-<id>/home`. The image is
pinned by its local Docker image ID. No automatic pull or backend fallback
occurs. Store creation and mount must both select SMB. The two routes
have independent Stores and histories. Never open a Windows SQLite file
from WSL. An incomplete creation leaves `smb-pending` for inspection.

Project Init imports the source and forks `work` from `main` by default.
Store list, doctor, Project Init and Branch fork use the local registration.
Windows path lookup through Samba uses exact spelling by default.
`--ignore-case` requests Samba case folding. Avoid source trees with
case collisions. The link inspection and mode commands below always take
relative paths with their stored spelling.

~~~powershell
[IO.File]::WriteAllText('R:\sample.txt', 'example')
& $exe workspace hardlink host:dev sample.txt alias.txt
& $exe workspace link-info host:dev alias.txt
& $exe workspace links host:dev sample.txt
& $exe workspace commit host:dev -m 'Add two names for the same file'
& $exe workspace unmount host:dev
~~~

The [Windows owner](../../control/crates/layerfs-windows/src/smb/owner.rs)
authenticates requests against its private endpoint. Linux handles
status, Commit and unmount. Close programs and handles and stop writers
first. Normal unmount checks the Linux dirty state, then checks smbd
descriptors under the export immediately before disconnecting. Neither
the Commit nor the unmount check prevents new opens. A busy refusal
keeps the drive connected. A late write that has already closed can
still reach Linux after the initial status check. If Linux then refuses
normal unmount, run `workspace status host:dev`. With `connected=false`,
`close_failed=false` and `dirty=1`, the same owner can still Commit the
pending changes and unmount. Verify them on a new mount.

`--discard` deliberately drops uncommitted changes. `--force --discard`
also skips the busy check. If shutdown is unconfirmed, preserve the
registration and inspect the Linux Workspace. Do not assume a lost reply
means the operation failed or repeat a Commit automatically.

A new mount that reports `NoSuchProject` or `NoSuchBranch` with confirmed
cleanup releases its name. Correct the selection before starting a new
mount. If the CLI says `mount unconfirmed`, keep the endpoint and inspect
the named WSL Workspace. An absent drive does not prove that Linux
refused the mount.

## Recover a stopped export

After a Windows owner crash or a stopped Samba container, let the old helper
finish releasing its mapping. From the same Windows home run the following
with an available drive letter.

~~~powershell
& $exe workspace recover host:dev --pending --path S:
& $exe workspace status host:dev
~~~

The owner lease must be free. Recovery checks the private binding, Linux
boot ID, original FUSE device, Workspace ID, project, path, Branch, ready
state, unchanged base and absence of the previous container. It starts
a new SMB session, preserves case handling and publishes a fresh control
key. No file operations are replayed and no Commit is implicit. Recovery
is owner-only. Close guest mappings and use fresh invitations on a later
ordinary mount. Inspect, then Commit and unmount normally.

Recovery requires the original running Linux daemon and FUSE mount.
It cannot salvage a dead Linux daemon's disposable overlay, an interrupted
operation, a WSL restart or power loss. If the checks fail, keep the
registration and inspect the Linux home. Older `smb1` endpoints have no
verified recovery binding.

If the helper times out waiting for Samba, keep the registration.
Do not restart WSL to fix a lost Windows mapping while this Workspace
holds pending edits. First check the original Linux mount and whether
the previous server is still running. A timeout can also occur before
Docker creates a server. Check WSL command startup separately from
Samba, including kernel messages about Hyper-V socket allocation.
See [the recovery check](../../engine/crates/layerfs-winfsp/optimization-verification.md#rechecking-recovery-and-io-errors).

## Share the live mount

Supply one or both guest account SIDs on the owner's mount command.
The values below assume two existing local users. No Windows account or
system file share is provisioned by a mount.

~~~powershell
$reader = (Get-LocalUser -Name DevReader).SID.Value
$writer = (Get-LocalUser -Name DevWriter).SID.Value
& $exe workspace mount team/app work --host --name dev --path R: --backend smb --reader $reader --writer $writer
~~~

Give the value after `invite=` in the mount result to those users. Each
guest runs the following in its own Windows logon with access to the CLI.
The guest supplies no role, Store path or password.

~~~powershell
$exe = (Resolve-Path .\target\release\layerfs.exe).Path
$env:LAYERFS_CALLER = 'windows_guest'
$invite = Read-Host 'Invitation'
& $exe workspace join $invite --path T:
Get-Content T:\sample.txt
& $exe workspace leave $invite --path T:
~~~

* The invitation identifies the owner SID and a random mount tag.
  A local named pipe checks both the owner and connecting Windows SID.
  The [grant service](../../control/crates/layerfs-windows/src/smb/Relay.cs)
  denies network logons and sends only that role's mount credential.
  Credentials stay valid for that mount. Treat the invited accounts as
  trusted to keep their role credentials private. Leaving removes that
  mapping. Unmount to revoke access and issue new invitations on remount.
* Samba runs unprivileged on the FUSE owner's UID. Separate shares admit
  only the assigned Samba user. The reader share is read-only. The writer
  may change or delete any accessible file, including through an alias.
  Guests get no owner endpoint, Store or Commit rights. On an ordinary
  SMB Store this is the entire isolation boundary. In ACL mode DACLs
  further limit access. There is no per-user Linux UID audit.
  Administrators, the WSL owner and Docker operators are trusted.
* The Windows relay listens on an ephemeral loopback port. The container
  has no external network interface. Signing and encryption are required,
  guest access and symlink traversal are disabled, and Samba leases and
  oplocks are off. The route does not use the Windows port 445 listener.
  Windows caching and native SMB API limitations still apply.

## File permissions and inheritance

Use Windows local accounts on the same machine as the owner. In ACL mode
Samba authenticates a separate NT token with the matching account SID.
The reader is capped at READ and the writer at CHANGE, including on
objects without an explicit DACL. A file ACE cannot give a guest the
owner's security administration rights. Bootstrap sensitive files before
inviting a writer. The default Samba ACL for an object with no saved
descriptor allows everyone subject to the share cap.

Use `Get-Acl` and `Set-Acl` on the owner drive. The following example
uses a fresh directory, grants the owner full access and gives the reader
and writer read and traverse permissions, inherited by new child files and
directories. Keep access for the owner. As on Windows, deleting or replacing
a file can also depend on the parent's delete-child right.

~~~powershell
$owner = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$dir = New-Item R:\protected -ItemType Directory
$acl = Get-Acl $dir.FullName
$access = [Security.AccessControl.AccessControlSections]::Access
$acl.SetSecurityDescriptorSddlForm("D:PAI(A;OICI;FA;;;$owner)(A;OICI;FRFX;;;$reader)(A;OICI;FRFX;;;$writer)", $access)
Set-Acl $dir.FullName $acl
~~~

Samba computes inheritance at creation. Aliases use one inode descriptor.
The daemon saves two opaque [inode attributes](../../docs/architecture/engine/commit/README.md)
in the Commit. DACL changes and data writes are separate operations.
Do not assume recursive reapplication to existing descendants, support for
domain groups, SACLs, or complete NTFS equivalence. Keep direct Linux
access to this Store and its mounts private.

## Compatibility and tests

See [the MSBuild run](measurement.md#compiler-results) for full and
incremental builds on both ACL modes. A stopped Linux machine blocked
one setup. If you explicitly stopped `linux-host` when preparing a
private test copy, start that machine with the matching Linux CLI and
home before mounting it. Check the worker and existing Workspace state
before choosing the next action. A failed mount can leave a Windows
registration even when no Linux Workspace is live.

On the tested Windows client, the two names share file identity and
writes. Both Win32 handle queries reported a count of one for two links,
and `FindFirstFileNameW` returned error 50. The [standalone probe](README.md)
retains these as failures on both its plain Linux and LayerFS exports.
Programs requiring those exact Windows APIs remain affected.
`workspace link-info` reports Linux inode and link count. `workspace links`
also walks a stable tree on demand and returns JSON-quoted relative names
after that header. Both use a validated regular file without traversing
symlinks. A changing or incomplete enumeration can fail.

The Windows-only `workspace links --visible T: sample.txt` command
requires no owner endpoint. It walks the mapped drive with the caller's
rights, comparing volume and file IDs on opened handles. It skips reparse
points and access-denied opens, and reports `visible` and `skipped`.
The result is a readable subset on a stable tree, with a cost proportional
to the scanned namespace. It does not change Win32 behavior. The native
probe also compares NT query classes 5, 18, 46, 54 and 62 against NTFS.

New SMB build outputs may lack the Linux execute bit. The owner can use
`workspace chmod host:dev u+x build/app.exe` for a trusted program and
`u-x` to undo the change. This changes the underlying inode, including
all aliases. The mode applies to the shared Linux identity. It does not
restrict execution to the Windows owner. Keep untrusted writers away
from programs you intend to execute.

Run [verify-cli.ps1](verify-cli.ps1) in a fresh PowerShell process with
a free R drive to test routing, link creation, rename, unlink, open handles,
MSBuild through a native hard link and product hashes on remount.
For an additional privacy check, pass `-CheckWinFspCheckpoint` on a host
with WinFsp. The harness saves an unpublished edit in a separate native
Store, discards the mount and gives each SMB guest the exact checkpoint
filename. Neither account should be able to read or write that file.
[verify-users.ps1](verify-users.ps1) requires administrator rights and
explicit `-TemporaryAccounts` approval. Run it under a 110-second process
deadline with R and T free. It creates two temporary local users for
separate logons and removes them in cleanup. Both standard users need
read and execute access to the CLI, `guest.ps1` and its directory.
For a private checkout, stage these two files and `verify-users.ps1`
under an administrator-controlled, user-readable directory with the
same relative paths. Keep the owner's Store and invitations private.
Check for residual test
users if interrupted. Both scripts accept `-CliDirectory`. Use `-FileAcls` with verify-cli for the ACL route. The two-user test uses ACL mode. [verify-recovery.ps1](verify-recovery.ps1) targets only its own Windows owner, or the test Samba container with `-ServerCrash`. Run each recovery case under its own 110-second deadline.

For [JsonCpp 1.9.6](../../engine/crates/layerfs-winfsp/cli.md), run each
stage as its own bounded command using the same fixture and drive.
Run Setup, Configure, Full, TestFull, Incremental, TestIncremental and
Publish in that order. For the ACL route add `FileAcls=$true` to the
case below and run CheckFull immediately after TestFull and CheckIncremental
immediately after TestIncremental. These stages split the CTest selection
into the reader suite and its complement. The fixture records the next stage and logs.
A successful intermediate stage leaves the mount active. Publish checks
the three products after Commit, unmount and remount, then releases it.

~~~powershell
$fixture = [IO.Directory]::CreateTempSubdirectory('layerfs-jsoncpp-smb-').FullName
$case = @{Source='D:\src\jsoncpp'; Drive='S:'; Smb=$true; Fixture=$fixture}
.\engine\crates\layerfs-winfsp\verify-jsoncpp.ps1 @case -Stage Setup
.\engine\crates\layerfs-winfsp\verify-jsoncpp.ps1 @case -Stage Configure
~~~
