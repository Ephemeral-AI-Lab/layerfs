# The workflow: sync, deliver, test, keep the Store healthy

> **Status:** Current general guide. Part of the
> [`layerfs-recursive-development`](../../SKILL.md) skill. From developing
> LayerFS inside LayerFS 2.0 (#887, 2026-12-02) with a PostgreSQL Store
> attached to a macOS host and a Docker machine. Times are single
> observations on that setup.

## Where things run

| Work | Where | Why |
| --- | --- | --- |
| Read, search, edit source | `file` calls on the task Branch | No mount needed; each change is a Commit. Format with `cargo fmt` in a Sandbox, then `workspace commit` |
| Linux builds and tests | `workspace exec` in the agent's Sandbox | Isolated files, processes and network |
| macOS builds, git, the pull request | a host mount (`workspace mount … --host --path <empty folder>`) | The host's toolchain and credentials |
| Tests that need root, FUSE or namespaces | a privileged container on an exported tree | Sandbox commands run non-root with no capabilities |

A shared Store must be reachable from every machine it is attached to:
LayerFS dials the Store URL exactly as configured, so use an address both
the host and the Docker machine can reach (Docker Desktop does not share the
host's loopback).

## Sync from GitHub, publish, deliver

[sync-and-publish.md](sync-and-publish.md) covers all three:

- syncing `main` from GitHub (`git pull --ff-only` on a host mount of a sync
  Branch, then `branch publish`);
- publishing a task to `main`, where parallel tasks integrate (merge onto
  the latest `main` as `<task>-pub`, build and test, one git commit, then
  `branch publish --expected`; publish refuses to skip what `main` gained);
- GitHub following `main`: a pull request for review, then a fast-forward
  push of the same commit.

## Keep host mounts unmountable

`workspace unmount` of a host mount is refused `Busy` (phase
`unmount:kernel`) while any process holds the mount: a shell or helper whose
working directory is inside it, an open file, or a Docker bind. A wave 2
delivery hit this when a helper kept its working directory in the mount
(#887, 2026-12-03).

- Run commands against the mount from outside it: `git -C <folder> …`,
  `cargo --manifest-path <folder>/Cargo.toml …`, or a subshell
  `(cd <folder> && …)` that ends before the unmount. Never leave a helper's
  or terminal's working directory in the mount.
- Never bind a host mount into `docker run -v`: the bind keeps it busy after
  the container exits.
- On `Busy`, follow the refusal's `fix`. It commits first when the call did
  not discard, so nothing is lost. On macOS NFS the fix ends with
  `--discard --force`, which ends the Workspace but leaves the holding
  process running. Before forcing, find the holder (`lsof +D <folder>`) and
  stop it, or move its working directory out, then unmount again. Never
  `--force` a mount another agent may still be using.

## Test what a Sandbox cannot

Export the Branch (`layerfs project export <store>/<repo> <folder> --branch
<task>`), build the test binaries in the dev image, and run each in a fresh
container with `--device /dev/fuse --cap-add SYS_ADMIN --security-opt
apparmor=unconfined` under a per-binary timeout. Touch the files that changed
since the last green build before building: an export keeps Commit times.
Tests that need user namespaces as root skip in a VM whose
`user.max_user_namespaces` is not 0.

## Keep the Store healthy

- **Commit generated state when a later step starts from it.** Deduplication
  makes a commit cost only what changed, provided the generated files are
  stable (Cargo with incremental compilation off). Every Commit is history
  until its Branch is removed and the Store compacted. End a Workspace whose
  remaining output is throwaway with `workspace unmount --discard`.
- **Unmount what is done.** A mounted Workspace's overlay file keeps its
  largest size until unmount, even after everything is committed.
- **Keep finished task Branches as the record** (owner, 2026-12-06): no
  `branch remove` and no `layerfs store compact <store>` unless the owner
  asks ([compaction.md](compaction.md)).
  After merged work is synced into `main`, the removed Branches usually own
  almost nothing: one compaction found 2.16 MB of dead bytes and freed 0.
  Compaction refuses `InUse` while any Workspace of the Store is mounted.
- **Live history is not reclaimed.** A Branch keeps every Commit it made; drop
  old generated history by moving to a new Branch or a new Store.

## When a Sandbox is lost

A restart of the Docker VM or of the machine's worker ends every Sandbox on
that machine. In the #887 lab on 2026-12-04 a Docker resize (8 to 16 GiB)
lost three shared Sandboxes, and four agents stood idle for about seven
hours until one was recreated. Recreate a lost Sandbox as soon as you find
it ([rule 14](../../SKILL.md#rules)).

**Signs.** `sandbox doctor <sandbox>` or `machine doctor <machine>` reports
`sandbox.record`: "it has no record", while `sandbox get` still answers
`ready`. Mounts and `workspace exec` into it fail.

**Recreate it.** One agent does it; the others wait for its note.

```text
layerfs sandbox get <sandbox> --detail      # its machine, and the image id: use the same image
layerfs sandbox remove <sandbox>
layerfs sandbox create <sandbox> --machine <machine> --image <image>
layerfs sandbox doctor <sandbox>            # ok
```

Then each agent mounts its Workspaces again from its Branches, under the
same names ([rule 2](../../SKILL.md#rules)). Sandbox-local disk is new, so
refill caches kept there (`cargo fetch --locked` for a Cargo home under
`/layerfs/home`: 445 MB for LayerFS).

**Two leftovers can block you.** Neither `machine doctor` nor `store doctor`
reported them on 2026-12-04.

| Answer | Cause | Fix |
| --- | --- | --- |
| `sandbox create` fails: "namespaces Sandbox path exists" | The lost Sandbox's runtime folder is still on the machine: on Docker, `/layerfs/data/run/layerfs-<id>-<sandbox>` and an empty `….root` beside it, inside the worker container | Rename the folder aside (it holds the lost Workspaces' uncommitted overlays), remove the empty `.root`, and create again. Delete the renamed folder once its users confirm they need nothing from it |
| `branch remove` fails: "mounts active: N holder(s)", though `workspace list` shows no Workspace on the Branch | The lost Workspaces' mount rows outlive them | `layerfs store repair-mount-holders <project> <branch> preview`; for each row whose Workspace is not in `workspace list`, `… settle --op <op>`, then `… release --op <op>` |

## Measured times

| Call | Time |
| --- | --- |
| `branch fork` | 0.04–0.08 s |
| `sandbox create` (image unpacked) | 0.2 s |
| `workspace mount`, host | 0.05–0.12 s |
| `workspace unmount` | 0.14 s |
| `workspace commit`, nothing changed | 0.12 s |
| `workspace commit`, 893 MB of new build output | 4.7 s |
| `workspace commit`, a task build after a one-line change | 0.7 s |
| `workspace commit`, 3.9 GB already in the Store (about 4,400 files) | 3.25 s |
| `workspace exec true` and a small `workspace commit`, any overlay size up to 3.8 GB, after 43 Commits | 0.02 s each |
| Fork, mount, exec, commit, unmount (a Workspace per call) | 0.15–0.25 s |
| `branch publish` | 0.06 s |
| `store compact`, nothing to reclaim | 4.4 s |
| `workspace status` with a large change | 1.3–2.1 s (lists at most 256 paths) |

Memory: each Store daemon in a Sandbox used 90–270 MB, the worker and helpers
3–8 MB; builds dominate (rustc 0.5–1.2 GB per crate).
