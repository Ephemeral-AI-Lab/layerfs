//! Shared fixture, open and verification helpers for the `file.cp` private
//! hard-link map benchmark (`perf/layerfs-1951/copy_hardlinks.py`). The timed span
//! covers only `file.cp` through its committed reply; fixture creation,
//! `Opened::work` SQL counter reads and result verification run outside it.

use crate::rt;
use layerfs_persistence::{PersistenceConfig, SqlitePersistenceProfile, StoreSelection};
use layerfs_protocol::sdk::{SdkCall, SdkValue};
use layerfs_storage::ReservationBlocks;
use layerfs_store_service::store::open::open_store_observed;
use layerfs_store_service::{Owner, OwnerConfig, StoreService};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

#[repr(C)]
struct Timespec {
    tv_sec: i64,
    tv_nsec: i64,
}

extern "C" {
    fn clock_gettime(clockid: i32, tp: *mut Timespec) -> i32;
}

fn cpu_s() -> f64 {
    let mut ts = Timespec { tv_sec: 0, tv_nsec: 0 };
    let rc = unsafe { clock_gettime(2, &mut ts) }; // CLOCK_PROCESS_CPUTIME_ID on Linux
    assert_eq!(rc, 0, "clock_gettime failed");
    ts.tv_sec as f64 + (ts.tv_nsec as f64) * 1e-9
}

fn status_kb(key: &str) -> u64 {
    let s = std::fs::read_to_string("/proc/self/status").unwrap();
    for line in s.lines() {
        if let Some(rest) = line.strip_prefix(key) {
            return rest.split_whitespace().next().unwrap().parse().unwrap();
        }
    }
    0
}

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

fn call(opened: &rt::Opened, method: &str, fields: Vec<(&str, SdkValue)>) -> SdkValue {
    opened
        .call(method, fields)
        .unwrap_or_else(|r| panic!("{method} refused: {r}"))
}

fn open_sdk_at(sqlite_path: &Path, overlay_dir: &Path, tag: &str) -> rt::Opened {
    let opened = open_store_observed(
        StoreSelection::Sqlite(
            PersistenceConfig::sqlite(sqlite_path.to_path_buf())
                .with_sqlite_profile(SqlitePersistenceProfile::Normal),
        ),
        rt::BINDING,
        rt::CURSOR,
        rt::CALLS,
        layerfs_store_service::SDK_CACHE_BYTES,
        ReservationBlocks::default(),
    )
    .unwrap();
    opened.prepare_sdk_writes().unwrap();
    std::fs::create_dir_all(overlay_dir).unwrap();
    let owner = Owner::start(
        &overlay_dir.join("overlay.sqlite"),
        layerfs_overlay::ProfileConfig::default(),
        OwnerConfig::default(),
    )
    .unwrap();
    let _ = tag;
    rt::Opened {
        service: StoreService::new(opened, &owner),
        owner,
    }
}

fn expected_map_entries(case: &str, size: usize) -> usize {
    match case {
        "ordinary" => 0,
        "one_inode" => 1,
        "pairs" => size / 2,
        "outside" => size,
        "multi_window" => 1,
        other => panic!("unknown case {other}"),
    }
}

fn expected_copied_files(case: &str, size: usize) -> usize {
    if case == "multi_window" {
        3
    } else {
        size
    }
}

fn write_fixture_files(src_root: &Path, case: &str, size: usize) {
    std::fs::create_dir_all(src_root).unwrap();
    match case {
        "ordinary" => {
            for i in 0..size {
                std::fs::write(src_root.join(format!("f{i:06}")), b"").unwrap();
            }
        }
        "one_inode" => {
            let first = src_root.join("h000000");
            std::fs::write(&first, b"").unwrap();
            for i in 1..size {
                std::fs::hard_link(&first, src_root.join(format!("h{i:06}"))).unwrap();
            }
        }
        "pairs" => {
            for i in 0..size / 2 {
                let a = src_root.join(format!("g{i:06}_a"));
                std::fs::write(&a, b"").unwrap();
                std::fs::hard_link(&a, src_root.join(format!("g{i:06}_b"))).unwrap();
            }
        }
        "outside" => {
            let outside = src_root.parent().unwrap().join("outside_aliases");
            std::fs::create_dir_all(&outside).unwrap();
            for i in 0..size {
                let a = src_root.join(format!("f{i:06}"));
                std::fs::write(&a, b"").unwrap();
                std::fs::hard_link(&a, outside.join(format!("g{i:06}"))).unwrap();
            }
        }
        "multi_window" => {
            let bytes300: Vec<u8> = (0..307200).map(|i| ((i * 37 + 11) % 251) as u8).collect();
            let bytes200: Vec<u8> = (0..204800).map(|i| ((i * 13 + 5) % 251) as u8).collect();
            let a = src_root.join("big_pair_a");
            std::fs::write(&a, &bytes300).unwrap();
            std::fs::hard_link(&a, src_root.join("big_pair_b")).unwrap();
            std::fs::write(src_root.join("solo.bin"), &bytes200).unwrap();
        }
        other => panic!("unknown case {other}"),
    }
}

fn find_store_sqlite(store_home: &Path) -> PathBuf {
    let mut hits: Vec<PathBuf> = std::fs::read_dir(store_home)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.extension().map(|x| x == "sqlite").unwrap_or(false)
                && p.file_name().map(|n| n != "overlay.sqlite").unwrap_or(true)
        })
        .collect();
    hits.sort();
    assert_eq!(hits.len(), 1, "expected one Store sqlite file, got {hits:?}");
    hits.pop().unwrap()
}

pub fn run_setup() {
    let dir = PathBuf::from(std::env::var("BENCH_DIR").unwrap());
    let case = std::env::var("BENCH_CASE").unwrap();
    let size: usize = std::env::var("BENCH_SIZE").unwrap().parse().unwrap();
    let out_sqlite = PathBuf::from(std::env::var("BENCH_FIXTURE_OUT").unwrap());
    if dir.exists() {
        std::fs::remove_dir_all(&dir).unwrap();
    }
    std::fs::create_dir_all(&dir).unwrap();
    let source = dir.join("source");
    write_fixture_files(&source.join("src"), &case, size);
    let mut store = rt::Store::sqlite("s2cpfix");
    store.dir = dir.join("store_home");
    std::fs::create_dir_all(&store.dir).unwrap();
    store.init(&source, &mut |_, _| {});
    let opened = store.open("setup");
    rt::fork_work(&opened);
    opened.stop();
    std::mem::forget(store);
    let sqlite = find_store_sqlite(&dir.join("store_home"));
    std::fs::copy(&sqlite, &out_sqlite).unwrap();
    for suffix in ["-wal", "-shm"] {
        let mut sp = sqlite.clone().into_os_string();
        sp.push(suffix);
        let sp = PathBuf::from(sp);
        if sp.exists() {
            let mut dp = out_sqlite.clone().into_os_string();
            dp.push(suffix);
            std::fs::copy(&sp, PathBuf::from(dp)).unwrap();
        }
    }
    println!("SETUP_OK");
}

/// Collects file entries under `root` (`rel_path -> inode`) via `file.list`
/// pages, outside the timed span.
fn list_files(opened: &rt::Opened, root: &str) -> BTreeMap<String, i64> {
    let mut out = BTreeMap::new();
    let mut dirs = vec![root.to_owned()];
    while let Some(d) = dirs.pop() {
        let mut page_pos: i64 = 0;
        loop {
            let fields = vec![
                rt::branch_arg(),
                ("path", t(&d)),
                ("pageSize", SdkValue::Int(1000)),
                ("pagePos", SdkValue::Int(page_pos)),
            ];
            let page = call(opened, "file.list", fields);
            let Some(SdkValue::List(items)) = page.get("items") else {
                panic!("no items: {page:?}");
            };
            for item in items {
                let full = item.get_text("path").unwrap();
                let kind = item.get_text("type").unwrap();
                let inode = item.get_int("inode").unwrap();
                if kind == "dir" {
                    dirs.push(full.to_owned());
                } else if kind == "file" {
                    let rel = full[root.len()..].to_owned();
                    out.insert(rel, inode);
                }
            }
            if page.get("hasMore") != Some(&SdkValue::Bool(true)) {
                break;
            }
            page_pos = page.get_int("nextPagePos").expect("nextPagePos when hasMore");
        }
    }
    out
}

struct CopyCheck {
    count: usize,
    groups: usize,
    partition_hash: String,
}

fn check_tree(opened: &rt::Opened, root: &str, case: &str, size: usize) -> CopyCheck {
    let files = list_files(opened, root);
    let expected_n = expected_copied_files(case, size);
    assert_eq!(files.len(), expected_n, "file count in {root}");
    let src_files = list_files(opened, "/src");
    let mut src_inodes: BTreeSet<i64> = src_files.values().copied().collect();
    if case == "outside" {
        let outside: BTreeMap<String, i64> = list_files(opened, "/outside_aliases");
        for v in outside.values() {
            src_inodes.insert(*v);
        }
    }
    let mut inode_group: BTreeMap<i64, usize> = BTreeMap::new();
    let mut group_sizes: Vec<usize> = Vec::new();
    let mut canon = String::new();
    for (rel, inode) in &files {
        assert!(!src_inodes.contains(inode), "{rel} shares inode with source");
        let next = inode_group.len();
        let g = *inode_group.entry(*inode).or_insert_with(|| {
            group_sizes.push(0);
            next
        });
        group_sizes[g] += 1;
        canon.push_str(&format!("{rel}={g};"));
    }
    if case == "ordinary" || case == "outside" {
        assert_eq!(inode_group.len(), expected_n, "distinct groups for {case}");
    } else if case == "one_inode" {
        assert_eq!(inode_group.len(), 1, "one inode shape must stay one inode");
    } else if case == "pairs" {
        assert_eq!(inode_group.len(), size / 2);
        assert!(group_sizes.iter().all(|&n| n == 2), "every group has 2 names");
    } else if case == "multi_window" {
        assert_eq!(inode_group.len(), 2);
    }
    let hash = format!("{}", blake3::hash(canon.as_bytes()));
    CopyCheck {
        count: files.len(),
        groups: inode_group.len(),
        partition_hash: hash,
    }
}

fn work_counts(w: &[layerfs_persistence::SqlWork; 3]) -> String {
    let mut parts = Vec::new();
    for one in w {
        parts.push(format!(
            "[{},{},{},{}]",
            one.connects, one.round_trips, one.statements, one.transactions
        ));
    }
    format!("[{}]", parts.join(","))
}

pub fn entry(diag: Option<fn(&Path) -> String>) {
    let mode = std::env::var("BENCH_MODE").unwrap_or_else(|_| "measure".to_owned());
    if mode == "setup" {
        run_setup();
        return;
    }
    let case = std::env::var("BENCH_CASE").unwrap();
    let size: usize = std::env::var("BENCH_SIZE").unwrap().parse().unwrap();
    let at = std::env::var("BENCH_AT").ok().filter(|s| !s.is_empty());
    let repeats: usize = std::env::var("BENCH_REPEATS").unwrap_or_else(|_| "1".into()).parse().unwrap();
    let idle_ms: u64 = std::env::var("BENCH_IDLE_MS").unwrap_or_else(|_| "1000".into()).parse().unwrap();
    let base_store = PathBuf::from(std::env::var("BENCH_STORE").unwrap());
    let run_root = PathBuf::from(std::env::var("BENCH_RUN_DIR").unwrap());
    if run_root.exists() {
        std::fs::remove_dir_all(&run_root).unwrap();
    }
    std::fs::create_dir_all(&run_root).unwrap();
    let sqlite_copy = run_root.join("store.sqlite");
    std::fs::copy(&base_store, &sqlite_copy).unwrap();
    for suffix in ["-wal", "-shm"] {
        let mut sp = base_store.clone().into_os_string();
        sp.push(suffix);
        let sp = PathBuf::from(sp);
        if sp.exists() {
            let mut dp = sqlite_copy.clone().into_os_string();
            dp.push(suffix);
            std::fs::copy(&sp, PathBuf::from(dp)).unwrap();
        }
    }
    let overlay_dir = run_root.join("overlay");
    let opened = open_sdk_at(&sqlite_copy, &overlay_dir, "m");

    let rss_before = status_kb("VmRSS:");
    let hwm_before = status_kb("VmHWM:");
    let work_before = opened.work();
    let mut per_copy = Vec::new();
    let mut roots = Vec::new();
    let mut total_wall = 0.0;
    let mut total_cpu = 0.0;
    let mut peak_rss = rss_before;
    for r in 0..repeats {
        let to = format!("/dst_{r}");
        let mut fields = vec![rt::branch_arg(), ("from", t("/src")), ("to", t(&to))];
        if let Some(a) = &at {
            fields.push(("at", t(a)));
        }
        let c0 = cpu_s();
        let t0 = Instant::now();
        let reply = call(&opened, "file.cp", fields);
        let wall = t0.elapsed().as_secs_f64();
        let cpu = cpu_s() - c0;
        assert_eq!(reply.get_text("kind"), Some("Committed"), "{reply:?}");
        let root_hex = reply
            .get("commit")
            .and_then(|c| c.get_text("root"))
            .expect("commit root")
            .to_owned();
        roots.push(root_hex);
        total_wall += wall;
        total_cpu += cpu;
        let rss_now = status_kb("VmRSS:");
        let hwm_now = status_kb("VmHWM:");
        peak_rss = peak_rss.max(hwm_now);
        per_copy.push(format!(
            "{{\"wall_s\":{wall:.6},\"cpu_s\":{cpu:.6},\"rss_after_kib\":{rss_now},\"hwm_kib\":{hwm_now}}}"
        ));
    }
    let work_after = opened.work();
    let rss_immediately_after = status_kb("VmRSS:");
    std::thread::sleep(std::time::Duration::from_millis(idle_ms));
    let rss_after_idle = status_kb("VmRSS:");

    // Verification outside the measured span (after the last copy).
    let mut checks = Vec::new();
    for r in 0..repeats {
        let chk = check_tree(&opened, &format!("/dst_{r}"), &case, size);
        checks.push(format!(
            "{{\"count\":{},\"groups\":{},\"partition_hash\":\"{}\"}}",
            chk.count, chk.groups, chk.partition_hash
        ));
    }
    for w in checks.windows(2) {
        assert_eq!(w[0], w[1], "repeated copy checks differ");
    }
    let store_sql = work_counts(&rt::since(&work_after, &work_before));
    // Read overlay SQLite diagnostics before terminal unmount deletes the overlay file.
    let diag_extra = diag.map(|f| f(&overlay_dir)).unwrap_or_default();
    opened.stop();
    let _ = std::fs::remove_dir_all(&run_root);
    let extra = if diag_extra.is_empty() {
        String::new()
    } else {
        format!(",{}", diag_extra.trim_start_matches(','))
    };
    let roots_json = format!("{roots:?}");
    let per_json = per_copy.join(",");
    let chk_json = checks.join(",");
    println!(
        "BENCH_JSON {{\"wall_s\":{total_wall:.6},\"cpu_s\":{total_cpu:.6},\"rss_before_kib\":{rss_before},\"rss_peak_kib\":{peak_rss},\"rss_after_kib\":{rss_immediately_after},\"rss_idle_kib\":{rss_after_idle},\"hwm_before_kib\":{hwm_before},\"store_sql_roles\":{store_sql},\"roots\":{roots_json},\"checks\":[{chk_json}],\"per_copy\":[{per_json}]{extra} }}"
    );
    let _ = expected_map_entries(&case, size);
}
