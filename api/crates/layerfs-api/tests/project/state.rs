//! A project's state, its answers and its cursor (call surface 2.0):
//! `project.list` and `project.get` derive `blocked` from the records of a
//! project's Store and that Store's machine with no probe, `busy` from the
//! `op` an Init or a delete keeps in the project's record, and `broken`
//! `unresolved` from one whose owner is gone. The records-only cases run on
//! any host; the cases that open a Store run where a sqlite Store opens.
use layerfs_api::home::{self, paths, write_record};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lfs-project-state-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn private_home(tag: &str) -> PathBuf {
    let home = tempdir(tag);
    home::open(&home).unwrap();
    home
}

fn call(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> Result<SdkValue, SdkRefusal> {
    let args = SdkValue::Map(
        args.iter()
            .map(|(n, v)| ((*n).to_owned(), v.clone()))
            .collect(),
    );
    layerfs_api::call(Some(crate::root::root_of(home)), name, args, &mut |_| {})
}

fn ok(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> SdkValue {
    call(home, name, args).unwrap_or_else(|r| panic!("{name}: {} {}", r.code, r.message))
}

fn items(list: &SdkValue) -> Vec<SdkValue> {
    match list.get("items") {
        Some(SdkValue::List(items)) => items.clone(),
        other => panic!("{other:?}"),
    }
}

/// The keys of a map, in order.
fn keys(value: &SdkValue) -> Vec<String> {
    match value {
        SdkValue::Map(fields) => fields.iter().map(|(key, _)| key.clone()).collect(),
        other => panic!("{other:?}"),
    }
}

/// Project `name` of Store `store`'s record: its name and `fields`.
fn project_record(home: &Path, store: &str, name: &str, fields: Vec<(&str, SdkValue)>) {
    let mut record = vec![("name".to_owned(), t(name))];
    record.extend(fields.into_iter().map(|(k, v)| (k.to_owned(), v)));
    write_record(
        &paths::project_record(home, store, name),
        &SdkValue::Map(record),
    )
    .unwrap();
}

/// A recorded operation `call` at `phase`, owned by process `pid` (0 is no
/// process; 1 is one that lives and is not this one).
pub(super) fn op(call: &str, phase: &str, pid: i64, uncertain: bool) -> SdkValue {
    SdkValue::map([
        ("id", t("op-0000000000000001")),
        ("name", t(call)),
        ("phase", t(phase)),
        ("args", SdkValue::Null),
        ("owner", SdkValue::map([("pid", SdkValue::Int(pid))])),
        ("started", SdkValue::Int(1_000)),
        ("updated", SdkValue::Int(1_000)),
        ("uncertain", SdkValue::Bool(uncertain)),
    ])
}

/// A home with sqlite Store `shop` on machine `gone`, which the home does
/// not record: the Store is blocked by it, `missing`, so no Store is asked.
fn shop_on_a_missing_machine(tag: &str) -> PathBuf {
    let home = private_home(tag);
    write_record(
        &paths::store_record(&home, "shop"),
        &SdkValue::map([
            ("name", t("shop")),
            ("kind", t("sqlite")),
            ("machine", t("gone")),
        ]),
    )
    .unwrap();
    home
}

#[test]
fn a_project_of_a_blocked_store_answers_blocked_from_records_alone() {
    let home = shop_on_a_missing_machine("blocked");
    project_record(
        &home,
        "shop",
        "api",
        vec![("created", SdkValue::Int(7_000))],
    );
    project_record(&home, "shop", "web", vec![]);
    let by = SdkValue::map([("machine", t("gone")), ("reason", t("missing"))]);

    let list = ok(&home, "project.list", &[]);
    let rows = items(&list);
    assert_eq!(rows.len(), 2, "{list:?}");
    for (row, name) in rows.iter().zip(["shop/api", "shop/web"]) {
        assert_eq!(keys(row), ["project", "state", "blocked_by"], "{row:?}");
        assert_eq!(row.get_text("project"), Some(name));
        assert_eq!(row.get_text("state"), Some("blocked"));
        assert_eq!(row.get("blocked_by"), Some(&by));
    }
    assert_eq!(list.get("next_cursor"), None, "one page");

    // the long form: every key, `commit` null (the Store was not read) and
    // `size` null for a blocked project
    let long = ok(
        &home,
        "project.list",
        &[
            ("detail", SdkValue::Bool(true)),
            ("with", SdkValue::List(vec![t("stats")])),
        ],
    );
    let row = &items(&long)[0];
    assert_eq!(
        keys(row),
        [
            "project",
            "state",
            "op",
            "blocked_by",
            "reason",
            "fix",
            "store",
            "engine",
            "machine",
            "commit",
            "created_at",
            "size"
        ]
    );
    assert_eq!(row.get_text("engine"), Some("sqlite"));
    assert_eq!(row.get_text("machine"), Some("gone"));
    assert_eq!(row.get("commit"), Some(&SdkValue::Null));
    assert_eq!(row.get("size"), Some(&SdkValue::Null));
    assert_eq!(row.get_text("created_at"), Some("1970-01-01T00:00:07Z"));

    let got = ok(&home, "project.get", &[("project", t("shop/api"))]);
    assert_eq!(
        got,
        SdkValue::map([
            ("store", t("shop")),
            ("state", t("blocked")),
            ("blocked_by", by.clone()),
        ])
    );
    let missing = call(&home, "project.get", &[("project", t("shop/none"))]).unwrap_err();
    assert_eq!(missing.code, "NotFound", "{missing:?}");
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_page_ends_at_its_limit_and_its_cursor_carries_the_store_filter_only() {
    let home = shop_on_a_missing_machine("cursor");
    for name in ["a", "b", "c"] {
        project_record(&home, "shop", name, vec![]);
    }
    let page = |args: &[(&str, SdkValue)]| ok(&home, "project.list", args);
    let names = |list: &SdkValue| -> Vec<String> {
        (items(list).iter())
            .filter_map(|row| row.get_text("project").map(str::to_owned))
            .collect()
    };
    let limit = ("limit", SdkValue::Int(2));
    let first = page(&[("store", t("shop")), limit.clone()]);
    assert_eq!(names(&first), ["shop/a", "shop/b"]);
    let cursor = first.get("next_cursor").cloned().expect("a cursor");
    // the cursor carries the filter: given alone, or with the same one
    let rest = page(&[("cursor", cursor.clone())]);
    assert_eq!(names(&rest), ["shop/c"]);
    assert_eq!(rest.get("next_cursor"), None);
    let same = page(&[("store", t("shop")), ("cursor", cursor.clone())]);
    assert_eq!(names(&same), ["shop/c"]);
    // another filter, an altered cursor or a bad limit is refused
    let refused = |args: &[(&str, SdkValue)]| call(&home, "project.list", args).unwrap_err().code;
    assert_eq!(
        refused(&[("store", t("other")), ("cursor", cursor.clone())]),
        "InvalidInput"
    );
    assert_eq!(
        refused(&[("cursor", t("bm90LWEtY3Vyc29y"))]),
        "InvalidInput"
    );
    assert_eq!(refused(&[("limit", SdkValue::Int(0))]), "InvalidInput");
    assert_eq!(refused(&[("limit", SdkValue::Int(1001))]), "InvalidInput");
    // the old paging and the old positional are gone, with no alias
    assert_eq!(refused(&[("page_size", SdkValue::Int(1))]), "InvalidInput");
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_recorded_init_or_delete_makes_the_project_busy_or_broken() {
    let home = shop_on_a_missing_machine("ops");
    let mine = std::process::id() as i64;
    project_record(
        &home,
        "shop",
        "busy",
        vec![("op", op("project.delete", "mark", mine, false))],
    );
    project_record(
        &home,
        "shop",
        "lost",
        vec![("op", op("project.delete", "mark", 0, true))],
    );
    project_record(
        &home,
        "shop",
        "stopped",
        vec![("op", op("project.init", "check", 0, false))],
    );
    // a gone owner's certain delete holds nothing: the Store's block shows
    project_record(
        &home,
        "shop",
        "stale",
        vec![("op", op("project.delete", "mark", 0, false))],
    );
    let state = |name: &str| {
        ok(
            &home,
            "project.get",
            &[("project", t(&format!("shop/{name}")))],
        )
    };

    let busy = state("busy");
    assert_eq!(busy.get_text("state"), Some("busy"), "{busy:?}");
    assert_eq!(
        busy.get("op"),
        Some(&SdkValue::map([
            ("name", t("delete")),
            ("phase", t("mark")),
            ("started_at", t("1970-01-01T00:00:01Z")),
        ]))
    );
    // A delete may be resumed. A missing machine cannot tell us
    // whether the interrupted Init has already published a project.
    let resume = t("layerfs project delete shop/lost");
    for (name, fix) in [("lost", Some(&resume)), ("stopped", None)] {
        let broken = state(name);
        assert_eq!(broken.get_text("state"), Some("broken"), "{broken:?}");
        assert_eq!(broken.get_text("reason"), Some("unresolved"));
        assert_eq!(broken.get("fix"), fix, "{broken:?}");
    }
    assert_eq!(state("stale").get_text("state"), Some("blocked"));

    // the listing says the same, row by row
    let list = ok(&home, "project.list", &[]);
    let rows = items(&list);
    let words: Vec<_> = rows
        .iter()
        .map(|row| row.get_text("state").unwrap_or("ready").to_owned())
        .collect();
    assert_eq!(words, ["busy", "broken", "blocked", "broken"], "{list:?}");
    assert_eq!(rows[1].get("fix"), Some(&resume));
    assert_eq!(rows[3].get_text("project"), Some("shop/stopped"));
    assert_eq!(rows[3].get("fix"), None);
    project_record(
        &home,
        "shop",
        "stopped",
        vec![("op", op("project.init", "install", 0, false))],
    );
    let stopped = state("stopped");
    assert_eq!(stopped.get_text("state"), Some("broken"));
    assert_eq!(stopped.get_text("reason"), Some("unresolved"));
    assert_eq!(stopped.get("fix"), None);
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_delete_is_refused_busy_while_another_live_process_holds_the_project() {
    let home = shop_on_a_missing_machine("held");
    // process 1 lives and is not this one
    project_record(
        &home,
        "shop",
        "api",
        vec![("op", op("project.init", "install", 1, false))],
    );
    let refused = call(&home, "project.delete", &[("project", t("shop/api"))]).unwrap_err();
    assert_eq!(refused.code, "Busy", "{refused:?}");
    // nothing changed: the record still holds the other process's Init
    let record = home::read_record(&paths::project_record(&home, "shop", "api"))
        .unwrap()
        .unwrap();
    assert_eq!(
        record.get("op").and_then(|op| op.get_text("name")),
        Some("project.init")
    );
    std::fs::remove_dir_all(home).unwrap();
}

/// The cases that open a Store: a sqlite Store on `native`.
#[cfg(target_os = "linux")]
mod with_a_store {
    use super::*;
    use layerfs_store::data::project::delete::run::{Intent, IntentState};
    use layerfs_store::data::project::record::project::ProjectRecord;

    fn shop_with_api(tag: &str) -> (PathBuf, PathBuf, String) {
        let home = private_home(tag);
        let folder = tempdir(&format!("{tag}-folder"));
        std::fs::write(folder.join("README.md"), "hello\n").unwrap();
        ok(&home, "store.create", &[("name", t("shop"))]);
        let made = ok(
            &home,
            "project.init",
            &[
                ("project", t("shop/api")),
                ("folder", t(&folder.display().to_string())),
            ],
        );
        assert_eq!(keys(&made), ["commit"], "{made:?}");
        let commit = made.get_text("commit").unwrap().to_owned();
        assert_eq!(commit.len(), 66);
        (home, folder, commit)
    }

    /// A Store of schema version 2 (#776 R1: before each Commit recorded
    /// its attempt) is refused at open by its version: `store get --with
    /// stats` answers `Unsupported` (raised `OldStore`) with that refusal
    /// as its message, which names the LayerFS release that upgrades it, and
    /// no fix; its projects are `blocked` by it `outdated`, and its doctor
    /// fails `store.format` (reason `outdated`) with that refusal as its
    /// message and no remedy, saying to keep the file, its project
    /// `not_checked`, blocked by the Store. None says `Failed` or Debug
    /// text, and none advises removing the Store.
    #[test]
    fn an_old_format_store_answers_outdated_and_which_release_upgrades_it() {
        let (home, folder, _) = shop_with_api("outdated");
        layerfs_api::close_idle(std::time::Duration::ZERO);
        rusqlite::Connection::open(paths::store_file(&home, "shop"))
            .unwrap()
            .execute_batch("PRAGMA user_version=36")
            .unwrap();
        let version = format!(
            "SQLite Store schema version 2 (before each Commit recorded its attempt, \
#776): written before LayerFS 2.0.0 and not opened by this release; keep it, unmount its \
Workspaces and run `layerfs store upgrade <store>` on it once with {}; if you have only a \
backup of it, restore that with the same release under a new name and back it up again; if \
that release answers `no such table: gc_intent`, first restore or open it with a build of \
commit {} in an empty home of its own, back it up there, and restore that backup with the \
pre-release",
            layerfs_persistence::OLD_STORE_UPGRADER,
            layerfs_persistence::GC_INTENT_COMMIT
        );
        let version = version.as_str();
        let with = |what: &str| ("with", SdkValue::List(vec![t(what)]));
        let stats = call(
            &home,
            "store.get",
            &[
                ("store", t("shop")),
                with("stats"),
                ("detail", SdkValue::Bool(true)),
            ],
        )
        .unwrap_err();
        assert_eq!(
            (stats.code.as_str(), stats.message.as_str()),
            ("Unsupported", version),
            "{stats:?}"
        );
        assert_eq!(stats.detail.get_text("code"), Some("OldStore"), "{stats:?}");
        assert_eq!(stats.detail.get_text("fix"), None, "{stats:?}");
        let by = SdkValue::map([("store", t("shop")), ("reason", t("outdated"))]);
        let got = ok(&home, "project.get", &[("project", t("shop/api"))]);
        assert_eq!(got.get_text("state"), Some("blocked"), "{got:?}");
        assert_eq!(got.get("blocked_by"), Some(&by), "{got:?}");
        let row = &items(&ok(&home, "project.list", &[]))[0];
        assert_eq!(row.get("blocked_by"), Some(&by), "{row:?}");
        // the doctor's finding is `store.format` with reason `outdated`; it
        // has no remedy (layerfs-project#227 D6) and says to keep the file,
        // and the project under it is not checked, blocked by the Store
        let report = ok(
            &home,
            "store.doctor",
            &[("store", t("shop")), ("detail", SdkValue::Bool(true))],
        );
        assert_eq!(report.get_text("status"), Some("error"), "{report:?}");
        assert_eq!(report.get_text("check"), Some("store.format"), "{report:?}");
        let message = format!("its file is of an older format: {version}");
        assert_eq!(report.get_text("message"), Some(message.as_str()));
        let evidence = report.get("evidence").expect("evidence");
        assert_eq!(evidence.get_text("reason"), Some("outdated"), "{report:?}");
        assert!(
            matches!(report.get("remedy"), None | Some(SdkValue::Null)),
            "{report:?}"
        );
        let why = report.get_text("no_fix_reason").unwrap_or_default();
        assert!(why.starts_with("keep the file"), "{report:?}");
        assert!(
            !format!("{report:?}").contains("store remove"),
            "{report:?}"
        );
        let Some(SdkValue::List(projects)) = report.get("projects") else {
            panic!("{report:?}");
        };
        assert_eq!(projects.len(), 1, "{report:?}");
        assert_eq!(projects[0].get_text("id"), Some("project:shop/api"));
        assert_eq!(projects[0].get_text("status"), Some("not_checked"));
        let blocked = SdkValue::map([("store", t("shop")), ("status", t("error"))]);
        assert_eq!(projects[0].get("blocked_by"), Some(&blocked), "{report:?}");
        assert!(
            !format!("{report:?}").contains("Text(\"failed\")"),
            "{report:?}"
        );
        layerfs_api::close_idle(std::time::Duration::ZERO);
        std::fs::remove_dir_all(home).unwrap();
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_ready_project_answers_main_s_head_and_its_size() {
        let (home, folder, commit) = shop_with_api("ready");
        let got = ok(&home, "project.get", &[("project", t("shop/api"))]);
        assert_eq!(
            got,
            SdkValue::map([
                ("store", t("shop")),
                ("state", t("ready")),
                ("commit", t(&commit)),
            ])
        );
        let list = ok(
            &home,
            "project.list",
            &[
                ("detail", SdkValue::Bool(true)),
                ("with", SdkValue::List(vec![t("stats")])),
            ],
        );
        let row = &items(&list)[0];
        assert_eq!(row.get_text("state"), Some("ready"), "{row:?}");
        assert_eq!(row.get_text("commit"), Some(commit.as_str()));
        assert_eq!(
            row.get_text("machine"),
            Some(layerfs_home::names::HOST_MACHINE)
        );
        assert_eq!(row.get_int("size"), Some(6), "README.md's six bytes");
        assert!(row
            .get_text("created_at")
            .is_some_and(|at| at.ends_with('Z')));
        // without `--with stats` the short row is the project alone
        let short = ok(&home, "project.list", &[]);
        assert_eq!(items(&short), [SdkValue::map([("project", t("shop/api"))])]);
        // `export --at` takes a prefix and exports that Commit
        let out = tempdir("ready-out").join("api");
        let exported = ok(
            &home,
            "project.export",
            &[
                ("project", t("shop/api")),
                ("destination", t(&out.display().to_string())),
                ("at", t(&commit[..12])),
                ("detail", SdkValue::Bool(true)),
            ],
        );
        assert_eq!(exported.get_text("commit"), Some(commit.as_str()));
        assert_eq!(exported.get_int("file_count"), Some(1));
        assert_eq!(exported.get_int("size"), Some(6));
        std::fs::remove_dir_all(out.parent().unwrap()).unwrap();
        layerfs_api::close_idle(std::time::Duration::ZERO);
        std::fs::remove_dir_all(home).unwrap();
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn the_store_s_list_hides_what_it_does_not_hold_and_a_left_intent_is_unresolved() {
        let (home, folder, _) = shop_with_api("hidden");
        // a record the Store does not list: hidden, and NotFound to get
        project_record(&home, "shop", "ghost", vec![]);
        let names: Vec<_> = (items(&ok(&home, "project.list", &[])).iter())
            .filter_map(|row| row.get_text("project").map(str::to_owned))
            .collect();
        assert_eq!(names, ["shop/api"]);
        let ghost = call(&home, "project.get", &[("project", t("shop/ghost"))]).unwrap_err();
        assert_eq!(ghost.code, "NotFound", "{ghost:?}");
        // and `project delete`, the fix `project doctor` names for it,
        // removes its entry
        let deleted = ok(&home, "project.delete", &[("project", t("shop/ghost"))]);
        assert_eq!(deleted, SdkValue::map([("ok", SdkValue::Bool(true))]));
        assert!(!paths::project_dir(&home, "shop", "ghost").exists());

        // a delete's intent left behind on a project the Store still lists
        let api = ProjectRecord::read(&home, "shop", "api").unwrap().unwrap();
        let pending = Intent {
            store: "shop".to_owned(),
            project: "api".to_owned(),
            stack: api.stack_id().unwrap(),
            deleted_ms: 77,
            attempt_ms: 1,
            state: IntentState::Pending,
            op: Some([0x3c; 16]),
        };
        Intent::write(&home, &pending).unwrap();
        let broken = ok(&home, "project.get", &[("project", t("shop/api"))]);
        assert_eq!(broken.get_text("state"), Some("broken"), "{broken:?}");
        assert_eq!(broken.get_text("reason"), Some("unresolved"));
        assert_eq!(
            broken.get_text("fix"),
            Some("layerfs project delete shop/api")
        );
        Intent::unlink(&home, "shop", "api").unwrap();

        // The phase can be stale by the time we see an empty listing.
        // A worker could still publish after the caller has exited.
        for (phase, uncertain) in [("check", false), ("send", false), ("install", true)] {
            project_record(
                &home,
                "shop",
                "half",
                vec![("op", op("project.init", phase, 0, uncertain))],
            );
            let half = ok(&home, "project.get", &[("project", t("shop/half"))]);
            let rows = items(&ok(&home, "project.list", &[]));
            let listed = rows
                .iter()
                .find(|row| row.get_text("project") == Some("shop/half"))
                .unwrap();
            for row in [&half, listed] {
                assert_eq!(row.get_text("reason"), Some("unresolved"), "{row:?}");
                assert_eq!(row.get("fix"), None, "{phase}: {row:?}");
            }
        }
        // An explicit delete can still clear this particular entry.
        let deleted = ok(&home, "project.delete", &[("project", t("shop/half"))]);
        assert_eq!(deleted, SdkValue::map([("ok", SdkValue::Bool(true))]));
        assert!(!paths::project_dir(&home, "shop", "half").exists());

        // a delete answers in its row's shape and the project is gone
        let deleted = ok(
            &home,
            "project.delete",
            &[("project", t("shop/api")), ("detail", SdkValue::Bool(true))],
        );
        assert_eq!(
            keys(&deleted),
            ["ok", "home_entry_kept", "outcome", "deleted_at"]
        );
        assert_eq!(deleted.get_text("outcome"), Some("deleted"));
        let gone = call(&home, "project.get", &[("project", t("shop/api"))]).unwrap_err();
        assert_eq!(gone.code, "NotFound");
        layerfs_api::close_idle(std::time::Duration::ZERO);
        std::fs::remove_dir_all(home).unwrap();
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn an_init_claims_its_name_at_once_and_a_refusal_leaves_no_entry() {
        let (home, folder, _) = shop_with_api("claim");
        // re-running with the same folder converges idempotently
        let same = call(
            &home,
            "project.init",
            &[
                ("project", t("shop/api")),
                ("folder", t(&folder.display().to_string())),
            ],
        )
        .unwrap();
        assert_eq!(
            same.get("unchanged"),
            Some(&SdkValue::Bool(true)),
            "{same:?}"
        );
        // a name the home already holds with a different folder is refused before anything is read
        let other = tempdir("claim-other");
        let again = call(
            &home,
            "project.init",
            &[
                ("project", t("shop/api")),
                ("folder", t(&other.display().to_string())),
            ],
        )
        .unwrap_err();
        let _ = std::fs::remove_dir_all(&other);
        assert_eq!(again.code, "Exists", "{again:?}");
        // a folder that is not there is refused before anything is claimed
        let missing = tempdir("claim-missing").join("absent");
        let refused = call(
            &home,
            "project.init",
            &[
                ("project", t("shop/web")),
                ("folder", t(&missing.display().to_string())),
            ],
        )
        .unwrap_err();
        assert_eq!(refused.code, "InvalidInput", "{refused:?}");
        assert!(!paths::project_dir(&home, "shop", "web").exists());
        // a name the Store holds but the home forgot: the Init claims the
        // entry, the Store refuses it, and the claimed entry is removed
        let kept = tempdir("claim-kept").join("api");
        std::fs::rename(paths::project_dir(&home, "shop", "api"), &kept).unwrap();
        let taken = call(
            &home,
            "project.init",
            &[
                ("project", t("shop/api")),
                ("folder", t(&folder.display().to_string())),
            ],
        )
        .unwrap_err();
        assert_eq!(taken.code, "Exists", "{taken:?}");
        assert!(!paths::project_dir(&home, "shop", "api").exists());
        std::fs::rename(&kept, paths::project_dir(&home, "shop", "api")).unwrap();
        std::fs::remove_dir_all(kept.parent().unwrap()).unwrap();
        // the finished record holds no `op`
        let record = home::read_record(&paths::project_record(&home, "shop", "api"))
            .unwrap()
            .unwrap();
        assert!(record.get("op").is_none(), "{record:?}");
        layerfs_api::close_idle(std::time::Duration::ZERO);
        std::fs::remove_dir_all(home).unwrap();
        std::fs::remove_dir_all(folder).unwrap();
    }

    fn assert_no_delete(home: &Path, commit: Option<&str>, reason: &str) {
        let got = ok(home, "project.get", &[("project", t("shop/api"))]);
        let short = items(&ok(home, "project.list", &[]));
        let detail = items(&ok(
            home,
            "project.list",
            &[
                ("detail", SdkValue::Bool(true)),
                ("with", SdkValue::List(vec![t("stats")])),
            ],
        ));
        assert_eq!(short.len(), 1);
        assert_eq!(detail.len(), 1);
        for row in [&got, &short[0], &detail[0]] {
            assert_eq!(row.get_text("state"), Some("broken"), "{row:?}");
            assert_eq!(row.get_text("reason"), Some(reason), "{row:?}");
        }
        assert_eq!(got.get("fix"), None, "{got:?}");
        assert_eq!(short[0].get("fix"), None, "{short:?}");
        assert_eq!(detail[0].get("fix"), Some(&SdkValue::Null), "{detail:?}");
        assert_eq!(got.get_text("commit"), commit);
        assert_eq!(detail[0].get("commit"), Some(&SdkValue::opt_text(commit)));
        if commit.is_none() {
            assert_eq!(detail[0].get("size"), Some(&SdkValue::Null));
        }
    }

    #[test]
    fn an_unreadable_store_cannot_confirm_an_init_left_only_a_home_entry() {
        let (home, folder, commit) = shop_with_api("unread-init");
        project_record(
            &home,
            "shop",
            "api",
            vec![("op", op("project.init", "check", 0, false))],
        );
        layerfs_api::close_idle(std::time::Duration::ZERO);
        let path = paths::store_file(&home, "shop");
        let db = rusqlite::Connection::open(&path).unwrap();
        let version: i64 = db
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        db.pragma_update(None, "user_version", 36).unwrap();
        drop(db);
        assert_no_delete(&home, None, "unresolved");
        rusqlite::Connection::open(&path)
            .unwrap()
            .pragma_update(None, "user_version", version)
            .unwrap();
        assert_no_delete(&home, Some(&commit), "unresolved");
        layerfs_api::close_idle(std::time::Duration::ZERO);
        std::fs::remove_dir_all(home).unwrap();
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_live_or_stopped_init_does_not_suggest_deleting_a_committed_project() {
        let (home, folder, commit) = shop_with_api("init-kept");
        // A live Init takes precedence over the listing.
        let mine = i64::from(std::process::id());
        project_record(
            &home,
            "shop",
            "api",
            vec![("op", op("project.init", "install", mine, false))],
        );
        let got = ok(&home, "project.get", &[("project", t("shop/api"))]);
        let short = items(&ok(&home, "project.list", &[]));
        for row in [&got, &short[0]] {
            assert_eq!(row.get_text("state"), Some("busy"), "{row:?}");
            assert_eq!(row.get("op").unwrap().get_text("name"), Some("init"));
            assert_eq!(row.get("fix"), None, "{row:?}");
        }

        // A refused Init left its claim over a project the Store already held.
        project_record(
            &home,
            "shop",
            "api",
            vec![("op", op("project.init", "install", 0, true))],
        );
        assert_no_delete(&home, Some(&commit), "unresolved");

        let old = layerfs_history::LayerStackId::from_authority([0xab; 16]);
        // A stale Stack ID hides the replacement's head and size.
        // A fresh local delete would resolve the replacement by name.
        project_record(
            &home,
            "shop",
            "api",
            vec![
                ("op", op("project.init", "check", 0, true)),
                ("stack", t(&layerfs_protocol::sdk::hex(&old.to_bytes()))),
            ],
        );
        assert_no_delete(&home, None, "unresolved");
        layerfs_api::close_idle(std::time::Duration::ZERO);
        std::fs::remove_dir_all(home).unwrap();
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn an_abandoned_certain_delete_cannot_hide_a_replacements_head() {
        let (home, folder, commit) = shop_with_api("dead-delete-replaced");
        let old = layerfs_history::LayerStackId::from_authority([0xab; 16]);
        project_record(
            &home,
            "shop",
            "api",
            vec![
                ("op", op("project.delete", "mark", 0, false)),
                ("stack", t(&layerfs_protocol::sdk::hex(old.as_slice()))),
                ("created", SdkValue::Int(99)),
            ],
        );
        let path = paths::project_record(&home, "shop", "api");
        let before = std::fs::read(&path).unwrap();
        assert_no_delete(&home, Some(&commit), "unresolved");
        let list = ok(&home, "project.list", &[("detail", SdkValue::Bool(true))]);
        assert_eq!(items(&list)[0].get("created_at"), Some(&SdkValue::Null));
        assert_eq!(std::fs::read(path).unwrap(), before);
        layerfs_api::close_idle(std::time::Duration::ZERO);
        std::fs::remove_dir_all(home).unwrap();
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn missing_manifests_do_not_suggest_deleting_a_committed_project() {
        let (home, folder, commit) = shop_with_api("manifests");
        let record = ProjectRecord::read(&home, "shop", "api")
            .unwrap()
            .expect("a record");
        for damaged in [
            record.clone().without("manifest"),
            record.clone().without("installed"),
            record.without("manifest").without("installed"),
        ] {
            damaged.write(&home).unwrap();
            assert_no_delete(&home, Some(&commit), "failed");
        }

        let report = ok(
            &home,
            "project.doctor",
            &[("project", t("shop/api")), ("detail", SdkValue::Bool(true))],
        );
        // the doctor's finding is `project.manifest`, with no remedy: no
        // call restores a manifest (Ephemeral-AI-Lab/layerfs#749), and
        // deleting the record would remove the project, so the
        // doctor names it only in its reason (layerfs-project#227 D6)
        assert_eq!(report.get_text("status"), Some("error"), "{report:?}");
        assert_eq!(
            report.get_text("check"),
            Some("project.manifest"),
            "{report:?}"
        );
        let message = report.get_text("message").unwrap_or_default();
        assert!(message.contains("`manifest` is missing"), "{report:?}");
        assert!(
            matches!(report.get("remedy"), None | Some(SdkValue::Null)),
            "{report:?}"
        );
        let why = report.get_text("no_fix_reason").unwrap_or_default();
        assert!(why.contains("project delete"), "{report:?}");

        layerfs_api::close_idle(std::time::Duration::ZERO);
        std::fs::remove_dir_all(home).unwrap();
        std::fs::remove_dir_all(folder).unwrap();
    }
}
