# Install LayerFS

> **Status:** Current general guide.

Install the latest release or [build from source](#1-prerequisites) on macOS,
Linux or Windows inside WSL2.

## Install a release

Run this in a terminal (inside the Linux home on WSL2, with `LAYERFS_ROOT` and
the install folder outside `/mnt`). The Linux tools need glibc 2.35 or newer
(Ubuntu 22.04, Debian 12).

```sh
curl -fsSL https://raw.githubusercontent.com/Ephemeral-AI-Lab/layerfs/main/install.sh | sh
```

The [installer](../../install.sh) downloads the host tools and matching Linux
bundle for x86_64 or arm64, checks both against the release's `SHA256SUMS`,
and runs `layerfs --version` before switching builds. It links
`~/.local/bin/layerfs` to `~/.local/share/layerfs/current/bin/layerfs`. Apply
the printed shell settings, then [check the install](#5-check-the-install).
Both [agent skills](#6-add-the-agent-skills) are in `current/skills/`.

To pass options, replace `| sh` with `| sh -s -- --no-bundle`, for example.

- `--bundle auto` matches the host CPU. `--bundle none` or `--no-bundle` skips
  the large image. Linux host mounts and Docker Sandboxes need the bundle.
  A release installed with its bundle keeps it.
- `--nightly` installs the newest nightly prerelease instead. The
  [release workflow](../../.github/workflows/nightly.yml) builds one from
  `main` at 23:00 UTC+8 on a day `main` changed, and no test suite runs on it.
- `--version TAG` picks one release, stable (`v2.0.1` or later: `v2.0.0` is
  source-only) or nightly. Use `--repo OWNER/REPO` only for a fork you trust to supply code.
- `--prefix DIR` puts `releases/<tag>/` and `current` under DIR.
- Rerun to upgrade. The older release stays (about 1.4 GB with its bundle),
  because a running machine still uses it. `layerfs machine start docker`
  moves the `docker` machine to the new build and closes its Sandboxes; then
  `--prune` removes every release but the current one.
- `--uninstall` removes managed builds and the command link, and keeps your
  LayerFS home and Stores. Stop your machines first (`layerfs machine stop
  docker`). Pass `--prune` and `--uninstall` the same `--prefix`.

## For coding agents

- Work inside the clone. Change nothing outside it, apart from what a step below
  installs.
- Ask the user before every `sudo` command, every system package, and every Docker
  image you pull.
- On Windows, run every step inside WSL2, in the Linux home folder (such as
  `~/layerfs`), never under `/mnt/c`.
- Finish with steps 5 and 6: show the user what `layerfs home doctor` answers, and
  ask where to add the skills before copying them.

## What you need

What you build depends on what you will use:

| You want | macOS | Linux and WSL2 |
| --- | --- | --- |
| Store, project, Branch and file calls | the `layerfs` command | the `layerfs` command |
| Host mode (`workspace mount … --host`) | the command and `layerfs-daemon` | the command and the sealed Linux bundle |
| Sandboxes on `host` | the command and `layerfs-daemon` | the command, the sealed Linux bundle, and root |
| Sandboxes on `docker`, `apple-container` or `lima` | the command and the sealed Linux bundle | the command and the sealed Linux bundle (`docker` only) |

The sealed Linux bundle is the Linux `layerfs` worker, `layerfs-daemon`,
`layerfs-sandbox-helper` and the Sandbox image, sealed into the build folder
(step 3). Only macOS host mode and macOS `host` Sandboxes work without it.

## 1. Prerequisites

### macOS

- Git and the Xcode command-line tools (`xcode-select --install`).
- Rust 1.85.1 through [rustup](https://rustup.rs):

  ```bash
  rustup toolchain install 1.85.1
  ```

- Docker Desktop, if you will seal the Linux bundle (step 3) or run `docker`
  Sandboxes.
- Python 3.11 or newer for step 3 (`brew install python`): the system
  `/usr/bin/python3` (3.9) cannot run `tools/linux_bundle.py`.

### Linux

Debian and Ubuntu package names; use your distribution's equivalents elsewhere.

```bash
sudo apt-get update
sudo apt-get install -y build-essential pkg-config libssl-dev fuse3 git
rustup toolchain install 1.85.1
```

`fuse3` installs the setuid `fusermount3` that host mode needs as a non-root user.
Step 3 needs Docker Engine and Python 3.11 or newer (`python3 --version`).

### Windows (WSL2)

LayerFS runs inside WSL2 as a Linux host; there is no native Windows build. In an
elevated PowerShell:

```powershell
wsl --set-default-version 2
wsl --install -d Ubuntu-24.04
```

Open Ubuntu and follow the **Linux** prerequisites there. For Sandboxes, also put
these lines in `/etc/wsl.conf`, then run `wsl --shutdown` in PowerShell and reopen
Ubuntu:

```ini
[boot]
systemd=true
```

For Docker, use Docker Engine inside the distribution: the `docker` machine's
worker shares the host's network there, as on any Linux host. Docker Desktop's
WSL2 integration runs the Engine in a VM of its own, which the `docker` machine
on Linux is not designed for
([platforms](../architecture/control/machines/platforms.md#docker-platformdocker)).
[Run LayerFS on Windows with WSL2](windows-wsl2.md) has the
kernel checks, what was tested and the WSL2 troubleshooting table.

## 2. Clone and build

```bash
git clone https://github.com/Ephemeral-AI-Lab/layerfs.git ~/layerfs
cd ~/layerfs
```

On macOS:

```bash
cargo +1.85.1 build --locked -p layerfs-cli -p layerfs-daemon --features layerfs-cli/tls
```

On Linux and WSL2:

```bash
cargo +1.85.1 build --locked -p layerfs-cli -p layerfs-daemon -p layerfs-sandbox \
  --bin layerfs --bin layerfs-daemon --bin layerfs-sandbox-helper --features layerfs-cli/tls
```

`--features layerfs-cli/tls` lets the command reach `https://` buckets
(Cloudflare R2, MinIO behind TLS); without it they are refused `Unsupported`.
It adds no prerequisite: PostgreSQL Stores already build the same TLS library
(Security.framework on macOS, `libssl-dev` on Linux).

On Linux the build links the system OpenSSL (`libssl-dev`) as before. The sealed
bundle's binaries (step 3) link OpenSSL statically instead; a host build that
wants that too sets `OPENSSL_STATIC=1` (and, where `libssl.a` is not in
`/usr/lib/x86_64-linux-gnu` or `/usr/lib/aarch64-linux-gnu`, the folder in
`X86_64_UNKNOWN_LINUX_GNU_OPENSSL_LIB_DIR` or `AARCH64_…`), and cleans
`openssl-sys` once in a target folder built before.

The build puts `layerfs` (and on macOS `layerfs-daemon` beside it) in
`target/debug/`. Add `--release` for optimized binaries in `target/release/`; the
rest of this guide then reads `release` for `debug`.

## 3. Seal the Linux bundle (when you need it)

Skip this step if the [table above](#what-you-need) says you need only the command,
or the command and `layerfs-daemon`.

The bundle is built in Docker by [`tools/linux_bundle.py`](../../tools/linux_bundle.py).
It uses two Docker images and never pulls them, so pull them first. These public
images work (tested on macOS arm64) and are its defaults:

```bash
docker pull rust:1.85.1-bookworm
docker pull node:24-bookworm
```

| Image | Option | What it is for |
| --- | --- | --- |
| build (`rust:1.85.1-bookworm`) | `--build-image` | builds the Linux binaries; any Debian image with Rust 1.85.1 for your machine's architecture, which names the bundle |
| sandbox (`node:24-bookworm`) | `--sandbox-image` (`seal`) | the root Sandbox commands see, saved into the bundle; any Linux image of your architecture |

Fetch the dependencies, then build and seal, one command at a time, from the
clone's folder:

```bash
python3 tools/linux_bundle.py fetch
python3 tools/linux_bundle.py daemon
python3 tools/linux_bundle.py worker
python3 tools/linux_bundle.py helper
python3 tools/linux_bundle.py runtime
python3 tools/linux_bundle.py seal --dest "$PWD/target"
```

`--dest` must be an absolute path. On an Apple silicon Mac, the steps took
14 s to 45 s each and the bundle is about 1.4 GB.

The three binaries the bundle carries (`layerfs` worker, `layerfs-daemon` and
`layerfs-sandbox-helper`) link the build image's OpenSSL (`libssl.a`,
`libcrypto.a`) statically, so a start of any of them loads none of it; a
security fix of OpenSSL reaches the bundle only when it is built again. Its
licence and source are in the bundle's `licenses/` and `SOURCES`, and
`bundle.json` names its version under `linked`. The Sandbox runtime layer's own
libraries stay shared and are listed the same way.

The bundle and the programs built for it record the commit they were built
from and whether the tree differed from it: git's `HEAD` and `git status`.
To build a tree whose git is not its source, such as a LayerFS export or a
`git archive` of a commit, set `LAYERFS_BUILD_COMMIT` (the full commit) and
`LAYERFS_BUILD_DIRTY` (`true` or `false`); git is then not asked. Set the
same pair for every step above, `seal` included (it refuses steps built as
another commit), and for the host build of `layerfs-cli` and `layerfs-daemon`
in step 2, so the command and the bundle name the same commit.

Each build step stops at its time limit (120 s by default, `--timeout` up to 300).
If a step stops there, run the same command again: Cargo keeps what it already
built. `fetch` and `runtime` need the network; the other steps run offline.
`seal` refuses unless the three build steps built the source the clone has now.
Cargo runs with 6 jobs; `--jobs` sets another count.

The Linux build keeps its own Cargo home and step records in `target/linux-bundle/`,
and its Cargo target in the Docker volume `layerfs-linux-bundle-<clone hash>-target`
(a bind mount on Docker Desktop keeps only whole seconds of the file times Cargo
sets, which would rebuild part of the tree on every run), so the next build after a
pull is warm. The sealed bundle lands in `target/bundle/linux-<arch>/`,
where the `layerfs` in `target/debug/` finds it. A bundle sealed from another
commit is refused as `Unavailable`: after you pull new source, build and seal again.

## 4. Put LayerFS on your PATH and name yourself

```bash
export PATH="$HOME/layerfs/target/debug:$PATH"
export LAYERFS_CALLER="user_$USER"
```

Every `layerfs` call names who makes it, with `--caller <name>` or
`LAYERFS_CALLER`; a call without one is refused. A person is `user_<login>`; an
agent uses its own name and session id, such as `claude_code_<session id>`. Add
both lines to your shell's startup file (`~/.zshrc` or `~/.bashrc`) to keep them. Run `layerfs` from this folder, not a copy: it finds `layerfs-daemon` and the
sealed bundle beside itself.

## 5. Check the install

```bash
layerfs home init
layerfs home doctor
```

`home init` creates the home in `~/.layerfs/home` (set `LAYERFS_ROOT` first to
use another root folder). `home doctor` checks the home and its machines and
changes nothing; it exits 0 even when it reports an error (add `--fail-on error`
to make it fail). What to expect:

| Your install | `home doctor` reports for `machine:docker` |
| --- | --- |
| without step 3 | `error machine.bundle: the Linux bundle at <dir> is missing or of another build` (expected when you skip step 3) |
| with the bundle sealed | `notice machine.provider: … it is stopped`, until you start the machine |

### Use `docker` Sandboxes

The built-in `docker` machine starts when you start it, and a Workspace mounts only
in a Sandbox on the machine that holds its Store. Make the Store on `docker`:

```bash
layerfs machine start docker
layerfs store create work --machine docker
layerfs sandbox create tests --machine docker
```

A Store on this computer (`macos-host` or `linux-host`) mounts with `--host` or in a
Sandbox on this computer; mounting it in a `docker` Sandbox is refused
(`Unsupported`, naming `store move`). `layerfs machine stop docker` stops the
machine; its container, data volume and image stay.

On Linux and WSL2, Docker Engine sets the host's `FORWARD` policy to drop, and
LayerFS never changes another table, so `sandbox create` is refused
`Unavailable`: `the forward chain FORWARD of table ip filter drops what it does
not accept`. Admit the Sandboxes' links (`lfs*`) once, as root:

```bash
sudo iptables -I DOCKER-USER -i lfs+ -j ACCEPT
sudo iptables -I DOCKER-USER -o lfs+ -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT
```

LayerFS reads these rules over nf_tables: use the `nf_tables` iptables
(`iptables --version` says so; Ubuntu's `iptables` package installs it). The
rules end when the host restarts (in WSL2, `wsl --shutdown`): add them again,
or from a unit that runs after Docker starts.

## 6. Add the agent skills

Three skills teach a coding agent to use LayerFS. Each is a folder in the clone:

| Skill | For |
| --- | --- |
| [`develop-in-layerfs`](../../skills/develop-in-layerfs/SKILL.md) | working on any project inside LayerFS: import it once, then per task a Branch, edits, builds and tests in a Sandbox, and delivery to `main` |
| [`contribute-to-layerfs`](../../skills/contribute-to-layerfs/SKILL.md) | filing an issue or opening a pull request on a LayerFS repository, with evidence from the call log; it needs the other two |
| [`maintain-layerfs`](../../skills/maintain-layerfs/SKILL.md) | reviewing or landing a pull request on a LayerFS repository; it needs the other two |

### Add them

Copy each folder where your agent looks for skills. From your project's folder:

```bash
# Claude Code, this project only
mkdir -p .claude/skills
cp -R ~/layerfs/skills/develop-in-layerfs ~/layerfs/skills/contribute-to-layerfs ~/layerfs/skills/maintain-layerfs .claude/skills/
```

```bash
# Claude Code, every project
mkdir -p ~/.claude/skills
cp -R ~/layerfs/skills/develop-in-layerfs ~/layerfs/skills/contribute-to-layerfs ~/layerfs/skills/maintain-layerfs ~/.claude/skills/
```

```bash
# Codex and other agents that read .agents/skills
mkdir -p .agents/skills
cp -R ~/layerfs/skills/develop-in-layerfs ~/layerfs/skills/contribute-to-layerfs ~/layerfs/skills/maintain-layerfs .agents/skills/
```

Add `contribute-to-layerfs` and `maintain-layerfs`, together, only if you will contribute to LayerFS. After a `git pull`
in the clone, copy again to update. `maintain-layerfs` was called
`review-layerfs` until 2026-12-27: if you copied that one, delete its folder.

With Node 22 or newer, the clone's installer can add all three instead, to
`.claude/skills/` and `.agents/skills/`, and later tell you when a copy is out of
date (`list`) or bring it up to date (`update`). It needs nothing from npm:

```bash
node ~/layerfs/api/skills/bin/layerfs-skills install --project <your project>
```

### Use them

Claude Code picks a skill up when your request matches it; you can also name it with
`/develop-in-layerfs`. With Codex and other agents, ask for the skill by name ("use
the develop-in-layerfs skill"). For example:

| You say | The agent |
| --- | --- |
| "Import this repo into LayerFS and set it up." | proposes the machine, Store and how to keep dependencies, asks you, then imports the project once |
| "In LayerFS, fix the failing parser test and deliver it." | forks a task Branch, edits with `file` calls, builds and tests in a Sandbox, publishes to `main` and keeps the Branch as the record |
| "Have three agents try different fixes in LayerFS; keep the best." | gives each agent its own Branch and merges the best one ([multi-agent example](../../skills/develop-in-layerfs/examples/multi-agent.md)) |
| "Use contribute-to-layerfs to fix issue 1234." | does the work inside LayerFS with `develop-in-layerfs` and opens the pull request with its evidence |

The skills expect `layerfs` on your PATH (step 4) and name a caller on every call.
On macOS their default machine is `docker`, which needs the sealed Linux bundle
(step 3).

Next: the [quickstart](../versioned/2.0.0/quickstart.md) walks through a Store, a
project, Branches, a Workspace and a Commit. It is the 2.0.0 manual: `workspace exec
--stream`, which it mentions, is gone since (#1276). The command's output is in the
answer only, and the text form still writes its stdout and stderr and exits with its
code ([`workspace.exec` output](../architecture/api/calls/errors-and-events.md#workspaceexec-output)).

## Troubleshooting

| You see | Why | Do |
| --- | --- | --- |
| `every call needs a caller: pass --caller <name> or set LAYERFS_CALLER` | No caller was named | Set `LAYERFS_CALLER` ([step 4](#4-put-layerfs-on-your-path-and-name-yourself)) |
| `machine.bundle: the Linux bundle at <dir> is missing or of another build` | The bundle is not sealed, or was sealed from other source | Seal it ([step 3](#3-seal-the-linux-bundle-when-you-need-it)) |
| `invalid mount path: … mount path must be absolute` from `seal` | `--dest` was relative | Pass `--dest "$PWD/target"` |
| `ModuleNotFoundError: No module named 'tomllib'` | Python older than 3.11 | Use Python 3.11 or newer |
| `machine docker is not running; start it with layerfs machine start docker` | The `docker` machine is stopped | `layerfs machine start docker` |
| `Store <s> is on machine macos-host; its Workspaces mount in a Sandbox there` | The Store is on this computer, the Sandbox on `docker` | Make the Store on `docker` ([Use `docker` Sandboxes](#use-docker-sandboxes)) |
| `no sealed Linux bundle at <dir>` | The bundle is not in the build folder | Seal it ([step 3](#3-seal-the-linux-bundle-when-you-need-it)) |
| `no LayerFS daemon at <dir>/layerfs-daemon` | On macOS, `layerfs-daemon` was not built beside `layerfs` | Build both ([step 2](#2-clone-and-build)) |
| A bundle refused as `Unavailable` | It was sealed from another commit than this build | Build and seal again from the same source |
| `Unsupported` for a SQLite Store | The Store is not on a local ext4, xfs or btrfs (Linux) or apfs or hfs (macOS) disk | Keep `LAYERFS_ROOT` on a local disk; in WSL2, not under `/mnt/c` |
| Host mode refused as a non-root user on Linux | `fusermount3` is missing | Install `fuse3` |
| `sandbox create` refused `Unavailable`: `the forward chain FORWARD of table ip filter drops what it does not accept` | Docker Engine's `FORWARD` policy drops the Sandboxes' traffic (Linux and WSL2) | Add the two `DOCKER-USER` rules ([Use `docker` Sandboxes](#use-docker-sandboxes)) |
| `npm install` in `api/mcp` fails with `EBADPLATFORM` on a macOS or Linux-arm64 source tree | npm checks the linked `api/node` manifest, whose `os`/`cpu`/`libc` describe the published Linux-x64 artifact; the check also applies to `file:` links, so the SDK install is refused before the addon build is even tried. (Windows development runs in WSL2 on x64 with glibc, where the manifest passes — arm64 WSL2 does not — and there is no native-Windows addon build.) | On a macOS or Linux-arm64 host, first build the addon for the host (`npm --prefix api run build:native` from the repository root), then install with `npm install --force` (same for `npm ci`) in `api/mcp`. The platform fields protect the published tarball — they must stay. `--force` bypasses npm's platform, engine and peer-dependency checks for this install; it does not build or select any addon |

## Remove what the install made

- The clone, and the LayerFS root (`~/.layerfs`, or your `LAYERFS_ROOT`).
- From step 3: the Docker volume `layerfs-linux-bundle-<clone hash>-target`
  (`docker volume ls --filter label=dev.layerfs.linux-bundle.clone` lists it with
  the clone it belongs to), and the two images you pulled; the rest is in the
  clone's `target/linux-bundle/`.
- From the `docker` machine: `layerfs machine stop docker`, then its container
  `layerfs-<home id>-docker`, its volume `layerfs-<home id>-docker-data` and the
  `layerfs-cache/sandbox:<digest>` image.

More: [Limitations](../versioned/2.0.0/limitations.md) and
[Machines and Stores](../versioned/2.0.0/machines-and-stores.md).
