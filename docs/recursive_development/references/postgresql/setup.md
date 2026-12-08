# Setup: a PostgreSQL Store shared by the host and Docker

> **Status:** Current general guide. Part of the
> [`layerfs-recursive-development`](../../SKILL.md) skill. The steps that set
> up the #887 lab on 2026-12-02 (macOS host, Docker Desktop, PostgreSQL 17,
> LayerFS 2.0). Command grammar is the `layerfs` command's own help
> (`layerfs help <family> <call>`); every call is in the
> [2.0.0 call table](../../../versioned/2.0.0/calls.md).

One PostgreSQL database holds the Store. The host machine and the Docker
machine both attach to it, so the same Branches can be mounted on the host
(macOS builds, git) and in Docker Sandboxes (Linux builds and tests).

The PostgreSQL server is yours, local or remote: LayerFS only connects to
the URL you give it and does not manage the server's life cycle (start,
upgrade, backup). This guide shows a light local setup for development.

## 1. The default CLI and home

Use the default CLI and home (owner, 2026-12-09): `layerfs` on `PATH`, with
`LAYERFS_ROOT` unset, so the home is `~/.layerfs/home`. Front ends that use
the default home, such as dsh-layerfs, then show the Stores you work in.

```sh
unset LAYERFS_ROOT
layerfs home get                       # the home is ~/.layerfs/home
```

Give a setup a private home only when it needs isolation (its own Stores,
machines and ports). Set it on every call, and expect front ends on the
default home not to show it:

```sh
export LAYERFS_ROOT=<folder for this home>
```

## 2. PostgreSQL (a local container)

Skip this step if you already have a server that every attached machine can
reach. Otherwise generate the password into a file only you can read, and never print it:

```sh
mkdir -p -m 700 <secret folder>
openssl rand -hex 24 > <secret folder>/pg-password && chmod 600 <secret folder>/pg-password
docker run -d --name <pg container> --restart unless-stopped \
  -p 0.0.0.0:<port>:5432 -v <pg volume>:/var/lib/postgresql/data \
  -e POSTGRES_PASSWORD="$(cat <secret folder>/pg-password)" -e POSTGRES_DB=<database> \
  postgres:17
docker exec <pg container> pg_isready -U postgres      # wait until it answers
```

- `--restart unless-stopped` brings it back after a reboot or a Docker
  restart.
- `POSTGRES_PASSWORD` stays in the container's configuration, readable by
  anyone who can run `docker inspect`; on a shared Docker host use the
  image's `POSTGRES_PASSWORD_FILE` with a mounted secret instead.
- Publish the port on an address the Docker machine can reach. Docker
  Desktop's VM does not share the host's loopback, so `127.0.0.1` in the
  Store URL would mean the VM itself.

## 3. Machines

```sh
layerfs machine list                   # the lab had `macos-host` (platform host) and `docker`
layerfs machine start docker           # start any machine that is not running
```

Runtimes built before #891 also need the host machine pointed at the daemon
that ships beside the command, or host mounts are refused:

```sh
layerfs machine update <host machine> --daemon <runtime>/bin/layerfs-daemon
```

## 4. The Store

The URL is dialled exactly as written, from every attached machine, and
never rewritten. Use an address both the host and the Docker VM reach and
that does not change: a DHCP reservation for the host's LAN address, or a
host name both machines resolve. A plain DHCP address can change (the lab's
did on 2026-12-03), and the Store then turns `blocked: unreachable` on every
machine:

```sh
layerfs store connect <store> 'postgresql://<LAN address>:<port>/<database>?sslmode=disable' \
  --user postgres --password-stdin < <secret folder>/pg-password
layerfs store attach <store> --machine <host machine> --dry-run
layerfs store attach <store> --machine <host machine>
layerfs store attach <store> --machine docker --dry-run
layerfs store attach <store> --machine docker
```

If the address changes anyway, run `store connect` again with the new URL;
attachments stay.

For Rust, connect a second Store for build output the same way
([rust.md](rust.md#why-target-gets-its-own-project-and-its-own-store)): a
second database on the same server (`docker exec <pg container> psql -U
postgres -c 'create database <build database>'`), connected as `<build>` and
attached to the same machines. It needs no backup.

## 5. Projects

Import each repository once from a clean folder (a fresh clone, with no build
output in it):

```sh
layerfs project init <store>/<repo> <clone folder>          # the LayerFS repository: 1.9 s
```

For Rust, add the build-output project and its `base` Branch in the build
Store ([rust.md](rust.md)): import a folder holding only a short README, fork
`base`, mount it with the source in a Sandbox, build with the
[build settings](rust.md#build-settings), and commit.

```sh
layerfs project init <build>/<repo>-target <folder with a README>
layerfs branch fork <build>/<repo>-target base main
```

For Node, add `.gitignore` and `/.lww` (`%include .gitignore`) in the first
Commit ([node.md](node.md)).

## 6. A development image

Build one image per toolchain with everything a build needs, so a fresh
Sandbox needs no install. For Rust, the pinned toolchain plus `rustfmt`,
`clippy` and any system packages the tests use, with temporary files on disk:

```dockerfile
FROM rust:<pinned version>-bookworm
RUN rustup component add rustfmt clippy \
 && sed -i 's#http://deb.debian.org#https://deb.debian.org#g' /etc/apt/sources.list.d/debian.sources \
 && apt-get -o Acquire::Retries=5 update \
 && apt-get -o Acquire::Retries=5 install -y --no-install-recommends fuse3 jq ripgrep \
 && rm -rf /var/lib/apt/lists/*
RUN mkdir -p /layerfs/home && chmod 1777 /layerfs/home
ENV TMPDIR=/layerfs/home CARGO_HOME=/layerfs/home/cargo-home CARGO_INCREMENTAL=1 CARGO_PROFILE_TEST_LTO=off
```

- A Sandbox's `/tmp` is a small tmpfs, which SQLite refuses; `TMPDIR` under
  `/layerfs/home` (the commands' home, on disk) avoids it.
- Docker Desktop's HTTP proxy dropped the large Debian package index mid
  download and the build hung silently; https sources with retries fixed it.
  Build without `-q` so a stall shows.
- A Sandbox applies the image's `Env` from #892 on. On older runtimes pass
  the same variables with `workspace exec --env`.

```sh
layerfs sandbox create <agent> --machine docker --image <image>       # 0.2 s once the image is unpacked
```

## 7. Check it

```sh
layerfs store get <store>
layerfs sandbox list
layerfs branch list <store>/<repo>
```

Then run the loop once ([rust.md](rust.md) or [node.md](node.md)): fork, mount
in a Sandbox, build, commit, unmount, remove.

## Rules that keep it safe

- The Store, its database, the projects and shared Sandboxes are shared
  state: agents remove only their own Workspaces and Branches, and a Sandbox
  only when nobody else uses it.
- Keep the password in its file; pass it with `--password-stdin` and never on
  a command line that is logged.
- Watch Docker's own free space (`docker run --rm alpine df -h /`) and the
  VM's memory: every Sandbox shares them. Size the VM's memory to the number
  of agents that build at once: a `-j 4` Rust build peaks near 2.6 GiB, and
  in S1 eight agents on a 7.75 GiB VM waited 100–387 s for one shared build
  slot. On 16 GiB and 12 CPUs, four `-j 3` builds admitted by free memory
  waited about 1 s ([rust.md](rust.md#keep-it-small-and-warm)).
- Resizing or restarting the VM ends every Sandbox on it: do it at a quiet
  point and recreate them in the same step
  ([workflow.md](workflow.md#when-a-sandbox-is-lost)).
- Every mounted Workspace keeps a local overlay file in its Sandbox that
  stays at the largest size it reached until unmount (S1: 7.5 GB of free
  pages in five committed Workspaces). Unmount Workspaces that are done.
