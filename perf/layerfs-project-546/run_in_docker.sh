#!/bin/sh
# Runs compare_builds.py on Linux, in Docker. PostgreSQL and its proxy start when the case uses them.
#
#   run_in_docker.sh <folder of builds> <new folder for results> <case> <sizes> <store> <delay ms> <label=build> <label=build> ...
#
# A build is a folder name in <folder of builds>, as a release has it:
#   <build>/bin/layerfs  and  <build>/bundle/linux-<arch>/{layerfs-daemon,layerfs-sandbox-helper,sandbox-image.tar,runtime/}
# NO_TIMES=1 leaves every time out: for a busy machine, where only CPU, memory and counts mean something.
# WRITEBACK=1 mounts the measured Workspace with --writeback.
# The benchmark has processors 0 to 5, PostgreSQL 6 and 7, the proxy 8.
# IMAGE needs python3, fuse3, nftables, iptables and strace (for the case `counts`).
set -eu
here=$(cd "$(dirname "$0")" && pwd)
builds=$(cd "$1" && pwd); mkdir -p "$2"; results=$(cd "$2" && pwd)
case=$3; sizes=$4; store=$5; delay=$6; shift 6
image=${IMAGE:-gh546-bench:1}
name=gh546-bench
out="$case-$store-$delay-$(echo "$sizes" | tr , _)-${NAME:-$(date +%H%M%S)}"
stop() { docker rm -f -v $name $name-pg $name-proxy >/dev/null 2>&1 || true; }
trap stop EXIT
trap 'exit 130' INT TERM
stop
proxy=
if [ "$store" = postgres ]; then
  docker run -d --name $name-pg --cpuset-cpus 6,7 -e POSTGRES_HOST_AUTH_METHOD=trust postgres:17-bookworm \
    -c max_connections=300 >/dev/null
  until docker exec $name-pg pg_isready -q -h 127.0.0.1; do sleep 0.5; done
  for n in $(seq 0 39); do echo "create database bench_$n;"; done | docker exec -i $name-pg psql -qX -U postgres
  address() { docker inspect "$1" --format '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}'; }
  docker run -d --init --name $name-proxy --cpuset-cpus 8 -v "$here:/perf:ro" "$image" \
    python3 -B /perf/compare_builds.py --case proxy "$(address $name-pg)" >/dev/null
  proxy="--proxy $(address $name-proxy)"
  sleep 1
fi
words=; copy=
for one in "$@"; do
  build=${one#*=}
  words="$words ${one%%=*}=/tmp/builds/$build/bin/layerfs"
  copy="$copy [ -d /tmp/builds/$build ] || cp -a /builds/$build /tmp/builds/;"
done
# a volume for /tmp: a Store cannot live on the container's own disk. The programs are copied there too,
# so that no call reads them through Docker Desktop's file sharing.
docker run --rm --init --privileged --cgroupns private --name $name --cpuset-cpus 0-5 \
  -v /tmp -v "$builds:/builds:ro" -v "$here:/perf:ro" -v "$results:/results" "$image" sh -ec "
    cd /sys/fs/cgroup && mkdir -p init && for p in \$(cat cgroup.procs); do echo \$p > init/cgroup.procs || true; done 2>/dev/null
    for c in \$(cat cgroup.controllers); do echo +\$c > cgroup.subtree_control || true; done
    mkdir -p /tmp/builds; $copy
    cd /tmp && exec python3 -B /perf/compare_builds.py --case $case --sizes $sizes --store $store --delay $delay $proxy ${NO_TIMES:+--no-times} ${WRITEBACK:+--writeback} \
      --out /results/$out.json $words" > "$results/$out.md" 2>&1 || { tail -5 "$results/$out.md"; exit 1; }
echo "$results/$out.md"
