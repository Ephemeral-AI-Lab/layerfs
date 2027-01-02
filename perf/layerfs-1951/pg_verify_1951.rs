//! Untimed PostgreSQL equivalence check: exact committed tree id and Store
//! SQL round trips after `file.cp` must match between main and change.
//! Built by perf/layerfs-1951/pg_equivalence.py against clean exported arms.
#[path = "../tests/support/verify/round_trips.rs"]
mod rt;
use layerfs_protocol::sdk::SdkValue;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

fn call(opened: &rt::Opened, method: &str, fields: Vec<(&str, SdkValue)>) -> SdkValue {
    opened
        .call(method, fields)
        .unwrap_or_else(|r| panic!("{method} refused: {r}"))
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

fn expected_files(case: &str, size: usize) -> usize {
    if case == "multi_window" {
        3
    } else {
        size
    }
}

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
                if item.get_text("type").unwrap() == "dir" {
                    dirs.push(full.to_owned());
                } else {
                    out.insert(full[root.len()..].to_owned(), item.get_int("inode").unwrap());
                }
            }
            if page.get("hasMore") != Some(&SdkValue::Bool(true)) {
                break;
            }
            page_pos = page.get_int("nextPagePos").expect("nextPagePos");
        }
    }
    out
}

fn canon_hashes(dst: &BTreeMap<String, i64>, src: &BTreeMap<String, i64>, out: &BTreeMap<String, i64>) -> (String, String, String, String) {
    let mut uniq: Vec<i64> = dst.values().copied().collect();
    uniq.sort();
    uniq.dedup();
    let rank: BTreeMap<i64, usize> = uniq.into_iter().enumerate().map(|(i, v)| (v, i)).collect();
    let mut part = String::new();
    let mut canon = String::new();
    for (rel, ino) in dst {
        part.push_str(&format!("{rel}={};", rank[ino]));
        canon.push_str(&format!("{rel}={ino};"));
    }
    let mut smap = String::new();
    for (rel, ino) in src {
        smap.push_str(&format!("{rel}={ino};"));
    }
    let mut omap = String::new();
    for (rel, ino) in out {
        omap.push_str(&format!("{rel}={ino};"));
    }
    (
        format!("{}", blake3::hash(part.as_bytes())),
        format!("{}", blake3::hash(canon.as_bytes())),
        format!("{}", blake3::hash(smap.as_bytes())),
        format!("{}", blake3::hash(omap.as_bytes())),
    )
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

fn run_case(label: &str, case: &str, size: usize, at: bool) -> String {
    let _turn = rt::postgresql_turn();
    let mut store = rt::Store::postgresql(label).expect("LAYERFS_TEST_POSTGRES_URL must be set");
    let source = store.dir.join("fixture");
    write_fixture_files(&source.join("src"), case, size);
    store.init(&source, &mut |_, _| {});
    let opened = store.open_sdk("pg");
    rt::fork_work(&opened);
    let mut fields = vec![rt::branch_arg(), ("from", t("/src")), ("to", t("/dst_0"))];
    if at {
        fields.push(("at", t("main")));
    }
    let w0 = opened.work();
    let reply = call(&opened, "file.cp", fields);
    let w1 = opened.work();
    assert_eq!(reply.get_text("kind"), Some("Committed"), "{reply:?}");
    let root = reply
        .get("commit")
        .and_then(|c| c.get_text("root"))
        .expect("commit root")
        .to_owned();
    let work = work_counts(&rt::since(&w1, &w0));
    let dst = list_files(&opened, "/dst_0");
    let src = list_files(&opened, "/src");
    let out = if case == "outside" {
        list_files(&opened, "/outside_aliases")
    } else {
        BTreeMap::new()
    };
    assert_eq!(dst.len(), expected_files(case, size), "copied file count");
    let (part, dhash, shash, ohash) = canon_hashes(&dst, &src, &out);
    opened.stop();
    drop(store);
    format!(
        "{{\"case\":\"{case}\",\"size\":{size},\"at\":{at},\"root\":\"{root}\",\"store_work\":{work},\"dst_count\":{},\"part_hash\":\"{part}\",\"dst_inode_hash\":\"{dhash}\",\"src_inode_hash\":\"{shash}\",\"out_inode_hash\":\"{ohash}\"}}",
        dst.len()
    )
}

fn main() {
    let cases = [
        ("ordinary", 1000usize),
        ("one_inode", 500),
        ("pairs", 1000),
        ("outside", 1000),
        ("multi_window", 1),
    ];
    let mut plan = Vec::new();
    for (case, size) in cases {
        for at in [false, true] {
            plan.push((case, size, at));
        }
    }
    let args: Vec<String> = std::env::args().collect();
    let only: Option<usize> = match args.as_slice() {
        [_] => None,
        [_, flag, idx] if flag == "--case" => Some(idx.parse().expect("--case index integer")),
        _ => panic!("usage: pg_verify_1951 [--case <0..9>]"),
    };
    assert!(only.map(|i| i < plan.len()).unwrap_or(true), "case index out of range");
    let mut rows = Vec::new();
    for (i, &(case, size, at)) in plan.iter().enumerate() {
        if only.is_some_and(|want| want != i) {
            continue;
        }
        let label = format!("{case}_{size}_{}", if at { "at" } else { "ws" });
        eprintln!("PG_CASE {label}");
        rows.push(run_case(&label, case, size, at));
    }
    println!("PG_VERIFY_JSON [{}]", rows.join(","));
}
