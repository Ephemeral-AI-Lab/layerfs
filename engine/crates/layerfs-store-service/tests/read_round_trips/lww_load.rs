//! #273 probe: `/.lww` rule loading inside real merges, on SQLite and
//! PostgreSQL. Every arm changes the same 20 files on both sides (one line
//! each side, merged cleanly) and holds rules that match none of them, so
//! the merges decide the same way and an arm's difference from `missing` is
//! its rule load and matching. Ignored: run by hand,
//!
//! ```text
//! cargo test --release -p layerfs-store-service --test read_round_trips lww_load -- --ignored --nocapture --test-threads 1
//! ```
//!
//! Arms: `missing` (no `/.lww`); `one` (64 rules); `siblings` (`/.lww`
//! including 15 files of 64 rules); `nested` (a chain of 15 includes of 64
//! rules); `comments` (15 sibling includes of about 1,000,000 bytes holding
//! only comments, the #273 source-limit fixture); `rules-122k` (16 files of
//! 7,680 rules, 122,880 in all, the #273 miss-heavy fixture). Kinds:
//! `branch` (`branch.merge`, rules from ours), `branch-fast` (ours
//! unchanged: the fast path, no rule load), `workspace` (a Workspace Commit
//! over a moved head, rules from the head) and `lane` (the same, with
//! another Commit landing as the lane is taken, so the in-lane step merges
//! and loads the rules again while it holds the lane). Each sample is a new
//! Store open; `LWW_LOAD_RUNS` (default 3) samples per arm and kind, each
//! printing one `LWW_LOAD` JSON line with SQL work, object and length
//! lookups, elapsed time, the `merge`/`merge.lane` timing nodes and, on
//! Linux, the resident peak above the start.
//!
//! The PostgreSQL arm needs `LAYERFS_TEST_POSTGRES_URL` (NOT_RUN without it).
use crate::adversary::{self, write, Service, TestStore};
use crate::rt;

use layerfs_persistence::SqlWork;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store_service::telemetry::{mark_phases, Recording};
use layerfs_telemetry::timer::TimingNode;
use std::fmt::Write as _;
use std::time::Instant;
use std::{cell::Cell, rc::Rc};

const FILES: usize = 20;

/// `VmHWM` and `VmRSS` in KiB (Linux); the peak is reset first by `reset`
/// (as the marker-scan probe reads them).
fn memory(reset: bool) -> Option<(u64, u64)> {
    if reset {
        std::fs::write("/proc/self/clear_refs", "5").ok()?;
    }
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let field = |key: &str| {
        status
            .lines()
            .find(|line| line.starts_with(key))?
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    };
    Some((field("VmHWM:")?, field("VmRSS:")?))
}

/// Returns the setup's freed heap to the system, so a sample's resident
/// peak counts what the sample itself holds.
fn trim() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        extern "C" {
            fn malloc_trim(pad: usize) -> i32;
        }
        // SAFETY: glibc's malloc_trim takes a byte count and touches only
        // the allocator's own free memory.
        unsafe {
            malloc_trim(0);
        }
    }
}

fn file_path(index: usize) -> String {
    format!("/p/f{index:02}.txt")
}

fn lines(index: usize, first: &str, last: &str) -> Vec<u8> {
    format!("{first} {index}\nmiddle {index}\n{last} {index}\n").into_bytes()
}

/// `count` rules that match no `/p/` path, distinct by `salt`.
fn rules(salt: &str, count: usize) -> String {
    let mut text = String::new();
    for i in 0..count {
        text.push_str(&match i % 5 {
            0 => format!("build-{salt}-{i}/**/*.o\n"),
            1 => format!("*.tmp{salt}{i}\n"),
            2 => format!("/gen/{salt}/{i}/\n"),
            3 => format!("!keep-{salt}-{i}.txt\n"),
            _ => format!("docs/**/draft-{salt}-{i}.md\n"),
        });
    }
    text
}

fn arm(name: &str) -> Vec<(String, String)> {
    match name {
        // One setup Commit like every other arm, with no rules file.
        "missing" => vec![("/rules/none".into(), rules("none", 4))],
        "one" => vec![("/.lww".into(), rules("one", 64))],
        "siblings" | "comments" | "rules-122k" => {
            let mut root = String::new();
            let mut files = Vec::new();
            for s in 1..=15 {
                root.push_str(&format!("%include rules/s{s:02}\n"));
                let text = match name {
                    "siblings" => rules(&format!("s{s}"), 64),
                    "comments" => {
                        let mut text = String::new();
                        let mut n = 0;
                        while text.len() < 1_000_000 - 80 {
                            text.push_str(&format!(
                                "# comment line {n:07} of sibling {s:02}, kept by nobody\n"
                            ));
                            n += 1;
                        }
                        text
                    }
                    _ => many(s),
                };
                files.push((format!("/rules/s{s:02}"), text));
            }
            root.push_str(&match name {
                "rules-122k" => many(0),
                _ => rules("root", 4),
            });
            files.push(("/.lww".into(), root));
            files
        }
        "nested" => {
            let mut files = vec![(
                "/.lww".into(),
                format!("%include rules/n01\n{}", rules("root", 4)),
            )];
            for n in 1..=15 {
                let include = if n < 15 {
                    format!("%include rules/n{:02}\n", n + 1)
                } else {
                    String::new()
                };
                files.push((
                    format!("/rules/n{n:02}"),
                    format!("{include}{}", rules(&format!("n{n}"), 64)),
                ));
            }
            files
        }
        other => panic!("unknown arm {other}"),
    }
}

/// 7,680 anchored rules of about 26 bytes, matching no `/p/` path.
fn many(file: usize) -> String {
    (0..7_680).fold(String::new(), |mut text, i| {
        let _ = writeln!(text, "dir{file:02}/sub{i:05}/**/*.tmp");
        text
    })
}

fn changes(files: impl IntoIterator<Item = (String, Vec<u8>)>) -> SdkValue {
    SdkValue::List(
        files
            .into_iter()
            .map(|(path, bytes)| {
                SdkValue::map([
                    ("op", SdkValue::text("write")),
                    ("path", SdkValue::text(&path)),
                    ("bytes", SdkValue::Bytes(bytes)),
                ])
            })
            .collect(),
    )
}

fn apply(service: &Service, branch: &str, files: impl IntoIterator<Item = (String, Vec<u8>)>) {
    service
        .call(
            "file.apply",
            vec![
                ("branch", SdkValue::text(branch)),
                ("changes", changes(files)),
            ],
        )
        .unwrap_or_else(|refusal| panic!("apply {branch}: {refusal:?}"));
}

fn fork(service: &Service, name: &str, from: &str) {
    service
        .call(
            "branch.fork",
            vec![
                ("name", SdkValue::text(name)),
                ("from", SdkValue::text(from)),
            ],
        )
        .unwrap_or_else(|refusal| panic!("fork {name}: {refusal:?}"));
}

fn ours_side() -> impl Iterator<Item = (String, Vec<u8>)> {
    (0..FILES).map(|i| (file_path(i), lines(i, "OURS", "last")))
}

fn their_side() -> impl Iterator<Item = (String, Vec<u8>)> {
    (0..FILES).map(|i| (file_path(i), lines(i, "first", "THEIRS")))
}

/// Writer, control reader and Workspace readers, summed.
fn work(service: &Service) -> SqlWork {
    let opened = &service.service.opened;
    let writer = opened.session_diagnostics(None).unwrap().unwrap();
    let control = opened
        .session_diagnostics(Some(0))
        .unwrap()
        .unwrap_or_default();
    let mut readers = SqlWork::default();
    for reader in &opened.diagnostics().unwrap().readers {
        readers.accumulate(reader);
    }
    rt::total(&[writer, control, readers.since(&control)])
}

fn elapsed(node: &TimingNode, name: &str) -> f64 {
    let own = if node.name() == name {
        node.elapsed().as_secs_f64() * 1e3
    } else {
        0.0
    };
    own + node
        .children()
        .iter()
        .map(|child| elapsed(child, name))
        .sum::<f64>()
}

/// One measured operation on `service`, printed as an `LWW_LOAD` line.
fn measure(
    store: &TestStore,
    service: &Service,
    arm: &str,
    kind: &str,
    run: usize,
    op: impl FnOnce(),
) {
    let lookups = || {
        let w = service.service.store.work();
        [
            w.object_batches,
            w.object_ids,
            w.length_batches,
            w.length_ids,
        ]
    };
    let (sql_before, lookups_before) = (work(service), lookups());
    let recording = Recording::start();
    trim();
    let rss_before = memory(true);
    let started = Instant::now();
    op();
    let ms = started.elapsed().as_secs_f64() * 1e3;
    let rss_after = memory(false);
    let sql = work(service).since(&sql_before);
    let after = lookups();
    let lookups: Vec<u64> = (0..4).map(|i| after[i] - lookups_before[i]).collect();
    let reports = recording.finish();
    let roots: Vec<_> = reports.iter().filter_map(|report| report.root()).collect();
    let merge: f64 = roots.iter().map(|root| elapsed(root, "merge")).sum();
    let lane: f64 = roots.iter().map(|root| elapsed(root, "merge.lane")).sum();
    let peak = match (rss_before, rss_after) {
        (Some((_, start)), Some((peak, _))) => peak.saturating_sub(start).to_string(),
        _ => "null".to_owned(),
    };
    let backend = if store.postgres.is_some() {
        "postgresql"
    } else {
        "sqlite"
    };
    println!(
        "LWW_LOAD {{\"backend\":\"{backend}\",\"arm\":\"{arm}\",\"kind\":\"{kind}\",\"run\":{run},\"sql\":{},\"lookups\":{lookups:?},\"ms\":{ms:.1},\"merge_ms\":{merge:.1},\"merge_lane_ms\":{lane:.1},\"peak_above_start_kib\":{peak}}}",
        rt::work_json(&sql),
    );
}

const ARMS: [&str; 6] = [
    "missing",
    "one",
    "siblings",
    "nested",
    "comments",
    "rules-122k",
];

fn scenarios(store: &TestStore) {
    let runs: usize = std::env::var("LWW_LOAD_RUNS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(3);
    let arms: Vec<String> = std::env::var("LWW_LOAD_ARMS").map_or_else(
        |_| ARMS.map(str::to_owned).to_vec(),
        |arms| arms.split(',').map(str::to_owned).collect(),
    );
    let setup = store.open();
    for arm_name in &arms {
        let base = format!("base-{arm_name}");
        store.fork(&base);
        let files = arm(arm_name);
        if !files.is_empty() {
            apply(
                &setup,
                &base,
                files.into_iter().map(|(p, t)| (p, t.into_bytes())),
            );
        }
    }
    for run in 0..runs {
        for arm_name in &arms {
            let base = format!("base-{arm_name}");
            // Branch merges, rules from ours.
            for (kind, ours_changes) in [("branch", true), ("branch-fast", false)] {
                let (l, r, m) = (
                    format!("l-{kind}-{arm_name}-{run}"),
                    format!("r-{kind}-{arm_name}-{run}"),
                    format!("m-{kind}-{arm_name}-{run}"),
                );
                fork(&setup, &l, &base);
                fork(&setup, &r, &base);
                if ours_changes {
                    apply(&setup, &l, ours_side());
                }
                apply(&setup, &r, their_side());
                let service = store.open();
                measure(store, &service, arm_name, kind, run, || {
                    let merged = service
                        .call(
                            "branch.merge",
                            vec![
                                ("branch", SdkValue::text(&l)),
                                ("with", SdkValue::text(&r)),
                                ("name", SdkValue::text(&m)),
                            ],
                        )
                        .unwrap_or_else(|refusal| panic!("merge: {refusal:?}"));
                    assert!(
                        matches!(merged.get("conflicts"), None | Some(SdkValue::List(_))),
                        "{merged:?}"
                    );
                });
                service.stop();
            }
            // Workspace merges, rules from the head; `lane` also merges in
            // the lane.
            for kind in ["workspace", "lane"] {
                let w = format!("w-{kind}-{arm_name}-{run}");
                fork(&setup, &w, &base);
                let service = store.open();
                let workspace = service.bind(store.branch(&w));
                for (path, bytes) in ours_side() {
                    write(&workspace, &path, &bytes);
                }
                apply(&setup, &w, their_side());
                let landed = Rc::new(Cell::new(false));
                if kind == "lane" {
                    let seen = landed.clone();
                    let setup_ptr = &setup as *const Service as usize;
                    let branch = w.clone();
                    mark_phases(Some(Box::new(move |name, end| {
                        if name == "lane" && !end && !seen.get() {
                            seen.set(true);
                            // SAFETY: `setup` outlives this Commit, which runs
                            // on this thread; the hook is removed after it.
                            let setup = unsafe { &*(setup_ptr as *const Service) };
                            apply(
                                setup,
                                &branch,
                                [("/q.txt".to_owned(), b"landed\n".to_vec())],
                            );
                        }
                    })));
                }
                measure(store, &service, arm_name, kind, run, || {
                    let committed = adversary::commit(&workspace);
                    assert!(
                        matches!(
                            adversary::verdict(&committed),
                            adversary::Verdict::Committed(_)
                        ),
                        "{kind} {arm_name}: {:?}",
                        committed.map(|c| c.history)
                    );
                });
                mark_phases(None);
                assert_eq!(landed.get(), kind == "lane", "landed in the lane");
                service.unmount(workspace);
                service.stop();
            }
        }
    }
    setup.stop();
}

const SEED: &[(&str, &[u8])] = &[
    ("/p/f00.txt", b"first 0\nmiddle 0\nlast 0\n"),
    ("/p/f01.txt", b"first 1\nmiddle 1\nlast 1\n"),
    ("/p/f02.txt", b"first 2\nmiddle 2\nlast 2\n"),
    ("/p/f03.txt", b"first 3\nmiddle 3\nlast 3\n"),
    ("/p/f04.txt", b"first 4\nmiddle 4\nlast 4\n"),
    ("/p/f05.txt", b"first 5\nmiddle 5\nlast 5\n"),
    ("/p/f06.txt", b"first 6\nmiddle 6\nlast 6\n"),
    ("/p/f07.txt", b"first 7\nmiddle 7\nlast 7\n"),
    ("/p/f08.txt", b"first 8\nmiddle 8\nlast 8\n"),
    ("/p/f09.txt", b"first 9\nmiddle 9\nlast 9\n"),
    ("/p/f10.txt", b"first 10\nmiddle 10\nlast 10\n"),
    ("/p/f11.txt", b"first 11\nmiddle 11\nlast 11\n"),
    ("/p/f12.txt", b"first 12\nmiddle 12\nlast 12\n"),
    ("/p/f13.txt", b"first 13\nmiddle 13\nlast 13\n"),
    ("/p/f14.txt", b"first 14\nmiddle 14\nlast 14\n"),
    ("/p/f15.txt", b"first 15\nmiddle 15\nlast 15\n"),
    ("/p/f16.txt", b"first 16\nmiddle 16\nlast 16\n"),
    ("/p/f17.txt", b"first 17\nmiddle 17\nlast 17\n"),
    ("/p/f18.txt", b"first 18\nmiddle 18\nlast 18\n"),
    ("/p/f19.txt", b"first 19\nmiddle 19\nlast 19\n"),
];

#[test]
#[ignore = "#273 probe: run by hand"]
fn lww_load_sqlite() {
    adversary::tmp();
    scenarios(&TestStore::sqlite("lww-load", SEED));
}

#[test]
#[ignore = "#273 probe: run by hand"]
fn lww_load_postgresql() {
    adversary::tmp();
    let _turn = rt::postgresql_turn();
    let Some(store) = TestStore::postgres("lwwload", SEED) else {
        return;
    };
    scenarios(&store);
}
