# Backends

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

How `layerfs-sandbox` (`backend/`; was `layerfs-sandbox-backend`) starts one daemon on a machine's kernel and runs
commands beside it, for the two backends [Sandboxes](README.md) use:
`process` (macOS) and `namespaces` (Linux).

| | |
| --- | --- |
| Source | [`layerfs-sandbox/src`](../../../../control/crates/layerfs-sandbox/src): [`runtime/`](../../../../control/crates/layerfs-sandbox/src), [`spawn/`](../../../../control/crates/layerfs-sandbox/src/spawn), [`backend/`](../../../../control/crates/layerfs-sandbox/src/backend), [`bin/layerfs-sandbox-helper`](../../../../control/crates/layerfs-sandbox/src/bin/layerfs-sandbox-helper) |

The crate is grouped by owner:

| Folder | What it holds |
| --- | --- |
| [`runtime/`](../../../../control/crates/layerfs-sandbox/src/runtime) | The backend-neutral surface: `dispatch.rs` (`Runtime`, `Sandbox`, matched over the backends), `cancel.rs` (one command's stop handle), `trace.rs` (a traced command's step times) and `types/` (what the backends share). |
| [`spawn/`](../../../../control/crates/layerfs-sandbox/src/spawn) | The process lifecycle both backends use: the daemon start (`daemon.rs`), its listener, the search path, streams and confined reads. |
| [`backend/process/`](../../../../control/crates/layerfs-sandbox/src/backend/process) | Everything only `process` uses, its OS facts included: the provider and Sandbox, process groups (`groups.rs`) and `macos/` (the `mount` table, `umount -f`, confined reads). macOS runs only `process`. |
| [`backend/namespaces/`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces) | Everything only `namespaces` uses, its OS facts included: the provider and Sandbox, the cgroup, the helper spec (`spec.rs`), host checks (`host_checks.rs`), the command filter (`seccomp.rs`), the root (`rootfs/`), the Sandbox's network (`network/`) and `linux/` (`mountinfo`, confined reads). Linux runs only `namespaces`. |
| `support/` (before #828) | Small formats other crates read, now elsewhere: `json/` in `layerfs-home`, `postgres_url.rs` and `removed_platforms.rs` in `layerfs-machine` `table/` (see [Shared types and formats](#shared-types-and-formats)). |

A machine's platform fixes its backend and callers never choose it: `host`
on macOS runs `Process`; `host` on Linux and every `lima`,
`apple-container` and `docker` machine run `Namespaces`; Windows has none
([`host/profile.rs`](../../../../control/crates/layerfs-machine/src/platform/host/profile.rs),
`namespaces` in [`profile.rs`](../../../../control/crates/layerfs-machine/src/table/profile.rs);
[Machines: platforms](../machines/platforms.md)).

## `backend/`: the sealed adapter and stored names

```text
 Backend::stored_name / parse / description / capabilities      kind.rs
        |
        v
 adapter(backend) -> &'static dyn BackendAdapter    adapter.rs: one match
        +-- Backend::Process     => &process::ADAPTER
        +-- Backend::Namespaces  => &namespaces::ADAPTER

 trait BackendAdapter: Sync     pub(crate), no default methods, no registry
   stored_name()   description()   capabilities()
```

`BackendAdapter` holds only what is fixed per backend. Each adapter builds on
every Unix host, so names and capabilities answer even where the backend
cannot run. Stored names do not follow Rust names; `capabilities.name` is a
different string and is not what records store.

| | `Process` | `Namespaces` |
| --- | --- | --- |
| Stored name | `process` | `namespaces` |
| Description | "Sandboxes run as this user's processes, served over loopback NFS" | "Sandboxes run in Linux namespaces and a cgroup" |
| `capabilities.name` | `process-macos` | `namespaces-linux` |
| `isolation` | `HostProcess` | `Namespaces`: mount, PID and IPC namespaces, a cgroup and a network namespace for its commands on the kernel that runs it (a VM's, or the host's own on a Linux host); no VM of its own |
| `mount_driver` | `LoopbackNfs` | `Fuse` |
| `requires_image` | no | yes |
| `search_path_policy` | `InheritHost` | `FixedContainer` |
| `supports_resource_limits` | no | no |
| `direct_store_access` | yes | yes |
| Launch options | `ProviderLaunchOptions::Local` | `::Namespaces` (identity, environment, image digest, archive, closed ports, image environment) |
| Record | `SandboxRecord::Local` | `SandboxRecord::Namespaces` (local facts + image + network) |
| Process boundary | named process groups | cgroup v2 directory |
| Kernel requirements | none | cgroup v2 with `cgroup.kill` (Linux 5.14), and `clone3` with `CLONE_INTO_CGROUP` allowed (Linux 5.7; not answered `ENOSYS` or `EPERM` by a seccomp filter around the worker): every command is created inside its cgroup, with no fallback |
| Source | [`process/adapter.rs`](../../../../control/crates/layerfs-sandbox/src/backend/process/adapter.rs) | [`namespaces/adapter.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/adapter.rs) |

### Every `namespaces` Sandbox's own network

A `process` Sandbox's commands use this host's network, its `127.0.0.1`
included (`Process`, macOS: the documented exception). Every
`namespaces` Sandbox's commands run in a network namespace of their own
(2026-11-24, spec "every Sandbox gets its own private network"): they bind
any port, `127.0.0.1:3000` in two Sandboxes at once; they reach the
internet, this host and the machine's other services as before; they cannot
reach another Sandbox's commands, and LayerFS's ports on the machine's own
addresses are closed to them: every daemon and a loopback worker listen on
the machine's `127.0.0.1`, which is not theirs, and the `inet layerfs`
input rule drops a non-loopback worker's port. LayerFS's forwards on the
host are not closed (Host-side forwards, below; owner to confirm). Nothing
chooses it: no call option, flag, record field or setting turns it off, and
`sandbox.create` has no new input. The daemon stays on the machine's
network, so its loopback listener, the worker's dial, lima's forward, the
daemon's Store connection (the URL as configured) and its name resolution
(the machine's own resolver file) are what they were.

| Machine | Where the namespace, its host end and the table live | Commands reach |
| --- | --- | --- |
| `macos-host` (`Process`) | none | this host's network, its `127.0.0.1` included |
| `linux-host` | this host's network namespace | out through this host (masqueraded); not this host's `127.0.0.1` |
| `docker` on a Linux host | this host's network namespace (`--network host` worker) | as `linux-host` |
| `docker` on macOS (Docker Desktop) | the worker container's namespace | out through the worker's bridge; not the worker's port 7070 on the container's addresses (its published port on this Mac stays reachable by `host.docker.internal`) |
| `lima` | the VM's | out through the VM; not the VM's `127.0.0.1` (its worker and daemons; its worker's forward on this Mac stays reachable by `host.lima.internal`) |
| `apple-container` | the container's in its VM | out through the container; not the worker's port 7070 on the container's addresses |

```text
 machine netns            | Sandbox netns (one per Sandbox)
   daemon 127.0.0.1:<p>   |   commands: lo, eth0 10.213.0.2k+1/31,
   worker, lima ssh -L    |   default via 10.213.0.2k
   lfs<id12> 10.213.0.2k/31 ===== veth ===== eth0
   table inet layerfs: forward (siblings dropped, out accepted, replies
   only in), input (the launcher's non-loopback port dropped), postrouting
   (pool masqueraded)
```

| Item | Rule | Source |
| --- | --- | --- |
| Holder | The outer `helper init` stage (deviation D1): it is the process the launcher records (pid, start time, boot) and checks at reopen, and it starts every command of the Sandbox (Commands, below); it is in the Sandbox's leaf, so one `cgroup.kill` ends the namespace with everything else, and it exits when the daemon's stage does. No nsfs bind mount is made, so a crash leaves nothing to unmount. | [`helper init.rs`](../../../../control/crates/layerfs-sandbox/src/bin/layerfs-sandbox-helper/init.rs), [`helper netns.rs`](../../../../control/crates/layerfs-sandbox/src/bin/layerfs-sandbox-helper/netns.rs) |
| Order (D18) | After its mount, pid and IPC `unshare` and the private mount propagation, outer keeps a handle on the machine's namespace, takes the lock, plans a slot, `unshare(CLONE_NEWNET)`, opens the new namespace, creates the veth pair from a routing socket opened in the machine's namespace (peer `eth0` created directly in the new one with `IFLA_NET_NS_FD`), addresses the host end, unlocks, configures the inside, writes `<sandbox>/network`, then `setns` back to the machine's namespace, spawns `init-inner` (which with the daemon inherits the machine's network) and `setns` into the Sandbox's namespace again to hold it. All host-path work (`/proc/self/ns`, `/proc/sys`, the lock) is done before `init-inner` starts, because its `pivot_root` moves the root of every process in the mount namespace, outer's included. A failure before the spawn ends the stage and the start, so the launcher's listener wait implies a wired network. Every Sandbox has a gate between the stages ([What its root shows](#what-its-root-shows)): one socket pair, `init-inner`'s end its standard input; `init-inner` builds, pivots and shares the root, says so, and starts the daemon only once outer answered that the commands' mount view is made (one byte each way: an end of file means the inner stage failed and its own error is logged; any other byte is logged as the outer stage's error); a failure on either side ends the Sandbox before its daemon starts, so no command runs without that view. | `helper init.rs`, `helper netns.rs` |
| Names | Host end `lfs` + the first 12 hex digits of the `ContainerId` (15 bytes, the kernel's limit); guest end `eth0`, never in the machine's namespace. | [`network/pool.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/network/pool.rs) `link_name` |
| Pool and slot (D3, D4) | One /16 per network namespace: the pool of the `lfs*` links already there (all must agree, else `Unavailable` naming both), else the first of `10.213.0.0/16`, `10.214.0.0/16`, `10.215.0.0/16`, `172.30.0.0/16`, `172.31.0.0/16` that overlaps no route (the default excepted) and no address; none free, or a pool in use that now clashes, is `Unavailable` naming the routes in the way; nothing is renumbered. The routes and addresses are read first and the links last, without the lock; one whose link is not there went meanwhile: it is no clash, and its slot is not given out. The init stage checks the pool and the link again under the lock; a machine that changed in between (another start, a new route) ends it with a `LAYERFS_SANDBOX_UNAVAILABLE <reason>` log line, which the launcher reads after the listener wait failed and answers `Unavailable` with, as its own check does (spec §3.2), not `Failed`. One /31 per Sandbox, host `.2k`, guest `.2k+1`: the lowest whose host address is on no `lfs*` link. The address on the link is the allocation, freed by the kernel with the namespace; a lingering link keeps its slot. The kernel is the record, not the machine record (owner to confirm): on a Linux host several machines and homes share one namespace, and only its own links are seen by all of them. | `network/pool.rs`, [`network/links.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/network/links.rs), [`network/setup.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/network/setup.rs) |
| Lock (D17) | The abstract Unix socket `@layerfs/network`, bound in the machine's namespace (abstract names are per network namespace, the resource's own scope, across the host's and a Linux Engine worker's filesystems); a waiter connects and waits for end of file, bounded by 10 s. Held for the slot, the pair and the host address only. | [`network/lock.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/network/lock.rs) |
| Inside | `lo` up; `eth0` with IPv6 off (`lo` keeps `::1`), the /31, up, default route via the host end; `net.ipv4.ping_group_range = 0 2147483647` (D9; a fresh namespace refuses unprivileged ICMP). The pair's MTU is the machine's default-route interface's (D10). The host end has no IPv6 link-local address (D11). | `network/setup.rs` `configure`, `network/links.rs` |
| Record | `<sandbox>/network` (0644, `lfs<id12> <guest>/31`), read by the launcher after the listener (missing or empty fails the start in its listener phase) into the namespace record and the daemon record, and the home's Sandbox record (`network`), which [`sandbox.get`](../../api/sdk/sandbox.md#sandboxget)'s long form answers. State for reopen, doctor and tests; nothing allocates from it. | [`instance/create.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/instance/create.rs), [`record/sandbox.rs`](../../../../control/crates/layerfs-sandbox/src/record/sandbox.rs) |
| Firewall (D6, D7, D8, D15, D20) | `table inet layerfs`, one nfnetlink transaction at every Sandbox create and every worker start (owner to confirm): `NEWTABLE` and three base chains (forward filter 0, input filter 0, postrouting nat 100, policy accept, no `EXCL`), a flush of the table's rules, then the rules: forward `iifname "lfs*" oifname "lfs*" drop`, `iifname "lfs*" accept`, `oifname "lfs*" ct state established,related accept`, `oifname "lfs*" drop`; input `iifname "lfs*" tcp dport <port> drop` per closed port (the chain is always there, empty with none); postrouting `ip saddr <pool> oifname != "lfs*" masquerade`. Idempotent, atomic, and self-healing after an `nft flush ruleset`. Only `meta`, `cmp`, `ct`, `bitwise`, `payload`, `immediate` and `masq`: no `fib` (Docker Desktop's kernel has none). No chain drops by policy, so Docker's and lima's tables keep working. | [`network/nftables.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/network/nftables.rs), [`network/netlink.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/network/netlink.rs) |
| Closed ports (D7) | A command's loopback is its own, so every daemon (`127.0.0.1`, which the listener parse asserts) and every worker on loopback (lima, a Linux Engine) is out of reach at the machine's own addresses by construction. The input chain drops the launcher's own listening port when its address is not loopback: Docker Desktop's and apple-container's worker, `0.0.0.0:7070` (`launch::network::serving_on`, set by `layerfs worker` after it binds). On a Linux host no user port is closed; a host's `127.0.0.1` listener is not reachable at its other addresses. What this closes is the machine's own addresses only; see Host-side forwards. | [`layerfs-sandbox launch/network.rs`](../../../../control/crates/layerfs-sandbox/src/lifecycle/network.rs), [`serve.rs`](../../../../api/crates/layerfs-api/src/worker/serve.rs) `prepare_network` |
| Forwarding | LayerFS sets `net.ipv4.ip_forward=1` only where it owns the namespace: the lima and apple-container preparation (`PREPARE`, every start) and Docker Desktop's worker entry (not a Linux Engine's `--network host` worker). On a Linux host (`linux-host`, Linux Engine `docker`) it never writes it, and a start reads it first: 0 is `Unavailable`, naming the setting (owner to confirm). | [`setup/worker.rs`](../../../../control/crates/layerfs-machine/src/setup/worker.rs), [`docker/lifecycle.rs`](../../../../control/crates/layerfs-machine/src/platform/docker/lifecycle.rs), `network/setup.rs` `forwarding` |
| Dropping forward chains (D19) | In nftables an accept in one table does not override a drop in another at the same hook. A start refuses `Unavailable` when a forward-hook base chain of an `ip` or `inet` table has policy drop and its table has no rule accepting `iifname "lfs*"` and none accepting `oifname "lfs*"` (Docker's `filter FORWARD` once it enabled forwarding; ufw's default), naming the chain and the rules that admit the host ends (`iptables -I DOCKER-USER -i lfs+ -j ACCEPT` and the return rule; owner to confirm). A rule matching the `lfs` prefix, as iptables-nft writes `-i lfs+`, is recognised, so a host that added them is admitted. Legacy (x_tables) iptables is not visible over nfnetlink and is not checked. | `network/nftables.rs` `dropping_forward`, `network/setup.rs` `forward_policy` |
| Resolver (D12, D13) | Decided by the launcher before any effect from its `/etc/resolv.conf`; a Sandbox has its own loopback and no IPv6. No loopback (or `0.0.0.0`) and no IPv6 `nameserver`: its file is bound as before (Docker Desktop `192.168.65.7`). A loopback one (systemd-resolved's `127.0.0.53`, a local dnsmasq) or an IPv6 one: `<sandbox>/resolv.conf` (0644) is written with its `search`, `domain` and `options` lines and only IPv4 nameservers that are not this host's own, its own and, for `127.0.0.53`, those of `/run/systemd/resolve/resolv.conf` (a Linux Engine `docker` worker, which shares the host's `/etc/resolv.conf`, reads it through a read-only bind of the host's `/run/systemd/resolve`, #1357; lima: `192.168.5.2`; a dual-stack upstream's IPv6 servers, which glibc would try first, are left out); no IPv4 server left, `Unavailable` naming `/etc/resolv.conf`, what it names and the fix: LayerFS runs no DNS forwarder (owner to confirm). The written file is the commands' alone (spec §3.1: the daemon's paths are unchanged): the daemon's view binds the launcher's file, and the commands' view ([What its root shows](#what-its-root-shows)) has the written file bound read-only at `/etc/resolv.conf`. The file is a snapshot taken at create: a long-lived Sandbox on a roaming host keeps the upstream servers it started with. `/etc/hosts` is bound unchanged; its `localhost` now means the Sandbox. | [`network/resolver.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/network/resolver.rs), `namespaces/create.rs`, [`helper root.rs`](../../../../control/crates/layerfs-sandbox/src/bin/layerfs-sandbox-helper/root.rs), [`docker/lifecycle.rs`](../../../../control/crates/layerfs-machine/src/platform/docker/lifecycle.rs) (the worker's bind) |
| Commands on it | A command joins nothing: it is a child of the outer stage, so it is on the Sandbox's network, in the commands' mount view and in the pid and IPC namespaces from its first instruction. The stage takes its first request only once it holds the network and made that view: one asked for earlier waits in its socket, and a stage that cannot wire the network ends with it unstarted, so a command never runs on the machine's network. A Sandbox an earlier build started has no such socket and runs no command (`namespaces::NO_COMMANDS`). | [`helper commands.rs`](../../../../control/crates/layerfs-sandbox/src/bin/layerfs-sandbox-helper/commands.rs), [`helper init.rs`](../../../../control/crates/layerfs-sandbox/src/bin/layerfs-sandbox-helper/init.rs) |
| Reopen (D16) | Also requires that the recorded init holds a network namespace other than the launcher's (`network::private`): a Sandbox started before this change is not reopened and answers its broken state with the `sandbox remove` fix (no backward compatibility in 2.0). | [`instance/handle.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/instance/handle.rs) |
| Leftovers (D5) | A pair dies with its namespace, which dies with the Sandbox's cgroup; a host end outlives it only while something outside holds the namespace (a user's `nsenter`) or during the kernel's asynchronous teardown (under a second). Doctor reports and never removes (owner to confirm): `machine.network` lists `lfs*` links no Sandbox recorded in the home owns, on any machine (`linux-host` and a Linux Engine `docker` share a Linux host's namespace, and a worker reads only its own machine's records, so the caller matches the links against all of the home's; when any of those records cannot be read it has no verdict and lists no link, since a delete fix could cut a live Sandbox's network), a missing table while Sandboxes are recorded and `ip_forward` 0, each with its fix; `sandbox.network` checks a running Sandbox's init namespace and host end. On a Linux host a link may be another home's, so nothing is swept, and doctor has no `--fix` action (spec §6 and §7.7 ask for one; owner to confirm). | [`machine/network.rs`](../../../../control/crates/layerfs-inspect/src/machine/network.rs) |
| Removal | lima, apple-container and Docker Desktop lose the namespace, links and table with the VM or container. On a Linux host the `linux-host` and `docker` machines are built in and never removed, so nothing removes this host's `table inet layerfs` (owner to confirm): with no `lfs*` link left it matches nothing, and `nft delete table inet layerfs` removes it. | — |

Breaking changes (2.0; no backward compatibility, owner 2026-11-19): a
command that relied on reaching a service on its machine's `127.0.0.1`
(another Sandbox's server, the daemon, a Linux host's loopback service)
reaches it at the machine's address instead, or not at all for another
Sandbox; a Sandbox started by a build before this change is broken after
the upgrade (`layerfs sandbox remove <sandbox>` and create it again); a
Linux host with `net.ipv4.ip_forward=0`, a dropping forward chain or a
resolver with no IPv4 nameserver a Sandbox reaches refuses `sandbox.create`
with `Unavailable` and the fix; IPv6 destinations other than `::1` fail at
once (`ENETUNREACH`).

Owner to confirm (built as the conservative defaults, 2026-11-24): a Linux
host's `ip_forward=0` is refused, never written; a dropping forward chain
is detected and refused with the rules to add; no pool copy in the machine
record; a resolver with no IPv4 nameserver a Sandbox reaches is refused;
the table is rewritten at every create and worker start; doctor reports
leftovers with a fix hint and has no `--fix` action (spec §6 and §7.7 ask
for one; the doctor call surface has no mutating action, and adding one is
a call-surface change); a Linux host's table is left behind and doctor
lists what is left; host-side forwards stay reachable (below).

**Host-side forwards (owner to confirm, 2026-11-24).** Goal 5 holds for the
machine's own addresses only. LayerFS's forwards on the host that runs the
machine are not closed: on a Mac, lima's `ssh -L` worker forward,
Docker Desktop's published worker port
(`127.0.0.1::7070`) and apple-container's (`127.0.0.1:<port>:7070`) all
listen on the Mac's `127.0.0.1`, which a command reaches through the host
gateway name (`host.lima.internal`, `host.docker.internal`): the packet
leaves through `lfs*` as forward traffic, so the input rule never sees it.
apple-container's gateway is the Mac's vmnet address, which does not reach
the Mac's loopback. Closing them would take a destination rule on the
gateway, which goal 3 forbids (no destination special case), on ports that
change at every start. What guards them is what guards them from any other
local process: a daemon admits only its controller (a Noise handshake with
the controller's static key, the peer key its setup authorizes, and the
expected instance), and a worker only a client that sends its 32-byte
secret first. Neither is readable by a command: the controller keys are in
the worker's root (`/layerfs/data`, outside the Sandbox's pivoted root);
the worker's secret is `/layerfs/state/secret` (0600, root; a 0700 tmpfs in
the Docker worker), outside it too; the daemon's own setup in the Sandbox
directory, which is bound into the root, is `config/daemon.setup` 0600 in a
0700 root-owned directory; the machines mount nothing of the Mac (lima
`mounts: []`; the Docker worker has its data volume, the bundle read-only
and the state tmpfs; apple-container its data volume); and every command
runs as a nonroot uid with no capabilities and no-new-privs. On a Linux
host the daemons and a Linux Engine's worker are on the host's `127.0.0.1`,
which no Sandbox reaches.

A `namespaces` Sandbox resolves names as the kernel that runs it does: the
init stage binds that machine's `/etc/hosts` and its resolver file (above)
read-only over the image's, so Docker Desktop's `host.docker.internal`, a
lima guest's `host.lima.internal`, a Linux Engine's `--add-host` entry and
any DNS name the machine resolves resolve in the Sandbox too. The image
copy leaves both files out: the binds are the Sandbox's only resolver
files. What a PostgreSQL Store's URL may name on each machine is
[Reach](../machines/workers-and-reach.md#reach-reachrs); the daemon dials
it from the machine's network.

On a Linux host, then, a `namespaces` Sandbox on `linux-host` or `docker` shares
the host's kernel: its separation is its namespaces (its network among
them), cgroup, seccomp filter and command identity (uid 501), not a VM. No
call option, record or answer has an `isolation` or `scheduling` field;
`isolation` above is this in-memory capability only, fixed per backend, so
it never counts a VM the machine may add (`IsolationModel::Namespaces`,
[`src/runtime/capabilities.rs`](../../../../control/crates/layerfs-sandbox/src/runtime/capabilities.rs)).

Capabilities "describe support, not qualification"
([`src/runtime/capabilities.rs`](../../../../control/crates/layerfs-sandbox/src/runtime/capabilities.rs)).

## `runtime/dispatch.rs`: `Runtime` and `Sandbox`

| Enum | Variants | Methods |
| --- | --- | --- |
| `Runtime`: one deployment's choice | `Process(ProcessProvider)` (macOS), `Namespaces(NamespaceProvider)` (Linux) | `backend`, `capabilities`, `local_directory`, `native_paths`, `launch`, `launch_with_binds`, `reopen`, `reopen_stopped` |
| `Sandbox`: the launched owner | `Process` (macOS), `Namespaces(Box<_>)` (Linux) | `backend`, `identity`, `endpoint`, `run`, `run_in`, `exec_stop`, `track`, `log_tail`, `inspect`, `stop`, `delete`, `scratch_directory`, `local_record`, `record` |

The `process` backend is macOS only: Linux starts no `process` Sandbox
(#533 O27), and a `process` record found there is refused with the
records-only `sandbox remove` as its fix (RV3 FAIL 3,
[`process/mod.rs`](../../../../control/crates/layerfs-sandbox/src/backend/process/mod.rs)).
A reopened namespaces Sandbox's commands are started by its own init stage; one
whose stage takes none (an earlier build's) refuses a command with that fix
(`namespaces::NO_COMMANDS`).
`reopen` starts nothing and checks the recorded identity; `reopen_stopped`
admits only one Delete. `endpoint` of a Sandbox whose daemon (or init) exited
is the stopped observation (`WireFailure::container_stopped`). `inspect`
leaves unknown exit and storage facts `None`.

### Stop and delete

| Step | Process | Namespaces |
| --- | --- | --- |
| `stop(s)` | Detach mounts; SIGTERM, wait `s`; SIGKILL, wait 5 s; then SIGKILL every named process group and the daemon's, wait 5 s | One write to `cgroup.kill`; wait `max(s, 5 s)` for the init to be gone and `populated 0`; what still runs after 200 ms has its Workspace mounts forced off once (`helper free`, below) |
| Second `stop` | refused | refused |
| `delete` before a known stop | refused ("known stop required") | refused |
| `delete` | kill groups if not yet, detach mounts, remove the directory | refuse while the cgroup holds a process; remove cgroup tree, directory and private root |
| Source | [`instance/handle.rs`](../../../../control/crates/layerfs-sandbox/src/backend/process/instance/handle.rs) | [`instance/handle.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/instance/handle.rs) |

The process and namespace owners share [one teardown state](../../../../control/crates/layerfs-sandbox/src/spawn/daemon.rs).
Each records the attempt before running stop or delete. A failed stop does
not count as a confirmed stop. A directory whose process never started can
be deleted directly. Neither operation is retried. On `Drop` an owner only reaps a daemon or init it started
that already exited; a running one is left for `stop`.

### Exit codes

| Backend | `ExecExit.code` | `pid` | Source |
| --- | --- | --- | --- |
| Process | the exit code, or 128 + signal | the command's | [`instance/exec.rs`](../../../../control/crates/layerfs-sandbox/src/backend/process/instance/exec.rs) |
| Namespaces | the command's code, or 128 + its signal, as the Sandbox's init stage reaped it; a command that did not start (its folder or program is not there, its group is full) is a failure that says why, and one whose init stage ended first (the Sandbox ended) a failure without a status, never an exit code | none | [`instance/exec.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/instance/exec.rs), [`helper commands.rs`](../../../../control/crates/layerfs-sandbox/src/bin/layerfs-sandbox-helper/commands.rs) |

Both: stdout and stderr are copied to the sinks as they arrive in 8 KiB
windows via a shared non-blocking `poll` loop (`spawn/streams.rs`); counts are
what each sink accepted. A sink failure closes the pipes, still waits for the
root exit, and returns the sink's error. End of stream is never the exit: once
the command's root process exits, stdout and stderr are drained for at most
200 ms (`POST_EXIT_DRAIN`), after which the pipes are closed and
`ExecExit.output_held` is `true` if a descendant still held either stream open
(later output is not returned). Stdin is fed non-blockingly on both backends
(or `/dev/null` when absent) and stops as soon as the root exits, so stdin over
64 KiB never blocks the answer on a descendant that inherited it. There is no
timeout while the root runs. The root's end is a message on a pipe the same
loop polls (`Ended`: its wait status and when it was reaped). On `namespaces`
the init stage writes it, and nothing of this process waits: every descriptor
is ready before the command is asked for. On `process` a thread does
(`layerfs-exec-wait`), started before the command is: one the OS
refuses to start is the command's error with nothing launched (`attempted:
false`); a failure while registering or preparing the launched process ends its
process group and reports `attempted: true`; `Waiter`'s drop joins that thread
so it does not outlive the call. A sink failure in `drive` waits for the exit
and reports `attempted: true` on both. The exit is the root
process's;
descendants are not signalled when the command answers and keep running in the
Sandbox until they exit or are ended by `workspace.cancel`,
`workspace.unmount` or `sandbox.remove` (on `process`, a descendant that
calls `setsid` leaves the command's process group and escapes `workspace.cancel`
and Sandbox stop; because stdout and stderr pipes close at `POST_EXIT_DRAIN`, a
background child that keeps writing without redirecting output receives
`SIGPIPE`/`EPIPE`).

## `spawn/`: one daemon process on this kernel

```text
 <root>/<name>/                0755  one directory per Sandbox (namespaces:
                                     0700; its root shows it as /layerfs/daemon)
   daemon/<store>/             0755  one Store daemon's folder (records layout 5)
     config/daemon.setup       0600  in a 0700 dir; written once
     overlay/template.sqlite         in a 0700 dir (daemon's template)
     overlay/<namespace>.sqlite      one per mounted Workspace
     daemon.log                0600  daemon stdout + stderr; new with the
                                     folder, never rotated (below)
     daemon.process            0600  process only: `<pid> <start> <boot>`
   config/helper.spec          0600  namespaces only
   config/image.env            0600  namespaces only: the image's Env
   rootfs/upper/  work/        0700  namespaces only: root's writable layer
   owner                       0600  real path of the record's folder
   workspaces -> <home>/sandbox/<sandbox>/workspaces   process only: link to its mount home
   daemon.log                        namespaces only: the init stages' log
   tmp/                        1777  commands' scratch and HOME
   groups/                     0700  process: one empty file per group
   commands                    0600  namespaces only: the init stage's socket
   bin/layerfs-daemon, layerfs-sandbox-helper   namespaces only, 0755
   runtime/lib/  runtime/bin/  0755  namespaces only: the bundle's runtime layer
 <root>/<name>.root/           0755  namespaces only: private root (sibling)
 <root>/images/<64 hex>.2/           namespaces only: unpacked image cache
```

| Phase (`LocalPhase`) | What | A failure keeps |
| --- | --- | --- |
| `Validate` | Name (ASCII letter or digit, then `A-Za-z0-9_.-`, at most 128), absolute non-empty executable, setup 1 to 8192 bytes, non-zero wait, directory absent. | nothing |
| `Create` | One `mkdir` of the directory (a name another start holds fails here), then the parts above. | the directory |
| `Start` | Spawn with `env_clear`, `PATH` from the search path, the provider's variables, its own process group, stdin null, output to `daemon.log`; record pid, start time and boot. | directory and process |
| `Listener` | Read only the appended bytes of `daemon.log` every millisecond until `LAYERFS_DAEMON_LISTEN <addr>`, the daemon's exit (`Protocol`) or the wait (`TimedOut`). A line over 256 bytes is not the marker; a non-loopback or port-0 address is `Protocol`. | directory and process |

| Fact | Rule | Source |
| --- | --- | --- |
| Root | Absolute, this user's, not group or other writable, `o+x`. `Local::new` (namespaces) also needs every ancestor `o+x`, since commands run as another identity; `Local::process` does not (a macOS home is 0750). | [`spawn/daemon.rs`](../../../../control/crates/layerfs-sandbox/src/spawn/daemon.rs) |
| Process identity | `LocalProcess { pid, start, boot }`: all three must match to count as alive; it lives in the bridge's `process` module. | [`process/identity.rs`](../../../../engine/crates/layerfs-os/src/process/identity.rs) |
| `daemon.log` | Made new (`O_EXCL`) with the Sandbox's directory by each start, which refuses a directory that exists, and removed with it at close: a daemon never opens a log an earlier one wrote, so there is no `daemon.1.log`. Nothing rotates it while the daemon runs (a rename would not move the daemon's descriptor, and its launcher waits for the listener line from the file's start); it grows until the Sandbox closes. With tracing off the daemon writes one line for each control connection that ends without `EndSession` (a caller that closes it) and for each reclaimed slot or expired request, none for a mount, exec or Commit itself. Rotating it while the daemon runs is not built in 2.0 (layerfs-project#180, live writers). | [`spawn/daemon.rs`](../../../../control/crates/layerfs-sandbox/src/spawn/daemon.rs), [`namespaces/instance/create.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/instance/create.rs) |
| Daemon allocator | `namespaces` (the backend whose daemon runs on glibc) starts its daemon with `GLIBC_TUNABLES=glibc.malloc.arena_max=N:glibc.malloc.mmap_threshold=8388608:glibc.malloc.trim_threshold=524288:glibc.malloc.tcache_count=16`, N the processor count and at least 8: one arena per processor instead of glibc's limit of eight per processor, a block of 8 MiB or more is mapped and given back when freed, free memory at the end of an arena's heap goes back once it is 512 KiB (with the 128 KiB glibc keeps to once the `mmap` threshold is set, a request's 128 KiB buffer at the end of a heap was given back and faulted in again for each request, up to a third more instructions for reading a changed file), and a thread keeps 16 freed blocks of one size (up to 1 KiB) instead of seven, because each change of an overlay asks for and frees about four blocks of 1 KiB for every page it changes. A smaller N costs speed (eight busy Workspaces on eight processors: 2 arenas doubled the time of the same Commits, 4 added a fifth). Arenas keep what they freed: the daemon gives it back itself once quiet after a Commit or an unmount ([Daemon: giving memory back](../../engine/daemon/README.md#giving-memory-back)). The init stage sets it on the daemon's process alone; a command's environment is cleared, so no command sees it. The macOS `process` daemon does not use glibc and is given nothing. A machine's worker gets the same limits ([Workers](../machines/workers-and-reach.md#giving-memory-back)). | [`instance/spec.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/instance/spec.rs) |
| Search path | Linux: `/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin`. macOS: this process's `PATH`, else that plus `/opt/homebrew/bin`. | [`spawn/search_path.rs`](../../../../control/crates/layerfs-sandbox/src/spawn/search_path.rs) |
| OS facts | Each lives in the one backend that runs on its OS; `spawn/` reaches it as `os`. `backend/namespaces/linux/`: `mountinfo` (the helper forces a dead daemon's mounts off, `MNT_FORCE` and `MNT_DETACH`). `backend/process/linux/`: FUSE `abort` controls, `fusermount3`. `backend/process/macos/`: the `mount` table, `umount -f`. The seccomp filter is `backend/namespaces/seccomp.rs`, the crate's only `unsafe`. | [`spawn/mod.rs`](../../../../control/crates/layerfs-sandbox/src/spawn/mod.rs), [`namespaces/linux/`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/linux), [`process/macos/`](../../../../control/crates/layerfs-sandbox/src/backend/process/macos), [`lib.rs`](../../../../control/crates/layerfs-sandbox/src/lib.rs) |

### The run folder

`<root>` is the run root, `machine/<host>/run/` of the home or
`run/` of a worker's root, and `<name>` the Sandbox's
run folder name
([Home: names outside the records](../home/README.md#names-outside-the-records)).
A `process` Sandbox's entries are this user's; a `namespaces` Sandbox's are
root's, and its commands run as another, nonroot identity and see only its
`tmp/` and `runtime/` ([What its root shows](#what-its-root-shows)). Everything in
the folder goes with it: `delete` removes it whole after a known stop, at
`sandbox.remove` or when a start fails
([Stop and delete](#stop-and-delete)).

| Entry | Written by | Read by | Source |
| --- | --- | --- | --- |
| `<name>/` | the launcher, one `mkdir` | `process`: anyone may pass and list it (0755); `namespaces`: root only (0700) | [`spawn/daemon.rs`](../../../../control/crates/layerfs-sandbox/src/spawn/daemon.rs) `create` |
| `config/daemon.setup` | the launcher, once, before the spawn: the daemon's private key, its caller's public key and the Store, a PostgreSQL URL with its password included | the daemon (`--config`). A `namespaces` command cannot read it; a macOS `process` command, running as the user who owns it, can | same, `prepare`; [`store.rs`](../../../../engine/crates/layerfs-protocol/src/provision/store.rs) `DaemonStore` |
| `config/helper.spec` | the launcher, once: absolute paths and binds, no secret | the helper's init stage, and a reopen | [`instance/create.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/instance/create.rs) `prepare`, [`instance/spec.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/instance/spec.rs) |
| `config/image.env` | the launcher, once: the image's configured `Env` (each `K=V` ended by a NUL; an entry with no name or no `=` left out), read at the Sandbox's start from the image cache's sidecar `config.Env` for an image copied from Docker, else from the archive's config blob when it holds the image (the bundle's), else empty. A Sandbox an earlier build made has none | the side that runs the Sandbox, for every command ([Commands](#backendnamespaces-linux-namespaces-and-the-helper)); a command cannot read it | [`instance/create.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/instance/create.rs) `prepare`, [`linux/environment.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/linux/environment.rs), [`backend/select.rs`](../../../../control/crates/layerfs-sandbox/src/backend/select.rs) `image_environment`, [`rootfs/docker_archive.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/rootfs/docker_archive.rs) `environment` |
| `overlay/template.sqlite`, `overlay/<namespace>.sqlite` | the daemon: its template before readiness, then one copy per mounted Workspace, named by the `namespace` of the Workspace's record and deleted at its terminal unmount | the daemon only; an inspection reads their sizes and never opens them | [`workspaces.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/roster/workspaces.rs), [Inspection](inspect.md#what-is-kept-private) |
| `rootfs/upper/`, `rootfs/work/` (`namespaces`) | made empty by the launcher; then whatever a command writes outside its Workspaces, through the Sandbox's `/` | commands, through that overlay only | [`instance/create.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/instance/create.rs), [`helper root.rs`](../../../../control/crates/layerfs-sandbox/src/bin/layerfs-sandbox-helper/root.rs) |
| `workspaces` | `process` only: a link the launcher makes to the mount home, the home's `sandbox/<sandbox>/workspaces/`, where the daemon makes one folder per Workspace, named by the Workspace (#846). A stop or delete lists the mounts under the link's target with the run folder's and forces them off, then removes the empty folders they leave; a daemon start does the same with what an earlier one left. A `namespaces` Sandbox has none: its daemon mounts at `/layerfs/workspaces/<name>`, on a tmpfs the init stage mounts in the Sandbox's own root | commands, as the mounts allow | [`spawn/daemon.rs`](../../../../control/crates/layerfs-sandbox/src/spawn/daemon.rs) `LocalPaths`, [`process/macos/mounts.rs`](../../../../control/crates/layerfs-sandbox/src/backend/process/macos/mounts.rs), [`helper root.rs`](../../../../control/crates/layerfs-sandbox/src/bin/layerfs-sandbox-helper/root.rs) |
| `daemon.log` | the daemon's stdout and stderr, into the file the launcher made | the launcher (the listener line), `log_tail` and the inspect route; a macOS `process` command can read it too | same; [Inspection](inspect.md) |
| `tmp/` | commands: it is their `HOME` and scratch directory, one per Sandbox; a `namespaces` command names it `/layerfs/home` | anyone who can reach it (1777) | [`exec/run.rs`](../../../../control/crates/layerfs-workspace/src/exec/run.rs), [`backend/dispatch.rs`](../../../../control/crates/layerfs-sandbox/src/backend/dispatch.rs) `scratch_directory`, `home_directory` |
| `groups/` | each `process` command's start: one empty file per process group, removed once the group has no member | the caller's side only | [`instance/groups.rs`](../../../../control/crates/layerfs-sandbox/src/backend/process/instance/groups.rs) |
| `commands` | the outer init stage: the Unix datagram socket it is asked for commands on ([Commands](#backendnamespaces-linux-namespaces-and-the-helper)) | root on this machine asks (0600, and each datagram's sender is checked); a command sees neither it nor its folder | [`instance/start.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/instance/start.rs) |
| `bin/`, `runtime/` | the launcher: copies of the daemon, the helper and the runtime layer | anyone may read and run them; only root may change them | [`instance/paths.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/instance/paths.rs) |
| `owner` | the caller's side, once, after the daemon started | a reopen with no `deploy.localDir`, and the run root sweep, which removes a run folder only when its marker is older than a minute and names no live daemon ([`sweep.rs`](../../../../control/crates/layerfs-sandbox/src/record/sweep.rs) `owner`) | [`lifecycle/boot.rs`](../../../../control/crates/layerfs-sandbox/src/lifecycle/boot.rs) `mark_owner`, `owned` |
| `<root>/<name>.root/` | the launcher makes it empty; the init stage mounts the Sandbox's root on it inside the Sandbox's own mount namespace, so from outside it stays empty | nothing outside the Sandbox | [`instance/paths.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/instance/paths.rs); `delete` removes it with `rmdir` |
| `<root>/images/` | the first Sandbox that needs a digest unpacks it once, under that digest's `<64 hex>.2.lock`, beside its sidecar `<64 hex>.2.json` | every Sandbox built on it, read-only; it is not removed with a Sandbox, and the lock files stay | [`rootfs/cache.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/rootfs/cache.rs), [`cache.rs`](../../../../control/crates/layerfs-sandbox/src/image/cache.rs) |

`tmp/` (the commands' `HOME`), the root's writable layer and the
Workspaces' overlay databases are plain folders and files of the run root,
on the filesystem of the home or of the machine's data root, which also
holds that side's sqlite Stores. Nothing gives a Sandbox a quota or
reserves space for it (`supports_resource_limits` is false for both
backends): what a command writes to its `HOME` takes space from the
Stores' disk. A `namespaces` Sandbox's `/tmp` is a tmpfs, in memory.

## `backend/process/`: macOS host processes

The machine is the boundary: daemon and commands share this kernel's
processes, network, users and filesystem. `ProcessProvider::launch`
accepts only `Local` options whose identity is this process's own uid and gid
and whose environment has no `PATH`
([`process/provider.rs`](../../../../control/crates/layerfs-sandbox/src/backend/process/provider.rs)).

This backend isolates nothing. A command is an ordinary process of the
calling user: it starts in the Workspace's directory with `HOME` set to the
Sandbox's `tmp/`, and from there reads and writes every file that user can,
on the host's own filesystem, including the LayerFS home and this
Sandbox's `daemon.setup`, and uses the host's network. It gets this
process's search path and, when present, the user's `RUSTUP_HOME`,
`CARGO_HOME` and `GIT_CONFIG_GLOBAL`, and nothing else of the caller's
environment
([`instance/exec.rs`](../../../../control/crates/layerfs-sandbox/src/backend/process/instance/exec.rs),
[`lifecycle/boot.rs`](../../../../control/crates/layerfs-sandbox/src/lifecycle/boot.rs) `start_named`).

| Rule | Source |
| --- | --- |
| Each command leads its own process group, named in `groups/<boot 32 hex>-<pid>-<start>` before anything waits on it; a group that cannot be named is killed at once. | [`instance/exec.rs`](../../../../control/crates/layerfs-sandbox/src/backend/process/instance/exec.rs) |
| A command with an exec slot starts held: its process is first a `bash` (`bash -p -c '… read -r _ && exec "$@"'`), with the identity, folder, environment and group of the command, and waits for a line on its stdin. The caller writes it once the slot has the stop handle, and the same process becomes the command by one exec; when the caller is gone first, or the slot refuses the handle, stdin ends and it never runs. `-p` takes no function, option or start file from the environment, where a function named `read` would end the wait; `SHELLOPTS` and `BASHOPTS`, which it would not pass on, go through `/usr/bin/env`. The command is a `bash` too, so a missing one is the same error as before. | `held` in [`instance/exec.rs`](../../../../control/crates/layerfs-sandbox/src/backend/process/instance/exec.rs) |
| A name is removed once its group has no member; a process that leaves its group (`setsid`) is followed only when named with `Sandbox::track(pid, start)`. | [`instance/groups.rs`](../../../../control/crates/layerfs-sandbox/src/backend/process/instance/groups.rs) |
| Groups of another boot, or whose leader id now names another start time, are never signalled. | `end`, `members` in `process/groups.rs` |

## `backend/namespaces/`: Linux namespaces and the helper

```text
 NamespaceProvider::new(root)   refused before any effect unless: root,
   user namespaces blocked, cgroup v2, /dev/fuse, root on a filesystem
   that can hold an overlay upper (not overlay, nfs, cifs, smb3, 9p,
   virtiofs or fuse*)
 launch_with_binds
   check binds; rootfs: unpack the docker-archive once per digest
   prepare: Local parts + copied daemon, helper and runtime layer + spec
            + image.env (the image's Env) + upper/work
   start_request (before any effect): ip_forward 1, no dropping forward
     chain, the pool, the resolver plan; else Unavailable
   cgroup::create /sys/fs/cgroup/layerfs/<id>  (needs cgroup.kill)
     layerfs/ gives its children +memory +pids, those its parent lists
     (give_controllers; a failed write is one log line, not a failure)
     split: makes the leaf <id>/init, then <id> gives its children the
     same controllers it has (a failed write is one log line)
   network::table: table inet layerfs, one transaction
   spawn: helper init --spec <spec>
            joins <id>/init; unshare(NEWNS | NEWPID | NEWIPC); private;
            lock, slot, unshare(NEWNET), veth lfs<id12>/eth0, unlock,
            configure, write <sandbox>/network; setns(machine netns)
            v                                    then setns(own netns): holder,
                                                 and starts the commands
          helper init-inner --spec <spec>          PID 1 of the namespace
            overlay(lower = image, upper/work = the Sandbox's), /proc,
            /dev (fuse, a 0600 node of its own; null zero full random
            urandom tty, bound from the machine's; pts, shm), /tmp,
            the Sandbox directory at /layerfs/daemon, each Bind at its guest
            path, the directory's tmp/ at /layerfs/home, the runtime layer
            read-only at /layerfs/tools, a tmpfs at /layerfs/workspaces,
            this host's /etc/hosts and resolver file read-only over the
            root's; pivot; then reaps, forever (records layout 5: it
            starts no daemon)
   wait for <sandbox>/ready (the inner stage's host pid, which the outer
     stage writes through a descriptor of the Sandbox directory it opened
     before the pivot moved its root); read
     <sandbox>/network

 start_daemon (one per Store, on its first mount; records layout 5)
   daemon/<store>/ in the Sandbox directory: 0600 setup, overlay/, log
     (a folder no record names is an earlier start's: see below)
   helper daemon --spec <spec> --inner <pid>:<start> --config <guest>
       --log <file>
     checks the inner stage is that process; forks into <id>/init
       (clone3 CLONE_INTO_CGROUP); the parent waits and ends as the child
     child: setns(pid) (its children only), then forks once more
       second child, inside the Sandbox's PID namespace: setns(mnt, ipc);
         /layerfs/tools/lib/ld-linux-<arch> --inhibit-cache
           --library-path /layerfs/tools/lib
           /layerfs/daemon/bin/layerfs-daemon --config
           /layerfs/daemon/daemon/<store>/config/daemon.setup as root
           (without the loader words where there is no runtime layer), on
           the machine's network; sends its pid as SCM_CREDENTIALS; exits
       child: receives the daemon's host pid, prints it, ends as the
         second child did
     the daemon, orphaned inside the Sandbox's PID namespace, is adopted
       and reaped by the inner stage (an orphan goes to the reaper of its
       last parent's namespace)
   await_listener on daemon/<store>/daemon.log

 run_in (one command; no process and no thread of this side for it)
   mkdir ws-<workspace>/exec-<exec>; the environment, from config/image.env
     and the request
   one datagram on <sandbox>/commands, six descriptors and nothing to read:
     setup (a socket), ended (a pipe), the group's folder, stdout, stderr,
     stdin (a socket; without one the command gets /dev/null)
   the outer init stage: its sender is root; clone3 CLONE_INTO_CGROUP
     child: waits on setup for uid, gid, folder, arguments and environment;
       a setup that ends without them (the caller is gone) ends it
   the child is in the group (cgroup.events): the slot is told its stop handle
   what to run, on setup
     child: uid:gid, no-new-privs, the filter, exec, which closes setup;
       or says on setup why not, and exits
   setup closed without a word: it runs
   stdout and stderr to the sinks, the request's bytes to stdin
   the outer init stage reaps it: its wait status and the time, on ended
```

### What its root shows

```text
 /layerfs/                       an image where a part of one of these paths
   workspaces/<name>/            is not a plain directory is refused
   home/                         the run folder's tmp/: commands' HOME
   tools/lib/  tools/bin/        the runtime layer, read-only (if it has one)
   daemon/                       the run folder: root only (0700)
     bin/                        the daemon's program and the helper
     daemon/<store>/             one Store daemon's folder (records layout 5)
       config/  overlay/         its setup; template.sqlite, <namespace>.sqlite
       daemon.log
     rootfs/upper/  work/        this root's own writable layer
     fusectl/                    the daemons' FUSE control filesystem
     stores/                     the sqlite Stores folder (none: PostgreSQL)
     daemon.log  owner  network  the init stages' log; ready; commands
                                 (tmp/ and runtime/ are there as well)
```

A daemon's setup names these paths: its overlay template
`/layerfs/daemon/daemon/<store>/overlay/template.sqlite`, its mounts
`/layerfs/workspaces` and a sqlite Store `/layerfs/daemon/stores/<file>`,
which its install manifest's locator names too. LayerFS's own records, leases and output
files keep this host's paths (`<root>/<name>/`, the Store's directory).

Commands see `/layerfs/daemon` as an empty folder. The outer init stage,
which starts them, holds a mount namespace of its own made from the
daemon's after the pivot (`commands_view`): the daemon's root is made shared
(`MS_SHARED`) within the Sandbox's mount namespace, which stays private to
the machine's, and the commands' copy a slave (`MS_SLAVE`), so every mount
and unmount the daemon makes later (a Workspace's) reaches commands and
nothing that view mounts goes back. In it an empty read-only tmpfs, root's
0700, covers `/layerfs/daemon`; a written resolver file (Resolver, above) is
bound at `/etc/resolv.conf` first. Every command is created in it, at no
cost of its own. The Files [root view](inspect.md#files) reads
this view
([`helper root.rs`](../../../../control/crates/layerfs-sandbox/src/bin/layerfs-sandbox-helper/root.rs),
[`helper init.rs`](../../../../control/crates/layerfs-sandbox/src/bin/layerfs-sandbox-helper/init.rs)).

| Item | Rule | Source |
| --- | --- | --- |
| `HelperSpec` | One 0600 file of absolute paths (`root`, `sandbox`, `daemon`, `config`, `cgroup`, `lower`, `upper`, `work`), an optional `runtime=` line (the Sandbox's copy of the runtime layer), `bind=<rw\|ro>\t<host>\t<guest>` lines, `network=<pool>\t<link>` (its pool and host end name) and an optional `resolver=<file>` (the resolver file written for it). A spec without `runtime=` (written before it) still parses and reopens unchanged. No secret: the helper never reads the daemon setup. | [`instance/spec.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/instance/spec.rs) |
| `Bind` | A sqlite Store's directory, read-write at `/layerfs/daemon/store`: the same directory, so SQLite's WAL and the writers' lock see one inode across Sandboxes and the host; none for a PostgreSQL Store. A bind's host side may not hold the runtime root or the private root, and its guest path may not hold `/layerfs/daemon`. | [`src/runtime/bind.rs`](../../../../control/crates/layerfs-sandbox/src/runtime/bind.rs), `check_bind` in [`instance/create.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/instance/create.rs) |
| Image | `sha256:<64 hex>`, the archive's config digest; a `docker save` archive with uncompressed layers (gzip or zstd layers refused); unpacked once per digest under `<root>/images` and shared read-only. A layer's whiteout (`.wh.<name>`) removes one entry of its own directory; one whose name is empty, `.` or `..` is refused and nothing is published. An image copied from Docker as a flat tar has no whiteouts: a `.wh.` name in it is an ordinary file. A reopen unpacks nothing: an image gone is refused. | [`rootfs/mod.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/rootfs/mod.rs), [`src/runtime/image.rs`](../../../../control/crates/layerfs-sandbox/src/runtime/image.rs), [`namespaces/provider.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/provider.rs) |
| Helper | `LAYERFS_SANDBOX_HELPER`, else beside the daemon or this executable; copied into the Sandbox's `bin/`, which a reopen uses. | `namespaces/provider.rs` |
| Runtime layer | `runtime/` beside the daemon (the sealed bundle's, R5), when it holds this architecture's loader; else none, and the daemon runs on the image's own loader and libraries as before. Copied into the Sandbox's `runtime/` (regular files of `lib/` and `bin/` only; anything else refused; the loader and programs 0755, the libraries 0644), so a bundle replaced under a running Sandbox changes nothing. The init stage binds it read-only, nosuid and nodev at `/layerfs/tools`, and starts the daemon through its loader (`--inhibit-cache --library-path /layerfs/tools/lib`) with `LAYERFS_SANDBOX_RUNTIME=/layerfs/tools` and no `LD_*` variable: the image's loader, libraries and `/etc/ld.so.cache` are never used, so an image with an older glibc, musl or no libc starts it. The image's `/etc/ld.so.preload` is still read by the loader. Its files are unmodified Debian binaries (glibc's loader and libraries, `libgcc_s`, `getent`, `bash-static`, `busybox-static`), several GPL or LGPL: the bundle's `licenses/` holds each package's copyright file and `SOURCES`, the written source offer naming every file's Debian source package, version and snapshot.debian.org page (`sandbox_runtime.sources` in `bundle.json`); `tools/linux_bundle.py sources` downloads exactly those sources to publish beside a release. The three binaries themselves link the build image's OpenSSL (`libssl-dev`) statically: its copyright file and source are in `licenses/` and `SOURCES`, and its version is in `bundle.json`'s `linked`. | `namespaces/provider.rs`, `namespaces/create.rs`, [`helper root.rs`](../../../../control/crates/layerfs-sandbox/src/bin/layerfs-sandbox-helper/root.rs), [`helper init.rs`](../../../../control/crates/layerfs-sandbox/src/bin/layerfs-sandbox-helper/init.rs), [`runtime.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/linux/runtime.rs) |
| Resolver files | `RESOLVER_FILES` (`/etc/resolv.conf`, `/etc/hosts`) of the launcher's root, each bound read-only at its own path in the Sandbox root, so the Sandbox resolves names as the launcher does; in the commands' mount view, `resolv.conf` is the spec's `resolver=` file instead when the launcher's names a loopback or IPv6 server (Resolver, above), and the daemon keeps the launcher's. A mount point the image lacks is made empty, 0644, in the Sandbox's own writable layer, and one that is a link or another non-file is replaced there; an image whose `/etc` is not a plain directory (a bind through a link would leave the root before the pivot), or whose entry is a directory, keeps its own; a file the launcher lacks is not bound. They are never in a Workspace, a diff or a Commit: they land on the root's `/etc` (the image and the Sandbox's upper layer), and `HelperSpec::resolver_targets` refuses the start when the Sandbox directory or a bind would hold one | [`instance/spec.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/instance/spec.rs), [`helper root.rs`](../../../../control/crates/layerfs-sandbox/src/bin/layerfs-sandbox-helper/root.rs) `resolver` |
| Command environment | `docker run`'s, with LayerFS's own entries: the backend composes it (`environment::compose`) from the Sandbox's `config/image.env` and the request's entries (LayerFS's `HOME`, then the caller's `env`), a later entry of a name replacing an earlier one in place: `PATH` = the container search path; the image's `Env` (an image's `PATH` replaces that default); the request's. So `HOME` is the Sandbox's `/layerfs/home` over an image's (the command identity has no account in the image), and the caller's variables win over both. The runtime layer's `bin` then ends `PATH` once, so `/layerfs/tools/bin` stays reachable. Its variables are set on the command alone, as data until its exec, never on a root process on the machine (an image's `LD_PRELOAD` or `LD_LIBRARY_PATH` would act there). A Sandbox with no such file starts its commands from the search path and the request's. `User`, `WorkingDir`, `Entrypoint` and `Cmd` of the image are not applied. | [`linux/environment.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/linux/environment.rs), [`instance/exec.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/instance/exec.rs) |
| Commands | The outer init stage starts them (`run_in`, in the diagram above): it is where a command runs already, so a command is one fork of it into its group and one exec, and no process or thread waits beside it. The stage is the Sandbox's single command server, one poll loop: it starts and reaps commands one at a time, askers wait in the socket's bounded datagram queue (`net.unix.max_dgram_qlen`), and its failure is the Sandbox's, so a stage that dies alone leaves running commands without reported ends and starts no further command until its Sandbox is removed. The stage reads nothing a sender wrote: a datagram another user sent, or one without its descriptors, starts nothing, and a text that is no program ends only the process that read it. That process becomes uid:gid with no capabilities and no-new-privs, installs the filter below and execs; one that cannot, or whose group is full, says why, and the run answers it with nothing left. The stage is in no command's group, so a cancel never reaches it. The stage takes the raw wait status, so a command ended by any signal, the real-time ones from 32 to 64 included, answers 128 + that signal and ends neither the stage nor the Sandbox; where the stage gives up, its inner stage is ended with it, and a Sandbox whose stage died alone is still removed (its group is killed before it goes). A command's process starts with descriptors 0-2 only: the stage is started with its creator's other descriptors closed. A datagram whose descriptors no longer fit the stage's limit is cut by the kernel; the stage writes the reason on its setup socket and the run answers that the command did not start. A command whose asker is gone (a killed worker) runs to its end. Where the stage alone is killed, running commands go on, their runs answer a failure without a status, and the Sandbox takes no further command. In a Sandbox with the runtime layer `/layerfs/tools/bin` ends the command's `PATH`; `argv[0]` (`bash`) is looked up on it inside the Sandbox, so the image's own `bash` wins and an image with none runs the runtime's static one. That directory holds only `bash`, `busybox` (no applet links) and `getent`. | [`instance/exec.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/instance/exec.rs), [`instance/start.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/instance/start.rs), [`helper commands.rs`](../../../../control/crates/layerfs-sandbox/src/bin/layerfs-sandbox-helper/commands.rs) |
| Command settings | The outer stage restores the default handling of every signal its Sandbox's creator could have changed (1 to 31 and 34 to 64; 32 and 33 are the C library's) and empties its signal mask before it starts anything, so an ignored `SIGCHLD`, `SIGINT` or `SIGHUP` of the creator reaches neither the stages nor a command: an ignored `SIGCHLD` would leave the kernel reaping commands without telling the stage. Each command's process takes the umask, nice value, CPU affinity and `RLIMIT_*` limits of the process that asked for it (the caller on a host's direct route, the worker on a docker or virtual machine), captured with the request and applied between its fork and its exec, as a command inherited from its helper's parent before; one whose process cannot take them does not start and says why. | [`instance/start.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/instance/start.rs) `Inherited`, [`seccomp.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/seccomp.rs) `default_signals`, `set_nice`, [`helper commands.rs`](../../../../control/crates/layerfs-sandbox/src/bin/layerfs-sandbox-helper/commands.rs), [`instance/exec.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/instance/exec.rs) |
| Daemon stage | `helper daemon` starts one Store's daemon in a running Sandbox, as in the diagram above. Its parent is forked after `setns` into the Sandbox's PID namespace, so the inner stage adopts and reaps it (a daemon started straight from a process outside that namespace would go to the machine's PID 1). The kernel gives the daemon's id across the namespaces in one `SCM_CREDENTIALS` message; one whose id cannot be sent is killed. A daemon's end ends only it; the Sandbox's `cgroup.kill` ends them all. | [`helper daemon.rs`](../../../../control/crates/layerfs-sandbox/src/bin/layerfs-sandbox-helper/daemon.rs), [`instance/daemon.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/instance/daemon.rs) |
| Dead daemon's mounts | A daemon that died leaves its Workspaces' FUSE mounts in the Sandbox's mount namespace, each answering `ENOTCONN`, where this process cannot reach them. A killed one can also stay: the kernel makes a thread of it wait for a reply only it could give, and that wait keeps its connection open. Placement's reclaim (`reclaim_daemon`) runs `helper clear --inner <pid>:<start> <point>...` before it removes the daemon's records: it enters the inner stage's mount namespace and forces each point off (`MNT_FORCE \| MNT_DETACH \| UMOUNT_NOFOLLOW`: its connection ends first, which frees whatever waits on it; a point that is a symbolic link is never followed; one already gone or no longer a mount is clear), then removes its folder; the commands' view, a slave, follows. Only points under `/layerfs/workspaces` are accepted. A Sandbox whose inner stage is gone took its mounts with it, and nothing is run. | [`helper clear.rs`](../../../../control/crates/layerfs-sandbox/src/bin/layerfs-sandbox-helper/clear.rs), [`lifecycle/serve.rs`](../../../../control/crates/layerfs-sandbox/src/lifecycle/serve.rs) `reclaim_daemon` |
| Unrecorded daemon folder | A start finds `daemon/<store>/` that no record names when the caller that made it crashed before saving the record. Placement starts a daemon only when no record names one, under the Sandbox's guard, so the folder is that start's: a process of the Sandbox's leaf group whose command line holds `--config` and that folder's setup path is stopped (TERM, 5 s, KILL), the folder is removed and the start goes on. One still running after KILL refuses the start and the folder stays. The `process` backend (macOS Sandboxes, the host environment on both systems) does the same at its daemon start: the start writes `daemon.process` (`<pid> <start> <boot>`, 0600) in the folder right after the spawn, so the process is found by its identity, never by a pid alone; a folder from before that write is matched by a process of this user whose arguments are exactly its start's: `--config <that folder's setup>` as the last two, or on Linux followed by `--new-session`, the one argument the daemon takes after them (`/proc` on Linux, `ps` on macOS, whose daemon takes none; a `ps` that cannot run refuses the start), so a process naming that setup with any other argument after it is left alone. Each candidate is observed first (`LocalProcess::observe`), its command line is read after that, and it counts only while that observed process still runs: a pid reused in between is never taken, and only the observed identity is signalled. | `reclaim_unrecorded` in [`instance/daemon.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/instance/daemon.rs); [`process/instance/orphan.rs`](../../../../control/crates/layerfs-sandbox/src/backend/process/instance/orphan.rs) |
| Command cgroup | With an exec slot, the command is created inside `ws-<workspace>/exec-<exec>` (`clone3` with `CLONE_INTO_CGROUP`), without one inside the init stage's own (the leaf); its stop handle is told while its process waits there for what to run, so a caller that is gone before it recorded the handle leaves nothing running. A command that cannot be created there never runs. No exec moves a process between groups: a write to `cgroup.procs` waits for an RCU grace period (5–28 ms after an idle spell), which every command paid before. Only the init stage joins its group, once per Sandbox. Once the command's exit is reported, the run removes its group if nothing of it runs, with one look and no wait; its Workspace's, `ws-<workspace>`, is made by the Workspace's first command and removed when the Workspace goes: at its unmount, after the Sandbox folder's guard and record lock are dropped (removing a cgroup waits on the kernel's one cgroup lock, so holding those locks across it would stall every mount, unmount and Exec of the Sandbox), or when a terminalized record leaves it (`terminalize_missing`), which also removes its command output files (either kills first what is still in it: the waiting process of a stopped caller), so commands of one Workspace that overlap never take it from each other and one empty group is not left until the Sandbox ends. A group's `populated` drops when its last process has exited, not when it is reaped, but not in order with the parent being told: since Linux 6.19 (d245698d727a) an exiting task leaves its cgroup after `exit_notify`, at its final context switch (later on PREEMPT_RT), so that look can still count the command (650828a686's message said it leaves before `exit_notify`, which holds before 6.19 only); a child signalled with the command may also exit after it. A cancel, early or not, removes the group itself once it reports it empty, which needs no ordering. A group something still runs in (nothing cancelled it) stays and ends with its Sandbox. One known gap follows the table. | `namespaces/exec.rs`, [`instance/cgroup.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/instance/cgroup.rs) |
| Sandbox group layout | The Sandbox's group `<id>` holds no process: its init stages, daemons and commands with no exec slot are in its leaf `<id>/init`, commands with one in `ws-<workspace>/exec-<exec>`. cgroup v2's no-internal-process rule allows only such a group to enable controllers for its children, so `create` splits it before any process joins and gives `init` and each `ws-<workspace>` the memory and pids controllers it has: a Workspace's memory, processes and OOM kills can be read while a command of it runs ([`sandbox.get`](../../api/sdk/sandbox.md#sandboxget) `workspaces[].usage`; its values and peak are those of all its commands since its first one, and a group with nothing in it is omitted), and `<id>`'s own files still count everything. `ws-<workspace>` enables nothing for its command groups. No limit is ever written. | `namespaces/cgroup.rs` `create`, `split`, `leaf` |
| End | One `cgroup.kill` on `<id>` ends everything the Sandbox started, its leaf and Workspace groups included, whatever session it left; `track` is a no-op. No signal ends a process that waits in the kernel on a killed daemon's mount: when the group still holds one after 200 ms, `helper free <cgroup folder>` runs once. It finds the mount namespaces through the threads still in the group (the init stages can be gone) and forces every LayerFS mount under `/layerfs/workspaces` off in each, but for one the machine's own namespace has too. Reopen checks the recorded init and its membership of the leaf. | `namespaces/cgroup.rs`, [`linux/host_checks.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/linux/host_checks.rs) `in_cgroup` |

A known gap in the command groups (owner decision, no product change made;
review 650828a686 F1):

| Gap | What happens | Options |
| --- | --- | --- |
| A command's group left after its exit (Linux 6.19 and later) | The run's one look after an uncancelled command (`remove_exec` from `namespaces/exec.rs` `run_in`) can find the group still counted, since the kernel unlinks the exiting task after its parent may already have been told; the empty group then stays until its Workspace is unmounted. The cancel path is unaffected (it waits for `populated 0`). The machines measured here run 6.8 and 6.18 | a bounded readiness wait on `cgroup.events` in the exec return path, which adds exec latency; or record the leftover as accepted |

The stage is a `namespaces` Sandbox's single command server: its starts and
reaps are serial, one poll loop for all commands of the Sandbox, and its death
is the Sandbox's, so running commands run on without reported ends and no
further command starts until the Sandbox is removed (owner accepted, #436,
2026-12-24). A command cut short because the stage's descriptor table was full
answers why it did not start, and a Workspace terminalized without an unmount
clean-up removes its command output files and group with its record.

A command that made a user namespace could hold its own copy of a Workspace
mount outside the daemon's unmount. Two guards stop it:

| Guard | Rule | Source |
| --- | --- | --- |
| Command filter | Seccomp, installed after no-new-privs: `unshare` and `clone` with `CLONE_NEWUSER` answer `EPERM`, `clone3` answers `ENOSYS` (the C library falls back to `clone`), all else allowed. A foreign ABI (i386 on x86_64, arm on aarch64) is filtered by its own numbers, x32 by the native ones; an unknown ABI is killed. A filter that cannot be installed fails the command. | [`namespaces/seccomp.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/seccomp.rs) |
| Host check | `user.max_user_namespaces=0`, or `/proc/sys/kernel/seccomp/actions_avail` listing `allow`, `errno` and `kill_process`; else `Unsupported`. The runtime never sets the limit. | [`linux/host_checks.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/linux/host_checks.rs) |

### On the `docker` machine

There is no docker backend. The `docker` machine runs `namespaces` Sandboxes
inside its worker container, as a VM's worker does; the container is root,
has `/dev/fuse` and a writable cgroup v2 tree, and the Sandbox root is the
bundle's image archive. The bundle is bound into the container, so its
`runtime/` is there beside the daemon. Its worker never sets `user.max_user_namespaces`
(that would change the whole Docker host), so the command filter alone blocks
user namespaces. Its Sandboxes resolve names with the worker's resolver
files (above): `host.docker.internal` names this host on Docker Desktop.
Their commands' networks are in the worker container's namespace on Docker
Desktop and in this host's on a Linux Engine, and the worker's own port on
the container's addresses is closed to them (Every `namespaces` Sandbox's
own network, above; its port published on the Mac is not: Host-side
forwards).

A Sandbox record written by the retired docker backend (`backend` or
`runtime` `docker`, or a started docker-machine record with no `runtime`) is
never reopened: every call but `sandbox.remove` is `Unsupported`, asking to
recreate it; `sandbox.remove` removes its records (outcome `already_gone`)
and touches no container, its `left` naming `docker rm -f <container>` when
the daemon record keeps the container's name (no older name is computed);
`sandbox.create` of that name clears the record first
([`record/sandbox.rs`](../../../../control/crates/layerfs-sandbox/src/record/sandbox.rs),
[`reopen.rs`](../../../../control/crates/layerfs-sandbox/src/record/reopen.rs),
[`remove.rs`](../../../../control/crates/layerfs-sandbox/src/lifecycle/remove.rs) `forget`).

## `runtime/cancel.rs`: stop handles

| Handle | Backend | Cancel |
| --- | --- | --- |
| `Stop::Cgroup { path }` | namespaces: `<sandbox cgroup>/ws-<workspace>/exec-<exec>` | SIGTERM to each process in `cgroup.procs`, wait the grace, `cgroup.kill`, wait 5 s for it to be empty; once empty (or found empty), remove the group; a cancel told before the command started kills and removes it the same way |
| `Stop::Group { pgid, leader }` | process: the command's process group, leader by pid, start and boot | SIGTERM to the group, wait the grace, SIGKILL, wait 5 s; a child that called `setsid` escapes it |

`cancel` answers `Ended` (nothing ran, not signalled) or `Signalled(SIGTERM
| SIGKILL)`; a process left after SIGKILL is an error. One attempt; nothing
here times a command out
([`runtime/stop.rs`](../../../../control/crates/layerfs-sandbox/src/runtime/stop.rs)).

## Shared types and formats

| Module | What | Source |
| --- | --- | --- |
| `runtime/types/` | `LaunchRequest`, `ProviderLaunchOptions`, `LocalRecord`, `NamespaceRecord`, `SandboxRecord`, `ExecRequest`, `ExecExit`, `SandboxInspection`, `CommandIdentity`, `Bind`, `Image`, `ContainerId` (a random 64-hex id per Sandbox), `RuntimeError` (`Io`, `Protocol`, `Unsupported`, `Unavailable`: the machine cannot give a Sandbox its network, answered `Unavailable` once the start is undone), `WireFailure` (whether attempted). They compile on Windows too. | [`runtime/`](../../../../control/crates/layerfs-sandbox/src) |
| `runtime/trace.rs` | Step times of a traced command (`exec.*`). | [`runtime/trace.rs`](../../../../control/crates/layerfs-sandbox/src/runtime/trace.rs) |
| `layerfs-machine` `table/postgresql_url.rs` | Reads every server host a `postgres://` URL names, as its client (tokio-postgres) reads them (`url_hosts`: the host list and `host`/`hostaddr` parameters, percent-decoded), and says which name this host's loopback (`loopback`, with `ip` reading every IPv4 form `inet_aton` reads and IPv6 zone ids), so a machine that does not share it can refuse it; the URL is never rewritten and never in a message. | [`table/postgresql_url.rs`](../../../../control/crates/layerfs-machine/src/table/postgresql_url.rs) |
| `layerfs-machine` `table/removed.rs` | Platforms removed in 2.0 (`firecracker`, `microsandbox`, `ssh`): a record naming one is refused, never run. | [`table/removed.rs`](../../../../control/crates/layerfs-machine/src/table/removed.rs) |
| `layerfs-home` `json/` | A small streaming JSON reader (`read.rs`: image manifests) and the quoting `SUPPORT.json` is written with (`strings.rs`). | [`json/`](../../../../control/crates/layerfs-home/src/json) |

## Adding a backend

There is no provider trait, registry or factory: a backend is one folder under
`backend/` (`adapter.rs`, `provider.rs`, `create.rs`, `sandbox.rs`,
`exec.rs`), one enum variant, and one arm in each exhaustive `match`; the
compiler lists every place that still needs it.

| # | Step | Where | Breaks until done |
| --- | --- | --- | --- |
| 1 | Add `Backend::<B>` to `Backend::ALL`. | [`backend.rs`](../../../../control/crates/layerfs-machine/src/table/backend.rs) | `adapter()` |
| 2 | A `static ADAPTER` with `stored_name`, `description`, `capabilities`, and its arm in `adapter()`. The stored name is permanent. | [`adapter.rs`](../../../../control/crates/layerfs-sandbox/src/backend/adapter.rs) | — |
| 3 | A `ProviderLaunchOptions` variant if it needs its own inputs, and a `SandboxRecord` variant, so no other provider reopens it. | [`src/runtime/options.rs`](../../../../control/crates/layerfs-sandbox/src/runtime/options.rs) | provider refusals |
| 4 | Provider (`launch` or `launch_with_binds`, `reopen`, `reopen_stopped`) and owner (`identity`, `endpoint`, `run_in`, `track`, `log_tail`, `stop`, `delete`, ...); reuse `shared/` for a process on this kernel; keep what only it uses, OS facts included, in its folder. | `backend/<b>/` | — |
| 5 | `Runtime::<B>` and `Sandbox::<B>` with every arm; refuse binds before any effect if it takes none; its `Stop` form. | [`backend/dispatch.rs`](../../../../control/crates/layerfs-sandbox/src/backend/dispatch.rs), [`runtime/stop.rs`](../../../../control/crates/layerfs-sandbox/src/runtime/stop.rs) | every `match self` |
| 6 | Platforms that use it (`backend` in each `profile.rs`) and their support rows; regenerate `control/SUPPORT.json`. | [`platform/`](../../../../control/crates/layerfs-machine/src/platform), [`support.rs`](../../../../control/crates/layerfs-machine/src/table/support.rs) | `SUPPORT.json` comparison |
| 7 | The caller: `deploy.sandbox` value, launch options, recorded `runtime` name and reopen by it. | [`layerfs-sandbox runtime.rs`](../../../../control/crates/layerfs-sandbox/src/backend/select.rs), [`lifecycle/boot.rs`](../../../../control/crates/layerfs-sandbox/src/lifecycle/boot.rs), [`reopen.rs`](../../../../control/crates/layerfs-sandbox/src/record/reopen.rs) | follow the compiler from `Runtime` |

Each backend keeps: one attempt per operation; a launch failure after an
effect returns the owner; the daemon setup is 0600 and never in `Debug`,
argv, environment or labels; commands run as the nonroot `CommandIdentity`,
cannot create a user namespace and end with the Sandbox; `run` streams to the
sinks and reports the root's exit; the backend waits once for
`LAYERFS_DAEMON_LISTEN <loopback addr>`. A new backend must pass
[`conformance.rs`](../../../../control/crates/layerfs-sandbox/tests/runtime/conformance.rs),
whose exhaustive matches (`binds`, `options`, `record`, `runtime`,
`lifecycle`) do not compile until it states its answers; update the expected
lists in [`adapters.rs`](../../../../control/crates/layerfs-sandbox/tests/runtime/adapters.rs);
pass the platform kit
(`cargo +1.85.1 test --locked -p layerfs-sandbox --test runtime platform_conformance`); and
add a lifecycle test of its own gated by `#[cfg(target_os = ...)]`. Commands
are in [Sandboxes: Demonstration](README.md#demonstration).

## Related

- [Sandboxes](README.md) and [Daemon channel and exec](daemon-channel-and-exec.md): the caller of this crate.
- [Machines: platforms](../machines/platforms.md): which platform and host get which backend, and the support table.
- [Engine: Daemon](../../engine/daemon/README.md): the process these backends start.
- [Engine: Kernel routes](../../engine/kernel-routes/README.md): the FUSE and loopback NFS routes the mount drivers name.
