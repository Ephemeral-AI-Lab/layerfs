# LayerFS 2.0.1 (v2.0.1)

> **Status:** Release record for LayerFS 2.0.1, published as the GitHub release
> [`v2.0.1`](https://github.com/Ephemeral-AI-Lab/layerfs/releases/tag/v2.0.1).
> Its public text is [github-release.md](github-release.md). The
> [2.0.0 manual](../../versioned/2.0.0/README.md) covers it.

## What 2.0.1 is

The work merged into `main` after `v2.0.0`: 199 commits up to `5994648dfa`,
and the change that adds this record. It is the first 2.0 release with prebuilt
binaries: macOS and Linux, x86_64 and arm64, installed by
[`install.sh`](../../install/README.md#install-a-release). The npm packages are
not published.

## Compatibility

A patch release normally keeps the Store format and the calls. This one does
not, in two places:

- **PostgreSQL Stores go from schema 6 to 8.** 2.0.1 refuses a 2.0.0 Store until
  `layerfs store upgrade <store>` has run. The upgrade is one way: 2.0.0 refuses
  the Store afterwards. SQLite Stores keep their schema.
- **The streamed output of `workspace exec` is removed** (#1276): `--stream` on
  the command line, and `stream`, `stdout` and `stderr` in Node. The output is in
  the answer, or in the file it names when it is over 1 MiB.

## What was tested

On 2026-12-26, on Linux arm64 (Docker Desktop, kernel 6.12), from one build of
every test with the 2.0.1 versions. The later commits of this change touch no
Rust source.

| Check | Result |
| --- | --- |
| `cargo test --locked --workspace --tests --no-run`, Clippy, `cargo fmt --check` | pass |
| Quick set (`ci_tests.py filter fast`), with PostgreSQL 17 | 4,821 tests: 4,816 passed, 5 failed (below) |
| Slow set (`filter nightly`, turn 1 of 5) | 910 of 910 passed |
| Linux mount set, a container for each of its 100 groups | 96 groups passed; the 19 tests that failed in the other 4 pass when each runs alone |

The five failures of the quick set come from the test setup:

- `layerfs-store::postgresql` `observed_reach::only_a_dial_no_server_answered_is_not_connected`
  needs a network where an unknown host name does not resolve. It passes there.
- Four `login::` tests of `layerfs-api::postgres` need a PostgreSQL server that
  accepts any password. Ours checked passwords, so what they test is **not
  verified** for this release.

In the mount set, 13 of the 19 tests shared a folder with others in one process,
and 6 did not find `cargo` at the path they were built with.

**Not run:** the test suite on macOS and on x86_64, the other four turns of the
slow set, the `@layerfs/node` tests, tests that need a second PostgreSQL server,
and the benchmarks. This release makes no measured speed claim; the pull request
of each change has its own measurements.

## Known problems

- [#1426](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1426): a Linux mount can answer every request with an I/O error after a very large parallel delete. That mount does not recover and refuses even a forced unmount, so its uncommitted changes can be lost. Mount the Branch again as a new Workspace.
- [#1565](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1565): a Commit can publish unresolved conflict markers through a hard link.
- [#1577](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1577): `commit diff --with patch` leaves out added and removed empty files.
- [#1264](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1264), [#1549](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1549), [#1550](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1550): work repeated in Saves, small-file reads and lookups, which costs time.

The [2.0.0 limitations](../../versioned/2.0.0/limitations.md) still apply.
