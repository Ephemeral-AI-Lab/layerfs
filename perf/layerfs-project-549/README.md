# First-scan component comparison for layerfs-project#549, PR 1

This Linux mini benchmark measures GNU grep on Docker FUSE, SQLite Normal,
release builds and no writeback. Use the same mounted_commit test probes
on main and the candidate. Only production code differs between arms.
The synthetic tree models the issue's scale, not its file distribution.
It has 43,324 distinct 11,541-byte files in 5,416 folders, eight per
folder except the last. Every file ends with its own unique matching
line. Compare sorted output to every expected path and line.

Build the test executables with cargo test --release --locked -p layerfs-daemon
--test mounted_commit --no-run. In an isolated disposable Linux container
with /dev/fuse, run the comparison script with the main and PR executables.
Prepare one sealed SQLite master, copy it for each fresh process and evict
file pages with POSIX_FADV_DONTNEED. Require zero resident bytes by fincore
before opening the Store. A new Workspace gets one scan. Use the same data
and eviction check for one native container filesystem control. No system
cache drops. Native directory metadata may be resident.

Time only LC_ALL=C grep -r -F -n -- MATCH549 . from spawn to exit and
output collection. Exclude setup, mount, verification and teardown. Count
opcode deltas on the scan's own mount, including asynchronous releases
before teardown. Record raw ns, opcodes, binary hashes and output
verification. Allow 25 seconds per scan and 120 seconds per test process.
Run a main/main noise pair first, then main/PR, PR/main, main/PR.
Keep all samples. Report medians of the three measured rows per build,
main median divided by PR median, and 1 minus PR/main for request savings.
If the two noise timings differ by over 15% of the faster row, treat timing
as exploratory. No speed gate. Require correct output, fewer requests,
at most one OPEN and no RELEASE on PR 1. Keep the transcript alongside
this plan. This measures a mounted scan only, excluding SDK and launch costs.

Separately run a seeded 1,200-round merge stress test on both builds.
Fail on unexpected I/O, a broken mount, a failed publication, or incorrect
data. Compare the final live tree with an independent fresh mount.

## Run on 2 January 2027

Release, Rust 1.85.1, GNU grep 3.8, Linux 6.6.87.2 WSL2 x86-64,
Docker CPUs 8–15, network disabled. The Docker image digest was
`sha256:ce3c966ffadd1c383c7083bd0f0d7adf39569e41ca3e6f01a536031d3ccb78f4`.
No competing build in either task ran during timing. Host load was
uncontrolled. Both test binaries ran the same probe. The baseline only
adds the test harness to LayerFS main `32f4185454d2c5` (upstream
`baf7444844f0`). LayerFS source snapshots with the probes were
`12ac6169de584c` and `1216f0646354c8` respectively. See
[the raw transcript](results.txt) for binary and Store SHA-256, cache
checks, verification times and all opcode counts.

| First scan | Main, s | PR 1, s | Main requests | PR 1 requests |
| --- | ---: | ---: | ---: | ---: |
| 1, main first | 12.612 | 9.652 | 200427 | 113780 |
| 2, PR first | 13.152 | 9.965 | 200432 | 113779 |
| 3, main first | 12.801 | 9.921 | 200428 | 113779 |
| Median | 12.801 | 9.921 | 200428 | 113779 |

Time fell 22.5% (1.29× throughput). The main/main noise pair was
13.442 s and 12.812 s, a 4.9% spread. The single native container
filesystem reference took 8.594 s with zero resident file bytes.
This reference includes cold storage reads for thousands of separate
files. The synthetic data is highly compressible. The absolute times
and native gap do not predict those of a real node_modules tree.

First-scan requests fell 43.2%. OPEN went from 43324 to 1 and RELEASE
from 43324 to 0. This explains 86647 of the 86649 fewer requests.
The median READ count fell by two. LOOKUP stayed at 48740. All six
accepted scans verified all 43324 lines. The comparison covers the
mounted command only. No SDK or PostgreSQL timing was taken.

**Invalid attempt.** A 118 s outer timeout covering preparation, the
native run, noise and all pairs interrupted pair 2. Cleanup raced the
first arm, adding 3578 unlinks and 447 rmdirs to its disposable mount.
That 9.879 s row is invalid. No result from that pair was kept in the
medians. The unchanged sealed master and binaries were verified by
hash. Pair 2 started over and pair 3 completed in order on fresh
copies. The script now separates stages and leaves cleanup to container
removal so no timeout handler walks a live mount.

**Correctness.** Both builds passed 1200 seeded rounds with 2400
publications, including 1802 merges each. Each round changes disjoint
directories concurrently and randomizes the order of publication.
Two readers run across installs. The test checks names, bytes, link
identity, Workspace health and final tree equality against both the
published root and a fresh mount. Neither reader reported ESTALE.
The distinct same-inode collision test reproduced EIO and a broken
Workspace on main with the test-only probe at `12caccda833b2d`.
PR 1 refuses the conflicting Commit before publication, retains the
edits, and installs successfully after FORGET. This reproduces the
reported failure mode independently of the original untraced event.

### Reproduction

In a disposable Linux container with FUSE, bash, Python 3, fincore
and GNU grep, pass absolute paths to the two test executables.
Use a fresh scratch location. Run each stage once, in order.

To check the publication guard separately, run the following test on
the candidate before timing. It holds a file open across unlink while
the other Workspace adds a hard link. The test checks that the rejected
Commit leaves the branch head and the local edits intact, then retries
after the last reference drops. The randomized test below uses disjoint
directories, so passing it alone cannot establish this property.

```bash
timeout -k 1 118 "$pr" --exact no_open::a_merged_link_waits_for_the_last_orphan_reference --nocapture
```

```bash
for stage in prepare noise pair1 pair2 pair3; do
  timeout -k 1 118 bash compare.sh "$main" "$pr" /tmp/scan549 "$stage" || exit
done
timeout -k 1 118 "$main" --ignored --exact random_merge::two_way_merges_under_readers --nocapture
timeout -k 1 118 "$pr" --ignored --exact random_merge::two_way_merges_under_readers --nocapture
```
