# LayerFS v2.0.1 — prebuilt binaries, faster Commits, safer merges

> **Status:** The text of the GitHub release
> [`v2.0.1`](https://github.com/Ephemeral-AI-Lab/layerfs/releases/tag/v2.0.1):
> the title above, and everything below the rule. The release workflow reads
> it from here. The full record is [README.md](README.md).

---

The first LayerFS 2.0 release with prebuilt binaries, for macOS and Linux on x86_64 and arm64 (Windows: inside WSL2):

```sh
curl -fsSL https://raw.githubusercontent.com/Ephemeral-AI-Lab/layerfs/main/install.sh | sh
```

> **PostgreSQL Stores need a one-way upgrade.** Stores made by 2.0.0 are refused until you run `layerfs store upgrade <store>`. After that, 2.0.0 cannot open them. Unmount the Store's Workspaces, back up the database, and update every computer that uses it. SQLite Stores keep their format.

> **`workspace exec --stream` is gone**, and so are the `stream`, `stdout` and `stderr` options in Node. A command's output comes in the answer; output over 1 MiB is kept whole in a file the answer names.

## What's new since v2.0.0

- **An installer.** It verifies each download, keeps the release you had until you remove it, and never replaces a `layerfs` it did not install. See the [install guide](https://github.com/Ephemeral-AI-Lab/layerfs/blob/v2.0.1/docs/install/README.md).
- **Faster Commits, status and reads.** Saves encode ahead while earlier data lands, Commits and `workspace status` read changes in pages, and cold reads of many small files read ahead.
- **PostgreSQL.** Commits on different Branches no longer wait for each other, and imports, first reads and file calls take fewer round trips.
- **Merges.** Several cases that lost a change or failed are fixed: a file's mode after it was replaced by a rename, and folders that one side moved, deleted or made again. Text files of up to 8 MiB merge line by line (1 MiB before).
- **Mounts and Sandboxes.** Creating a file in a full Store answers "no space" instead of stopping the mount, a killed daemon no longer hangs, each Sandbox has a FUSE device of its own, and `--allow-other` lets Windows programs open a WSL2 host mount.
- **Clearer answers.** `workspace doctor` names the request that stopped a mount, `workspace commit --detail` shows where the time went, and a refused edit shows the nearby text.

Every change is listed in the [comparison with v2.0.0](https://github.com/Ephemeral-AI-Lab/layerfs/compare/v2.0.0...v2.0.1).

## Known problems

- A Linux mount can fail every request with an I/O error after a very large parallel delete, such as pnpm removing `node_modules`. That mount does not recover, and its uncommitted changes can be lost: commit before such a delete, and mount the Branch again as a new Workspace if it happens ([#1426](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1426)).
- A Commit can publish unresolved conflict markers through a hard link ([#1565](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1565)).
- `commit diff --with patch` leaves out added and removed empty files ([#1577](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1577)).
- No power-loss guarantee is claimed. Keep data you cannot rebuild somewhere else too.

## Updating

Run the installer again. `layerfs machine start docker` then moves the `docker` machine to the new build and closes its Sandboxes: commit your work in them first. The npm packages are not part of this release.

## Tested

The full build, the quick and mount test sets and one of the five parts of the slow set ran on Linux arm64, with SQLite and PostgreSQL 17. Four PostgreSQL login tests failed because they need a server that accepts any password, so what they cover is not verified. The test suite did not run on macOS or x86_64, and no benchmarks were run. Details are in the [release record](https://github.com/Ephemeral-AI-Lab/layerfs/blob/v2.0.1/docs/release-notes/2.0.1/README.md).
