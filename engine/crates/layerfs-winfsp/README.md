# Windows native mount spike (#1217)

For the subsequent experimental **Windows CLI and daemon for SQLite and PostgreSQL**, see [Build and verify](cli.md). This page covers the original PostgreSQL example.

[Step 1 approval](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1217#issuecomment-7664320164) covers a local experiment. The example serves a private PostgreSQL fixture on a Windows x64 drive letter. No SDK route, host support-table entry, installer, doctor change or Sandbox is included. The official [WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos](https://winfsp.dev/) installer provides the driver, DLL, headers and import library separately.

See the [registered PostgreSQL and SQLite results](measurement-results.md)
for mount, cold reads, Commit and pending-edit export on the draft.
The [Windows verification record](verification.md) also covers the
[recovery comparison](measurement-recovery.md), permission checks,
virtual machine faults and builds on both backends.

## Open the existing fixture on the test machine

Use PowerShell 7.4+ in the Windows checkout. Run the launcher in the same Windows logon and elevation context as the client. It needs the already prepared example, Ubuntu WSL user `layerfs-dev`, local Docker Engine, volume `layerfs-1217-pg`, the private password file in that user's home and an unused drive letter.

```powershell
.\engine\crates\layerfs-winfsp\mount.ps1 -Drive R
```

Wait for `READY`. In another PowerShell window try the following on this disposable fixture.

```powershell
Get-ChildItem R:\d00
[IO.File]::ReadAllText('R:\d00\提交.txt')
[IO.File]::WriteAllText('R:\d02\example.tmp', 'hello')
[IO.File]::Move('R:\d02\example.tmp', 'R:\d02\example.txt')
```

Close all clients. In the first window type `commit` after an edit and wait for `COMMITTED`, then `unmount`. **Unmount discards outstanding edits.** An error or EOF ends this fixture session. Never put unique work on it. The script removes its own temporary PostgreSQL container and keeps the database volume. Use `-ListOnly` for a read-only smoke check. Start a fresh launcher to read a committed file again.

## Build and exercise a fresh fixture

The Windows build needs Rust 1.85.1 MSVC x64, VS 2022 C++ Build Tools with Windows SDK, and WinFsp 2.2 with Developer files in the standard location. From the source root run `.\engine\crates\layerfs-winfsp\build.ps1`. It drops the GCC-only symbol visibility macro for MSVC while preserving the bundled SQLite settings. The binary is `target\release\examples\winfsp_spike.exe`. Only the daemon's mount ports and Store-side services are built for this example.

For a **new** host, prepare a dedicated PostgreSQL 17 server in Ubuntu. Keep the fixture password private and reuse it with its volume. The WSL profile, port and volume names below match the two PowerShell scripts. Do not share this database with a real Store.

```bash
umask 077
mkdir -p "$HOME/lfs-1217"
test -f "$HOME/lfs-1217/pg.pass" || openssl rand -hex 24 > "$HOME/lfs-1217/pg.pass"
export POSTGRES_PASSWORD="$(cat "$HOME/lfs-1217/pg.pass")"
docker run --rm --name layerfs-1217-db -p 127.0.0.1:55417:5432 \
  --mount type=volume,src=layerfs-1217-pg,dst=/var/lib/postgresql/data \
  -e POSTGRES_PASSWORD -e POSTGRES_DB=layerfs postgres:17-bookworm
```

With this server ready, on the Linux export of the same source run the two commands below. Use a fresh schema and input directory for each new run. Project Init imports 64 directories with 256 files each and forks Branch `work` from the initial Layer. The Linux process exits before the native mount.

```bash
cargo build --locked -p layerfs-daemon --example winfsp_spike
bash engine/crates/layerfs-winfsp/fixture.sh spike1217_new
```

On Windows run `.\engine\crates\layerfs-winfsp\verify.ps1 -Schema spike1217_new` against that running container. It bounds the child and both mount processes to 15 s together. It does no cache preparation. Stop that server after verification before using `mount.ps1 -Schema spike1217_new`, which owns a new container on the same volume.

## What had to change

* The native adapter calls WinFsp's C interface directly. C handles the SDK's layouts and dispatcher. The Rust bridge keeps the boxed mount alive until dispatcher shutdown, validates UTF-16 and contains panics. The adapter uses `Mounted`, `MountServices`, `RequestServices` and one fence. It calls the existing kernel read, data, mutation and directory plans. The Windows process owns a real SQLite overlay and opens the PostgreSQL Store directly. WSL hosts setup and the database only.
* Unix daemon bootstrap, installation, FUSE and NFS stay out of the Windows build. Private file identity, allocated size and free space use handle and volume queries in `layerfs-win32`. The overlay verifies that its retained file and name still refer to the same single-link file. Both the overlay and the pack spill admission check use the query layer without depending on the driver. Commit attempt IDs use the locked `getrandom` implementation on Windows. This PostgreSQL fixture is independent of the experimental native CLI.
* WinFsp's security-by-name walk borrows the mount root, takes one LOOKUP per child and forgets each transient component after acquiring its successor. An Open transfers the last reference into its WinFsp file context. A Create supplies its own reference. A regular file keeps one VFS descriptor. Rename changes a binding and leaves its serial, exposed as the Windows file ID, intact. Close releases the descriptor, then forgets the final non-root lookup. A directory context retains its lookup. Each listing opens a descriptor, resumes by name, publishes the accepted prefix without adopting lookup references and closes that descriptor.
* The coarse operation guard serializes callbacks. LeaveOperation settles tickets once the SDK has composed the reply. It cannot prove delivery to a Windows client. Unexpected failures fence the fixture. The example checks for closed handles before Commit, enables flush and purge on cleanup, and uses the existing `commit_captured` path. It checks the open and lookup counters on normal teardown, revokes the kernel mount and retires the namespace.

## Original PostgreSQL spike scope

Only a single cooperating client and ordinary UTF-8 names were exercised. File security uses a fixed current-user descriptor. The test ran elevated. Multi-user isolation, cached mappings, concurrent Commit, forced teardown, deletion, replace-over-open, full metadata, links and folder mounts remain unqualified. That build's reported volume capacity was synthetic. The spike requests case-sensitive lookup with preserved spelling. Product decisions on case handling, licensing and Windows SQLite Stores remain open. The experimental CLI adds version checks. Crash recovery, general cache coherence and independent security review remain open.

See the [local verification record](spike-results.md) for the single cold-start observation and the final build checks.
