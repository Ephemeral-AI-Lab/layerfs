## Follow-up: move the file family's arguments

The caller comparison in slim.json measures the later control-layer
change only. A is dev/layerfs main at 3231442bdf4b28, B is slimroute510-29
at 1239eb0614671f. In the same Linux Docker Sandbox mount those branches
as base and build-src. From the latter, run the commands below with the
two-Store Rust environment. Use private build targets.

    set -eu
    D=$CARGO_TARGET_DIR
    export CARGO_PROFILE_RELEASE_DEBUG=line-tables-only
    for i in base build-src; do
        (cd /layerfs/workspaces/$i
         cargo build --release --locked --offline --features layerfs-cli/tls --bin layerfs -j 14 --target-dir "$D/slim-$i"
         cp "$D/slim-$i/release/layerfs" "$D/slim510-$i")
    done
    export A=$D/slim510-base B=$D/slim510-build-src
    cd perf/layerfs-project-510-copy
    gcc -Wall -Wextra -Werror -O2 -fno-builtin -fPIC -shared probe.c -ldl -o "$D/probe.so"
    for size in 1024 1048576 104857600; do
        timeout 119 python3 -B count.py caller "$A" "$B" "$D/probe.so" "$size"
    done
    timeout 119 python3 -B ../layerfs-project-510/cross.py

At all three sizes each baseline process copied the whole payload four
times and each candidate three. The removed copy came from building
engine arguments for a borrowed StoreOp::File at methods.rs:238.
The file family now supplies its owned vector. At 100 MiB that avoids
104,857,600 bytes per caller write. The separate public borrowed method
still copies when called directly. The three other matching copies are
unchanged. See README.md for measurement boundaries and pair ordering.
All 36 write/export checks passed. The compatibility script also passed
help, malformed commands and both mixed-worker directions (eight writes
each). This comparison does not estimate RSS or latency.
