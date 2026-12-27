# Run LayerFS on Windows with WSL2

> **Status:** Current general guide.

For the separate experimental native x64 build, see the [WinFsp development guide](../../engine/crates/layerfs-winfsp/cli.md). Its Windows CLI and daemon use WinFsp to mount a Workspace from a local SQLite Store on NTFS or a PostgreSQL Store. The [optional SMB backend](../../tools/windows-smb/cli.md) exports an independent WSL Workspace to Windows.

The released CLI requires a Unix host (see
[2.0.0 limitations](../versioned/2.0.0/limitations.md#not-verified)). On
Windows, run LayerFS **inside WSL2**, where it runs as a standard Linux host
(`linux-host`) with kernel FUSE mounts and, as root, Linux `namespaces`
Sandboxes.

Every command, kernel check and refusal below was verified inside WSL2 at the
commit listed in [What was tested](#what-was-tested), except where a row or
note states `NOT_RUN`.

## What was tested

| Item | Value |
| --- | --- |
| LayerFS | `main` at `11ab049e0` |
| Windows host | Windows 11 (`10.0.26100.6584`), WSL `2.4.12.0` |
| WSL2 kernel | `5.15.167.4-microsoft-standard-WSL2` (`x86_64`) |
| Distribution | Ubuntu `22.04.5 LTS` (glibc `2.35`), `/etc/wsl.conf` with `[boot] systemd=true` |
| Build | `cargo +1.85.1 build --locked -p layerfs-cli -p layerfs-daemon -p layerfs-sandbox --bin layerfs --bin layerfs-daemon --bin layerfs-sandbox-helper` (debug) |
| Non-root host mode | **PASS** — `home init`, `store create`, `project init` (from WSL2 ext4 and from `/mnt/c/...`), `branch fork`, `file write`/`edit`/`read`, `commit diff`, `workspace mount --host` (default, `--writeback`, `--path`), `workspace exec`, `workspace status`, `workspace commit`, `workspace unmount`, `branch publish`, and `machine`/`store`/`project` doctors |
| Root `namespaces` Sandboxes | **PASS** (kernel test suites in an isolated `unshare --net` namespace with `net.ipv4.ip_forward=1`) — `layerfs-sandbox`: `namespaces` (`72/72`, zero `NOT_RUN` skips), `network_kernel` (`2/2`), `network_pool` (`8/8`), `network_resolver` (`7/7`), `kernel_application` (`1/1`), `kernel_commit` (`1/1`), `kernel_mount_routes` (`2/2`) |
| `docker` machine in WSL2 | **NOT_RUN** for this guide — Docker Desktop WSL2 integration was stopped and no sealed Linux bundle was built. The 2.0 benchmarks ran on the built-in `docker` machine in x86_64 WSL2 at `main @ c85cef5569` ([layerfs.ai/benchmarks](https://layerfs.ai/benchmarks/), [layerfs-benchmark @ adfa4f402](https://github.com/Ephemeral-AI-Lab/layerfs-benchmark/tree/adfa4f402/)) |
| `@layerfs/node` inside WSL2 | **NOT_RUN** — Node was not installed inside the WSL2 distro |
| Native Windows host build | **NOT BUILT** — `control/` and `engine/` require Unix (`std::os::unix`) and have no Windows mount driver yet |

## Native Windows vs. inside WSL2

| Mode | Status | How mounts work |
| --- | --- | --- |
| **Inside WSL2** (this guide) | Works today | Standard Linux FUSE (`/dev/fuse` + `fusermount3` for non-root `--host`; direct `mount(2)` with `allow_other` for root `namespaces` Sandboxes) |
| **Native Windows host** | Not built | Would require porting `control/` off `std::os::unix` and adding a native Windows filesystem route (for example via [WinFsp](https://winfsp.dev) or loopback SMB alongside `layerfs-fuse` and `layerfs-nfs` over `layerfs-vfs`) |

## 1. Windows and WSL2 prerequisites

1. **Install WSL 2** from an elevated Windows PowerShell prompt if you do not
   have a Linux distribution yet:

   ```powershell
   wsl --set-default-version 2
   wsl --install -d Ubuntu-24.04
   ```

   The [release builds](README.md#install-a-release) need glibc 2.35 or newer:
   Ubuntu 22.04 has 2.35, Ubuntu 24.04 has 2.39. Building from source was
   tested here on Ubuntu 22.04.

2. **Check the WSL2 kernel and enable systemd** (required for cgroup v2
   delegation if you plan to run root `linux-host` Sandboxes):

   ```bash
   uname -r
   # 5.15.167.4-microsoft-standard-WSL2 (5.14+ provides cgroup.kill)
   ```

   Ensure `/etc/wsl.conf` inside the WSL2 distro contains:

   ```ini
   [boot]
   systemd=true
   ```

   If you change `/etc/wsl.conf`, restart WSL from Windows PowerShell with
   `wsl --shutdown` and reopen your WSL terminal.

   The stock Microsoft WSL2 `5.15` kernel tested here already enables the
   kernel features LayerFS uses: `CONFIG_FUSE_FS=y`, `CONFIG_NF_TABLES=y`,
   `CONFIG_NETFILTER_NETLINK=y`, `CONFIG_NFT_CT=y`, `CONFIG_NFT_MASQ=y`,
   `CONFIG_VETH=y`, `CONFIG_SECCOMP=y`, and `CONFIG_USER_NS=y`.

3. **Install system packages and Rust `1.85.1` inside WSL2**:

   ```bash
   sudo apt-get update
   sudo apt-get install -y build-essential pkg-config libssl-dev fuse3
   ```

   - `fuse3` installs the setuid `/usr/bin/fusermount3` helper required by
     non-root host mode (`workspace mount --host`).
   - `libssl-dev` provides OpenSSL 3 headers and `libssl.so.3` / `libcrypto.so.3`.
   - `libfuse3-dev`, `clang`, and `libsqlite3-dev` are not required (`fuser`
     talks to `/dev/fuse` and `fusermount3` directly, and `rusqlite` bundles
     SQLite).
   - Install `nftables` only if you want to inspect or remove
     `table inet layerfs` with `nft` by hand; LayerFS programs `nf_tables`
     directly over netlink.

   Install the pinned Rust toolchain:

   ```bash
   rustup toolchain install 1.85.1
   ```

## 2. Build from source inside WSL2

Clone the repository onto WSL2's **Linux ext4 filesystem** (for example
`~/layerfs`, not `/mnt/c/...`):

```bash
git clone https://github.com/Ephemeral-AI-Lab/layerfs.git ~/layerfs
cd ~/layerfs
cargo +1.85.1 build --locked -p layerfs-cli -p layerfs-daemon
```

Add `-p layerfs-sandbox --bin layerfs-sandbox-helper` if you also plan to run
root `linux-host` `namespaces` Sandboxes. Add `--release` for optimized
binaries (`target/release/`).

## 3. Run as a non-root user (Store, files and host-mode FUSE)

Keep `LAYERFS_ROOT` on WSL2's Linux ext4 filesystem (such as the default
`~/.layerfs` or `/tmp/demo`), never under `/mnt/c/...`:

```bash
export PATH="$HOME/layerfs/target/debug:$PATH"
export LAYERFS_ROOT=/tmp/demo

layerfs home init
```

On Linux (including WSL2), `linux-host` runs the daemon of the sealed Linux
bundle beside the `layerfs` you run: `bundle/linux-x86_64/layerfs-daemon`
next to its `bin/` (for `target/debug/layerfs`, `target/bundle/linux-x86_64/`).
There is no cache place and no record chooses another daemon; when building
from source, seal one there with `python3 tools/linux_bundle.py seal --dest
target` ([Workers and reach](../architecture/control/machines/workers-and-reach.md#where-the-bundle-and-the-host-daemon-come-from)).

Then run the standard workflow:

```bash
mkdir -p /tmp/demo/src/docs
printf '# Shop API\n' > /tmp/demo/src/README.md
printf 'one\ntwo\nthree\n' > /tmp/demo/src/docs/a.txt

layerfs store create shop
layerfs project init shop/api /tmp/demo/src
layerfs branch fork shop/api agent main
printf '# Shop API, agent\n' | layerfs file write shop/api agent /README.md -m "Update title"
layerfs file edit shop/api agent /docs/a.txt --old-string two --new-string TWO -m "Edit a"

# Mount a writable FUSE Workspace as a normal user (via setuid fusermount3)
layerfs workspace mount shop/api agent --host
layerfs workspace exec host:agent 'echo hello-from-wsl > out.txt && uname -r'
layerfs workspace status host:agent
layerfs workspace commit host:agent -m "wsl host mode commit"
layerfs workspace unmount host:agent

# Optional: kernel writeback and an explicit empty mount directory
mkdir -p /tmp/demo/mnt
layerfs branch fork shop/api wb main
layerfs workspace mount shop/api wb --host --writeback --path /tmp/demo/mnt
layerfs workspace exec host:wb 'echo writeback-ok > wb.txt'
layerfs workspace commit host:wb -m "wsl writeback commit"
layerfs workspace unmount host:wb

layerfs branch publish shop/api agent
layerfs machine doctor linux-host
layerfs store doctor shop
layerfs project doctor shop/api
```

### Opening a host mount from Windows programs

A default host mount is open only to processes of your Linux user.
Windows programs (Explorer, PowerShell, `cmd`, Git for Windows, VS Code
opened on a `\\wsl.localhost` folder) reach WSL files through WSL's plan9
server, which runs as root and so is refused every access. Mount with
`--allow-other` to let them in (#1207). It needs the line
`user_allow_other` in `/etc/fuse.conf`, which LayerFS never edits; add it
once (it lets every user's FUSE mounts ask for `allow_other`). The line
must end in a newline: `fusermount3` skips a last line without one, such as
`printf user_allow_other | sudo tee -a` leaves, and so does LayerFS's check.
The first command below appends a newline when the file's last byte is
not one (an append would otherwise join the two lines into one); the second
adds the line only when it is missing. Both only append, so a symbolic link
stays one, and both are safe to run again. These are the commands the
`--allow-other` refusal and `machine doctor` give (#1227).

```bash
[ -z "$(tail -c1 /etc/fuse.conf 2>/dev/null)" ] || echo | sudo tee -a /etc/fuse.conf >/dev/null
grep -qsx user_allow_other /etc/fuse.conf || echo user_allow_other | sudo tee -a /etc/fuse.conf >/dev/null
mkdir -p ~/ws && chmod 700 ~/ws && mkdir ~/ws/win
layerfs branch fork shop/api win main
layerfs workspace mount shop/api win --host --path ~/ws/win --allow-other
```

Then open `\\wsl.localhost\<distro>\home\<you>\ws\win` in Windows. Windows
programs act as your Linux user (WSL's default user), under the files'
modes. **Who else can enter:** root always, and every other local user
wherever the files' modes allow. Most project files are `644` (readable by
all), so the real protection is a parent folder they cannot enter: `~/ws`
above, tightened with `chmod 700` (`mkdir -p -m 700` leaves an existing
folder as it was). VS Code also needs `wsl.localhost` in its
`security.allowedUNCHosts` setting, and Git for Windows refuses every WSL
folder, a mount or not, as `dubious ownership` until it is listed in
`safe.directory`. `workspace unmount` answers `Busy` while
a Windows window still has the folder open: close it and unmount again.
Without the line in `/etc/fuse.conf` the mount is refused `Unsupported`
naming it, and `machine doctor linux-host` notes it (`machine.allow_other`).

### Importing a Windows folder

`layerfs project init` can import a source folder from `/mnt/c/...` into a
Store that lives on WSL2's ext4 filesystem:

```bash
layerfs project init shop/win-app /mnt/c/Users/<you>/path/to/repo
```

Because WSL2 mounts `/mnt/c` as 9p DrvFs without Unix permission metadata by
default, files imported from `/mnt/c` arrive with mode `0777` unless
`options = "metadata"` is enabled under `[automount]` in `/etc/wsl.conf` (or
the repo is cloned inside WSL2's ext4 filesystem first).

A Git checkout made by Git for Windows is imported as Windows wrote it, and
its defaults (`core.autocrlf=true`, `core.symlinks=false`) do not run on
Linux. In a Workspace of such an import:

| What | Why | What you see |
| --- | --- | --- |
| A script will not start | its lines end in CRLF, so the `#!` line names `/bin/sh` followed by a carriage return | `./run.sh: cannot execute: required file not found` (exit 127) |
| A symbolic link is a small text file | Git for Windows checks out a link as a file holding the target's name | `./link.sh: line 1: run.sh: command not found`, or a build that reads the name as content |
| `git status` lists files you did not change | Git inside WSL2 compares the CRLF files with the LF ones in its index | ` M run.sh` |

To develop a Git repository in LayerFS from Windows, clone it inside WSL2
(`git clone <url> ~/src/<repo>`) and import that folder, as in
[the steps above](#3-run-as-a-non-root-user-store-files-and-host-mode-fuse).
To import an existing Windows checkout anyway, check it out again for Linux
first: `git -C <checkout> config core.autocrlf input`, `git -C <checkout>
config core.symlinks true` (symbolic links on Windows need Developer Mode),
then `git -C <checkout> rm --cached -r -q . && git -C <checkout> reset
--hard`, all with Git for Windows.

## 4. Root `linux-host` `namespaces` Sandboxes in WSL2

Host mode (`--host`) needs no root and is enough for local development. Full
`namespaces` Sandboxes on `linux-host` (mount, PID, IPC and network
namespaces, cgroup v2 `cgroup.kill`, and seccomp) require root and three
WSL2-specific prerequisites:

1. **cgroup v2 with `memory` and `pids` controllers** — provided by
   `[boot] systemd=true` in `/etc/wsl.conf`. Verify:

   ```bash
   cat /sys/fs/cgroup/cgroup.subtree_control
   # memory pids
   ```

2. **IPv4 forwarding enabled** — WSL2 defaults to `net.ipv4.ip_forward = 0`,
   and LayerFS intentionally never changes it on a Linux host
   ([Backends](../architecture/control/sandboxes/backends.md#every-namespaces-sandboxs-own-network)):

   ```bash
   sudo sysctl -w net.ipv4.ip_forward=1
   ```

3. **A traversable (`o+x`) `LAYERFS_ROOT`** — Sandbox commands drop
   privileges to uid `501` and must traverse every ancestor directory down to
   their Workspace. Do not use `/root/.layerfs` (since `/root` is `0700`), and
   pre-create a custom `LAYERFS_ROOT` with mode `0755` before `layerfs home
   init` (since `home init` creates missing parent directories with `0700`):

   ```bash
   sudo mkdir -p -m 755 /tmp/layerfs-root
   sudo LAYERFS_ROOT=/tmp/layerfs-root layerfs home init
   ```

4. **A Sandbox rootfs image** — `sandbox create` on `linux-host` needs either
   the sealed bundle's `sandbox-image.tar` in `bundle/linux-x86_64/` beside
   the `bin/` of the `layerfs` you run, or a local Docker image
   passed with `--image`
   ([Machines, Stores and backups](../versioned/2.0.0/machines-and-stores.md#creating-a-vm-machine)).

To verify the Linux `namespaces` and netlink/nftables kernel stack directly in
WSL2 without changing the host's `net.ipv4.ip_forward` setting, run the
`layerfs-sandbox` kernel tests inside an isolated network namespace:

```bash
cargo +1.85.1 test --locked --no-run -p layerfs-sandbox
sudo unshare --net bash -euo pipefail -c '
  ip link set lo up
  sysctl -qw net.ipv4.ip_forward=1
  timeout 110s cargo +1.85.1 test --locked -p layerfs-sandbox --test network_kernel --test namespaces -- --test-threads=1
'
```

## 5. Limits and troubleshooting on WSL2

| Symptom | Cause | Fix |
| --- | --- | --- |
| `store create` refuses with `is on a 9p filesystem (WSL2 serves the Windows drives under /mnt with it)` (before #1206: `has mode 0777 ... requires a private directory (mode 0700)`, whose `chmod 700` has no effect there) | `LAYERFS_ROOT` is on `/mnt/c/...` (9p DrvFs), which exposes `0777` whatever `chmod` does and is also rejected by the SQLite Store filesystem guard (`ext4`, `xfs` or `btrfs` only) | Set `LAYERFS_ROOT` to a path on WSL2's Linux ext4 filesystem (e.g. `~/.layerfs` or `/tmp/demo`) |
| `workspace mount --host --path /mnt/c/...` refuses `InvalidInput` with `mount target ... is on a 9p filesystem` (before #1206: `fusermount3: mounting over filesystem type 0x01021997 is forbidden`) | fusermount3 mounts on no 9p folder, and WSL2's Windows drives are 9p | Mount on an empty folder on WSL2's Linux filesystem (e.g. under `~`), or leave out `--path` |
| `PermissionDenied` (`Access is denied`) when opening a mounted `--host` Workspace from Windows Explorer or PowerShell via `\\wsl.localhost\<distro>\...` | Host mode mounts FUSE as your Linux user without `allow_other` by default ([`mount.rs`](../../engine/crates/layerfs-fuse/src/mount.rs)); WSL2's `plan9` server runs as `root` (uid `0`, switching only its filesystem uid to your user per request), which the kernel FUSE driver then refuses | Mount with `--allow-other` ([Opening a host mount from Windows programs](#opening-a-host-mount-from-windows-programs)), or work from inside WSL2 (WSL terminal, `layerfs workspace exec`, or VS Code / editor **Remote - WSL**, which runs as your Linux user) |
| `--allow-other` refused `Unsupported`: `/etc/fuse.conf does not hold user_allow_other` | `fusermount3` grants `allow_other` to an ordinary user only with that setting | Add the line as [Opening a host mount from Windows programs](#opening-a-host-mount-from-windows-programs) shows (it ends the file's last line first), then mount again |
| `no sealed Linux bundle at <dir>` or `no LayerFS daemon at <dir>/layerfs-daemon` | Building from source puts `layerfs-daemon` in `target/debug/` or `target/release/`, with no sealed bundle beside it | Seal one into the build folder with `python3 tools/linux_bundle.py seal --dest <build folder>` (`target` for a cargo build), which puts it at `bundle/linux-x86_64/` beside the build's `bin/`, the `<dir>` the message names |
| `home doctor` reports `machine:docker error ... /var/run/docker.sock does not answer` | Docker Engine is not running inside the distribution | Expected when using only `linux-host` / `--host`. To use the `docker` machine, install and start Docker Engine inside the distribution (`sudo systemctl start docker`) and provide a sealed Linux bundle. Docker Desktop's WSL2 integration runs the Engine in a VM of its own, which the `docker` machine on Linux is not designed for |
| `sandbox create` refuses with `net.ipv4.ip_forward=0` | WSL2 starts with IPv4 forwarding disabled | Run `sudo sysctl -w net.ipv4.ip_forward=1` |
| `sandbox create` on `docker` refuses `Unavailable` with `the forward chain FORWARD of table ip filter drops what it does not accept` | Docker Engine inside WSL2 sets the `FORWARD` policy to drop, and LayerFS never changes another table | Add the two `DOCKER-USER` rules of [Use `docker` Sandboxes](README.md#use-docker-sandboxes) with the `nf_tables` iptables (`sudo apt-get install -y iptables`); add them again after `wsl --shutdown` |
| `sandbox create` refuses with `<dir> is not traversable by others (o+x)` | `/root` or a `LAYERFS_ROOT` created by `home init` has mode `0700` | Use a `LAYERFS_ROOT` outside `/root` and pre-create it with `mkdir -p -m 755 "$LAYERFS_ROOT"` (or `chmod o+x "$LAYERFS_ROOT"`) |
| Prebuilt Linux binary fails with `GLIBC_2.35 not found` or a later version | The distribution is older than Ubuntu 22.04 (glibc `2.35`) | Use Ubuntu 22.04 or newer, or build from source inside WSL2 with Rust `1.85.1` |
