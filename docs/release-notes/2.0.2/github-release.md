# LayerFS v2.0.2: 93 Workspace states down to 29

> **Status:** The text of the GitHub release `v2.0.2`: the title above, and
> everything below the rule. The release workflow reads it from here. The full
> record is [README.md](README.md).

---

**LayerFS used to remember its failures. Now it finishes or stops.** LayerFS 2.0.2 removes most of the states a Workspace could get stuck in, and merges and publishes up to 8.8 times faster with a remote PostgreSQL Store.

```sh
curl -fsSL https://raw.githubusercontent.com/Ephemeral-AI-Lab/layerfs/main/install.sh | sh
```

174 pull requests from 18 people went into it, 9 of them contributing for the first time. Thank you!

**Updating from 2.0.1?** `workspace unmount` now discards uncommitted changes instead of refusing: commit first, and read "Before you update" below. Your Stores need no upgrade.

## Why it is simpler

When a call failed, 2.0.1 often saved a state such as "uncertain" or "leaving" for a later call to find and repair. That repair could fail too, and leave another state behind.

We read all 144 fixes made between 2 and 27 December. **67 of them came from states like these. 23 of those 67 added another state; only one removed one.** We were fixing the design one symptom at a time, so we changed the design:

```text
2.0.1   fails -> saves a state -> a later call repairs it -> may fail again
2.0.2   fails -> says what happened -> you mount again
```

This works because a Workspace is disposable. Your Commits are in the Store, so a broken Workspace can be replaced instead of repaired.

| States inside a Workspace | 2.0.1 | 2.0.2 |
| --- | ---: | ---: |
| Taking a Workspace down | 9 | **0** |
| Draining and retrying a detach | 8 | **0** |
| Mount phases | 7 | **1** |
| Kinds of cleanup sweep | 10 | **4** |
| Everything else | 59 | **24** |
| **Total** | **93** | **29** |

The table counts the 17 kinds of state we set out to cut. A few newer fields, which finish the cleanup of a Workspace that is already gone, are not in it. The same work on Stores and Sandboxes goes on.

- **One way to unmount.** It always means the same, with no `--discard` and no `--force` ([#1779](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1779), [#1787](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1787)).
- **A broken Workspace stays its own problem.** It refuses commands and Commits, can still be unmounted, and no longer blocks new mounts of its Store ([#1739](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1739)).
- **Less code to go wrong.** The Sandbox daemon is 20% smaller. Production code is about 8,800 lines shorter, with this release's fixes included, and LayerFS builds from 11 fewer packages.

## Faster with a remote PostgreSQL Store

2.0.1 waited for the network for almost every folder and file it compared. 2.0.2 asks for many at a time. Measured on 2.0.1 and 2.0.2 side by side, with 10 ms to the server:

| What you do | 2.0.1 | 2.0.2 | |
| --- | ---: | ---: | ---: |
| Publish a reinstalled tree of 10,000 files | 17.9 s | **2.0 s** | 8.8× |
| Merge that tree | 19.3 s | **3.2 s** | 6.0× |
| Publish 150 edited files | 4.1 s | **0.8 s** | 4.9× |
| Merge 150 changed folders | 2.9 s | **1.3 s** | 2.2× |
| First listing of 10,000 files in one folder | 1.5 s | **0.8 s** | 1.8× |

- **Agents wait less for each other.** With two Workspaces committing while a third client publishes and forks, 60 Commits take 3.2 s instead of 4.1 s. The slowest 5% start at 137 ms, down from 187 ms ([#1769](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1769)).
- **Large files need far less memory.** `layerfs file write` of a 100 MiB file peaks at 177 MiB in the machine's worker, down from 379 MiB, and at 310 MiB in the command, down from 511 MiB.
- **Local work gains too.** On SQLite, merging or publishing 2,048 changed folders takes about 24% less time ([#1878](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1878)). Unmounting is about 30% faster on SQLite and PostgreSQL.

Imports, mounts, reads, small writes and the Commits of a single Workspace take as long as before. Two things cost a little more: the first listing of 10,000 files in 200 folders on SQLite takes 4 to 7% longer, about 25 ms, and merging or publishing 2,048 changed folders on SQLite peaks 3 to 4 MB higher. How it was measured is in the [release record](https://github.com/Ephemeral-AI-Lab/layerfs/blob/v2.0.2/docs/release-notes/2.0.2/README.md#speed).

## Bug fixes

**Lost or wrong data**

- Rewriting parts of a large committed file in a certain order could bring back up to 4,095 bytes of its old content, without an error ([#1682](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1682), [#1755](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1755)).
- `backup restore` replaced a Store with an older backup of it and dropped the newer Commits and Branches. It now refuses, and suggests a new name ([#1604](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1604)).
- A Commit could publish unresolved conflict markers when the file was renamed or had a hard link ([#1589](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1589)).

**Stuck mounts, Branches and Stores**

- After a large parallel delete, such as pnpm removing `node_modules`, a Linux mount could answer every request with an I/O error ([#1678](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1678)).
- On PostgreSQL, a connection lost during a write, merge or publish could make a Branch impossible to remove ([#1673](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1673), [#1687](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1687), [#1692](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1692)).
- On SQLite, one disk error in a write refused every later write for about a minute ([#1657](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1657)).
- A killed import could block `store compact` on a shared PostgreSQL Store for good ([#1926](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1926)).
- Merging a file about 4,000 folders deep could end the process that merges ([#1694](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1694)).

**Unclear or missing answers**

- A file call that failed before its Commit could answer `Unknown`. It now says that nothing was changed ([#1619](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1619)).
- `project init` names the file or folder it cannot read or store, and leaves no broken project behind ([#1600](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1600)).
- `file edit` accepts a new text longer than 256 KiB ([#1606](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1606)).
- `commit diff --with patch` shows added and removed empty files ([#1579](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1579)), and `file grep --count` keeps the matches before binary data ([#1668](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1668)).

**Stricter checks**

- LayerFS is stricter about the paths and names it accepts in macOS `--host` mounts, folder-scoped clients, image archives and MCP exports. We recommend that everyone updates ([#1602](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1602)).

## Before you update

- **Commit before you unmount.** `workspace unmount` permanently discards uncommitted changes and stops running commands. 2.0.1 refused instead. Remove `--discard` and `--force` from the unmount calls in your scripts and SDK clients.
- **Commit your work in Docker Sandboxes first.** After you run the installer again, `layerfs machine start docker` moves the `docker` machine to the new build and closes its Sandboxes. Update the command and the machine together.
- **Stores of 2.0.0 and 2.0.1:** a SQLite Store, and a PostgreSQL Store that 2.0.1 opens, need no upgrade. A PostgreSQL Store still on 2.0.0 needs `layerfs store upgrade <store>`, which is one way.
- **Stores and backups made before 2.0.0**, such as by 2.0.0-rc.2, are refused and left unchanged. Upgrade them once with [`nightly-20261228-0319`](https://github.com/Ephemeral-AI-Lab/layerfs/releases/tag/nightly-20261228-0319); the refusal says how ([#1714](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1714)).
- **Host mounts in a Linux container** can be refused with "FUSE abort control unavailable" where 2.0.1 mounted. Mount the `fusectl` filesystem at `/sys/fs/fuse/connections` in that container.
- **Using `workspace mount --host`?** Commit and unmount before you update. While the old build still serves a Workspace on this computer, a new mount of the same Store is refused unless you pass `--force`.
- **Folders report a link count of 1.** Tools that count subfolders by the link count of their parent need another way ([#1724](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1724)).
- **Stricter command lines.** `workspace status` and `workspace changes` refuse a `--path` such as `./src` instead of answering that nothing changed ([#1652](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1652)), and an option given both directly and with its `-from` form is refused ([#1698](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1698)).
- **If you set `LAYERFS_NFS_MOUNT`** on a Mac, your command must now mount `127.0.0.1:{export}`.
- The npm packages are not part of this release.

## Planned removals

The `machine` and `backup` commands, the `--machine` option, `store move`, `store attach` and `store detach` are planned for removal in a later release. **They still work, and most have no replacement yet, so keep using them.** The command line now says so on stderr when you use one, and names a replacement only where this release has it. With `--json`, read an error from the last line of stderr; with `--progress`, the JSON lines start at the second line. The [list](https://github.com/Ephemeral-AI-Lab/layerfs/blob/v2.0.2/README.md#planned-removals) says what to do for each. No date is set.

## Known problems

- **Merging Branches that both removed `/.lww`** can overwrite an edit without a conflict ([#1901](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1901)).
- **`branch merge --units` can drop a file** that its answer says was kept, when one unit lies inside another. Both input Branches still have the file ([#1590](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1590)).
- **`file apply` with `"recursive": null`** on an `rm` removes a whole folder. Write `false`, or leave the field out ([#1631](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1631)).
- **`file apply` accepts incomplete Base64** and can shorten a file ([#1811](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1811)).
- **On a Mac host mount**, a rename onto an existing name that starts with `.nfs` can lose the renamed file ([#1842](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1842)).
- **File names with accents or in Japanese or Korean** can fail to open on a Mac host mount, and a write can make a second file, when the name is stored in decomposed Unicode ([#1621](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1621)).
- **A Commit that merges can leave out uncommitted files.** When someone else moved the Branch and replaced a folder or removed a hard link, new or edited files you had there may not be in the merged Commit, although it reports success. A Workspace is temporary: commit often, and give each agent a Branch of its own ([#1749](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1749)).
- **`project export` is slow from a distant PostgreSQL Store**, as in 2.0.1: 2,400 files took 29 s at 10 ms.
- No power-loss guarantee is claimed. Keep data you cannot rebuild somewhere else too.

## Tested

The default test set with every long step, the mount tests and the fault tests ran on Linux x86_64, with SQLite and PostgreSQL: 6,546 passed. One more, a mount test that waits 3 seconds for the kernel, failed once, and passed when the mount tests ran again. The tests also ran on Linux arm64 shortly before the release, with one failure caused by the network of that computer. The test suite did not run on macOS. The [release record](https://github.com/Ephemeral-AI-Lab/layerfs/blob/v2.0.2/docs/release-notes/2.0.2/README.md#what-was-tested) names what was not run.

## All changes

[Compare with v2.0.1](https://github.com/Ephemeral-AI-Lab/layerfs/compare/v2.0.1...v2.0.2)
