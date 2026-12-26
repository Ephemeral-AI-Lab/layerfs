# PostgreSQL metadata Commit on Linux FUSE

[Issue #1217](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1217)
also changes a shared file-length calculation. This is the
[small comparison](../../skills/contribute-to-layerfs/guides/mini-bench.md)
for that path. The [Windows results](../../engine/crates/layerfs-winfsp/measurement-optimization.md)
measure the Windows routes and carry their own limits.

[The submitted result](result.json) uses main at
[`ee0a1a32d`](https://github.com/Ephemeral-AI-Lab/layerfs/commit/ee0a1a32d72093380efce892a039dd9fe741d218).
The two IDs in the file are LayerFS source Commits, before recording
results and updating documentation. The [control, binary hashes and
earlier #1611 result](../../engine/crates/layerfs-winfsp/optimization-observations.txt)
keep the two series separate.

Each file starts at mode 0644 and holds its four-byte little-endian
index repeated 1,024 times. Change every mode to 0600 and Commit.
For the opposite case, replace one file's content with the seven bytes
`changed`, leaving its mode alone. Compare every exported name, mode
and byte against the expected result and across both builds.

## Reproduce

Use a private, disposable Linux test machine with Docker, FUSE,
an ordinary uid 1000 account and a local ext4 scratch directory.
Use only an isolated test server. The client reads that server's
data directory and has permission to evict test buffers. It never
needs a production database or host-wide cache eviction.

1. Build both exports with Rust 1.85.1, default features,
   `cargo +1.85.1 build --locked --release -p layerfs-cli -p layerfs-daemon`.
   Under each export's `target`, place the release daemon at
   `bundle/linux-x86_64/layerfs-daemon`. Set `MAIN` and `CHANGE`
   to the absolute export directories and `A` and `B` to the two
   **LayerFS** source Commit ids. See [the build instructions](../../docs/install/README.md).
2. Use a client image built from `rust:1.85.1-bookworm` with
   `fuse3`, `postgresql-client`, Python 3.11, util-linux and user
   `bench` (uid and gid 1000). The base image digest here was
   `sha256:e51d0265072d2d9d5d320f6a44dde6b9ef13653b035098febd68cce8fa7c0bc4`.
   Set `CLIENT` to its tag. Pull the PostgreSQL image below first.
3. Start in a new empty private directory for **each** invocation.
   Set `NET` and `PG` to unique unused Docker names. The following
   setup uses Bash. Save the server id. Test readiness on TCP
   before the next command. A stopped or inaccessible server is
   a setup failure.

```bash
set -euo pipefail
umask 077
mkdir pgdata tmp
cp -R "$CHANGE/perf" .
# Only in this reviewer's copy, keep the original result elsewhere.
if test -f perf/layerfs-1217/result.json; then
  mv perf/layerfs-1217/result.json submitted.json
fi
secrets=$(mktemp -d /dev/shm/lfs-bench.XXXXXXXX)
openssl rand -hex 24 > "$secrets/pass"
{ printf 'benchpg:5432:*:postgres:'; cat "$secrets/pass"; } > "$secrets/pgpass"
image=postgres@sha256:b05ed042e6779f57c6a9b67eb475035c254a7ac8b6dfb1280491aa5bd83da3b8
network=$(docker network create --internal "$NET")
server=$(docker run -d --name "$PG" --user 1000:1000 --network "$NET" --network-alias benchpg \
  -v "$PWD/pgdata:/var/lib/postgresql/data" -v "$secrets/pass:/run/pass:ro" \
  -e POSTGRES_PASSWORD_FILE=/run/pass -e 'POSTGRES_INITDB_ARGS=--no-locale --encoding=UTF8' \
  "$image" -c autovacuum=off -c shared_preload_libraries=pg_stat_statements)
timeout 42s docker exec "$server" sh -ec \
  'until pg_isready -h 127.0.0.1 -U postgres -d postgres -q; do sleep .4; done'
docker exec "$server" psql -XqAt -v ON_ERROR_STOP=1 -U postgres -d postgres -c 'CREATE EXTENSION pg_buffercache'
```

4. Apply the 10 ms delay to the isolated server's own network
   namespace. Check that this is an internal network, the current
   host process namespace differs and the server is still running.
   Use the host where the Docker engine runs.

```bash
test "$(docker network inspect -f '{{.Internal}}-{{.Id}}' "$NET")" = "true-$network"
test "$(docker inspect -f '{{.HostConfig.NetworkMode}}' "$server")" = "$NET"
pid=$(docker inspect -f '{{.State.Pid}}' "$server")
test "$pid" -gt 1
test "$(sudo readlink /proc/"$pid"/ns/net)" != "$(readlink /proc/self/ns/net)"
sudo nsenter -t "$pid" -n tc qdisc add dev eth0 root netem delay 10ms
sudo nsenter -t "$pid" -n tc qdisc show dev eth0 | grep -E 'netem.*delay 10ms'
```

5. Reserve the test machine. Use the same exclusive lock for both
   invocations. For noise use `right=/main` and `id=$A`. For the
   comparison use `right=/change` and `id=$B`. The script stops
   at 112 s. Keep failed attempts. It creates
   [result.json](result.json) only for a completed comparison.

```bash
exec 8>"$HOME/.lfs-1217-bench.lock"
flock -n 8
docker run --rm --user 1000:1000 --network "$NET" --device /dev/fuse --cap-add SYS_ADMIN \
  -v "$MAIN:/main:ro" -v "$CHANGE:/change:ro" -v "$PWD/perf:/perf" -v "$PWD/tmp:/tmp" \
  -v "$PWD/pgdata:/pgdata:ro" -v "$secrets/pass:/run/bench-password:ro" \
  -v "$secrets/pgpass:/run/pgpass:ro" -e PGPASSFILE=/run/pgpass -e LAYERFS_LOGS_TAG=gh:layerfs:1217 -w /perf "$CLIENT" \
  timeout -k 1s 115s python3 -Bu /perf/layerfs-1217/metadata_commit.py \
  /main/target/release/layerfs "$right/target/release/layerfs" "$A" "$id"
```

6. After the client exits, including on failure, stop and remove
   the recorded server, remove the private network and unlink both
   secret files. Check for any remaining mounts before removing
   the disposable homes or server directory. Keep the output.

```bash
docker stop "$server"
docker rm "$server"
docker network rm "$network"
unlink "$secrets/pass"
unlink "$secrets/pgpass"
rmdir "$secrets"
flock -u 8
```

## Scope of the numbers

Each invocation uses 18 new databases and homes. Within each shape the
order is AB, BA, AB. Three setup workers prepare the six fixtures.
All finish before the first cache check. Each check issues CHECKPOINT,
evicts that database's shared buffers, completes setup file writes,
requests page eviction and requires both zero resident bytes and
zero target buffers. Other databases, server catalogs shared among
databases, executable pages, storage below Linux and the host are
outside the cold claim. Autovacuum is disabled on this fixture only.

- `time_ms` includes mount, the first counter snapshot, edits and
  Commit. `step_ms` covers edits and Commit inside that interval.
  Counts use the before and after snapshots per [counts.py](../counts.py).
  They include the counting calls. A nested interval gets no separate
  cold-start credit.
- CPU includes CLI children and daemon ticks. Memory is daemon RSS
  after observation and peak since launch, in /proc KiB divided by
  1,000, as in [the example](../example/read_small_files.py).
  The PostgreSQL process is outside these two measures.
  Disk is the change in `pg_database_size`, excluding cluster WAL.
- All six mounts close before the same setup pool exports the saved
  branches. Proof, preparation, counters after Commit and teardown
  are outside the timed interval. The entire script has a wall limit.
  Results give each median, all pairs and counts from the first pair.
  The manual 1 GiB comparison is separate.
