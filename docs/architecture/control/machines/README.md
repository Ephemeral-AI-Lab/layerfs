# Machines

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

A machine is a kernel Sandboxes run on: `layerfs-machine` keeps its record
and calls, and its `platform/` module (was `layerfs-platform`) makes,
starts, stops and removes it through one adapter per platform.

| | |
| --- | --- |
| Layer | [Control](../README.md) |
| Crates | `layerfs-machine`: records, calls, worker client; the driver modules `platform/` (adapters), `setup/` and `table/` (profiles, support table) |
| Source | [`layerfs-machine/src`](../../../../control/crates/layerfs-machine/src): [`platform/`](../../../../control/crates/layerfs-machine/src/platform), [`setup/`](../../../../control/crates/layerfs-machine/src/setup), [`table/`](../../../../control/crates/layerfs-machine/src/table) |
| Uses | [Home](../home/README.md), [Sandboxes: backends](../sandboxes/backends.md) (`Backend`, `removed_platforms`) |
| Used by | [Stores and projects](../stores-and-projects/README.md), [Sandboxes](../sandboxes/README.md), [Doctor](../doctor/README.md), [API: machine](../../api/sdk/machine.md) |
| Flows | [Call](../../flows/call.md), [Workspace](../../flows/workspace.md) |

## Picture

```text
 layerfs-machine  machine.create/start/stop/remove/update/status/list/get/
                  platforms: records, home lock, op intent, InUse
      |  Spec (every path and setting) + Bundle + Tools
      v
 layerfs-machine  setup/:   spec.validate(), check_bundle()
      |                               (before any effect)
      +--> adapter(platform)  one match -> platform/<p>/adapter.rs ADAPTER
      +--> Platform::profile() one match -> platform/<p>/profile.rs PROFILE
      |                                       |
      |                                       v
      |                               support.rs rows -> SUPPORT.json
      v
 setup/vm.rs      one provider CLI call (limactl, container, docker)
 setup/guest.rs   a root shell in the guest (Guest enum)
 setup/worker.rs  prepare -> install -> launch -> ready
      |
      v
 Running { endpoint: host loopback address + secret, lasting state }
      --> layerfs-machine writes worker.json and record.json
```

The `platform/` adapters know nothing of the home: the caller passes every path
and setting in a `Spec` and writes every record
([`spec.rs`](../../../../control/crates/layerfs-machine/src/setup/spec.rs)).

## What it does

| Behaviour | Detail | Source |
| --- | --- | --- |
| Keeps machine records | `machine/<name>/record.json`: platform, size, images, lasting guest state, recorded state, `op` and settled `last_op {name, phase, at, outcome}`, built-in settings; read once and kept whole. A machine is its `record.json`: a folder without one (holding only a `start.lock`) is no machine, in a list, a name check or the doctor | [`machine.rs`](../../../../control/crates/layerfs-machine/src/record/machine.rs) |
| Built-in machines | `machine/macos-host/` (macOS) or `machine/linux-host/` (Linux) and `machine/docker/` exist from the first call and are never removed | [`adapter_spec.rs`](../../../../control/crates/layerfs-machine/src/record/adapter_spec.rs) `ensure_built_ins` |
| `machine.create` | takes `start.lock` in the machine's folder, which it makes first for a new name (`new_start_lock`), before it settles or claims anything; home lock only to claim and to record; a name is taken by a `record.json`, not by the folder; a create that ends with no `record.json` (stopped, refused or failed before the VM existed) clears its records and its `Claim` alone removes the folder, while it still holds the lock and only if the folder's `start.lock` is the file it holds; a create waiting on that lock, or finding the folder gone, makes the folder again and takes the new file within the 600 s wait (`take_current_making`); a takeover clears the folder but the lock it holds; checks cooperative stop at `bundle`, emits `boot` (`commit`) heartbeats, and keeps the claimed `op` and forwarded worker port while the VM boots. Settles any dead `op` first: a settled `missing` create is cleaned (`adapters::remove`) and taken over; a committed `failed` dead create converges through `bring_up` when parameters match, else refuses `Exists` naming what differs | [`create.rs`](../../../../control/crates/layerfs-machine/src/lifecycle/create.rs), [`settle.rs`](../../../../control/crates/layerfs-machine/src/lifecycle/settle.rs) |
| `machine.start` | the only call that starts a machine: settles any dead `op` (`start`/`stop` directly, `create`/`remove` via a 10 s provider probe outside the home lock; `Unavailable` with `machine doctor` if the provider cannot answer), dials the recorded worker once; a worker that answers and is this CLI's build answers `unchanged`: its provider and worker are not touched; only the home's records of the Sandboxes that worker no longer holds (it answers `NoSuchSandbox` to a read of one, as after a VM or Engine restart that restarted it) are closed, as by the records, and named in `closed` when there are any (`Reach::Lost`). Any other (none recorded, silent, of another build, stopped) is replaced (one root, one build, 2026-12-09): it stops and confirms the old worker, closes every Sandbox this home records on the machine by its records (`Related.close_on` with `Reach::Ended`: what runs ends, the record goes, its retired tombstone is written), checks cooperative stop before entering `boot` (marked commit), records the new ordered `incarnation` before the worker serves, then starts machine and worker from the bundle beside this CLI under `start.lock` with `boot` heartbeats and replaces `worker.json`; the new worker's start sweep closes the previous incarnation's Sandbox records on its side. It answers `outcome: "started"`, `closed` and, for a Sandbox skipped or not closed, `left`; it is never refused for Sandboxes or Workspaces, and leftovers of earlier builds are skipped and reported, never removed ([Workers and reach](workers-and-reach.md#lifecycle)) | [`boot.rs`](../../../../control/crates/layerfs-machine/src/lifecycle/boot.rs), [`start.rs`](../../../../control/crates/layerfs-machine/src/lifecycle/start.rs), [`settle.rs`](../../../../control/crates/layerfs-machine/src/lifecycle/settle.rs) |
| `machine.stop` | settles any dead `op` into `last_op`, checks cooperative stop at `check` before entering `stop` (marked commit), then stops worker and VM (disks stay) with `stop` heartbeats; refused `InUse` while Sandboxes are recorded on it | [`stop.rs`](../../../../control/crates/layerfs-machine/src/lifecycle/stop.rs), [`force_stop.rs`](../../../../control/crates/layerfs-machine/src/lifecycle/force_stop.rs), [`settle.rs`](../../../../control/crates/layerfs-machine/src/lifecycle/settle.rs), [`inventory.rs`](../../../../control/crates/layerfs-sandbox/src/status/inventory.rs) |
| `machine.remove` | settles any dead `op` into `last_op` via the provider within 10 s (`Unavailable` with `machine doctor` if unreachable), checks cooperative stop at `check` before entering `delete` (marked commit), deletes VM and disk under `start.lock` with `delete` heartbeats, and removes the folder; refused `InUse` while it holds Stores or Sandboxes; `outcome: removed`. Of a removed platform's machine only its record is removed (`{ok: true}`, `message` "only its record was removed (<reason>); nothing on its host was touched") | [`remove.rs`](../../../../control/crates/layerfs-machine/src/lifecycle/remove.rs), [`settle.rs`](../../../../control/crates/layerfs-machine/src/lifecycle/settle.rs) |
| `machine.update` | changes settings; refused `InUse` while Sandboxes run on it. A resize (`cpus`, `memory`) is not built: on a VM machine it is refused `Unsupported` ("resizing a <platform> machine is not built yet; nothing was changed"), after the `InUse` check; on a built-in machine `InvalidInput` | [`update.rs`](../../../../control/crates/layerfs-machine/src/update.rs) |
| `machine.list`, `machine.get` | records and the row's `supports`; reads report an unsettled dead `create` as `broken` `failed` (`fix: layerfs machine start <m>`), ignore dead `remove`/`start`/`stop` `op`s and never settle or clear `op`; with `--with live` one probe of each machine's provider and one hello to its worker (at most 10 s, else `unknown`, skipping live `op` and dead `create` while still probing dead `remove` without settling `op` or writing `last_op`), starting nothing; the record is written only when the observed state word or recorded reason changed (preserving any `op`). An `outdated` verdict is kept with the worker its build expects, in `outdated_by {protocol, bundle, error}` alone, never `reason`, which a build older than that field would read as its own (`Hello::this_build`, `current_reason`): a read by a build that expects another worker, or of a record without `outdated_by`, answers the recorded `state` instead and dials nothing; its next live read or `machine start` records its own verdict | [`list.rs`](../../../../control/crates/layerfs-machine/src/status/list.rs) `list`, `get`; [`live.rs`](../../../../control/crates/layerfs-machine/src/status/live.rs); [`with_users.rs`](../../../../control/crates/layerfs-machine/src/with_users.rs) |
| `home.get --with platforms` | this host's support rows plus live `ready`, `missing`, `version` from `probe`; starts nothing (`layerfs_machine::platforms`, called from `layerfs-inspect` `home.rs`) | [`available.rs`](../../../../control/crates/layerfs-machine/src/platform/available.rs), [`probe.rs`](../../../../control/crates/layerfs-machine/src/setup/probe.rs) |
| Docker default image | with no image named, the bundle's `sandbox-image.tar` is loaded into Docker once; the record keeps `loaded_image: {id, bundle}`, and an Engine tag `layerfs-cache/sandbox:<config hex>` reuses it across homes after `docker image inspect` | [`default_image.rs`](../../../../control/crates/layerfs-machine/src/setup/default_image.rs), [`docker/image_cache.rs`](../../../../control/crates/layerfs-machine/src/platform/docker/image_cache.rs) |
| Finds the bundle | `bundle/linux-<arch>/` beside the `bin/` the running `layerfs` sits in (links resolved), with `bundle.json`; `LAYERFS_BUILD`, an internal setting, names another build folder whose `bundle/linux-<arch>/` it is for a program that sits in no build folder (a `layerfs` with a sealed bundle beside it ignores it); there is no cache place ([where they come from](workers-and-reach.md#where-the-bundle-and-the-host-daemon-come-from)); none is `Unsupported`, naming where it looked and that `tools/linux_bundle.py` seals one; one sealed from another commit than this build's (`source.head`, when the build names its commit) is `Unavailable` | [`bundle.rs`](../../../../control/crates/layerfs-machine/src/setup/bundle.rs) |
| Host machine's daemon | `host_daemon_place`: on macOS the `layerfs-daemon` beside the running `layerfs` (resolved through links); on Linux the bundle's (its namespaces Sandbox takes the helper beside the daemon); `LAYERFS_DAEMON`, an internal hook, names another. No record chooses it: a `daemon` an older home's record holds is ignored, and `machine update --daemon` is gone | [`bundle.rs`](../../../../control/crates/layerfs-machine/src/setup/bundle.rs), [`deploy.rs`](../../../../control/crates/layerfs-sandbox/src/deploy.rs) |
| Bundle contents | `layerfs` (guest worker), `layerfs-daemon`, `layerfs-sandbox-helper`, `sandbox-image.tar`, and the Sandbox runtime layer `runtime/` (R5): `lib/` the loader and every library `ldd layerfs-daemon` lists, copied from the daemon's build image, and `bin/` that image's `getent` and Debian's static `bash` and `busybox`; `licenses/` holds the Debian copyright files of each package they come from. `bundle.json` lists every file's sha256 in `files` (so the bundle `hash` covers the runtime) and `sandbox_runtime: {hash, loader, glibc, packages}`; `seal` refuses a library `ldd` lists that it did not copy | [`tools/linux_bundle.py`](../../../../tools/linux_bundle.py), [Sandboxes: backends](../sandboxes/backends.md) |
| Reaches a running machine | worker client, PostgreSQL `reach`, daemon `forward` | [Workers and reach](workers-and-reach.md) |

### Platforms and profiles

```text
 Platform::ALL = [Host, Docker, AppleContainer, Lima]
   profile() -> &'static Profile     (platform/<p>/profile.rs PROFILE)
   adapter() -> &'static dyn Adapter (platform/<p>/adapter.rs ADAPTER)
```

| `Profile` field | Meaning |
| --- | --- |
| `name` | what callers write (`layerfs machine create dev lima`); `parse` takes the exact name only |
| `tool` | the provider CLI, if any |
| `how` | `BuiltIn` (one each, never created or removed) or `Created` |
| `hosts` | the hosts a machine of this platform can be on |
| `backend(host)`, `kernel(host)` | the Sandbox backend and kernel route per host |
| `executor(host)` | who runs a sqlite Store's calls: `Local` (the caller) or `Worker`; `route()` maps it to `InProcess` or `Worker` |
| `worker_bind` | the guest address the worker binds |
| `options` | what `machine create` takes, each `int`, `size` or `text` |
| `description` | one line |

The per-platform values are in [Platforms](platforms.md).

### The sealed adapter

```text
 pub(crate) trait Adapter: Sync          no default methods
   probe(tools, host, &mut missing) -> Option<version>   starts nothing
   guest(spec)                      -> Guest
   create(spec, bundle)             -> Running
   remove(spec)                     -> ()
   start(spec, bundle)              -> Option<Running>   None: nothing to start
   stop(spec)                       -> ()
   provider_state(spec)             -> State   no worker or guest contact
   status(spec)                     -> Status  starts nothing
   loopback(spec)                   -> Loopback  Shared, or Apart(this host)
   forward(spec, guest_port)        -> Forward
```

| Public call (`setup/calls.rs`) | Checks first | Then |
| --- | --- | --- |
| `create`, `start` | `validate`, `check_bundle`; `start` answers `None` when the route is `InProcess` | the adapter; `create` forwards `spec.state.port` when the caller recorded one (`worker_port`), `start` refuses `InvalidInput` without it on `lima` and `apple-container` |
| `stop`, `remove`, `status` | `validate` (`InUse` is the caller's check) | the adapter |
| `status_within`, `provider_within` | as `status` | every command killed with its process group at the deadline, answered `Unknown` |
| `reach`, `loopback_hint` | `validate` | `reach::dial` with the adapter's `loopback`: the URL as given or a refusal; the hint a dial that made no connection adds on an `Apart` machine when the URL names a host by name; nothing runs and no message holds the URL ([Reach](workers-and-reach.md#reach-reachrs)) |
| `forward`, `forward_close` | `validate`; port 0 is `InvalidInput` | the adapter; close ends only a pid whose command line still names the port |
| `load_image`, `cached_image` | `validate`; `docker` only | `docker load -i`, answers `sha256:<64 hex>` |
| `copy_in`, `copy_out` | `validate`; the platform's `guest` | one `tar` stream in, `cat` out to a new 0600 file |

`Status` is `{state, kernel, worker, free_disk, tool_version, down_reason}`:
`kernel` is what the provider said, `None` when it did not answer (the
Docker Engine is not running; `state` is then `Stopped`); `worker` is
whether the worker answered its hello, asked only when the kernel runs
(`Some(false)` with no endpoint, `None` on an in-process machine).
`Status::word` and `Status::reason` say it in the call surface's words: no
provider answer is `broken` `engine_down`; a VM's kernel state passes
through `with_worker`, where running with no worker hello is `broken`
`not_answering` ("the machine runs but its worker does not answer"), never
`stopped`; provider `Failed` is `broken` `failed`; `Missing` is `broken`
`missing`; else running is `ready` and stopped `stopped`
([`platform/dispatch.rs`](../../../../control/crates/layerfs-machine/src/platform/dispatch.rs)).

### Spec

| Item | Value | Source |
| --- | --- | --- |
| `Spec` | `name`, `kind`, `vm_name` (the record's `vm_name` only, `layerfs-<id8>-<machine>`; empty for the host machine, whose adapters do not read it; a record without one reads `broken` `outdated` and is refused `Failed` by `provider_spec`, fix `layerfs machine remove <machine>` (record only; the built-in `docker` is recorded again by the next call)), `cpus`, `memory`, `disk`, `image` (Sandbox image archive), `os_image` (the VM's own system), `state: Lasting {port, gateway}`, `worker`, `work_dir`, `tools` | [`spec.rs`](../../../../control/crates/layerfs-machine/src/setup/spec.rs) |
| `WORKER_PORT` | 7070, the worker's port in the guest | same |
| Guest paths | `/layerfs/data` (data disk), `/layerfs/bundle`, `/layerfs/state`, `/layerfs/image` | same |
| `Tools::from_env` | `PATH`, then the fallback folders (macOS: Homebrew's, `/usr/local/bin`, Docker Desktop's; `LAYERFS_TOOL_FALLBACKS` replaces them), also every provider command's `PATH`; Docker socket `/var/run/docker.sock`, which the machine layer replaces with the docker machine's socket ([Tools and the docker socket](platforms.md#tools-and-the-docker-socket)) | same |
| `parse_size` | bytes or `K`/`M`/`G`/`T` (powers of 1024), optional `iB`/`B`; 0 refused | same |
| Record to `Spec` | an absolute-path `image` becomes `Spec::image`; `Spec::os_image` comes from `os_image`, or on `docker` from `image` | [`src/record/adapter_spec.rs`](../../../../control/crates/layerfs-machine/src/record/adapter_spec.rs) |

## Invariants

| Rule | Enforced by |
| --- | --- |
| One crate-private sealed trait and one exhaustive match for behaviour; one match for facts; no registry or factory | [`adapter.rs`](../../../../control/crates/layerfs-machine/src/platform/adapter.rs) `adapter`, [`profile.rs`](../../../../control/crates/layerfs-machine/src/table/profile.rs) `profile` |
| Every refusal of a platform, host and Store kind comes from the one support table | [`support.rs`](../../../../control/crates/layerfs-machine/src/table/support.rs) `sandbox_allowed` |
| A spec and the bundle are checked before any effect | [`platform/dispatch.rs`](../../../../control/crates/layerfs-machine/src/platform/dispatch.rs) |
| A create that fails before its VM exists removes what it made, its folder and `start.lock` included; after, it keeps the VM (`vm_exists`, recorded `failed`); `Unknown` keeps everything with an uncertain `op`. The worker host port the VM forwards (`worker_port`) is recorded as `lasting.port` with the claim, before the VM is made, so `machine start` can start a kept VM on it | [`create.rs`](../../../../control/crates/layerfs-machine/src/lifecycle/create.rs), [`error.rs`](../../../../control/crates/layerfs-machine/src/platform/error.rs) |
| The home lock is never held while a VM boots; `start.lock` serialises start, stop, create and remove of one machine, a create of a new name included (it makes the folder before it takes the lock) | [`create.rs`](../../../../control/crates/layerfs-machine/src/lifecycle/create.rs), [`boot.rs`](../../../../control/crates/layerfs-machine/src/lifecycle/boot.rs) |
| One attempt; a readiness wait is not a retry | [`setup/worker.rs`](../../../../control/crates/layerfs-machine/src/setup/worker.rs) `ready`, [`setup/tool.rs`](../../../../control/crates/layerfs-machine/src/setup/tool.rs) `run` |
| No guest mounts the host home: Lima `mounts: []`; docker mounts its data volume and the bundle only, never the Engine socket; apple-container mounts only its volume | [`lima/template.rs`](../../../../control/crates/layerfs-machine/src/platform/lima/template.rs), [`docker/lifecycle.rs`](../../../../control/crates/layerfs-machine/src/platform/docker/lifecycle.rs), [`apple_container/lifecycle.rs`](../../../../control/crates/layerfs-machine/src/platform/apple_container/lifecycle.rs) |
| No Sandbox command can create a user namespace: VM guests set `user.max_user_namespaces=0` and read it back; every namespaces command runs under a seccomp filter (the docker worker relies on the filter alone) | [`setup/worker.rs`](../../../../control/crates/layerfs-machine/src/setup/worker.rs), [`seccomp.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/seccomp.rs) |
| A removed platform's record (`firecracker`, `microsandbox`, `ssh`) is shown, refused `Unsupported`, and `machine.remove` removes only its record | [`machine.rs`](../../../../control/crates/layerfs-machine/src/record/machine.rs) `removed`, [`removed.rs`](../../../../control/crates/layerfs-machine/src/table/removed.rs) |

### Windows records and host placement

The Windows build reads the same platform profiles and support table as
other hosts. Profile data can be inspected independently of a driver. The
Unix provider lifecycle, socket probing, image preparation and guest setup
are not built for Windows. The host profile describes a worker on Windows. Home has no built-in host
machine there. A missing Unix host record stays missing, Docker remains the
only built-in name, and the native NFS experiment grants no Sandbox support.
The [in-process selection](../../../../control/crates/layerfs-machine/src/route/runs_here.rs)
uses the host profile's executor. A Windows caller finds the matching
`layerfs-service.exe` beside its CLI or in the selected build's `bin`
directory. [Host placement](../../../../control/crates/layerfs-machine/src/setup/bundle.rs)
selects that name even when only an old executable is present. In that
case `home.get` reports the service missing. The [controller](../../api/sdk/windows-nfs.md)
owns foreground startup.

The [machine record](../../../../control/crates/layerfs-machine/src/record/machine.rs)
requires positive evidence that a start or stop owner is gone before treating
the operation as stale. An unknown Windows owner blocks removal as well as
ordinary admission. The record-only status is broken with reason unresolved
and no suggested destructive fix. A verified live owner still reports Busy.

## Limits and failures

| Limit or failure | Value or error | Source |
| --- | --- | --- |
| Host-only build | `platform/` is `#![cfg(unix)]`; `layerfs-machine` builds its calls only with the `machine` feature, which the guest worker lacks | [`src/platform/mod.rs`](../../../../control/crates/layerfs-machine/src/platform/mod.rs), [`layerfs-machine/src/lib.rs`](../../../../control/crates/layerfs-machine/src/lib.rs) |
| Missing tool or host fact | probe pushes `tool:<cli>` or `host:<fact>`; create refuses `Unsupported` with `missing`; version query 10 s | [`probe.rs`](../../../../control/crates/layerfs-machine/src/setup/probe.rs) |
| VM size | at least 1 CPU, 256 MiB memory, 1 GiB disk (`InvalidInput`) | [`spec.rs`](../../../../control/crates/layerfs-machine/src/setup/spec.rs) `validate` |
| Names | machine and VM names are plain names; `work_dir` absolute (`InvalidInput`) | same |
| Provider calls | 30 s per call, 120 s create (`limactl create`, `container volume create`, `container run`), 300 s boot | [`setup/vm.rs`](../../../../control/crates/layerfs-machine/src/setup/vm.rs) |
| Guest command, copy | 60 s, 600 s | [`setup/guest.rs`](../../../../control/crates/layerfs-machine/src/setup/guest.rs) |
| Host command output | 1 MiB kept per stream; exit polled every 1 ms growing to 20 ms; each command in its own process group, all of it killed at the deadline; output read until the deadline and 1 s more, never longer; a timeout, or output a descendant still holds then, is `Unknown` | [`setup/tool.rs`](../../../../control/crates/layerfs-machine/src/setup/tool.rs) `run` |
| Another process starting the machine | waits up to 600 s on `start.lock`, then `Unavailable` | [`boot.rs`](../../../../control/crates/layerfs-machine/src/lifecycle/boot.rs) |
| Host machine's daemon not there | `Unavailable` before any launch, naming the path and that the host daemon is the one of the build the `layerfs` sits in (or that `LAYERFS_DAEMON` names it); no `fix` | [`deploy.rs`](../../../../control/crates/layerfs-sandbox/src/deploy.rs) `daemon` |
| Bundle lacks `layerfs`, `layerfs-daemon` or `layerfs-sandbox-helper`, or hash not hex | `InvalidInput`, `missing: bundle:<name>` | [`setup/worker.rs`](../../../../control/crates/layerfs-machine/src/setup/worker.rs) `check_bundle` |
| Errors | one `Code`: `Exists`, `InUse`, `Unsupported`, `Unavailable`, `Denied`, `Failed`, `Unknown`, `InvalidInput`, `NotFound`; with `missing` and `vm_exists` | [`error.rs`](../../../../control/crates/layerfs-machine/src/platform/error.rs) |
| Live `op` / dead uncertain `create` or `remove` `op` / dead `start` or `stop` `op` | `Busy` / `Unresolved` / settled into `last_op` on next write (`Op::last_op`) through the settle core: decided once (`create`/`remove` by one provider probe outside the home lock) and written once under it only if the record did not change, else `Conflict` | [`machine.rs`](../../../../control/crates/layerfs-machine/src/record/machine.rs), [`settle.rs`](../../../../control/crates/layerfs-machine/src/lifecycle/settle.rs) |

## Demonstration

The platform tests run real lifecycle calls against stand-in tools (shell
scripts on `Spec.tools.path` that log and refuse): no VM, Engine or root.

| Test or example | Command | Platform | Shows |
| --- | --- | --- | --- |
| `layerfs-sandbox/tests/runtime/platform_conformance.rs` | `cargo +1.85.1 test --locked -p layerfs-sandbox --test runtime platform_conformance` | macOS, Linux | over `Platform::ALL`: profile against the support rows and `SUPPORT.json`; each lifecycle call through its tool or fixed refusal; `reach`, `forward`; options against `Spec::validate` |
| `layerfs-machine/tests/platform/adapter.rs` | `cargo +1.85.1 test --locked -p layerfs-machine --features machine --test platform adapter` | macOS, Linux | built-in machines refuse create and remove before any tool runs |
| `layerfs-machine/tests/table/platform.rs` | `cargo +1.85.1 test --locked -p layerfs-machine --features machine --test table platform` | macOS, Linux | names, backend, route, bind and options per platform and host |
| `layerfs-machine/tests/bundle_preflight.rs` | `cargo +1.85.1 test --locked -p layerfs-machine --features machine --test bundle_preflight` | macOS, Linux | a bad bundle is refused before any effect |
| `layerfs-machine/tests/standalone/worker_replace.rs` | `cargo +1.85.1 test --locked -p layerfs-machine --features machine --test worker_replace` | macOS | a worker of another build: other calls are refused naming its build and `machine start`; the start replaces it and answers `closed` (and `left`), a second start is `unchanged`; `machine stop` closes the Sandboxes through the worker, then by their records, and a second stop is `unchanged` |

## Pages

| Page | What it covers |
| --- | --- |
| [Platforms](platforms.md) | `host`, `docker`, `apple-container`, `lima`; the support table, `SUPPORT.json`, removed platforms and adding a platform |
| [Workers and reach](workers-and-reach.md) | Worker setup and protocol, the worker server, PostgreSQL `reach` and daemon forwards |
