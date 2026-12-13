# The lab after its reset: contributor pull requests

> **Status:** Research; informative and not a product contract. Part of
> [the lab after its reset](README.md).

One contributor opened seven pull requests against LayerFS: three
documentation changes, a CLI hint, a WSL2 refusal, a host-worker build
check and a WSL2 mount option. All seven merged between 22:51 and 02:12,
each gated inside LayerFS: the code
under test was a Branch of the Store's `project/layerfs`, the build came
warm from `build/layerfs`, and the tests ran in Sandbox `work`.

## Where each step ran

| Step | Where | Why there |
| --- | --- | --- |
| the code under test | a `land-<pr>` Branch: current `main` plus the pull request's diff, applied with `layerfs file apply` as one Commit | the gate sees exactly what the squash will land |
| the build and tests | Sandbox `work`, through `workspace exec`, over the kept build mounted warm | isolated, and warm |
| fetching the pull request | git in the install clone on the Mac | git refs and GitHub credentials live there, not in the Store |
| the boundary guard, LOC count, skill-mirror check | on an export of the `land-<pr>` Branch | they read the Store's tree exactly |
| the macOS compile check | the Mac | it is the platform being checked |
| review comments, merges, the sync of the Store's `main` | `gh`, and a host mount for `git pull` | GitHub and git |

## What landed

| Pull request | Change | Gate | Merged |
| --- | --- | --- | --- |
| #1209, #1201, #1203 | documentation | read; checks of the combined tree | 22:51, squash |
| #1205 | CLI: name the real mistake for an unquoted `exec` command | every `layerfs-cli` test target, rustfmt, guard, macOS check of the changed packages | 22:51, squash |
| #1208 | WSL2: refuse a mount point or Store on a Windows drive | the same, `kernel_guard` 6/6; its two 9p tests `NOT_RUN` (only WSL2 has 9p) | 22:51, squash; owner gate for `risk:store` |
| #1211 | host worker: a hard link, chmod or chown of `layerfs` no longer refuses its callers | all 20 `layerfs-machine` test targets (`worker` 32/32), clippy on changed files, rustfmt, guard, macOS check | 01:33 after two fixes by the contributor; owner sign-off for security and wire |
| #1212 | workspace: opt-in `--allow-other` for WSL2 host mounts | `calls` 76, `help` 16, `doctor` 185, `doctor_output` 14, `facts` 9, macOS check | 02:12, with a maintainer's fix pushed to it |

The first five were gated together on one Branch and merged in one pass;
GitHub's `main` afterwards had the same tree hash as the tree the gate
tested. Each merge was pinned to the head that was reviewed
(`--match-head-commit`), and each squash commit stays credited to the
contributor.

## What the gates caught

- **A macOS compile failure (#1212).** The pull request's own run was on
  Linux. `cargo check -p layerfs-daemon` on the Mac failed with three type
  errors: the dispatch code passed a new pair of options, and the macOS
  `attach` still took one. Returned with Request changes; the contributor
  fixed it.
- **Tests inside product source (#1212).** The full boundary guard failed
  on two `#[cfg(test)]` modules in product source; the contributor had run
  only one mode of the guard. The maintainer fixed it on the pull request
  (below).
- **A looser check than the tool it predicts (#1212).** The `fuse.conf`
  pre-check accepted a last line with no newline, which `fusermount3`
  ignores. Fixed by the contributor.
- **A comment that promised too much, and a flaky test (#1211).** The code
  comment named no exceptions to its guarantee (kernels 6.11 and 6.12,
  network filesystems), and a ctime test could fail on filesystems with
  one-second timestamps. Fixed by the contributor.

Not caught in the Sandbox, and said so in the review records: the actual
`allow_other` FUSE mount (the image has no `fusermount3` and the Sandbox
is unprivileged), and the 9p tests.

## The first fix on a contributor's pull request

The review policy changed at 22:58 (#1213): a maintainer fixes a mechanical
finding on the pull request before it merges, instead of merging and
opening a follow-up. #1212 was its first use:

1. A Branch `fix-1212` holding current `main` plus the pull request.
2. The two test modules moved into the crates' `tests/` folders with
   `layerfs file` calls, unchanged. The guard passed; `facts` went from 6
   to 9 tests and `doctor` from 184 to 185, all passing.
3. The same change committed on top of the pull request's head and pushed
   to its branch: a fast-forward, with no AI attribution.
4. `main` had gained three skill changes meanwhile; the merge was clean.
5. A review record naming the new head, an approval, and a squash merge
   pinned to it. GitHub's merged tree matched the checked tree.

The steps are now the skill's [maintainer page](../../../skills/contribute-to-layerfs/references/maintainer.md).

## What it showed

- A gate inside LayerFS costs a warm build, not a cold one: #1212 rebuilt
  17 crates in about five minutes over the kept build.
- The steps that must stay on the Mac are few and named: git fetch, the
  macOS compile, and GitHub.
- Two Sandbox limits made some tests unrunnable (no `fusermount3`, no
  privileges), and one test expects the caller `cargo`. The lab's record
  notes them so a later gate does not take them for failures.
- An owner approval posted from an account whose organisation membership
  is private does not count for the triage workflow, which reads the
  author as a contributor. Still open.
