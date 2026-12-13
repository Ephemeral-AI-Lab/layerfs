# Update LayerFS

Run this when the [build check](../SKILL.md#your-build) finds the installed
`layerfs` behind its target and the user agrees to update. Add
`--caller <caller>` to every `layerfs` call.

**Contents:** [The target commit](#the-target-commit) · [Before you ask](#before-you-ask) · [From upstream](#a-from-upstream) · [From the Store](#b-from-the-store) · [After the update](#after-the-update) · [The skill itself](#the-skill-itself)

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
(cd <clone> && cargo +1.85.1 build --locked -p layerfs-cli -p layerfs-daemon)
```

- On Linux and WSL2, build the binaries the
  [install guide](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/install/README.md#2-clone-and-build) lists.
- With a sealed Linux bundle, build and seal it again with the clone's
  `resources.json`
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

## After the update

- `layerfs --version --json` answers the target, not `dirty`.
- `layerfs machine list --with live`: the machines you use are `ready`;
  `layerfs home doctor`: no new error.
- Recreate the Sandboxes you need. Name the image by the id
  `layerfs machine images <machine>` lists when its tag is gone from the
  host's Docker.
- Programs that run the same `layerfs` (an agent harness, a web UI) use the
  new build at their next call.

## The skill itself

An installed copy of this skill is a copy of `skills/develop-in-layerfs` at
one commit, and it goes stale as the build does: after `main` moves,
replace it with a fresh copy, and `contribute-to-layerfs` beside it. When
you develop LayerFS inside LayerFS, export it from LayerFS's own project;
else copy it from a checkout of upstream `main`.

```bash
rm -rf <skills>/develop-in-layerfs
layerfs project export --caller <caller> <project> <skills>/develop-in-layerfs --path /skills/develop-in-layerfs
```

Install it once, where every harness on this computer reads it:
`~/.agents/skills/` (DeepSeek Harness reads it, and so do other harnesses
that read `.agents/skills`), with `~/.claude/skills/<name>` a link to it
for Claude Code. A copy only in a `.claude/skills` folder reaches Claude
Code alone: a DeepSeek Harness session answered `skill "develop-in-layerfs"
is unknown` while Claude Code loaded it.
