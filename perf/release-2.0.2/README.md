# LayerFS 2.0.1 against 2.0.2

The measurements behind the [speed tables of 2.0.2](../../docs/release-notes/2.0.2/README.md#speed),
2027-01-01: `v2.0.1` (`55f2f59f06`) against `main` at `5de12de3fb`, both release
builds with Rust 1.85.1 and `--features layerfs-cli/tls`.

The scripts are here as they ran. They expect these places inside a Linux container
with `/dev/fuse`, `SYS_ADMIN`, an init process and a fusectl mount at
`/sys/fs/fuse/connections`:

| Path | What |
| --- | --- |
| `/b/old`, `/b/new` | `release/layerfs` of each build, and its daemon in `bundle/linux-x86_64/` |
| `/b/perf` | the files of this folder, `counts.py`, and the folders `layerfs-project-471`, `-510` and `-527` of `perf/` |
| `/work` | a volume that an ordinary user may write |
| `/out` | where `suite.sh` writes the results |
| `rel202-pg` | an empty PostgreSQL 17 server |
| `rel202-pg10` | another one, with `tc qdisc add dev eth0 root netem delay 10ms` in its own network |

`PGPASSWORD` holds the password of both servers; `merge.py` needs it in place of
its own `none`. Then `suite.sh real old new <case>...` runs the cases one after
the other, and `suite.sh noise2 old old <case>...` compares 2.0.1 with itself.

| Script | Cases |
| --- | --- |
| `reinstall.py` | merge and publish a reinstalled tree of 10,000 files |
| `everyday.py` | import, mount, list, read, write, Commit, unmount and export |
| `listing.py` | only the listings and the first read, with more pairs |

## Results

- `real.*`: 2.0.1 against 2.0.2. `noise.*`, `noise2.*`: 2.0.1 against itself.
- `listing-*`, `l2-*`: named by first build, second build, Store and shape. `l2-new-old-*` has the builds swapped.
- In `everyday.py`, the CPU and memory rows of `noise.everyday-sqlite` read 0: the script did not find the daemon yet.
- `noise2.everyday-pg` and `noise2.reinstall` were stopped at 5 minutes. Their `.err` files hold the runs that finished. The first ran with 10,000 files; the script then went to 2,000 on PostgreSQL.
- `listing-old-new-sqlite-folders` stopped at a mount that met a daemon still ending. `listing.py` then got its second try, and `l2-*` replaced the run.
- Other work ran on the computer. `*.progress` gives the load before each case.
