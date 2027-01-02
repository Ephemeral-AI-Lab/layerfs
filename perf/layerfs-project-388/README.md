# PostgreSQL store/project verify (#388)

Reproduces the frozen cold-cache comparison between:
- **`main`** (`6ab3f8fb3350`, `bench-main-6ab3f8 @ 32e18acf1af971`)
- **Base `A`** (`172098711656c8cc7b945d29178901df0b802291`, `base-388-17209871 @ 325c8815a31d51`)
- **PR `B`** (`6e3a05743908508f127dd9128bc5edacfc753380`, `gh-388-pg-store-verify @ 12f12b2e04c24b`)
- **Candidate `C3`** (`gh-388-one-sweep @ 1283a775b45e97`, sha256 `e344448dd89cb6f3661f7f88ffb9085c9f310fbe9d76a1b9730894fa08c39bf9`) for all intact timings, wire, RTT, and `SIGINT` measurements
- **Post-damage-fix `C_fix`** (`gh-388-one-sweep-ship @ 1280972f21a650`, sha256 `ec50c34140958bbb03020d1e2840b35c0047e91d9b1d41afbe28f11dc1192166`) for the 24-case damaged-Store parity run (fixes the dangling `pack_id` branch in `store.rs:323-326`, unreachable on intact Stores)

## Fixtures (`13.1×` apart in pack bytes)

| Fixture | Packs | Pack bytes | Objects | Canonical bytes | Relation bytes | Projects | Roots |
| --- | ---: | ---: | ---: | ---: | ---: | --- | ---: |
| `bench_small` | 762 | 47,575,343 (45.37 MiB) | 8,192 | 133,321,390 | 53,149,696 | `bld`, `src` | 288 |
| `bench_large` | 2,658 | 623,099,040 (594.23 MiB) | 33,084 | 624,290,976 | 656,072,704 | `big` | 29 |

- **Cold raw binary `COPY` floors** (`mincore` verified `resident_bytes_after: 0`):
  - `bench_small`: `183.1 ms` (`247.8 MiB/s`, `47,579,936` wire bytes, `763` messages)
  - `bench_large`: `2,119.4 ms` (`280.4 MiB/s`, `623,115,009` wire bytes, `2,659` messages)
- **Cold `main/main` noise**: `store_verify_small` `21.2%` (`16,235.2` vs `13,120.6 ms`), `project_bld_small` `4.5%` (`2,628.5` vs `2,749.8 ms`), `project_src_small` `12.3%` (`6,463.7` vs `5,716.3 ms`), `store_verify_large` `6.7%` (`6,125.3` vs `5,728.0 ms`), `project_big_large` `8.6%` (`24,312.8` vs `22,299.5 ms`).

## Cold 3-pair medians (`B → C3`, `mincore` verified cold before every arm)

| Case | Wall ms (`B → C3`) | Client CPU ms | PG CPU ms | Peak RSS MiB | Last RSS MiB | Scratch peak B | Threads | PG conns |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `store_verify_small` | 1,843.4 → 1,543.4 (-16.0%) | 5,828.9 → 1,803.4 | 1,401.4 → 1,363.1 | 124.3 → 95.3 (-23.3%) | 46.2 → 54.4 | 0 → 0 | 24 → 7 | 5 → 4 |
| `project_bld_small` | 1,731.2 → 1,211.7 (-30.7%) | 1,443.5 → 703.9 | 1,184.0 → 914.3 | 132.0 → 71.9 (-45.5%) | 52.8 → 24.7 | 0 → 0 | 16 → 7 | 5 → 4 |
| `project_src_small` | 1,664.7 → 1,148.9 (-32.1%) | 1,372.3 → 857.2 | 896.4 → 685.5 | 41.4 → 29.5 (-28.7%) | 37.7 → 29.3 | 0 → 0 | 16 → 7 | 5 → 4 |
| `store_verify_large` | 2,438.4 → 2,176.5 (-13.3%) | 4,528.9 → 1,900.3 | 3,733.9 → 2,614.2 | 303.7 → 119.4 (-60.7%) | 159.3 → 84.8 | 1,839,104 → 2,019,328 | 24 → 7 | 5 → 4 |
| `project_big_large` | 6,815.2 → 5,289.2 (-23.5%) | 6,336.9 → 2,372.2 | 5,880.7 → 3,732.6 | 229.5 → 104.1 (-54.6%) | 111.8 → 75.9 | 4,317,184 → 4,079,616 | 16 → 7 | 5 → 4 |

Pair fractional reductions (`B → C3`): `store_verify_small` `[+16.0%, +21.1%, +9.7%]`, `project_bld_small` `[+28.4%, +34.7%, +30.7%]`, `project_src_small` `[+32.7%, +23.5%, +32.1%]`, `store_verify_large` `[+14.5%, +13.3%, -5.7%]`, `project_big_large` `[+35.5%, +23.5%, +18.4%]`. Note: `store_verify_large` reaches **97.4%** of the `2,119.4 ms` cold raw binary `COPY` floor.

## Cold 3-pair medians (`A → C3`)

| Case | Wall ms (`A → C3`) | Client CPU ms | PG CPU ms | Peak RSS MiB | Last RSS MiB | Scratch peak B | Threads | PG conns |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `store_verify_small` | 12,682.9 → 1,332.3 (-89.5%, 9.5×) | 12,000.3 → 1,412.2 | 5,570.8 → 1,077.0 | 79.2 → 95.0 | 26.3 → 51.5 | 0 → 0 | 7 → 7 | 4 → 4 |
| `project_bld_small` | 2,689.6 → 665.4 (-73.9%, 4.0×) | 1,373.5 → 380.8 | 2,310.9 → 409.3 | 103.3 → 71.8 | 43.2 → 63.0 | 0 → 0 | 7 → 7 | 4 → 4 |
| `project_src_small` | 5,435.1 → 866.3 (-84.0%, 6.3×) | 2,394.6 → 639.4 | 3,279.3 → 406.0 | 26.1 → 29.4 | 26.0 → 29.3 | 0 → 0 | 7 → 7 | 4 → 4 |
| `store_verify_large` | 4,637.7 → 2,179.9 (-53.4%, 2.13×) | 4,148.0 → 1,937.4 | 5,285.1 → 2,698.1 | 104.9 → 123.5 | 35.2 → 79.5 | 1,839,104 → 2,019,328 | 7 → 7 | 4 → 4 |
| `project_big_large` | 19,393.4 → 4,866.2 (-76.7%, 4.0×) | 16,011.0 → 2,219.3 | 19,399.8 → 3,680.6 | 119.4 → 104.8 | 89.4 → 81.5 | 4,124,672 → 4,079,616 | 7 → 7 | 4 → 4 |

RSS trade-off vs `A` (fixed bounded buffers; `B → C3` cuts peak RSS `-23.3%` to `-60.7%` on every case): `store_verify_large` peak RSS rises `104.9 → 123.5 MiB` (`+18.6 MiB`) and last RSS rises `35.2 → 79.5 MiB` (`+44.3 MiB`); `store_verify_small` peak RSS rises `79.2 → 95.0 MiB` (`+15.8 MiB`) and last RSS rises `26.3 → 51.5 MiB` (`+25.2 MiB`); `project_big_large` peak RSS falls `119.4 → 104.8 MiB`.

## Wire proxy, `+10 ms` RTT, `SIGINT`, and damaged-Store parity

| Case | Wire MB / RT (`A`) | Wire MB / RT (`B`) | Wire MB / RT (`C3`) | `+10 ms` RTT (`A / B / C3`) |
| --- | ---: | ---: | ---: | ---: |
| `store_verify_small` | 140.78 / 4,005 | 50.39 / 259 | 53.74 / 238 | 47,309.3 / 4,024.8 / 3,878.0 ms |
| `project_bld_small` | 316.11 / 9,618 | 47.30 / 338 | 47.31 / 326 | NOT_RUN / 4,538.4 / 3,945.4 ms |
| `project_src_small` | 7.64 / 21,824 | 1.04 / 625 | 1.26 / 606 | NOT_RUN / 7,609.3 / 6,899.1 ms |
| `store_verify_large` | 1,362.12 / 4,475 | 1,124.40 / 1,082 | 645.10 / 366 | 33,596.8 / 8,448.6 / 5,174.6 ms |
| `project_big_large` | 8,069.44 / 46,855 | 1,323.28 / 911 | 634.14 / 771 | NOT_RUN / 14,193.3 / 14,007.0 ms |

- **Wire amplification on `bench_large`**: `store_verify_large` `1.04×` pack bytes; `project_big_large` `1.02×` pack bytes (`12.7×` less than `A`).
- **`+10 ms` RTT (`10.16–10.38 ms` calibrated)**: `A` omitted (`NOT_RUN`) where 9,618–46,855 RTs exceed the 120 s watchdog.
- **`SIGINT` (`bench_large` at `+10.2 ms` RTT mid-content)**: `22.04 ms` to return, `0` leftover backends, `0` leftover temp bytes, `status: not_checked`, `content: {status: not_checked, reason: cancelled}`.
- **Damaged-Store parity (`A` vs `C_fix`, 8 cases × 3 scopes = 24)**: `20/24` exact JSON (`missing_pack_row/store` fixed `6/6`), `1/24` `pack`-order exact set match (`corrupt_ordinal_block/store`, `22/22`), `3/24` >64-cap `pack`-vs-`id` order with identical `rc`, `status`, `layers`, `scanned`, and `problems_count` (`flipped_pack_byte/store` `1096`, `truncated_pack_body/store` `1098`, `bad_pack_digest/store` `1096`).
- **Executor physical lines**: `pipeline.rs` (`504`) + `readers.rs` (`145`) = **`649` lines** after `rustfmt` and review fixes (`624` pre-review-fix, `587` pre-format; `-34.0%` vs `B` `983`).

## Memory bounds (fixed; never sized by input)

Byte bounds count payload bytes and exclude `HashMap`/`BTreeMap`/`Arc`/`Vec` container overhead.

| Structure | Bound | Behavior past bound |
| --- | --- | --- |
| `SharedPacks` (meta / payload) | 12 MiB / 44 MiB | Evict oldest generation; refetch from snapshot |
| `SharedCanonical` (non-`Chunk` `<= 64 KiB`) | 4 MiB | Evict oldest generation; decode again on miss |
| `SharedLocator` (meta / payload) | 8,192 / 8,192 entries | Evict oldest generation; query snapshot |
| `SharedContext.values` | 32,768 entries | Evict oldest generation; cleared on overlap; query snapshot |
| `SharedContext.chunks` | 65,536 entries | Evict oldest generation; re-check on miss |
| Per-peer `PackCache` | 2 MiB / peer | Evict peer-local decoded pack entries |
| Per-peer `GroupCache` | Bounded / peer | Evict peer-local decompressed group entries (`DECODED_GROUP_CACHE_BYTES`) |
| Per-peer `child_packs` | 8 MiB / peer | Peer-local dependency pack window |
| Per-peer `Locations` | 8,192 entries / peer | Peer-local locator window |
| Per-peer `Scratch` `MemRecords` | 512 KiB / peer | Spill before mutation to SQLite `records` (`cache_size=-2048`) |
| Pipeline `IN_FLIGHT_BYTES` | 64 MiB total | Across peers; new windows wait until active bytes drop |
| Pipeline `MAX_PENDING` | 6 tickets | Bounds head-of-line completion buffer across `store`, `history`, and `auxiliary` |
| Active content window | 1,024 ids / 8 MiB / peer | Bounded; one larger supported singleton runs alone |

## Running `verify_pg.py`

`verify_pg.py` emits a two-arm `median_main` / `median_change` (plus `--damage`) receipt. The committed `result.json` combines the frozen `B → C3` and `A → C3` 3-pair runs, the `main` (`6ab3f8fb3350`) noise run, wire-counting proxy, `+10 ms` RTT, `SIGINT`, and `C_fix` 24-case damaged-Store parity runs. Post-review fixes on `gh-388-one-sweep-ship` touch only error, overlap, and wide-DAG paths (unchanged intact hot path).

```bash
export LAYERFS_BENCH_PG_URL='postgresql://127.0.0.1:5432/{db}?sslmode=disable'
export LAYERFS_BENCH_PG_USER='layerfs'
export LAYERFS_BENCH_PG_PASS='<password>'
export LAYERFS_BENCH_PG_CONT='<pg-container>'   # optional: cold restarts & cgroup CPU
export LAYERFS_BENCH_PG_DATA='<pgdata-dir>'     # optional: POSIX_FADV_DONTNEED + mincore proof
python3 perf/layerfs-project-388/verify_pg.py <base_bin> <change_bin> <base_sha> <change_sha>
python3 perf/layerfs-project-388/verify_pg.py <base_bin> <change_bin> <base_sha> <change_sha> --damage
```

## Final 88 GB check

```text
88 GB | host/route NOT_RUN (standard 2-minute allowance only) | fixture NOT_RUN | pack bytes NOT_RUN | roots NOT_RUN
raw NOT_RUN s | B NOT_RUN s | C NOT_RUN s | C NOT_RUN MiB/s | C/raw NOT_RUN %
peak client RSS NOT_RUN MiB | scratch peak NOT_RUN GiB | PG CPU NOT_RUN s
connections NOT_RUN | verdict parity NOT_RUN | interrupt NOT_RUN ms | leftovers NOT_RUN
issue acceptance NOT_RUN | under 30 min NOT_RUN | evidence NOT_RUN
```
