# WinFsp multi-window write results

On 2026-12-26 all six [registered rows](measurement-append.md) and
their independent verifiers passed on Windows x64. B predates the
partial-write fix. C includes it. In the normal successful path C took
18.07 ms less from mount through Commit on PostgreSQL and 19.16 ms
more on SQLite. The SQLite checkpoint interval grew by 0.61 ms end to
end. Every paired change stayed below its joint flag threshold.

These are single observations in a fixed order. Differences in mount
time dominate both Commit comparisons. In X the faster mount offset
most of the additional 9.79 ms in writes and 3.28 ms in export. The
local comparisons cannot establish either a causal improvement or a
production performance bound. The [capacity test](../../../control/crates/layerfs-windows/tests/winfsp_capacity.rs)
is the separate proof of the failure path.

## Results

Product = mount + writes + Commit (Q) or checkpoint (X). No separate
warm read is credited. The command wall includes teardown. The
independent verifier starts a new process. The SQLite controller also
includes serial transport. The command and independent proof fit the
15 s and 9.5 s limits on both clocks. The two X verifiers each checked
both the original Branch and recovery. All Q verifiers checked the
committed result. Every view passed the registered 16,384-name,
64-probe and exact-content checks with clean teardown.

| PG-Q | B | C | C − B | Change |
| --- | ---: | ---: | ---: | ---: |
| Mount ns | 215838800 | 196569200 | -19269600 | -8.93% |
| Writes ns | 34550700 | 34215900 | -334800 | -0.97% |
| Commit ns | 37974900 | 39507800 | +1532900 | +4.04% |
| Product ns | 288364400 | 270292900 | -18071500 | -6.27% |
| Command wall ns | 1267366200 | 1235740600 | -31625600 | -2.50% |
| Verifier wall ns | 1401663700 | 1374137900 | -27525800 | -1.96% |
| Working set B | 25731072 | 25833472 | +102400 | +0.40% |
| Lifetime peak B | 28254208 | 29315072 | +1060864 | +3.75% |
| Workspace B | 1048576 | 1114112 | +65536 | +6.25% |
| Store before B | 15421440 | 15421440 | 0 | 0.00% |
| Store after B | 15691776 | 15691776 | 0 | 0.00% |

| SQL-Q | B | C | C − B | Change |
| --- | ---: | ---: | ---: | ---: |
| Mount ns | 587874380 | 600109390 | +12235010 | +2.08% |
| Writes ns | 91444740 | 92696240 | +1251500 | +1.37% |
| Commit ns | 64332080 | 70010540 | +5678460 | +8.83% |
| Product ns | 743651200 | 762816170 | +19164970 | +2.58% |
| Command wall ns | 3240498900 | 3312659700 | +72160800 | +2.23% |
| Verifier wall ns | 3941319500 | 4221855000 | +280535500 | +7.12% |
| Controller ns | 3302434559 | 3376157396 | +73722837 | +2.23% |
| Controller proof ns | 3966940419 | 4253358886 | +286418467 | +7.22% |
| Working set B | 21811200 | 21770240 | -40960 | -0.19% |
| Lifetime peak B | 22085632 | 22630400 | +544768 | +2.47% |
| Workspace B | 1048576 | 1048576 | 0 | 0.00% |
| Store before B | 3358720 | 3358720 | 0 | 0.00% |
| Store after B | 3325952 | 3325952 | 0 | 0.00% |

| SQL-X | B | C | C − B | Change |
| --- | ---: | ---: | ---: | ---: |
| Mount ns | 602164680 | 589700120 | -12464560 | -2.07% |
| Writes ns | 93954280 | 103740500 | +9786220 | +10.42% |
| Export ns | 36410380 | 39694530 | +3284150 | +9.02% |
| Product ns | 732529340 | 733135150 | +605810 | +0.08% |
| Command wall ns | 3228066100 | 3293398100 | +65332000 | +2.02% |
| Verifier wall ns | 6536312200 | 6478663000 | -57649200 | -0.88% |
| Controller ns | 3288203111 | 3370350749 | +82147638 | +2.50% |
| Controller proof ns | 6578566180 | 6513010317 | -65555863 | -1.00% |
| Working set B | 17248256 | 17416192 | +167936 | +0.97% |
| Lifetime peak B | 17997824 | 18112512 | +114688 | +0.64% |
| Workspace B | 1048576 | 1048576 | 0 | 0.00% |
| Export B | 790528 | 790528 | 0 | 0.00% |
| Store before B | 3358720 | 3358720 | 0 | 0.00% |
| Store after B | 3325952 | 3325952 | 0 | 0.00% |

Workspace and export are NTFS unnamed data cluster counts times 4,096.
These are allocation snapshots. For example 790,528 B means 193
allocated clusters, distinct from the length of the edited file. SQLite
Store sizes include sidecars. The 32,768 B shared-memory file in the
closed input is absent after teardown. PostgreSQL uses allocated blocks
in the target database directory at the cold boundary and after the
measured invocation. The PostgreSQL C Workspace used 16 additional
clusters and its filesystem process lifetime peak grew by 1,060,864 B.
Working sets exclude client, operating system and database processes.
The registration specifies all [scope exclusions](measurement-append.md#source-and-controls).
These results do not change the allocation limitation on [v1](measurement-results.md).

## Input and execution record

[Console receipts and trace summaries](append-observations.txt) preserve
the order and original SHA-256. Text uses LF for publication. Each trace
digest covers the uncompressed file. The two input columns below are
resident pages / shared buffers on PG and overlapping Store reads
before launch and through the command on SQL. The final column counts
**all** data device reads in that interval, including filesystem work.
The readiness probes are outside the product timer.

| Row | CPU % | Free KiB | Before | Through command | Device read bytes |
| --- | ---: | ---: | ---: | ---: | ---: |
| PG-Qb | 6 | 5410016 | 0 / 0 | n/a | n/a |
| PG-Qc | 2 | 7008976 | 0 / 0 | n/a | n/a |
| SQL-Qb | 0 | 1276852 | 0 | 193 | 1220608 |
| SQL-Qc | 1 | 1246580 | 0 | 194 | 1224704 |
| SQL-Xc | 1 | 1246672 | 0 | 149 | 1040384 |
| SQL-Xb | 1 | 1292476 | 0 | 149 | 1040384 |

* Both PostgreSQL 17.12 copies matched the sealed master, then reported
  0 of 3,836 target database pages resident and zero target buffers.
  QPC was 10 MHz. The Windows host reported Defender and real-time
  scanning off. Other scanners and unrelated OS caches were uncontrolled.
* Each SQLite run used new byte copies of the powered-off Windows
  Server 2022 system disk and NTFS data disk. No restored RAM. The guest
  reported Defender and real-time scanning on, version 1.321.69.0,
  SysMain running and QPC at 100 MHz. No settings were changed.
* On SQL-Qb the readiness check expected S: but Windows assigned E:.
  Before starting the measurement, verify the test disk serial, label
  and partition offset, and assign S: in the same guest. This setup
  step also ran on the other three fresh guests. The receipt includes
  the original error. The table uses the successful preflight. Neither
  the command nor its verifier was repeated.
* Follow the [driver invocation](measurement-run.md#invocation) with
  the schema and action letters in the [registration](measurement-append.md).
  Use `PerfQ` and `VerifyQ` for both providers and `PerfX` and
  `VerifyX` on SQLite only. For these SQLite rows C prepared the
  fixture before sealing. SQLite Store profile was Normal, WAL,
  synchronous NORMAL. Durable execution is NOT_RUN — disabled by
  owner until explicit reauthorization.

| Input | ID or SHA-256 |
| --- | --- |
| Registration (LayerFS) | `12259c78dba6bfc39f7b492ff031ef8b2e4501362c2f75c405da4e1e222d7fa644` |
| PostgreSQL cluster | `12c87082454b4b2641fa57814bd17b8dccf6f7e882e35fe0b44b844c999a8873` |
| Windows system disk | `302f1499e4ea1a3fcf961d5a762ca90b86726d49104db744d4e1db45aaa73177` |
| NTFS data disk | `c910bfbda6937f8ea185552734553ec0ac63503de51777d5fffca9c76ba00938` |
| SQLite root | `6c9d8353918c4535610aae1c2de83ef2fd2b2d0107a09e80d6c655d683ccab33` |
| [Driver](tests/measure.ps1) | `0881ecc36ec57fa661ca143bb202b2ed78a8c5bd938738940b03e80e34894f42` |
| [Workload](tests/NativeWorkload.cs) | `5a0d1e6b4fc8a3c97db5b9e938fcfc846a51672845e6711a9f5a2d8abea0d427` |
| [Append and verifier](tests/AppendWorkload.cs) | `49752412bc99c8ff4cfb231522c077350dc2b948768899b2a00bd631930a9c80` |
| Guest measurement supervisor | `f4328c5c18f374f3c11d356a4a67ea8002a10c274c6158b98c84dc4abae43c54` |
| NTFS trace matcher | `dbd6ba521fea73f522a6355076a248d71e6768233d9067cac8bf80ddd12295ac` |
| [Report template](../../../docs/policy/benchmark_agent_report.md) | `11a84de85fd90f9ecb4080eba86d504f9ac2dd98288d4602602e56194d47d865` |
