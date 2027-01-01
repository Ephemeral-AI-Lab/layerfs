# Store move experiment for layerfs-project 473

Run on Linux in an isolated sandbox with Python 3.11 and a private ext4 HOME.
Use two absolute paths to matching release CLI and worker builds. The worker
runs from the same executable as its caller. Set LAYERFS_CALLER explicitly.

    python3 move.py MAIN CHANGE MAIN_ID CHANGE_ID MIB

Run main against itself before comparing. Use 30 and 300 MiB. The script
creates fresh homes for three alternating pairs, verifies branch heads and
exported bytes and prints all samples. Use the same three pairs at 1024 MiB.
Time covers the two move calls, excluding setup, eviction and verification.
Only the input and SQLite payload pages are evicted and checked before each
phase. Metadata, executable and host caches are uncontrolled. RSS is the
loopback worker after the return move and its process high water mark.
CPU includes the worker and CLI child processes. This does not test power
loss or measure production network performance.

## Matched main comparison on 2026-12-29

The two builds use the same main (3271bcad461c2d). The candidate
12cb2713f99d2b includes the framing change and precedes the additional
record checks from review. Both were built with the following command.

    cargo build --locked --release --features layerfs-cli/tls -p layerfs-cli --bin layerfs -j 13

| Out and back | Median ms | Median CPU ms | Median worker peak KiB | Paired time differences in ms |
| --- | --- | --- | --- | --- |
| 30 MiB main/main | 743 → 606 | 668 → 591 | 33540 → 33972 | −108, −110, −148 |
| 300 MiB main/main | 4587 → 4680 | 4176 → 3780 | 33152 → 33792 | +948, −2009, +93 |
| 30 MiB main/change | 571 → 680 | 480 → 473 | 34400 → 25728 | +135, +109, +5 |
| 300 MiB main/change | 4570 → 4106 | 3741 → 3266 | 33792 → 33024 | +9, −918, −1412 |

All 48 moves verified exported bytes, heads and source retirement. One
300 MiB control attempt failed eviction and was repeated. Load ranged from
44 to 59 on 48 logical CPUs. The 30 MiB candidate was slower in each pair
and one 300 MiB peak reached 47484 KiB. These runs show lower median CPU
and worker memory but cannot establish a consistent speed or RSS improvement.

The same release binaries also passed in both mixed CLI and worker orders
at both sizes, with 12 verified exports and remote edits of 65535, 65536
and 65537 bytes. Both revisions shared the saved build identity.

SHA-256 in main and candidate order

    187d97776f62c4f39f112e1d208c6e5b4e76b6b1eed6dcc39fb63fc0fa2bb488
    2d17b5b87dbb77cf253f79e5c1793232badefeef5f06ecfbb43df116435f2c57

## Earlier exploratory runs across different bases

[Every sample and release binary hash](result.json) is included. Each pair
lists the baseline first regardless of execution order. The baseline is
source main at task start, 32ba6c2284b152. The final measurement uses
1254c2a60ec1b2 including two intervening main updates through 3202fc94720e3a
(merge planning and workspace teardown). The builds share the saved build
identity. Use the source commits and executable digests to tell them apart.

| Out and back | Median ms | Median CPU ms | Median worker peak KiB | Paired time differences in ms |
| --- | --- | --- | --- | --- |
| 30 MiB control | 355 → 352 | 329 → 320 | 34176 → 33956 | −9, −1, 0 |
| 300 MiB control | 3108 → 2887 | 2886 → 2764 | 34180 → 34176 | −283, −173, +616 |
| 30 MiB final | 431 → 388 | 384 → 345 | 34560 → 25728 | −57, −47, −29 |
| 300 MiB final | 3452 → 2727 | 3139 → 2562 | 33792 → 32496 | −903, −596, +76 |

The intermediate reply-only version 125642118a2393 saved memory but had
slower medians (409 → 675 and 3026 → 3066 ms). The final build also avoids
copying a large attachment into a contiguous caller frame on a known route.
One 300 MiB baseline Store occupied one extra 4096-byte page. All other
paired sizes matched. Head and exported digest checks passed for each arm.
CPU and worker peak RSS fell in every final pair. Wall time varied, especially
at 300 MiB. These three pairs per size cannot establish a latency guarantee.
The payload files were evicted. Other cache state was uncontrolled, so
these are exploratory comparisons. The loopback worker did not need the
Sandbox network firewall, which was unavailable on the runner.

## Recovery decisions for the integration

The issue inventory still has 26 compatibility and recovery cases. The
following changes reduce work within them. Existing readers retain their
inputs. No new record format, recovery registry or retry was added.

| Area | Change and required evidence |
| --- | --- |
| #513 | Pin the checkpoint entry once. Last lease release checks ownership under the unlink lock. Retain PID evidence and the worker close fence for existing readers. |
| #514 | Clean remove writes its intent once instead of twice, excluding worker handoff. Retry reads the original pending copy IDs. A binding, location, intent or pending set change before deletion refuses the operation. |
| #514 | Clean move still writes five times. Starting at send before snapshot created a false cleanup obligation on an untouched machine. Snapshot stays at check. Installation, authority switch and retirement keep separate proofs. No new power loss guarantee. |
| #515 | Admission rejects a different engine or binding. Compaction uses one request per run. Retain format, swap and original operation evidence for uncertain results. |
| #516 | Verify the staging digest before upload. Keep the sending marker for an uncertain bucket result. The local loopback test covers changed bytes. Live object rollback and lost publication still need remote tests. |
| #517 | SQLite repair reads the named main snapshot and checks the current record and liveness under lock. Preserve old incomplete indexes and deletion receipts across name reuse. |
| #518 | Keep existing wire and on-disk forms until mixed-version lifetime, crash, disk-full, bucket and power-loss evidence permits retirement. |

The admission tests use a process gate to kill removal before deletion,
change the binding, and recreate the Store before upgrade. The attachment
tests cover exact wire bytes, partial writes and a lost caller connection.
