# CCE / Orca host-mode adapter

> **Status:** Current general guide.

This directory packages the container adaptations for LayerFS **host mode** on a
Baidu CCE node running an Orca-style Ubuntu 22.04 image. It does not implement
or replace FUSE. The upstream `workspace mount --host` path and its setuid
`fusermount3` helper remain unchanged.

This is an opt-in, isolated-test profile. Do not apply it to an existing Orca
Deployment without a separate security review. In particular, the application
needs `SYS_ADMIN` in its **bounding** set so the setuid helper can mount. The
LayerFS process itself runs as UID/GID 1000 with no effective or permitted
capabilities. No container is privileged.

## Components

1. [`fuse-device-plugin.yaml`](fuse-device-plugin.yaml) deploys the pinned
   [Nextflow FUSE device plugin](https://github.com/nextflow-io/k8s-fuse-plugin)
   v0.4 image. Its Allocate response grants only `/dev/fuse` with `rwm`; the
   plugin itself uses no host network, service-account token, privilege
   escalation or capabilities. Limit a real deployment to approved FUSE nodes.
2. [`tools/append_mtab_layer.py`](../../tools/append_mtab_layer.py) appends an
   OCI layer containing only `etc/mtab -> /proc/self/mounts`. It preserves the
   base config and existing layers and writes a new image identity. It never
   changes the base image or a registry.
3. [`test/host-mount.yaml`](test/host-mount.yaml) is the isolated integration
   fixture. It supplies the Orca UID/GID identity through read-only ConfigMaps,
   uses local `emptyDir` volumes for the Store, overlay and mount target, and
   exercises mount, ordinary filesystem write, Commit, normal unmount, remount
   and readback. Its image digest and host paths are the reviewed test identity;
   adapt them when building for another environment.

## Why the container adaptations are needed

- A `hostPath` alone maps `/dev/fuse` without adding its device-cgroup rule.
  Request `nextflow.io/fuse: 1` instead of adding `privileged: true`.
- CCE `fsGroup` makes an `emptyDir` setgid (`2777`), which LayerFS project import
  correctly refuses. The test's unprivileged init container only chmods the
  test's four emptyDirs; it does not use `fsGroup` on the imported source.
- The Orca image has no UID 1000 passwd/group entry. Read-only `subPath` mounts
  provide that identity without rebuilding its user database.
- `fusermount3` reads `/etc/mtab` and uses `/etc/mtab.fuselock`. The adapted OCI
  image supplies the standard mtab symlink; an `emptyDir` `subPath` makes only
  that lock file writable. The root filesystem remains read-only.
- The helper requires `allowPrivilegeEscalation: true` and a bounding
  `SYS_ADMIN`. No capability is added to the device-plugin container.

LayerFS Store and overlay state must stay on local storage or an appropriate
single-owner RWO volume. Do not place SQLite/overlay state on JuiceFS. JuiceFS
can remain the separate workspace data plane.

## Checks

Format and test the Python adapter from the repository root:

```bash
pipx run --spec ruff==0.17.2 ruff format --check tools/append_mtab_layer.py tools/test_append_mtab_layer.py
pipx run --spec ruff==0.17.2 ruff check tools/append_mtab_layer.py tools/test_append_mtab_layer.py
python3 -B -m unittest tools.test_append_mtab_layer
```

The integration fixture requests the device resource and completes only after
both normal unmounts. Forced teardown is not part of this profile: a non-root
host daemon cannot mount its own fusectl copy, so the daemon's `ABORT_UNBOUND`
record is expected. Use normal unmount and preserve custody on any failure.
