# Windows native hard links over SMB

See the [SMB CLI guide](cli.md) for the integrated backend and multi-user checks.

## Standalone compatibility probe

This experimental probe for [#1217](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1217)
exercises the Windows SMB client against a Linux LayerFS Workspace.
[WinFsp network volumes](../../engine/crates/layerfs-winfsp/cli.md) remain
a separate route. The probe changes no product command, driver, Store
format or supported platform.

## Reproduce

Use PowerShell 7.4+, Visual Studio 2022 C++ Build Tools with v143 and
the Windows SDK, and a Windows SMB client with
[alternative TCP ports](https://learn.microsoft.com/en-us/windows-server/storage/file-server/smb-ports).
The machine must allow encrypted SMB3 with a temporary local test identity.
Leave existing security policies in place. The probe uses free drives
`R:` and `S:` and refuses an existing loopback SMB mapping or connection.

In WSL2 Ubuntu, use a non-root account with Docker access, the LayerFS
Linux CLI, its matching host daemon and a working FUSE host mount. Use
the same WSL distribution for the CLI and Docker engine. The daemon must
see the nested FUSE mount when it binds the fixture into a container.
The image needs Python 3, Samba and socat. Build it once from the repo
root inside that distribution.

~~~sh
docker build --force-rm -t lfs-smb-p1:trial - < tools/windows-smb/Dockerfile
~~~

Run the test in Windows from the repo root. Pass a WSL directory containing
`layerfs` to select a particular build. The default is
`$HOME/layerfs/target/debug` inside WSL. The matching daemon lives under
the build's `bundle/linux-x86_64` directory.

~~~powershell
pwsh -NoProfile -File .\tools\windows-smb\verify.ps1 -Distro Ubuntu -User layerfs-dev
~~~

The parent imposes a 110 second wall limit. Each run keeps its own
printed fixture home, SQLite Store and Branch for inspection. It removes
its temporary mappings and container, then unmounts its Workspace.
The script returns 0 for all checks passing, 1 for a failed operation,
or 2 for reported compatibility discrepancies after the full run.
A 2 is a failed compatibility check. Read the individual results.

## Data path and checks

* [The fixture](fixture.sh) creates a fresh Linux SQLite Store and a
  Branch containing a seed file. It mounts that Branch through FUSE.
  A private Docker container binds the fixture folder and its nested mount.
  No Store files are shared over SMB.
* [The server](serve.sh) creates an account only inside the disposable
  container. It drops to the mount owner's UID and GID. The test passes
  a new random password through stdin for each server. It saves no Windows
  credentials. [Samba](smb.conf) requires signed and encrypted SMB3,
  disables guest access, leases and oplocks, and only listens on the
  container loopback interface with Docker networking disabled.
* [The transport](ProbePipe.cs) binds a Windows loopback port chosen by
  the OS and copies the SMB stream through WSL and Docker standard I/O.
  It leaves Windows port 445 and the host sharing service alone.
  [The server monitor](server.py) forwards readiness, numeric query
  levels and termination status. This transport is a test fixture.
* [Win32 probes](ProbeFile.cs) compare local NTFS, an ordinary directory
  on the Linux filesystem over SMB (`R:`), and LayerFS over SMB (`S:`).
  They call `CreateHardLinkW` directly. They check conflicting names,
  sharing modes, byte-range locks, file IDs, alias writes, rename, security
  descriptor equality, read-only enforcement, link count and enumeration.
  Removing the original name of a committed file must retain its alias.
* [MSBuild](msbuild.ps1) compiles the repository's C++ fixture through
  a native hard link. It edits the other name and invokes Build again.
  It checks source markers in both products. The test closes SMB, verifies
  Linux inode identities, commits, unmounts, remounts, starts a new server
  and checks the two SHA-256 hashes through a fresh SMB session. The last
  step verifies Store integrity.

## Observed boundary

On Windows 11 build 26300 with Samba 4.17.12 and SMB 3.1.1 encryption,
the probe returned **2**. The Linux CLI and daemon were built from the
working tree based on `d96f648cced87224279e3f9e7fa547665ced449f`.

| Check | NTFS | Linux directory over SMB | LayerFS over SMB |
| --- | --- | --- | --- |
| Native creation, shared bytes and file identity | Pass | Pass | Pass |
| Duplicate name, sharing conflict and range lock errors | 183, 32, 33 | 183, 32, 33 | 183, 32, 33 |
| Read-only alias rejects write | 5 | 5 | 5 |
| By-handle and standard link counts | 2 | 1 | 1 |
| FindFirstFileNameW | Two names | Error 50 | Error 50 |
| Linux inode link count | N/A | 2 | 2 |

Both SMB paths reproduced the metadata failures. The result does not
identify which endpoint is responsible. The LayerFS build, increment,
Commit, fresh connection and product checks passed. This experiment
does not validate Windows DACL persistence, multi-user delegation,
remote deployment, crash durability or general NTFS compatibility.
