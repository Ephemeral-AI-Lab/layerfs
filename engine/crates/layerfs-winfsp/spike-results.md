# #1217 native Windows experiment

Local record on 2026-12-25. The test host reported Windows 10.0.26300 x64, AMD Ryzen 9 7940HX, WinFsp 2.2.26323, Rust 1.85.1 MSVC and VS 2022 toolset 14.44.35207. Ubuntu WSL2 hosted PostgreSQL 17.12 on loopback port 55417. WinFsp and the filesystem process ran on Windows. No WSL share, FUSE translation, workspace Exec or project CLI mount was used.

## Functional result

The Windows process opened the private PostgreSQL Store, bound project `spike` Branch `work`, acquired its root, prepared serials, established the kernel mount and served drive R. The PowerShell process opened and renamed a file while retaining a reader. The file ID stayed stable. The Commit advanced the Branch. Both launchers exited with no retained file contexts or non-root lookup references. A new launcher with a new PostgreSQL container on the same Docker volume recovered all 1,048,765 bytes of `d01/final-check.bin` and found no old name.

* Base Git revision `d96f648cced87224279e3f9e7fa547665ced449f`, local branch `spike/1217-windows-winfsp`. CLI `5e282a3e67c9d504a306e031bad440c3ad9ce3a3` managed the separate source project `dev1217/layerfs` Branch `winfsp-1217`.
* Final release source export `127cd1346ebfda475b0741240e91d854b30dd4e9bf6c4f1fb7007b9513ca05fe84`. Executable SHA-256 `9978B548162463B544FF2ACC35EF04C0F8BA2221822D5C71911376823FA3F5D0`, Cargo.lock SHA-256 `50C3EF565465C12F35A9BE57A94AB14DE361CB97131EBD64EE74D847DB9415F6`. The later launcher fix isolates the helper process's stdin. Launcher SHA-256 `0AF5100B7A85EC48AC289B0D11497AFF9893C85D83E775224B0C4DF3C9D65AF3`.
* Final file ID `0x6042`. Fixture Commit `1279e21d9f37a6e5a024302c5025a7e1adf2e9cb1ae88073dcce80c01a593fb811`. This functional check used the saved fixture and has no performance credit.
* Linux `cargo test --locked -p layerfs-store-service --test mount --no-run`, then the same selection under a 115 s timeout with `-- --test-threads=1` and a dedicated PostgreSQL database. 18 passed, 1 ignored (requires a relink replay Store), 0 failed. SQLite used Normal. Durable execution was NOT_RUN, disabled by the owner.
* Windows boundary scan passed on 2,060 production files. All 57 Python boundary tests passed. Rustfmt, Ruff 0.17.2 and Git whitespace checks passed. Native compilation retains unused-code warnings for Unix-only capabilities. The full product suite, broader Windows compatibility and independent ACL tests were not run.

## Single development sample

One custom case `1217-native-tree-01`, no comparison or performance gate. The component timers are from the earlier source export before moving Windows queries to a separate crate. The later release gets no timing credit from them.

| Operation in order | Time in ns | Observation |
| --- | ---: | --- |
| Native mount through dispatcher start | 94,509,400 | Includes opening the Store and binding. Excludes process launch. |
| First recursive enumeration plus payload probes | 436,846,900 | 16,384 distinct paths. Checked one 4 KiB file in each of 64 directories, 262,144 bytes total. |
| Commit after write and rename | 52,077,700 | One producer, one new Commit. |
| Separate fresh-process verifier | 189,595,900 | Restored the renamed Unicode file and checked its parent, under 10 s. |
| Whole verification command | 1,459,899,900 | Includes both processes and teardown, under 15 s. Database already running. |

The cumulative time from just before launching the first process through the read was 655,646,700 ns, and through the Commit 761,130,300 ns. The intervals overlap. The second mount was for correctness only. The source tree was generated as in `fixture.sh`, with 67,108,864 logical bytes. The fixture's PostgreSQL relation files, including indexes and auxiliary forks, occupied 7,487,488 bytes before the sequence and 7,577,600 after. This is not whole-server storage.

**Cache eligibility is INCOMPLETE for independent cold phases.** Before the sequence, a checkpoint and PostgreSQL 17 `pg_buffercache_evict` evicted 886 buffers for this schema only. WSL `POSIX_FADV_DONTNEED` on all 115 relation files followed by `mincore` and a PostgreSQL buffer check found 0/1,828 guest pages and 0 shared buffers resident. No global cache drop was used. The underlying Windows virtual disk cache was unverified. Shared catalogs were outside that check. Read and Commit followed mount in the same process. These numbers describe one cold-start sequence. No separate cold-Commit or benchmark qualification is claimed. Defender antivirus, real-time and on-access scanning all reported off. No exclusions or protection changes were made.

* Private checkout target and exclusive measurement lock. No concurrent build for the sample. Unrelated host activity was uncontrolled. The existing LayerFS Docker machine stayed available.
* Source export `1255f89ec60382a47dfcb7eef0e611868e574e5e28b9ba40bbd6b52c9fbdebdbb1`, harness export `12f2bd00b3a151772c6c75dab58fd36cd20fed170e54ab4ed4936aeee10fe142ee`. Windows release SHA-256 `EAD27AA957C2DD35F28A85D2CB55C8058DFBFE8D04AE7BEA351E919EAA4212D6`, lock `2516C41ED5C6D4FABBFDD42D76DBB99C803CA404ED7D35F8FA367D13A5DEC69D`, verification script `F2F516ADD0F707431DF8ECE5E6AE9B3E6B86134375CFE8524A807C4159A38D12`. Linux initializer SHA-256 `51fcd17a89670ef9a94949b47657409d781aa3dc1971160d106f02ae6ba666bb`. PostgreSQL image ID `sha256:b05ed042e6779f57c6a9b67eb475035c254a7ac8b6dfb1280491aa5bd83da3b8`.
* Command `.\engine\crates\layerfs-winfsp\verify.ps1 -Schema spike1217_sample1`. Host receipt directory `%TEMP%\layerfs-1217\sample1-ready`. The wall timer and cache records were saved there. The component lines below were captured from console output.

```text
READY R: mount_ns=94509400
entries=16384 bytes_read=262144 read_ns=436846900 cumulative_ns=655646700
rename_id=0x0000000000004042
COMMITTED commit_ns=52077700 id=CommitId(123a4605586c78b3172132293462129ea0b941f21c16a9a6be6417729bdab22502)
through_commit_ns=761130300
UNMOUNTED opens=0 lookups=0
READY R: mount_ns=85561300
UNMOUNTED opens=0 lookups=0
verified_fresh_process_ns=189595900
wall_ns=1459899900
```

## Failures retained

Early development probes hit a narrow SDK device string, then the Unix random-source path during Commit admission. These were fixed before sampling. The first harness preflight failed in 545,781,600 ns because PowerShell resolved a drive before it existed. No mount, read or Commit ran. After correcting path composition, residency was checked again before starting the only sample. The later launcher tests exposed lost commands on redirected stdin. The WSL keepalive process had inherited the stream. Separate mounts found neither attempted test name persisted. The corrected launcher passed with a fresh file and explicit Commit acknowledgement.
