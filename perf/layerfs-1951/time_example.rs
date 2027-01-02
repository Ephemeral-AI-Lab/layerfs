//! Release timing entry: compiled against unmodified product crates, with
//! no diagnostic counters linked (`perf/layerfs-1951/copy_hardlinks.py` places this
//! file and `common.rs` under `layerfs-store-service/examples/` to build).
#[path = "../tests/support/verify/round_trips.rs"]
mod rt;
#[path = "cp_bench_1951_common.rs"]
mod common;

fn main() {
    common::entry(None);
}
