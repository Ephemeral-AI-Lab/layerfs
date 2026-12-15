# The LayerFS lab after its reset: one day on two PostgreSQL Stores

> **Status:** Research; informative and not a product contract. A dated
> record of the LayerFS lab from the evening of 2026-12-12 to 02:30 UTC on
> 2026-12-13, written from the agents' reports and read-only queries.
> It follows [LayerFS in LayerFS since December 2](../layerfs_in_layerfs_since_dec2/README.md),
> whose Stores were dropped in this reset.

On 2026-12-13 LayerFS was reinstalled on the lab's Mac at the owner's
request, and the old lab Stores were dropped. Three agent sessions then rebuilt the lab from nothing
and kept working in it: installing the build, creating two PostgreSQL
Stores, settling how a Rust build is kept, landing seven contributor pull
requests, and correcting the skills the agents follow. Every task ran
inside LayerFS, following the [`develop-in-layerfs` skill](../../../skills/develop-in-layerfs/SKILL.md);
git and GitHub ran only on host mounts and clones on the Mac.

Times are UTC.

## Contents

| Page | What it covers |
| --- | --- |
| [Build](build.md) | the kept Rust build: its shape, what it costs, how warm it is, the two compactions, and what went wrong |
| [Contributor pull requests](contributor-prs.md) | landing seven pull requests from one contributor with gates inside LayerFS, and the first fix made on a contributor's pull request |

## The lab in LayerFS terms

| LayerFS | In the lab |
| --- | --- |
| machine | `docker` (the Docker VM on macOS; 14 CPUs, 11.7 GiB) for Sandboxes, and `macos-host` for host mounts |
| Store | two PostgreSQL databases in one container, `layerfs-pg`: `project` (the record) and `build` (Cargo output only) |
| project | `project/layerfs` (the source, imported from a clone), `build/layerfs` (Cargo `target/`) |
| Branch | a task Branch per change, kept as the record (17 on `project/layerfs` at the end); one build Branch, `b2` |
| Sandbox | `work` on `docker`, image `rust:1.85.1-bookworm`, clippy and rustfmt installed into its home |
| caller | `claude_code_<session>` for each session; the call log names who made every Commit |

## The day in order

| UTC | What happened |
| --- | --- |
| 12-12 evening | LayerFS reinstalled from a fresh clone, the Linux bundle sealed, `docker` started; Stores `lab` and `lab_build` created in `layerfs-pg`, `layerfs` imported |
| 22:51 | five contributor pull requests squash-merged after one combined gate ([contributor pull requests](contributor-prs.md)) |
| 22:58 | the review policy changed to fix a contributor's pull request on the pull request (#1213) |
| 23:35 to 23:45 | the stripped build baseline `b2` built and saved; the Stores renamed `project` and `build` |
| 23:56 | the skill checks the installed build against its target before every task (#1214) |
| 00:58 to 01:11 | the build-shape measurements and the decided Rust shape written into the skill (#1216, #1218) |
| 01:22 | Store `project` compacted from 3,229 MB to 64 MB |
| 01:33 | #1211 merged after its gate |
| 01:52 to 02:09 | a skill review by three fresh agents found contradictions; three fixes merged (#1219, #1220, #1221) |
| 02:01 | the build moved to `build/layerfs`; Store `build` compacted from 5,376 MB to 2,262 MB |
| 02:12 | #1212 merged with a maintainer's fix pushed to it |
| 02:22 | the installed LayerFS updated to `7561517`, the Linux bundle resealed, `docker` restarted |

Fourteen pull requests merged on GitHub in that time, seven by the
contributor and seven by the owner's agents; the Store's `main` followed
GitHub by syncs from upstream.

## What changed from the December 2 lab

| | Dec 2 to 12 | After the reset |
| --- | --- | --- |
| Build output | each agent saved its own build Branch | one stripped build of `main`, test executables kept, saved once per new `main`; every check mounts it warm and discards ([build](build.md)) |
| Build size | 30 to 60 GB `target/` per build Branch | 6.3 GB, stored in 2.2 GiB |
| How `main` moves | tasks published to the Store's `main`; GitHub followed by a fast-forward push | with a git upstream, only a sync from upstream moves the Store's `main`; tasks go upstream as pull requests and are squash-merged there ([deliver](../../../skills/develop-in-layerfs/references/deliver.md#how-main-moves)) |
| Contributor pull requests | merged, then fixed in a follow-up | fixed on the pull request before the merge ([maintainer](../../../skills/contribute-to-layerfs/references/maintainer.md)) |
| The installed build | checked when someone noticed | checked against its target before every task ([update](../../../skills/develop-in-layerfs/references/update.md)) |

The merge model changed because the old one broke as soon as pull
requests were squash-merged: a task published to the Store's `main` before
review left a commit upstream never had, the squash on GitHub made a
different one, and the next sync was refused.

## Lessons

- **Measure on the shape you will use.** Two of the first build numbers
  were wrong because the probe mounted the source under another name; the
  cause was a build script watching absolute paths, not file times
  ([build](build.md#what-went-wrong)).
- **A kept build fits once per Sandbox.** Its mount names are fixed and a
  Workspace's path follows its name, so two sessions queued for Sandbox
  `work`. Agents that build at the same time each need a Sandbox.
- **Removing a Store's project needs its Sandboxes gone.** Deleting the old
  build project waited for both other sessions to release `work`.
- **Gates inside LayerFS catch what a contributor's own run missed:** a
  macOS compile failure and tests inside product source
  ([contributor pull requests](contributor-prs.md)).
- **Fresh agents find what the authors cannot.** Three reviewers with no
  history of the skill found two bugs in its Rust commands and the merge
  model's conflict with the review policy.

## How this was measured

Times and counts come from the agents' own reports at the time, each from
a command's output. Store sizes come from `layerfs store get <store> --with
stats` and the compaction answers; pull request times from GitHub. The
build-shape numbers are one sample each, recorded in
[Rust build shape](../../../skills/develop-in-layerfs/experiments/rust-build-shape.md).
