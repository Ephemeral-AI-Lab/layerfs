#!/bin/bash
# suite.sh <name> <first build> <second build> <case>...: the cases one after the other, inside the box
set -u; N=$1 A=/b/$2/release/layerfs B=/b/$3/release/layerfs F=$2 S=$3; shift 3; cd /work
export HOME=/work TMPDIR=/work PGHOST10=rel202-pg10 LAYERFS_PERF_PG_URL="postgresql://postgres:$PGPASSWORD@rel202-pg10:5432/postgres"
c() { local n=$1; shift; echo "## $n $(date +%T) load $(cut -d' ' -f1 /proc/loadavg)" >> /out/$N.progress; timeout 300 "$@" > /out/$N.$n.log 2> /out/$N.$n.err; echo "$n exit $?" >> /out/$N.progress; }
db() { D=${1}_$(date +%s); psql -qX -h rel202-pg -U postgres -c "CREATE DATABASE $D"; }
for k in "$@"; do case $k in
 everyday-sqlite) c $k python3 -B /b/perf/everyday.py $A $B sqlite /out/$N.$k.json;;
 everyday-pg) c $k python3 -B /b/perf/everyday.py $A $B postgresql /out/$N.$k.json;;
 merge) db m; c $k python3 -B /b/perf/layerfs-project-527/merge.py $A $B "postgresql://rel202-pg:5432/$D";;
 reinstall) db r; c $k python3 -B /b/perf/reinstall.py $A $B "postgresql://rel202-pg:5432/$D" /out/$N.$k.json;;
 lane) c $k python3 -B /b/perf/layerfs-project-471/lane_contention.py $A $B;;
 calls-*) c $k python3 -B /b/perf/layerfs-project-510/calls.py $A $B $F $S ${k#calls-};;
esac; done; echo ALL-DONE >> /out/$N.progress
