# Update LayerFS

Run this when the [build check](../SKILL.md#your-build) finds the installed
`layerfs` behind its target and the user agrees to update, or finds it
lacking a feature the task needs ([C](#c-add-a-feature-at-the-same-commit)).
Add `--caller <caller>` to every `layerfs` call.

**Contents:** [The target commit](#the-target-commit) · [Before you ask](#before-you-ask) · [From upstream](#a-from-upstream) · [From the Store](#b-from-the-store) · [Add a feature at the same commit](#c-add-a-feature-at-the-same-commit) · [After the update](#after-the-update)

## The target commit

The git commit the installed build should be:

- **Upstream:** `git ls-remote https://github.com/Ephemeral-AI-Lab/layerfs
  refs/heads/<branch>`, `main` unless the task names another Branch.
- **When you develop LayerFS inside LayerFS:** the newest sync Commit on the
  target Branch of the LayerFS project; its message names the upstream
  commit ([sync](deliver.md#sync-main-from-upstream)):

  ```bash
  layerfs commit list <project> main --limit 200 --json \
    | jq -r 'first(.items[] | (.message // "") | select(startswith("sync from upstream ")) | split(" ")[3]) // "null"'
  ```

  Commits above it were published in LayerFS after the sync: no build from
  upstream has them until they are pushed and synced. `null` (no sync
  Commit names one yet) means: use upstream.

The installed build is the clone that `command -v layerfs` runs from
(`~/layerfs/target/debug/layerfs` is the clone `~/layerfs`).

## Before you ask

- **Who is mounted:** `layerfs workspace list`. The swap at the end
  (`machine start` with the new build) closes every Sandbox and mount on
  that machine, other agents' included, and their uncommitted work goes with
  them. Name them to the user.
- **How far behind:** `git -C <clone> fetch origin`, then
  `git -C <clone> log --oneline <installed>..<target>`.
- **The clone is clean:** `git -C <clone> status --short` is empty and the
  clone has no commits of its own. Otherwise stop and report: never reset it.

## A. From upstream

You use LayerFS; your projects are not LayerFS.

```bash
git -C <clone> merge --ff-only <target>
(cd <clone> && cargo +1.85.1 build --locked -p layerfs-cli -p layerfs-daemon --features layerfs-cli/tls)
```

- `tls` lets the command reach `https://` buckets (Cloudflare R2, MinIO
  behind TLS); without it they are refused `Unsupported`. It needs nothing
  new: the TLS library it uses is built anyway for PostgreSQL Stores
  (Security.framework on macOS, the system OpenSSL on Linux).

- On Linux and WSL2, build the binaries the
  [install guide](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/install/README.md#2-clone-and-build) lists.
- With a sealed Linux bundle, build and seal it again
  ([step 3](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/install/README.md#3-seal-the-linux-bundle-when-you-need-it)):
  a bundle sealed from another commit is refused `Unavailable`.
- Then the swap: `layerfs machine start <machine>` for each machine you use.

## B. From the Store

You develop LayerFS inside LayerFS. The Store's LayerFS project is where
work meets, so the update starts there.

1. **Sync** the target Branch from upstream
   ([sync](deliver.md#sync-main-from-upstream)). Its Commit names the
   target.
2. **Move the clone to the same commit:** `git -C <clone> merge --ff-only
   <target>`. The clone is the install, never a place to edit. This host's
   binaries (macOS builds only there) and the sealed bundle (sealed with this
   host's Docker) build in it, not in a Sandbox.
3. **Check that the clone is the Store's tree:**

   ```bash
   layerfs project export <project> <empty folder> --at <sync Commit>
   diff -rq -x .git -x target <empty folder> <clone>
   ```

   No output means the same tree. Remove the folder afterwards.
4. **Build, seal and swap** as in [A](#a-from-upstream).

A Branch other than `main` (testing a LayerFS change before it is
published) never replaces the installed build: build it in a folder of its
own and test it against a scratch home
([Rust example](../examples/rust-layerfs.md#when-the-project-is-layerfs)).

## C. Add a feature at the same commit

The installed build is the commit you want but lacks a Cargo feature the
task needs: `layerfs --version --json` does not list it in `.features`, or
a call is refused with "needs a build with the `<name>` feature" (`tls`:
an `https://` bucket, such as Cloudflare R2). Rebuild only the `layerfs`
command, at the installed commit, with the feature. The commit stays the
same, so the sealed bundle and the machines still match it: no seal, no
`machine start`, and no Sandbox or mount closes. Ask the user first: it
replaces the `layerfs` every program on this computer runs.

```bash
I=$(layerfs --version --json | jq -r .commit)    # the installed commit; stop if .dirty
mkdir <scratch>/lfs-feature && git -C <clone> archive "$I" | tar -x -C <scratch>/lfs-feature || exit
(cd <scratch>/lfs-feature && LAYERFS_BUILD_COMMIT="$I" LAYERFS_BUILD_DIRTY=false CARGO_TARGET_DIR=<clone>/target cargo +1.85.1 build --locked -p layerfs-cli --features tls)
rm -rf <scratch>/lfs-feature
layerfs --version --json    # the same .commit, .dirty false, .features lists tls
```

- The archive holds the installed commit even when the clone has moved
  on since, and has no `.git`, so the two variables give the command its
  identity; `CARGO_TARGET_DIR` puts the command where it was
  (`<clone>/target/debug/layerfs`) and reuses what is already compiled
  (29 s on macOS for `tls`, 2026-12-13). Keep a copy of the old command
  first if you may want it back.
- This `-p layerfs-cli --features tls` build is the host install, not a
  check: it is a separate variant on purpose and never goes into a kept
  build Branch, where checks use the one workspace build shape.
- Afterwards, calls that go through this host's worker may be refused
  `Unavailable` with "host worker hello does not match this home, protocol
  or executable; wait for its idle exit": the running worker was started by
  the old command. It exits 60 s after the last call it took and finished,
  and every program still running the old command (another agent, a web UI,
  a script) keeps it alive with each call, or starts it again. A refused
  call, `doctor` and `machine get --with live` do not. So the wait is a
  minute only once nothing calls the old command: stop or move those
  programs first, then call again; nothing needs restarting.
- Programs that run the same `layerfs` (an agent harness, a web UI) use the
  new command at their next call.
- Only the command on this computer changes. The sealed bundle's worker is
  built with `--no-default-features` (`tools/linux_bundle.py`), so it has
  no `tls`, and needs none: the calling process sends every bucket request,
  and a worker only stages and serves bytes.

## After the update

- `layerfs --version --json` answers the target, not `dirty`, and
  `.features` lists `tls`.
- `layerfs machine list --with live`: the machines you use are `ready`;
  `layerfs home doctor`: no new error.
- Recreate the Sandboxes you need. Name the image by the id
  `layerfs machine images <machine>` lists when its tag is gone from the
  host's Docker.
- Programs that run the same `layerfs` (an agent harness, a web UI) use the
  new build at their next call.
