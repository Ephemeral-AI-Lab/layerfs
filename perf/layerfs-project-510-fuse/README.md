# Linux FUSE follow-up for project issue 510

The saved two-Store test build of
`127131bb3960eeedad5d7d5c70a948f493c7ea1a5a60497c9bd4677b35efc06fde`
matches the contents published on dev/layerfs as
`32c2d3ba1507d193bb24b5b45ecdbe4b93a5d11e6e1c070815a02159d07cabd41f`.
This check covers that tree before the subsequent #473 change.
The build's embedded Git identity is fixed. Do not install it.

## What happened

Of 265 distinct failures saved by rust_build.py for the restricted Sandbox,
248 were in layerfs-daemon and nine were in four layerfs-sandbox programs
listed below. Checking those 257 names against the FUSE runs found 256
passes (247 daemon and nine Sandbox). See results.tsv. The other eight
failures were outside this comparison. Leave the original run intact.

* The kernel suite passed 32/32. A separate ready-mount probe saw Linux
  FUSE ABI 7.39, filesystem fuse, source layerfs, two receiver loops, 177
  requests and 168 completions at drain with no active or retained work.
  All three forget-underflow cases passed a separate targeted run.
* The user daemon passed 8/8 on a fresh device. The four Sandbox programs
  passed 9/9 including lost replies, observed Commit and resource failures.
* The stalled unmount suite passed 6/7 on both this tree and pre-change
  main `32c0d2e0c96cc2d1e5cf1b73e0172f13987921c75978d78a0cb51071207f0c0d2b`.
  In stalled_abort_facts_survive_a_second_drain_stop, the test's own
  support/kernel/abort_write.rs:82 got EBUSY (16) creating a seccomp
  NEW_LISTENER. The simulated second drain stop is unverified. Removing
  Docker's seccomp profile in a separate disposable container still left
  one inherited filter and gave the same error. Recheck on a Linux kernel
  permitting the listener. No host security settings were changed.
* In mounted_commit, 51/52 passed together. The Python SQLite fixture
  in failures::f5_store_busy_inside_the_producer_is_settled_and_releases_both_owners
  saw a locked database setting up BEGIN IMMEDIATE. It passed twice alone
  and once on pre-change main. This is an isolated pass, not a clean suite.
* The runner requires Cargo's build-target/tmp. The first unmount run
  without it failed five fixture creations. All 16 passed with it.
  Running user-daemon tests again after other programs changed the private
  device to 0600 gave five permission failures. A second fresh container
  with 0666 passed 8/8. Run fuse_user first or in a fresh container.
* UID 0 is invalid for application and the unreachable-PostgreSQL setup
  in store (16 and one setup failures). Application passed 45/45 under
  501:20. The two previously failing mounted cases in store require root
  and passed as root, the other 49 passed as 501:20. The zero-test
  daemon_fault_fuse executable adds no coverage. Ignored tests remain
  ignored. No timing, live database or macOS claims.

## Reproduction

Use the matched test binaries in SHA256SUMS from the Linux LayerFS build
Sandbox (Rust 1.85.1, cargo test --locked --workspace --features
layerfs-cli/tls --tests --no-run). Match the source via the build pointer,
not the CLI version. For the before comparison, fork at the pre-change
main above and rebuild the two daemon tests with the same settings.
The baseline hashes are

    1d0db0df70a4577501d9988c7ba669671eeb86ba48024ef1928f1ac618187075  deps/unmount_stalled-b46353143cd54fea
    550ad475aaa5c9d69b85b74f1a6c16f853997eee5a173366a617cd2e7a49128d  deps/mounted_commit-2aaf0db2b1a7d5ee

The standard Sandbox is UID 501 with no capabilities, no fusermount3
and /dev/fuse 0600 owned by root. Use the owner's authorized disposable
companion on Linux. Here the kernel was 6.6.87.2-microsoft-standard-WSL2
and the local Debian 12 image with fuse3 and Python was
`sha256:9dcd2c2b680c9c3b6435892d65b03b435b7e9d635654f6b46a03898677b11151`.
Use only verified binaries. Supply no host binds, network, credentials,
development Stores or Docker socket. A private volume provides ext4.

    docker run --rm -d --name "$box" --network none --device=/dev/fuse \
      --cap-add SYS_ADMIN --pids-limit 768 --memory 5g \
      --mount type=volume,target=/layerfs --env LAYERFS_CALLER=codex_510fuse \
      --env LAYERFS_ROOT=/layerfs/root --env TMPDIR=/layerfs/tmp \
      -w /layerfs/workspaces/build-target/debug "$img" sleep 7200
    docker exec "$box" sh -ec 'mkdir /layerfs/root /layerfs/tmp ../tmp; chmod 1777 /layerfs/tmp ../tmp'

Transfer just the named binaries from build-target/debug preserving
relative paths. For example use tar in layerfs workspace exec and pipe
base64-encoded segments (720 KiB raw per command, below the output limit)
through base64 -d into docker exec -i. Verify the archive checksum before
extraction and executable hashes afterwards. Use this command for each
program with its exact relative path from SHA256SUMS.

    docker exec -e LAYERFS_TEST_DAEMON=/layerfs/workspaces/build-target/debug/layerfs-daemon \
      "$box" timeout -k 5s 120s "$program" --test-threads=1

The programs in results.tsv were run as root (test code drops privileges
where needed), with one test thread per program. Several different
programs ran concurrently. For application and non-mount store checks set
--user 501:20 with a private writable HOME and LAYERFS_ROOT. For a single
case append its full name and --exact. Stop the disposable container
afterwards. This procedure leaves the development machine unchanged.
