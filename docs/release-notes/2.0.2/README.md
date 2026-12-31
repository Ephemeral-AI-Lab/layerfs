# LayerFS 2.0.2 (v2.0.2)

> **Status:** Release record for LayerFS 2.0.2, published as the GitHub release
> [`v2.0.2`](https://github.com/Ephemeral-AI-Lab/layerfs/releases/tag/v2.0.2),
> whose text is [github-release.md](github-release.md). The
> [2.0.0 manual](../../versioned/2.0.0/README.md) covers it, except where
> [Compatibility](#compatibility) says otherwise.

## What 2.0.2 is

The work merged into `main` after `v2.0.1`: 177 commits up to `5de12de3fb`, the
change that makes the command line warn about planned removals
([layerfs-project#528](https://github.com/Ephemeral-AI-Lab/layerfs-project/issues/528)),
and this record.

## Fewer states

[layerfs-project#469](https://github.com/Ephemeral-AI-Lab/layerfs-project/issues/469)
lists the states of a Workspace in 17 rows and counts them before and after: 93
in 2.0.1, 29 now.

- **The count is of Workspaces only.** Newer fields that record how a Workspace
  is retired are counted apart in that issue, and are not in the 29.
- **The work goes on** for the use of a Store
  ([#471](https://github.com/Ephemeral-AI-Lab/layerfs-project/issues/471)) and
  for Sandboxes
  ([#472](https://github.com/Ephemeral-AI-Lab/layerfs-project/issues/472)).
- **Where the 144 fixes come from:** the audit in
  [#468](https://github.com/Ephemeral-AI-Lab/layerfs-project/issues/468). 67 came
  from a lifecycle state, 10 from a cache or an index, and 67 from neither. No
  one has measured yet whether 2.0.2 needs fewer fixes.

Production lines, by `tools/production_loc.py`:

| | `v2.0.1` | `5de12de3fb` | Change |
| --- | ---: | ---: | ---: |
| core | 57,845 | 56,702 | -1,143 |
| engine | 138,590 | 132,327 | -6,263 |
| control | 92,125 | 90,516 | -1,609 |
| api | 14,543 | 14,627 | +84 |
| **Total** | **303,103** | **294,172** | **-8,931 (-2.9%)** |

The warnings add 82 lines. The daemon went from 12,315 to 9,820 lines, and
`Cargo.lock` from 227 to 216 packages. With its tests, the repository grew.

## Compatibility

- **`workspace unmount` is final.** It discards uncommitted changes and stops
  commands, also while a Commit runs, and takes no `--discard` or `--force`
  (#1779, #1787). If the answer of a Commit was lost, `commit get` finds it by
  its attempt. An attempt that is not found does not prove that the Commit failed.
- **Command and daemon go together.** The protocol between them changed. Run
  `layerfs machine start <machine>` after an update; it closes the Sandboxes of
  that machine.
- **Store formats are those of 2.0.1:** SQLite 5, PostgreSQL 8. SQLite formats 2
  to 4 and PostgreSQL formats 3 to 5, written before 2.0.0, are refused (#1714).
  The prerelease `nightly-20261228-0319` upgrades them, so it has to stay
  published.
- **A Linux host mount needs the FUSE control filesystem.** When
  `/sys/fs/fuse/connections` is not mounted and the daemon may not mount one, as
  in a container without privileges, the mount is refused with "FUSE abort
  control unavailable". 2.0.1 mounted without it.
- **Folders report `st_nlink` 1** on FUSE and NFS (#1724).
- **Refused now:** a `--path` of `workspace status` and `workspace changes` with a
  `.`, `..` or empty part, which answered that nothing changed (#1652), and an
  option given both directly and with its `-from` form (#1698).
- **Host mounts of the older build:** while the daemon of an older build serves
  Workspaces on this host, a new mount of that Store is refused. Unmount them
  before you update, or mount with `--force`.
- **`LAYERFS_NFS_MOUNT`** must mount `127.0.0.1:{export}` (#1602).
- **Standard error:** a call that is planned for removal writes one line there
  first, in plain text. An error of `--json` is the last line, and the JSON lines
  of `--progress` start at the second.

## Speed

`v2.0.1` against `main` at `5de12de3fb`, measured on 2027-01-01. Release builds
with Rust 1.85.1, on Linux x86_64 (Debian 13, 30 cores), each with its own
daemon. The listing, Commit and unmount cases use a FUSE host mount; the merge,
publish and 100 MiB cases use none. PostgreSQL 17.12 with every reply held for 10 ms.
Three pairs that take turns going first, and the median, unless the table says
otherwise. The page cache was not cleared for either build. Other work ran on
the computer.

| Case | 2.0.1 | 2.0.2 | Faster in | 2.0.1 against itself |
| --- | ---: | ---: | --- | --- |
| Merge a reinstalled tree of 10,000 files, PostgreSQL | 19,294 ms | 3,219 ms | 3 of 3 | 19.3 to 19.5 s in 5 runs |
| Publish that tree | 17,940 ms | 2,046 ms | 3 of 3 | 17.9 to 18.1 s in 5 runs |
| Merge 150 changed folders, PostgreSQL | 2,930 ms | 1,336 ms | 3 of 3 | +1% |
| Publish 150 edited files, PostgreSQL | 4,067 ms | 828 ms | 3 of 3 | 0% |
| Merge 2,048 changed folders, SQLite | 249 ms | 189 ms | 3 of 3 | 0% |
| Publish 2,048 changed folders, SQLite | 223 ms | 170 ms | 3 of 3 | -1% |
| First listing of 10,000 files in one folder, PostgreSQL | 1,519 ms | 824 ms | 5 of 5 | not run |
| 60 Commits beside a third client, PostgreSQL | 4,136 ms | 3,240 ms | 3 of 3 | -3% |
| The same, p95 of one Commit | 187 ms | 137 ms | 3 of 3 | 0% |
| Unmount, SQLite | 102 ms | 71 ms | 3 of 3 | -3% and +16% |
| Unmount, PostgreSQL | 61 ms | 43 ms | 3 of 3 | not run |
| Write a 100 MiB file, peak memory of the worker | 379 MiB | 177 MiB | 3 of 3 | 0% |
| The same, peak memory of the command | 511 MiB | 310 MiB | 3 of 3 | 0% |

- **The same as before:** import, mount, reads, small writes, Commits of one
  Workspace, the time to write a 100 MiB file, and the first listing of 2,000
  files in 100 folders on PostgreSQL.
- **Slower:** the first listing of 10,000 files in 200 folders on SQLite, by 4 to
  7% (about 25 ms), in 14 pairs in each order on a busy computer. 2.0.1 against
  itself differed by 5% there in 8 pairs, so the cost is near the noise. The second
  listing was 3 to 7% slower, and the daemon's peak memory about 1 MB higher.
- **More memory:** with 2,048 changed folders on SQLite, the worker's peak went
  from 36.3 to 39.0 MB in the merge (3 of 3 pairs) and from 34.3 to 38.4 MB in
  the publish (2 of 3).
- **Slow in both:** `project export` of 2,400 files from PostgreSQL, 29 s.

The merge and publish cases of 150 and 2,048 folders are
[`merge.py`](../../../perf/layerfs-project-527/merge.py), the 60 Commits are
[`lane_contention.py`](../../../perf/layerfs-project-471/lane_contention.py), and
the 100 MiB file is [`calls.py`](../../../perf/layerfs-project-510/calls.py). The
other scripts, and the raw results of every case, are in
[`perf/release-2.0.2`](../../../perf/release-2.0.2/README.md).

## What was tested

On 2027-01-01, on Linux x86_64 (Debian 13, kernel 6.12), with SQLite and
PostgreSQL 17, on this version of the source: `5de12de3fb`, the change that adds
the warnings, and the version number. Only documents changed afterwards. Every
step of the long tests ran (`--all-steps`).

| Check | Result |
| --- | --- |
| `tools/test_container.py default --all-steps`, without mounts | 6,027 passed |
| The same, mounts | 392 passed, 1 failed; run again: 393 passed |
| The same, fault switches | 121 and 6 passed |
| Clippy of the whole workspace, and `cargo fmt --check`, on Linux arm64 | pass |

The test that failed once is
`custody::kernel_forget_arrives_on_a_live_connection_with_its_exact_decrement` of
`layerfs-daemon::kernel`. It waits 3 s for the kernel to give memory back. It then
passed 25 of 25 times alone.

The same tests, without every long step, ran on Linux arm64 (Docker Desktop)
before the last changes to the warnings: 6,025 passed and 1 failed without mounts,
and 393 passed with them. The failure,
`observed_reach::only_a_dial_no_server_answered_is_not_connected`, needs a network
where an unknown host name does not resolve. It passes on x86_64.

**Not run:** the test suite on macOS, the tests that need a bucket or a running
machine, the load tests, the `@layerfs/node` tests, and `tools/live_test.py`. One
required test of `layerfs-api::sandbox`,
`exec_background::workspace_exec_answers_on_root_exit_reports_output_held_and_cancel_ends_descendant`,
did not run on either computer: it needs a built LayerFS to mount with.

## Known problems

The [release policy](../../policy/release-policy.md) asks for no open issue that
loses data. 2.0.2 was released with the ones below still open, by the owner's
decision.

- [#1901](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1901): grouping a `/.lww` that both sides removed can overwrite an edit.
- [#1590](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1590): `branch merge --units` can drop a file that its answer says was kept.
- [#1631](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1631): `file apply` with `"recursive": null` on an `rm` removes a whole folder.
- [#1621](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1621): on a Mac host mount, names in decomposed Unicode fail to open and get a second file on write.
- [#1811](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1811): `file apply` accepts incomplete Base64 and can shorten a file.
- [#1842](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1842): on a Mac host mount, a rename onto an existing `.nfs*` name can lose the renamed file.
- [#1856](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1856): `--unchanged-since` does not see that another hard link of the file changed.
- [#1922](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1922): `branch publish` refuses a Branch that already contains `main` through a merge.
- [#1749](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1749): the merge in a `workspace commit` can leave out uncommitted files when the other side replaced their folder or removed a hard link.
- [#1264](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1264), [#1549](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1549): work repeated in Saves and small-file reads, which costs time.

All three problems that the 2.0.1 record lists as errors are fixed: #1426 (#1678),
#1565 (#1589) and #1577 (#1579). The
[2.0.0 limitations](../../versioned/2.0.0/limitations.md) still apply.
