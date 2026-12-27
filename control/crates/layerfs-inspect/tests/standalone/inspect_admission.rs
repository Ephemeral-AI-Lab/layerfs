//! Inspect requests in this process (layerfs-project#178 isolation rules 3
//! and 4, the Local route): at most two at once and the third `Busy`, a
//! stuck one answered `Unavailable` at the hard deadline while its helper
//! keeps its permit, a soft budget its work checks between units, a panic
//! answered `Failed`; and what the Local route reads on `native`: a
//! Sandbox's `daemon.log` and its overlay files' sizes, found from the
//! daemon record in the home, with no worker log.
//!
//! The permits are the process's, so every test here takes one lock.
#![cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "../../../layerfs-machine/tests/support/shortened.rs"]
mod shortened;
use layerfs_home::disk::{self, paths, write_record};
use layerfs_home::names::MachineName;
use layerfs_os::process::LocalProcess;
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::record::{DaemonRecord, Local};
use shortened::shortened;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{mpsc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use {
    layerfs_inspect::{self, Window},
    layerfs_sandbox::route::inspect::{HARD, PERMITS, SOFT},
};

/// The soft budget and the deadline of the tests that shorten them.
const SOFT_NOW: Duration = Duration::from_millis(1_500);
const HARD_NOW: Duration = Duration::from_millis(2_250);
const SHORT: (&str, u64) = ("LAYERFS_TEST_INSPECT_SOFT_MS", 1_500);

static PROCESS: Mutex<()> = Mutex::new(());
static NEXT: AtomicU32 = AtomicU32::new(0);

/// The test's turn, once no earlier test's helper is still running.
fn serial() -> MutexGuard<'static, ()> {
    let guard = PROCESS.lock().unwrap_or_else(|poison| poison.into_inner());
    until(Duration::from_secs(15), "earlier helpers", || {
        layerfs_inspect::running() == 0
    });
    guard
}

fn until(within: Duration, what: &str, done: impl Fn() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < within, "{what}: not within {within:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

/// A new home.
fn new_home(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lfs-inspect-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    disk::private_dir(&dir).unwrap();
    disk::ensure(&dir).unwrap();
    dir
}

/// Sandbox `name` of `root` (a home, or a worker's root) as the side that
/// runs it records it, its run folder `directory` named in its daemon
/// record; the folder itself is the caller's to make.
fn sandbox(root: &Path, name: &str, directory: &Path) {
    let me = LocalProcess::observe(std::process::id()).unwrap();
    let daemon = DaemonRecord::local(Local {
        platform: "macos".to_owned(),
        name: directory
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        container: "ab".repeat(32),
        runtime: "process",
        uid: layerfs_home::lock::flock::euid(),
        gid: layerfs_home::lock::flock::egid(),
        directory: directory.display().to_string(),
        process: Some((me.pid, me.start, format!("{:032x}", me.boot.unwrap()))),
        port: Some(1),
        image: "local".to_owned(),
        labels: Vec::new(),
        network: None,
    });
    write_record(
        &paths::sandbox_record(root, name),
        &SdkValue::map([
            ("layout", SdkValue::Int(4)),
            ("name", t(name)),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("id", t(name)),
            ("runtime", t("process")),
            ("environment", daemon.to_record()),
        ]),
    )
    .unwrap();
}

/// Sandbox `s1` of `home` with its run folder made and in it the folder of
/// its one daemon, of Store `shop` (records layout 4: `daemon/shop/`, with
/// its `overlay/`), holding `log` as its `daemon.log`. Answers that
/// daemon's folder.
fn running_sandbox(home: &Path, log: &str) -> PathBuf {
    let folder = paths::run_root(home).join("layerfs-0a1b2c3d-s1");
    let daemon = folder.join("daemon").join("shop");
    std::fs::create_dir_all(daemon.join("overlay")).unwrap();
    std::fs::write(daemon.join("daemon.log"), log).unwrap();
    sandbox(home, "s1", &folder);
    daemon
}

/// `(store, namespace)` of a Workspace of the daemon of Store `shop`.
fn shop(namespaces: &[i64]) -> Vec<(String, i64)> {
    (namespaces.iter())
        .map(|namespace| ("shop".to_owned(), *namespace))
        .collect()
}

fn texts(answer: &SdkValue) -> Vec<String> {
    let Some(SdkValue::List(lines)) = answer.get("lines") else {
        panic!("{answer:?}")
    };
    lines
        .iter()
        .map(|line| line.get_text("text").unwrap().to_owned())
        .collect()
}

fn code(outcome: Result<SdkValue, layerfs_protocol::sdk::SdkRefusal>) -> String {
    match outcome {
        Ok(value) => format!("ok {value:?}"),
        Err(refusal) => refusal.code,
    }
}

#[test]
fn the_third_request_is_busy_and_a_stuck_one_is_abandoned_at_the_hard_deadline() {
    assert_eq!((PERMITS, SOFT.as_secs(), HARD.as_secs()), (2, 4, 6));
    let name = "the_third_request_is_busy_and_a_stuck_one_is_abandoned_at_the_hard_deadline";
    if !shortened(name, &[SHORT]) {
        return;
    }
    let _turn = serial();
    let home = new_home("busy");
    running_sandbox(&home, "started\n");
    let window = Window::default();
    assert_eq!(
        texts(&layerfs_inspect::sandbox_log(&home, "s1", &window).unwrap()),
        ["started"]
    );

    // two reads that do not come back until past the deadline
    let stuck = HARD_NOW + Duration::from_millis(1_500);
    let (done, answers) = mpsc::channel();
    let started = Instant::now();
    for _ in 0..2 {
        let done = done.clone();
        std::thread::spawn(move || {
            let outcome = layerfs_inspect::admit(move |_| {
                std::thread::sleep(stuck);
                Ok(SdkValue::Null)
            });
            let _ = done.send((outcome, started.elapsed()));
        });
    }
    until(Duration::from_secs(2), "both admitted", || {
        layerfs_inspect::running() == 2
    });

    // the third is refused at once, and its work never runs
    let (ran, did_run) = mpsc::channel();
    let asked = Instant::now();
    let third = layerfs_inspect::admit(move |_| {
        let _ = ran.send(());
        Ok(SdkValue::Null)
    });
    let refusal = third.unwrap_err();
    assert_eq!(refusal.code, "Busy", "{refusal:?}");
    assert!(asked.elapsed() < Duration::from_millis(500));
    assert!(did_run.try_recv().is_err(), "refused work ran");
    // the Local route of a call takes its permit from the same two
    assert_eq!(
        code(layerfs_inspect::sandbox_log(&home, "s1", &window)),
        "Busy"
    );
    let sizes =
        layerfs_inspect::overlay_sizes(&home, layerfs_home::names::HOST_MACHINE, "s1", &shop(&[1]));
    assert_eq!(sizes.unwrap_err().code, "Busy");

    // each caller is answered at the hard deadline, before its work ends
    for _ in 0..2 {
        let (outcome, after) = answers.recv_timeout(Duration::from_secs(8)).unwrap();
        let refusal = outcome.unwrap_err();
        assert_eq!(refusal.code, "Unavailable", "{refusal:?}");
        assert!(
            refusal.message.contains("in 2.25 s and was abandoned"),
            "{refusal:?}"
        );
        assert!(after >= HARD_NOW && after < stuck, "{after:?}");
    }
    // the abandoned helpers still hold both permits: still `Busy`
    assert_eq!(layerfs_inspect::running(), 2);
    assert_eq!(
        code(layerfs_inspect::sandbox_log(&home, "s1", &window)),
        "Busy"
    );
    // once they end, requests are admitted again
    until(Duration::from_secs(4), "the helpers' end", || {
        layerfs_inspect::running() == 0
    });
    assert!(started.elapsed() >= stuck);
    assert_eq!(
        texts(&layerfs_inspect::sandbox_log(&home, "s1", &window).unwrap()),
        ["started"]
    );
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn work_past_its_soft_budget_answers_what_it_has_so_far() {
    let name = "work_past_its_soft_budget_answers_what_it_has_so_far";
    if !shortened(name, &[SHORT]) {
        return;
    }
    let _turn = serial();
    let started = Instant::now();
    // a walk of many units, as a folder listing is
    let answer = layerfs_inspect::admit(|budget| {
        let mut entries = 0;
        while !budget.spent() {
            entries += 1;
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(SdkValue::map([
            ("entries", SdkValue::Int(entries)),
            ("has_more", SdkValue::Bool(true)),
            ("reason", t("deadline")),
        ]))
    })
    .unwrap();
    let after = started.elapsed();
    assert!(after >= SOFT_NOW && after < HARD_NOW, "{after:?}");
    assert_eq!(answer.get_text("reason"), Some("deadline"));
    assert!(answer.get_int("entries").unwrap() > 40, "{answer:?}");
    assert_eq!(
        layerfs_inspect::running(),
        0,
        "the permit is free with the answer"
    );
    // work that ends in time never sees its budget spent
    let quick = layerfs_inspect::admit(|budget| Ok(SdkValue::Bool(budget.spent()))).unwrap();
    assert_eq!(quick, SdkValue::Bool(false));
}

#[test]
fn work_that_panics_is_failed_and_frees_its_permit() {
    let _turn = serial();
    for _ in 0..3 {
        let refusal = layerfs_inspect::admit(|_| panic!("a read\nwent wrong")).unwrap_err();
        assert_eq!(refusal.code, "Failed", "{refusal:?}");
        assert_eq!(
            refusal.message,
            "an inspect request panicked and changed nothing: a read went wrong"
        );
        assert_eq!(layerfs_inspect::running(), 0);
    }
    assert_eq!(
        layerfs_inspect::admit(|_| Ok(SdkValue::Int(7))).unwrap(),
        SdkValue::Int(7)
    );
}

#[test]
fn the_local_route_reads_a_native_sandbox_s_log_from_its_recorded_run_folder() {
    let _turn = serial();
    let home = new_home("log");
    let folder = running_sandbox(&home, "one\ntwo\n");
    let first = layerfs_inspect::sandbox_log(&home, "s1", &Window::default()).unwrap();
    assert_eq!(texts(&first), ["one", "two"]);
    assert_eq!(first.get("has_more"), Some(&SdkValue::Bool(false)));
    // followed by cursor
    std::fs::write(folder.join("daemon.log"), "one\ntwo\nthree\n").unwrap();
    let cursor = first.get_text("cursor").unwrap().to_owned();
    let window = Window {
        cursor: Some(cursor.clone()),
        ..Window::default()
    };
    assert_eq!(
        texts(&layerfs_inspect::sandbox_log(&home, "s1", &window).unwrap()),
        ["three"]
    );
    // a window is checked before the Sandbox is looked up
    for window in [
        Window {
            limit: Some(0),
            ..Window::default()
        },
        Window {
            cursor: Some(cursor.clone()),
            before: Some(cursor.clone()),
            limit: None,
        },
    ] {
        assert_eq!(
            code(layerfs_inspect::sandbox_log(&home, "nobody", &window)),
            "InvalidInput"
        );
    }
    // the Sandbox recreated: a new file, and the old cursor is stale
    std::fs::rename(folder.join("daemon.log"), folder.join("kept")).unwrap();
    std::fs::write(folder.join("daemon.log"), "again\n").unwrap();
    let stale = layerfs_inspect::sandbox_log(&home, "s1", &window).unwrap_err();
    assert_eq!(stale.code, "InvalidInput", "{stale:?}");
    assert!(stale
        .message
        .starts_with("sandbox.log: the cursor is stale"));

    // a second Store's daemon: the log names its daemon (records layout 4)
    let other = folder.parent().unwrap().join("ware");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("daemon.log"), "ware's\n").unwrap();
    let several = layerfs_inspect::sandbox_log(&home, "s1", &Window::default()).unwrap_err();
    assert_eq!(several.code, "InvalidInput", "{several:?}");
    assert!(several.message.contains("shop, ware"), "{several:?}");
    let of = |store| layerfs_inspect::daemon_log(&home, "s1", Some(store), &Window::default());
    assert_eq!(texts(&of("ware").unwrap()), ["ware's"]);
    assert_eq!(texts(&of("shop").unwrap()), ["again"]);
    assert_eq!(code(of("none")), "NoSuchSandbox");
    assert_eq!(code(of("../shop")), "InvalidInput");

    // the host machine has no machine worker, so no machine worker log
    let native = MachineName::parse(layerfs_home::names::HOST_MACHINE).unwrap();
    let none = layerfs_inspect::machine_log(&home, &native, &Window::default()).unwrap_err();
    assert_eq!(none.code, "Unsupported", "{none:?}");
    assert_eq!(none.detail.get_text("reason"), Some("no_worker"));
    // and a home is not asked for one, whatever names the kind
    let asked = layerfs_inspect::ask(
        &home,
        layerfs_home::names::HOST_MACHINE,
        "machine_log",
        SdkValue::map([]),
    );
    assert_eq!(asked.unwrap_err().code, "Unsupported");
    let unknown = layerfs_inspect::ask(
        &home,
        layerfs_home::names::HOST_MACHINE,
        "nothing",
        SdkValue::map([]),
    );
    assert_eq!(unknown.unwrap_err().code, "InvalidInput");
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_sandbox_with_no_run_folder_on_this_side_is_no_such_sandbox() {
    let _turn = serial();
    let home = new_home("lost");
    let window = Window::default();
    // no record
    let none = layerfs_inspect::sandbox_log(&home, "s1", &window).unwrap_err();
    assert_eq!(none.code, "NoSuchSandbox", "{none:?}");
    // a record with no daemon record: created, never started
    write_record(
        &paths::sandbox_record(&home, "s1"),
        &SdkValue::map([
            ("layout", SdkValue::Int(4)),
            ("name", t("s1")),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
        ]),
    )
    .unwrap();
    assert_eq!(
        code(layerfs_inspect::sandbox_log(&home, "s1", &window)),
        "NoSuchSandbox"
    );
    // a daemon record whose run folder is gone
    let folder = paths::run_root(&home).join("layerfs-0a1b2c3d-s1");
    sandbox(&home, "s1", &folder);
    let gone = layerfs_inspect::sandbox_log(&home, "s1", &window).unwrap_err();
    assert_eq!(gone.code, "NoSuchSandbox", "{gone:?}");
    assert_eq!(gone.message, "no Sandbox s1 runs on this machine");
    // a run folder with no log yet: an empty log
    std::fs::create_dir_all(&folder).unwrap();
    let empty = layerfs_inspect::sandbox_log(&home, "s1", &window).unwrap();
    assert!(texts(&empty).is_empty());
    // the log is read from the folder alone: whether the daemon the record
    // names still runs is never asked, so one that ended leaves it readable
    std::fs::write(folder.join("daemon.log"), "last words\n").unwrap();
    assert_eq!(
        texts(&layerfs_inspect::sandbox_log(&home, "s1", &window).unwrap()),
        ["last words"]
    );

    // a record that names a folder outside the run root is never read
    let outside = home.join("elsewhere");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("daemon.log"), "not a Sandbox's\n").unwrap();
    for directory in [
        outside.clone(),
        paths::run_root(&home),
        paths::run_root(&home).join("a").join(".."),
        PathBuf::from("/"),
    ] {
        sandbox(&home, "s1", &directory.join("x"));
        // `sandbox` names `<directory>/x`; put the directory itself
        let path = paths::sandbox_record(&home, "s1");
        let record = disk::read_record(&path).unwrap().unwrap();
        let daemon = record.get("environment").unwrap().clone();
        let daemon = disk::with_field(daemon, "directory", t(&directory.display().to_string()));
        write_record(&path, &disk::with_field(record, "environment", daemon)).unwrap();
        let refused = layerfs_inspect::sandbox_log(&home, "s1", &window).unwrap_err();
        assert_eq!(refused.code, "InvalidInput", "{directory:?}: {refused:?}");
        assert!(refused.message.contains("outside"), "{refused:?}");
    }
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn overlay_sizes_are_read_by_stat_without_opening_a_file() {
    let _turn = serial();
    let home = new_home("overlay");
    let folder = running_sandbox(&home, "");
    let overlay = folder.join("overlay");
    // files this process cannot open: a size read that opened one would fail
    for (name, bytes) in [
        ("overlay.sqlite", 4096),
        ("1.sqlite", 8192),
        ("3.sqlite", 0),
    ] {
        let path = overlay.join(name);
        std::fs::write(&path, vec![7u8; bytes]).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    }
    // a link is not a Workspace's overlay file, whatever it points at
    std::os::unix::fs::symlink(overlay.join("1.sqlite"), overlay.join("4.sqlite")).unwrap();
    let asked = shop(&[1, 2, 3, 4]);
    // the answer, as a worker sends it and the home side answers it: null
    // for a Workspace with no overlay file (2) and for the link (4)
    let sizes =
        layerfs_inspect::overlay_sizes(&home, layerfs_home::names::HOST_MACHINE, "s1", &asked)
            .unwrap();
    // with them, what this side sees of the Sandbox's daemon process
    // (layerfs-project#164): the record names this test, a host process,
    // which has no cgroup for its Workspaces either
    let started = sizes.get("daemon").unwrap().get_int("started_at").unwrap();
    assert_eq!(
        layerfs_home::json::print(&sizes),
        format!(
            concat!(
                r#"{{"overlay_sizes":[{{"store":"shop","namespace":1,"bytes":8192}},"#,
                r#"{{"store":"shop","namespace":2,"bytes":null}},"#,
                r#"{{"store":"shop","namespace":3,"bytes":0}},"#,
                r#"{{"store":"shop","namespace":4,"bytes":null}}],"#,
                r#""daemon":{{"pid":{},"started_at":{}}},"usage":null,"usage_reason":"host_process","#,
                r#""workspace_usage":null,"workspace_usage_reason":"host_process"}}"#
            ),
            std::process::id(),
            started
        )
    );
    // a Sandbox with no Workspace is asked for its process alone
    let none = layerfs_inspect::overlay_sizes(&home, layerfs_home::names::HOST_MACHINE, "s1", &[])
        .unwrap();
    assert_eq!(none.get("overlay_sizes"), Some(&SdkValue::List(Vec::new())));
    assert_eq!(none.get("daemon"), sizes.get("daemon"));
    // the request by its kind is the same read
    let named = asked.iter().map(|(store, namespace)| {
        SdkValue::map([
            ("store", t(store)),
            ("namespace", SdkValue::Int(*namespace)),
        ])
    });
    let request = SdkValue::map([
        ("sandbox", t("s1")),
        ("workspaces", SdkValue::List(named.collect())),
    ]);
    let answer = layerfs_inspect::ask(
        &home,
        layerfs_home::names::HOST_MACHINE,
        "overlay_sizes",
        request,
    )
    .unwrap();
    assert_eq!(answer, sizes);
    // a Store that is not a Store name is never a folder: its size is null
    let odd = layerfs_inspect::overlay_sizes(
        &home,
        layerfs_home::names::HOST_MACHINE,
        "s1",
        &[("../shop".to_owned(), 1)],
    )
    .unwrap();
    let Some(SdkValue::List(odd)) = odd.get("overlay_sizes") else {
        panic!("{odd:?}")
    };
    assert_eq!(odd[0].get("bytes"), Some(&SdkValue::Null), "{odd:?}");
    // what is not a list of `{ store, namespace }` is refused, and so is a
    // lost Sandbox
    let one = |store: SdkValue, namespace: SdkValue| {
        SdkValue::List(vec![SdkValue::map([
            ("store", store),
            ("namespace", namespace),
        ])])
    };
    for workspaces in [
        SdkValue::Null,
        SdkValue::List(vec![SdkValue::Int(1)]),
        one(t("shop"), t("1")),
        one(t("shop"), SdkValue::Int(-1)),
        one(SdkValue::Null, SdkValue::Int(1)),
    ] {
        let request = SdkValue::map([("sandbox", t("s1")), ("workspaces", workspaces)]);
        let refused = layerfs_inspect::ask(
            &home,
            layerfs_home::names::HOST_MACHINE,
            "overlay_sizes",
            request,
        );
        assert_eq!(refused.unwrap_err().code, "InvalidInput");
    }
    let lost =
        layerfs_inspect::overlay_sizes(&home, layerfs_home::names::HOST_MACHINE, "s2", &asked)
            .unwrap_err();
    assert_eq!(lost.code, "NoSuchSandbox", "{lost:?}");
    for name in ["overlay.sqlite", "1.sqlite", "3.sqlite"] {
        let path = overlay.join(name);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    std::fs::remove_dir_all(home).unwrap();
}
