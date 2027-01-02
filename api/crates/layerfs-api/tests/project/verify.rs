//! Public answers over a real Normal SQLite Store with live and retained roots.
use layerfs_api::home::{self, paths};
use layerfs_protocol::sdk::{hex, SdkValue};
use rusqlite::{params, Connection};
use std::{
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

#[test]
fn project_verify_reports_a_missing_pack_below_the_ceiling() {
    let f = Fixture::new();
    let home = f.home();
    let raw = f.raw();
    let pid: i64 = raw
        .query_row(
            "SELECT pack_id FROM object_location WHERE role=10",
            [],
            |r| r.get(0),
        )
        .unwrap();
    ok(
        home,
        "branch.fork",
        [
            ("project", t(PROJECT)),
            ("name", t("work")),
            ("from", t("main")),
        ],
    );
    ok(
        home,
        "file.write",
        [
            ("project", t(PROJECT)),
            ("branch", t("work")),
            ("path", t("/other")),
            ("content", t("second pack")),
        ],
    );
    let project = || ok(home, "project.verify", [("project", t(PROJECT))]);
    assert_eq!(project().get_text("status"), Some("ok"));
    let triggers = raw
        .prepare("SELECT name,sql FROM sqlite_master WHERE type='trigger' AND tbl_name='pack'")
        .unwrap()
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    raw.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
    for (name, _) in &triggers {
        raw.execute_batch(&format!("DROP TRIGGER \"{name}\""))
            .unwrap();
    }
    assert_eq!(
        raw.execute(
            "DELETE FROM pack WHERE pack_id=?1 AND pack_id < (SELECT max(pack_id) FROM pack)",
            [pid]
        )
        .unwrap(),
        1
    );
    for (_, sql) in triggers {
        raw.execute_batch(&sql).unwrap();
    }
    let answer = project();
    assert_eq!(answer.get_text("status"), Some("error"));
    assert!(answer.get_int("problems_count").unwrap() > 0);
}

const PROJECT: &str = "shop/app";

fn call(home: &Path, method: &str, args: SdkValue, events: &mut dyn FnMut(SdkValue)) -> SdkValue {
    layerfs_api::call(Some(crate::root::root_of(home)), method, args, events)
        .unwrap_or_else(|e| panic!("{method}: {} {}", e.code, e.message))
}

fn ok<const N: usize>(home: &Path, method: &str, args: [(&str, SdkValue); N]) -> SdkValue {
    call(home, method, SdkValue::map(args), &mut |_| {})
}

fn list<'a>(value: &'a SdkValue, key: &str) -> &'a [SdkValue] {
    let Some(SdkValue::List(found)) = value.get(key) else {
        panic!("{key}: {value:?}")
    };
    found
}

fn t(value: &str) -> SdkValue {
    SdkValue::text(value)
}

struct Fixture(std::path::PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let temp = std::env::temp_dir().join(format!(
            "layerfs-verify-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        home::private_dir(&temp).unwrap();
        home::open(&temp).unwrap();
        let source = temp.join("src");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("file"), b"original data\n").unwrap();
        ok(&temp, "store.create", [("name", t("shop"))]);
        ok(
            &temp,
            "project.init",
            [
                ("project", t(PROJECT)),
                ("folder", t(source.to_str().unwrap())),
            ],
        );
        Self(temp)
    }
    fn home(&self) -> &Path {
        &self.0
    }
    fn raw(&self) -> Connection {
        Connection::open(paths::store_file(self.home(), "shop")).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn verify_attributes_live_and_retained_damage_in_the_correct_scope() {
    let f = Fixture::new();
    let home = f.home();
    let raw = f.raw();
    let root = || -> Vec<u8> {
        raw.query_row(
            "SELECT l.root_id FROM layer l JOIN layer_stack s ON s.head_layer_id=l.layer_id",
            [],
            |row| row.get(0),
        )
        .unwrap()
    };
    let old = root();
    ok(
        home,
        "branch.fork",
        [
            ("project", t(PROJECT)),
            ("name", t("work")),
            ("from", t("main")),
        ],
    );
    ok(
        home,
        "file.write",
        [
            ("project", t(PROJECT)),
            ("branch", t("work")),
            ("path", t("/file")),
            ("content", t("changed contents")),
        ],
    );
    ok(
        home,
        "branch.publish",
        [("project", t(PROJECT)), ("branch", t("work"))],
    );
    ok(
        home,
        "branch.remove",
        [("project", t(PROJECT)), ("branch", t("work"))],
    );
    let live = root();
    assert_ne!(old, live);
    let length_shift = |id: &[u8], delta: i64| {
        assert_eq!(raw.execute("UPDATE object_location SET canonical_length=canonical_length+?2 WHERE object_id=?1", params![id,delta]).unwrap(), 1);
    };
    length_shift(&old, 1);
    let store = ok(home, "store.verify", [("store", t("shop"))]);
    assert_eq!(store.get_text("status"), Some("error"), "{store:?}");
    let old_id = hex(&old);
    assert!(
        list(&store, "problems").iter().any(|p| {
            p.get_text("layer") == Some("content")
                && p.get_text("object") == Some(&old_id)
                && p.get("live") == Some(&SdkValue::Bool(false))
                && list(p, "reached_by").is_empty()
        }),
        "{store:?}"
    );
    let project = ok(home, "project.verify", [("project", t(PROJECT))]);
    assert_eq!(project.get_text("status"), Some("ok"), "{project:?}");
    assert_eq!(
        list(&project, "layers")[0].get_text("reason"),
        Some("project_scope")
    );
    length_shift(&old, -1);
    for n in 0..10 {
        ok(
            home,
            "branch.fork",
            [
                ("project", t(PROJECT)),
                ("name", t(&format!("fork-{n}"))),
                ("from", t("main")),
            ],
        );
    }
    length_shift(&live, 1);
    for (method, args) in [
        ("store.verify", [("store", t("shop"))]),
        ("project.verify", [("project", t(PROJECT))]),
    ] {
        let answer = ok(home, method, args);
        assert_eq!(answer.get_text("status"), Some("error"), "{answer:?}");
        let live_id = hex(&live);
        let problem = list(&answer, "problems")
            .iter()
            .find(|p| {
                p.get_text("object") == Some(&live_id) && p.get_text("layer") == Some("content")
            })
            .unwrap_or_else(|| panic!("{answer:?}"));
        assert_eq!(problem.get_int("reached_by_count"), Some(11), "{problem:?}");
        let heads = list(problem, "reached_by");
        assert_eq!(heads.len(), 8);
        assert_eq!(heads[0].get_text("project"), Some(PROJECT));
        assert_eq!(heads[0].get_text("branch"), Some("fork-0"));
    }
}

#[test]
fn verify_abort_releases_the_sqlite_snapshot_in_every_phase() {
    let f = Fixture::new();
    let conn = f.raw();
    for phase in ["physical", "structural", "content"] {
        let flag = Arc::new(AtomicBool::new(false));
        let mut signalled = None;
        let answer = layerfs_api::call_scoped_cancellable(
            Some(crate::root::root_of(f.home())),
            None,
            "store.verify",
            SdkValue::map([("store", t("shop"))]),
            &mut |event| {
                let progress = event.get("progress").unwrap();
                if progress.get_text("phase") == Some(phase) && signalled.is_none() {
                    conn.execute_batch("PRAGMA wal_autocheckpoint=0; CREATE TABLE verify_wal_marker(value INTEGER); DROP TABLE verify_wal_marker").unwrap();
                    signalled = Some(std::time::Instant::now());
                    flag.store(true, Ordering::Relaxed);
                }
            },
            layerfs_api::Client::Rust,
            flag.clone(),
        )
        .unwrap();
        assert!(
            signalled.expect("the phase started").elapsed() < std::time::Duration::from_secs(1)
        );
        assert_eq!(answer.get_text("status"), Some("not_checked"), "{answer:?}");
        assert!(
            list(&answer, "layers")
                .iter()
                .any(|item| item.get_text("layer") == Some(phase)
                    && item.get_text("reason") == Some("cancelled")),
            "{answer:?}"
        );
        let (busy, _, _): (i64, i64, i64) = conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .unwrap();
        assert_eq!(busy, 0, "{phase} left the SQLite WAL pinned");
    }
}

#[test]
fn cold_sqlite_verify_returns_while_the_directory_lane_is_held() {
    use nix::fcntl::{Flock, FlockArg};
    use std::{fs::File, sync::mpsc, time::Duration};

    let f = Fixture::new();
    layerfs_store::admin::open::close::close_idle(Duration::ZERO);
    let path = paths::store_file(f.home(), "shop");
    assert!(!path.with_file_name("store.sqlite-shm").exists());
    let lane = Flock::lock(
        File::open(path.parent().unwrap()).unwrap(),
        FlockArg::LockExclusive,
    )
    .unwrap();
    let home = f.home().to_path_buf();
    let flag = Arc::new(AtomicBool::new(false));
    let requested = flag.clone();
    let (answer, wait) = mpsc::channel();
    let child = std::thread::spawn(move || {
        let found = layerfs_api::call_scoped_cancellable(
            Some(crate::root::root_of(&home)),
            None,
            "store.verify",
            SdkValue::map([("store", t("shop"))]),
            &mut |_| {},
            layerfs_api::Client::Rust,
            flag,
        )
        .unwrap();
        let _ = answer.send(found);
    });
    let result = wait.recv_timeout(Duration::from_millis(900));
    requested.store(true, Ordering::Relaxed);
    drop(lane);
    let report = result.expect("verify must return while the lane is still held");
    child.join().unwrap();
    assert_eq!(report.get_text("status"), Some("not_checked"), "{report:?}");
    assert_eq!(
        list(&report, "layers")[1].get_text("reason"),
        Some("busy"),
        "{report:?}"
    );
}

#[test]
fn unreadable_other_head_withholds_a_partial_reach_count() {
    let f = Fixture::new();
    let home = f.home();
    let raw = f.raw();
    let shared: Vec<u8> = raw
        .query_row(
            "SELECT object_id FROM object_location WHERE role=?1",
            [layerfs_content::ObjectRole::WholeFile.code()],
            |row| row.get(0),
        )
        .unwrap();
    ok(
        home,
        "branch.fork",
        [
            ("project", t(PROJECT)),
            ("name", t("other")),
            ("from", t("main")),
        ],
    );
    ok(
        home,
        "file.write",
        [
            ("project", t(PROJECT)),
            ("branch", t("other")),
            ("path", t("/extra")),
            ("content", t("extra")),
        ],
    );
    let other: Vec<u8> = raw.query_row(
        "SELECT c.root_id FROM branch b JOIN \"commit\" c ON c.commit_id=b.head_commit_id WHERE b.name='other'",
        [], |row| row.get(0),
    ).unwrap();
    for id in [&shared, &other] {
        assert_eq!(
            raw.execute(
                "UPDATE object_location SET canonical_length=canonical_length+1 WHERE object_id=?1",
                [id]
            )
            .unwrap(),
            1
        );
    }
    let answer = ok(home, "store.verify", [("store", t("shop"))]);
    let id = hex(&shared);
    let problem = list(&answer, "problems")
        .iter()
        .find(|p| p.get_text("check") == Some("store.objects") && p.get_text("object") == Some(&id))
        .unwrap_or_else(|| panic!("{answer:?}"));
    assert_eq!(
        problem.get("reached_by"),
        Some(&SdkValue::Null),
        "{problem:?}"
    );
    assert!(problem.get("reached_by_count").is_none(), "{problem:?}");
}

#[test]
fn an_unresolved_live_head_leaves_project_content_unchecked() {
    let f = Fixture::new();
    ok(
        f.home(),
        "branch.fork",
        [
            ("project", t(PROJECT)),
            ("name", t("lost")),
            ("from", t("main")),
        ],
    );
    let raw = f.raw();
    raw.execute_batch("PRAGMA foreign_keys=OFF; PRAGMA ignore_check_constraints=ON")
        .unwrap();
    let mut missing = [0x44; 33];
    missing[0] = 0x12;
    let check_report = || {
        let report = ok(f.home(), "project.verify", [("project", t(PROJECT))]);
        assert_eq!(report.get_text("status"), Some("error"), "{report:?}");
        let layers = list(&report, "layers");
        assert_eq!(layers[1].get_text("status"), Some("error"), "{report:?}");
        assert_eq!(
            layers[2].get_text("status"),
            Some("not_checked"),
            "{report:?}"
        );
    };
    for head in [missing.as_slice(), &missing[..2]] {
        assert_eq!(
            raw.execute(
                "UPDATE branch SET head_commit_id=?1 WHERE name='lost'",
                [head]
            )
            .unwrap(),
            1
        );
        check_report();
    }
    raw.execute(
        "UPDATE branch SET branch_id=X'11',head_commit_id=NULL WHERE name='lost'",
        [],
    )
    .unwrap();
    check_report();
}

#[test]
fn a_damaged_file_digest_names_its_object_and_live_head() {
    let f = Fixture::new();
    let raw = f.raw();
    let id: Vec<u8> = raw
        .query_row(
            "SELECT object_id FROM object_location WHERE role=?1",
            [layerfs_content::ObjectRole::WholeFile.code()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        raw.execute(
            "INSERT INTO file_digest(digest,length,root) VALUES(zeroblob(32),?1,?2)",
            params![b"original data\n".len() as i64, &id],
        )
        .unwrap(),
        1
    );
    let report = ok(f.home(), "store.verify", [("store", t("shop"))]);
    let problem = list(&report, "problems")
        .iter()
        .find(|p| p.get_text("check") == Some("store.advisory.file_digests"))
        .unwrap_or_else(|| panic!("{report:?}"));
    assert_eq!(
        problem.get_text("object"),
        Some(hex(&id).as_str()),
        "{problem:?}"
    );
    assert_eq!(problem.get_int("reached_by_count"), Some(1), "{problem:?}");
    assert_eq!(
        list(problem, "reached_by")[0].get_text("branch"),
        Some("main")
    );
}
