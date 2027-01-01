//! `store.upgrade` and `--with format` (#804 §11 families A, B and M) on
//! the frozen fixtures, written by a real old build:
//!
//! - A, golden upgrade: the PostgreSQL schema-6 fixture, the format LayerFS
//!   2.0.0 wrote, upgrades to the latest format with every Branch head, every
//!   Commit id and the Commit count unchanged and every file at every head
//!   byte-identical (sha256), as the old build's manifest says. This release
//!   has no SQLite step: the SQLite fixture, which an earlier release
//!   upgraded, holds the same already;
//! - B, works afterwards: the upgraded Store takes a Commit, a merge and a
//!   compaction, and a second upgrade answers `current` with nothing done;
//! - a SQLite Store written before LayerFS 2.0.0 is refused, unchanged;
//! - M, format display: `store get --with format` and each `store list`
//!   item for current, outdated, unsupported and newer Stores, including a
//!   Store this build refuses to open, where `--with stats` fails.
//!
//! INTEGRATION: these need the engine and control halves (#804 W1, W2); on a
//! build without them each test says NOT_RUN and passes. The PostgreSQL
//! cases also need `LAYERFS_TEST_POSTGRES_URL` and `LAYERFS_TEST_PSQL` (see
//! `upgrade_support`). A mount of the upgraded Store is not tested here: it
//! needs a Linux daemon; B covers Commit, merge and compact.
use crate::upgrade_support;
use layerfs_protocol::sdk::SdkValue;
use std::path::Path;
use upgrade_support::*;

/// `store.upgrade fx`'s long answer and the phases it sent.
fn upgrade(home: &Path) -> (SdkValue, Vec<String>) {
    let (outcome, events) = call_events(home, "store.upgrade", &[("store", t("fx")), DETAIL]);
    let answer = outcome.unwrap_or_else(|e| panic!("store.upgrade: {e:?}"));
    (answer, phases(&events))
}

/// `store get fx --with format`'s section.
fn format(home: &Path) -> SdkValue {
    let got = ok(
        home,
        "store.get",
        &[("store", t("fx")), with(&["format"]), DETAIL],
    );
    got.get("format").cloned().unwrap_or_default()
}

fn section(version: Option<i64>, latest: i64, status: &str, fix: Option<&str>) -> SdkValue {
    SdkValue::map([
        ("version", version.map(SdkValue::Int).unwrap_or_default()),
        ("latest", SdkValue::Int(latest)),
        ("status", t(status)),
        ("fix", fix.map(t).unwrap_or_default()),
    ])
}

/// A then B on a home whose Store `fx` is the PostgreSQL schema-6 fixture.
fn golden_then_works(home: &Path) {
    let (before, after) = (6, 8);
    let manifest = manifest("postgresql/v6");
    // M on a Store this build refuses to open: outdated, with the fix
    let fix = "layerfs store upgrade fx";
    assert_eq!(
        format(home),
        section(Some(before), after, "outdated", Some(fix))
    );
    let stats = call(
        home,
        "store.get",
        &[("store", t("fx")), with(&["stats"]), DETAIL],
    );
    let refused = stats.unwrap_err();
    assert_eq!(refused.code, "Unsupported", "{refused:?}");
    assert_eq!(refused.detail.get_text("code"), Some("OldStore"));
    assert_eq!(refused.detail.get_text("fix"), Some(fix));
    // A: one upgrade, then the manifest holds
    let (answer, sent) = upgrade(home);
    assert_eq!(
        answer,
        SdkValue::map([
            ("outcome", t("upgraded")),
            ("store", t("fx")),
            ("engine", t("postgresql")),
            ("format_before", SdkValue::Int(before)),
            ("format_after", SdkValue::Int(after)),
            (
                "steps",
                SdkValue::List(
                    (before..after)
                        .map(|from| t(&format!("{from}->{}", from + 1)))
                        .collect()
                )
            ),
            ("warnings", SdkValue::List(vec![])),
        ])
    );
    assert_eq!(sent, ["check", "convert"]);
    assert_eq!(format(home), section(Some(after), after, "current", None));
    matches_manifest(home, &manifest, true);
    works_afterwards(home, &manifest, after);
}

/// B on a home whose Store `fx` is at the latest format, `latest`, and holds
/// what `manifest` says.
fn works_afterwards(home: &Path, manifest: &SdkValue, latest: i64) {
    // a second upgrade answers current and does nothing
    let (again, sent) = upgrade(home);
    assert_eq!(again.get_text("outcome"), Some("current"), "{again:?}");
    assert_eq!(again.get_int("format_before"), Some(latest));
    assert_eq!(again.get_int("format_after"), Some(latest));
    assert_eq!(again.get("steps"), Some(&SdkValue::List(vec![])));
    assert_eq!(sent.first().map(String::as_str), Some("check"), "{sent:?}");
    assert!(!sent.iter().any(|phase| phase == "commit"), "{sent:?}");
    // the short form
    let short = ok(home, "store.upgrade", &[("store", t("fx"))]);
    assert_eq!(short, SdkValue::map([("outcome", t("current"))]));
    // a Commit, a fork, a merge and a compaction on the upgraded Store
    let written = ok(
        home,
        "file.write",
        &[
            ("project", t("fx/web")),
            ("branch", t("feature")),
            ("path", t("/after-upgrade.txt")),
            ("content", t("written after the upgrade\n")),
            ("message", t("after upgrade")),
        ],
    );
    let commit = written.get_text("commit").unwrap().to_owned();
    ok(
        home,
        "branch.fork",
        &[
            ("project", t("fx/web")),
            ("name", t("upgraded")),
            ("from", t("other")),
        ],
    );
    ok(
        home,
        "file.write",
        &[
            ("project", t("fx/web")),
            ("branch", t("upgraded")),
            ("path", t("/on-upgraded.txt")),
            ("content", t("a Branch forked after the upgrade\n")),
            ("message", t("on upgraded")),
        ],
    );
    let merged = ok(
        home,
        "branch.merge",
        &[
            ("project", t("fx/web")),
            ("branch", t("feature")),
            ("from", t("upgraded")),
            ("message", t("merge after upgrade")),
            DETAIL,
        ],
    );
    assert_eq!(
        merged.get_text("parent"),
        Some(commit.as_str()),
        "{merged:?}"
    );
    for path in ["/after-upgrade.txt", "/on-upgraded.txt", "/other.txt"] {
        ok(
            home,
            "file.stat",
            &[
                ("project", t("fx/web")),
                ("branch", t("feature")),
                ("path", t(path)),
            ],
        );
    }
    ok(home, "store.compact", &[("store", t("fx"))]);
    let read = ok(
        home,
        "file.read",
        &[
            ("project", t("fx/web")),
            ("branch", t("feature")),
            ("path", t("/after-upgrade.txt")),
        ],
    );
    assert_eq!(read.get_text("text"), Some("written after the upgrade\n"));
    // the rest of the history is as the old build left it
    let (again, _) = upgrade(home);
    assert_eq!(again.get_text("outcome"), Some("current"));
    let lib_only = SdkValue::map([(
        "projects",
        SdkValue::map([(
            "lib",
            manifest
                .get("projects")
                .unwrap()
                .get("lib")
                .unwrap()
                .clone(),
        )]),
    )]);
    matches_manifest(home, &lib_only, false);
    layerfs_api::close_idle(std::time::Duration::ZERO);
}

/// INTEGRATION. The SQLite fixture, which an earlier release upgraded: it is
/// current, holds what the old build wrote, and works (family B).
#[test]
fn a_sqlite_store_an_earlier_release_upgraded_keeps_everything_and_works() {
    let Some(home) = sqlite_fixture_home("sqlite-golden") else {
        return;
    };
    if !built(&home, "fx") {
        return;
    }
    assert_eq!(format(&home), section(Some(5), 5, "current", None));
    let manifest = manifest(SQLITE_FIXTURE);
    matches_manifest(&home, &manifest, true);
    works_afterwards(&home, &manifest, 5);
    let _ = std::fs::remove_dir_all(home.parent().unwrap());
}

/// A SQLite Store written before LayerFS 2.0.0 (format 2, 3 or 4):
/// `store.upgrade` and an open refuse it with one text, which names the
/// release that upgrades it; nothing advises removing it, and the file is as
/// it was.
#[test]
fn a_sqlite_store_written_before_2_0_is_refused_and_unchanged() {
    let Some(home) = sqlite_fixture_home("sqlite-before-2-0") else {
        return;
    };
    for (user_version, version) in [(42, 2), (62, 3), (82, 4)] {
        set_user_version(&home, "fx", user_version);
        let file = home.join("store/fx/store.sqlite");
        let before = std::fs::read(&file).unwrap();
        assert_eq!(
            format(&home),
            section(Some(version), 5, "unsupported", None),
            "user_version {user_version}"
        );
        let upgrade = call(&home, "store.upgrade", &[("store", t("fx")), DETAIL]).unwrap_err();
        let open = call(
            &home,
            "store.get",
            &[("store", t("fx")), with(&["stats"]), DETAIL],
        )
        .unwrap_err();
        assert_eq!(upgrade.message, open.message);
        for refused in [upgrade, open] {
            assert_eq!(refused.code, "Unsupported", "{refused:?}");
            assert!(
                refused
                    .message
                    .starts_with(&format!("SQLite Store schema version {version} ("))
                    && refused.message.contains(layerfs_persistence::OLD_STORE_UPGRADER)
                    // told once to keep it (#1706 adds its own word to the others)
                    && refused.message.matches("keep it").count() == 1
                    && !refused.message.contains("store remove")
                    && !refused.message.contains("project delete"),
                "{refused:?}"
            );
            assert_eq!(refused.detail.get_text("fix"), None, "{refused:?}");
        }
        layerfs_api::close_idle(std::time::Duration::ZERO);
        assert!(
            std::fs::read(&file).unwrap() == before,
            "user_version {user_version}: the file changed"
        );
    }
    // the refusals left the Store usable once its header says format 5 again
    set_user_version(&home, "fx", 102);
    matches_manifest(&home, &manifest(SQLITE_FIXTURE), false);
    layerfs_api::close_idle(std::time::Duration::ZERO);
    let _ = std::fs::remove_dir_all(home.parent().unwrap());
}

/// INTEGRATION. Families A and B on the PostgreSQL schema-6 fixture.
#[test]
fn postgresql_v6_fixture_upgrades_keeping_everything_and_works_afterwards() {
    let Some(server) = Postgres::from_env() else {
        return;
    };
    let db = format!("lfs_upgrade_{}", std::process::id());
    let home = postgresql_fixture_home(&server, "pg-golden", &db);
    if built(&home, "fx") {
        golden_then_works(&home);
    }
    layerfs_api::close_idle(std::time::Duration::ZERO);
    server.drop_database(&db);
    let _ = std::fs::remove_dir_all(home.parent().unwrap());
}

/// INTEGRATION. `store connect` of a database that already holds the
/// PostgreSQL schema-6 fixture: refused as an older Store whose fix is
/// `layerfs store upgrade fx`, with the Store recorded (no projects yet);
/// that fix then upgrades it and records its projects, and everything the
/// old build wrote is there. (Before, the refused connect saved nothing and
/// the fix answered `NotFound`.)
#[test]
fn connecting_a_postgresql_v6_database_leads_to_a_working_upgrade() {
    let Some(server) = Postgres::from_env() else {
        return;
    };
    let db = format!("lfs_upgrade_connect_{}", std::process::id());
    server.drop_database(&db);
    server
        .client("postgres")
        .batch_execute(&format!("CREATE DATABASE {db}"))
        .unwrap();
    server.restore(&db, &postgresql_v6());
    let home = tempdir("pg-connect").join("home");
    crate::root::made(&home);
    ok(&home, "home.init", &[]);
    let (url, user) = server.store_url(&db);
    let connect = [
        ("store", t("fx")),
        ("url", t(&url)),
        ("user", t(&user)),
        ("password", t("unused")),
    ];
    let refused = call(&home, "store.connect", &connect).unwrap_err();
    let fix = "layerfs store upgrade fx";
    assert_eq!(refused.code, "Unsupported", "{refused:?}");
    assert_eq!(refused.detail.get_text("code"), Some("OldStore"));
    assert_eq!(refused.detail.get_text("fix"), Some(fix));
    if built(&home, "fx") {
        assert_eq!(format(&home), section(Some(6), 8, "outdated", Some(fix)));
        let projects = home.join("store/fx/project");
        assert!(
            std::fs::read_dir(&projects).map_or(true, |mut dir| dir.next().is_none()),
            "no project is recorded before the upgrade"
        );
        let (answer, _) = upgrade(&home);
        assert_eq!(answer.get_text("outcome"), Some("upgraded"), "{answer:?}");
        assert_eq!(
            answer.get("warnings"),
            Some(&SdkValue::List(vec![])),
            "{answer:?}"
        );
        assert_eq!(format(&home), section(Some(8), 8, "current", None));
        matches_manifest(&home, &manifest("postgresql/v6"), true);
    }
    layerfs_api::close_idle(std::time::Duration::ZERO);
    server.drop_database(&db);
    let _ = std::fs::remove_dir_all(home.parent().unwrap());
}

/// INTEGRATION. A recorded PostgreSQL Store written before LayerFS 2.0.0:
/// `store.upgrade` refuses it, names the release that upgrades it and gives
/// no fix, `store disconnect` neither; the database is as it was. Only
/// format 2, which no release converts, is to be disconnected.
#[test]
fn a_postgresql_store_written_before_2_0_is_refused_with_no_fix() {
    let Some(server) = Postgres::from_env() else {
        return;
    };
    let db = format!("lfs_upgrade_old_{}", std::process::id());
    let home = postgresql_fixture_home(&server, "pg-old", &db);
    if built(&home, "fx") {
        let mut client = server.client(&db);
        client
            .batch_execute(
                "ALTER TABLE layerfs.history_meta \
                   DROP CONSTRAINT history_meta_schema_version_check; \
                 ALTER TABLE layerfs.store_policy \
                   DROP CONSTRAINT store_policy_schema_version_check",
            )
            .unwrap();
        let disconnect = "layerfs store disconnect fx";
        for (version, fix) in [(2, Some(disconnect)), (3, None), (4, None), (5, None)] {
            client
                .batch_execute(&format!(
                    "UPDATE layerfs.history_meta SET schema_version = {version}; \
                     UPDATE layerfs.store_policy SET schema_version = {version}"
                ))
                .unwrap();
            assert_eq!(
                format(&home),
                section(Some(version), 8, "unsupported", fix),
                "{version}"
            );
            let refused = call(&home, "store.upgrade", &[("store", t("fx")), DETAIL]).unwrap_err();
            assert_eq!(refused.code, "Unsupported", "{version}: {refused:?}");
            assert_eq!(
                refused.detail.get_text("fix"),
                fix,
                "{version}: {refused:?}"
            );
            assert_eq!(
                refused
                    .message
                    .contains(layerfs_persistence::OLD_STORE_UPGRADER),
                fix.is_none(),
                "{version}: {refused:?}"
            );
            let after: i64 = client
                .query_one("SELECT schema_version FROM layerfs.history_meta", &[])
                .unwrap()
                .get(0);
            assert_eq!(after, version);
        }
    }
    layerfs_api::close_idle(std::time::Duration::ZERO);
    server.drop_database(&db);
    let _ = std::fs::remove_dir_all(home.parent().unwrap());
}

/// INTEGRATION. A stop, and a kill, in `convert` of a real conversion. The
/// stop is asked once the server shows the conversion waiting for another
/// session's lock: `Stopped` in `convert`, nothing changed, and
/// `last_op` says so. A run killed there settles by the Store's format: one
/// still old is upgraded by the next call, one already upgraded reads as the
/// success it was.
#[test]
fn a_postgresql_upgrade_stopped_or_killed_in_convert_settles() {
    let Some(server) = Postgres::from_env() else {
        return;
    };
    let db = format!("lfs_upgrade_stop_{}", std::process::id());
    let home = postgresql_fixture_home(&server, "pg-stop", &db);
    if built(&home, "fx") {
        let path = home.join("store/fx/record.json");
        let record = || layerfs_api::home::read_record(&path).unwrap().unwrap();
        let mut holder = server.client(&db);
        holder
            .batch_execute("BEGIN; LOCK TABLE layerfs.branch IN ACCESS EXCLUSIVE MODE")
            .unwrap();
        let stop = layerfs_api::Stop::new();
        let mut watcher = None;
        let refused = layerfs_api::call_with_stop(
            Some(crate::root::root_of(&home)),
            "store.upgrade",
            SdkValue::map([("store", t("fx")), DETAIL]),
            &mut |event| {
                if phases(std::slice::from_ref(&event)) == ["convert"] {
                    // a cancel that reaches the server before the statement
                    // starts is lost, so the stop waits until it runs
                    let (mut client, stop) = (server.client(&db), stop.clone());
                    watcher = Some(std::thread::spawn(move || {
                        let waiting = "SELECT EXISTS (SELECT FROM pg_stat_activity \
                                       WHERE datname = current_database() \
                                       AND wait_event_type = 'Lock')";
                        let began = std::time::Instant::now();
                        while !client.query_one(waiting, &[]).unwrap().get::<_, bool>(0) {
                            assert!(began.elapsed().as_secs() < 30, "no lock was waited for");
                            std::thread::sleep(std::time::Duration::from_millis(2));
                        }
                        stop.request();
                    }));
                }
            },
            &stop,
        )
        .expect_err("a stop in convert");
        watcher.expect("the convert phase was seen").join().unwrap();
        holder.batch_execute("ROLLBACK").unwrap();
        assert_eq!(refused.code, "Stopped", "{refused:?}");
        assert_eq!(refused.detail.get_text("phase"), Some("convert"));
        assert_eq!(
            refused.detail.get("committed"),
            Some(&SdkValue::Bool(false))
        );
        let stopped = record();
        assert_eq!(stopped.get("op"), None, "{stopped:?}");
        let last = stopped.get("last_op").expect("a stopped upgrade's last_op");
        assert_eq!(last.get_text("phase"), Some("convert"), "{last:?}");
        assert_eq!(last.get_text("outcome"), Some("stopped"), "{last:?}");
        let fix = "layerfs store upgrade fx";
        assert_eq!(format(&home), section(Some(6), 8, "outdated", Some(fix)));

        // killed before its COMMIT, then after it
        for outcome in ["upgraded", "current"] {
            let dead = SdkValue::map([
                ("id", t(&format!("op-dead-{outcome}"))),
                ("name", t("store.upgrade")),
                ("phase", t("convert")),
                ("args", SdkValue::Null),
                ("owner", SdkValue::map([("pid", SdkValue::Int(99_999_999))])),
                ("started", SdkValue::Int(1)),
                ("updated", SdkValue::Int(1)),
                ("uncertain", SdkValue::Bool(false)),
            ]);
            let dead = layerfs_home::disk::with_field(record(), "op", dead);
            layerfs_api::home::write_record(&path, &dead).unwrap();
            if outcome == "current" {
                // a call that is no upgrade settles it as the success it was
                ok(&home, "store.compact", &[("store", t("fx"))]);
                let settled = record();
                assert_eq!(settled.get("op"), None, "{settled:?}");
                assert_eq!(settled.get("last_op"), None, "{settled:?}");
            }
            let (answer, _) = upgrade(&home);
            assert_eq!(answer.get_text("outcome"), Some(outcome), "{answer:?}");
            let ended = record();
            assert_eq!(ended.get("op"), None, "{ended:?}");
            assert_eq!(ended.get("last_op"), None, "{ended:?}");
        }
        matches_manifest(&home, &manifest("postgresql/v6"), true);
    }
    layerfs_api::close_idle(std::time::Duration::ZERO);
    server.drop_database(&db);
    let _ = std::fs::remove_dir_all(home.parent().unwrap());
}

/// Sets `PRAGMA user_version` of Store `store`'s closed file: the header
/// alone, which is all `--with format` reads.
fn set_user_version(home: &Path, store: &str, version: i64) {
    layerfs_api::close_idle(std::time::Duration::ZERO);
    let file = home.join("store").join(store).join("store.sqlite");
    rusqlite::Connection::open(file)
        .unwrap()
        .execute_batch(&format!("PRAGMA user_version={version}"))
        .unwrap();
}

/// INTEGRATION. Family M: the format section of current, unsupported
/// (schema 1 and those written before LayerFS 2.0.0 by name, a transient
/// version, an unrecognized one) and newer SQLite Stores, from the header alone, in `store get` and
/// in each `store list` item; plain get and list stay records-only.
#[test]
fn the_format_section_reads_each_status_from_the_header_alone() {
    let home = tempdir("format").join("home");
    crate::root::made(&home);
    ok(&home, "home.init", &[]);
    if !{
        ok(&home, "store.create", &[("name", t("fx"))]);
        built(&home, "fx")
    } {
        return;
    }
    // a fresh Store is current
    assert_eq!(format(&home), section(Some(5), 5, "current", None));
    // plain get and list answer no format
    let plain = ok(&home, "store.get", &[("store", t("fx")), DETAIL]);
    assert!(plain.get("format").is_none(), "{plain:?}");
    let cases: [(i64, SdkValue); 9] = [
        (36, section(Some(2), 5, "unsupported", None)),
        (44, section(Some(2), 5, "unsupported", None)),
        (76, section(Some(4), 5, "unsupported", None)),
        (84, section(Some(4), 5, "unsupported", None)),
        (16, section(Some(1), 5, "unsupported", None)),
        (45, section(None, 5, "unsupported", None)),
        (5, section(None, 5, "unsupported", None)),
        (102, section(Some(5), 5, "current", None)),
        (122, section(None, 5, "newer", None)),
    ];
    for (version, want) in cases {
        set_user_version(&home, "fx", version);
        let have = format(&home);
        // a transient or retired version may name its version or not; its
        // status and fix are what the section promises
        if want.get("version") == Some(&SdkValue::Null) || version == 16 {
            for key in ["latest", "status", "fix"] {
                assert_eq!(
                    have.get(key),
                    want.get(key),
                    "user_version {version}: {key}"
                );
            }
        } else {
            assert_eq!(have, want, "user_version {version}");
        }
        // the Store does not open: stats fails, format answers. (`--with
        // live` on a native sqlite Store reads the file's presence and the
        // leases without opening it, so it answers `ready` here, as on the
        // base build; it is not asserted.)
        let stats = call(&home, "store.get", &[("store", t("fx")), with(&["stats"])]);
        if want.get_text("status") == Some("current") {
            assert!(stats.is_ok(), "user_version {version}: stats {stats:?}");
        } else {
            assert!(stats.is_err(), "user_version {version}: stats {stats:?}");
        }
        // a newer Store is never called outdated
        if version == 122 {
            let refused = stats.unwrap_err();
            assert!(!refused.message.contains("outdated"), "{refused:?}");
        }
    }
    // store list: each item's format, beside a current Store
    ok(&home, "store.create", &[("name", t("shop"))]);
    set_user_version(&home, "fx", 36);
    let listed = ok(&home, "store.list", &[with(&["format"]), DETAIL]);
    let items = list(listed.get("items"));
    let of = |name: &str| {
        items
            .iter()
            .find(|item| item.get_text("store") == Some(name))
            .and_then(|item| item.get("format").cloned())
            .unwrap_or_default()
    };
    assert_eq!(of("fx"), section(Some(2), 5, "unsupported", None));
    assert_eq!(of("shop"), section(Some(5), 5, "current", None));
    let plain = ok(&home, "store.list", &[DETAIL]);
    assert!(list(plain.get("items"))
        .iter()
        .all(|item| item.get("format").is_none()));
    // the short form keeps the section's news: no null fix
    let short = ok(
        &home,
        "store.get",
        &[("store", t("shop")), with(&["format"])],
    );
    assert_eq!(
        short.get("format"),
        Some(&SdkValue::map([
            ("version", SdkValue::Int(5)),
            ("latest", SdkValue::Int(5)),
            ("status", t("current")),
        ]))
    );
    layerfs_api::close_idle(std::time::Duration::ZERO);
    let _ = std::fs::remove_dir_all(home.parent().unwrap());
}

/// #1706: no answer about a SQLite Store too old to open names a call that
/// deletes it, and none changes it; the refused upgrade says to keep the file.
#[test]
fn a_store_too_old_to_open_is_kept() {
    let home = tempdir("keep").join("home");
    crate::root::made(&home);
    ok(&home, "home.init", &[]);
    ok(&home, "store.create", &[("name", t("fx"))]);
    if !built(&home, "fx") {
        return;
    }
    let file = home.join("store").join("fx").join("store.sqlite");
    // format 1 of both kinds, a transient one, and one no build recognizes
    for version in [16, 22, 45, 50] {
        set_user_version(&home, "fx", version);
        let before = std::fs::read(&file).unwrap();
        let store = ("store", t("fx"));
        let upgrade = call(&home, "store.upgrade", &[store.clone()]).unwrap_err();
        assert_eq!(upgrade.code, "Unsupported", "{version}: {upgrade:?}");
        assert!(
            upgrade
                .message
                .ends_with("; keep its file for a LayerFS version that reads it"),
            "{version}: {upgrade:?}"
        );
        let opened = call(&home, "store.get", &[store, with(&["stats"])]).unwrap_err();
        let listed = ok(&home, "store.list", &[with(&["format"]), DETAIL]);
        let doctor = call(&home, "store.doctor", &[("store", t("fx")), DETAIL]);
        for answer in [
            format!("{upgrade:?}"),
            format!("{opened:?}"),
            format!("{:?}", format(&home)),
            format!("{listed:?}"),
            format!("{doctor:?}"),
        ] {
            assert!(!answer.contains("store remove"), "{version}: {answer}");
        }
        layerfs_api::close_idle(std::time::Duration::ZERO);
        assert_eq!(std::fs::read(&file).unwrap(), before, "{version}");
    }
    let _ = std::fs::remove_dir_all(home.parent().unwrap());
}

/// INTEGRATION. Family M on PostgreSQL: a connected current Store reads
/// `current` 8, the fixture `outdated` 6 with the upgrade as its fix.
#[test]
fn the_postgresql_format_section_reads_current_and_outdated() {
    let Some(server) = Postgres::from_env() else {
        return;
    };
    let db = format!("lfs_format_{}", std::process::id());
    let home = postgresql_fixture_home(&server, "pg-format", &db);
    if built(&home, "fx") {
        assert_eq!(
            format(&home),
            section(Some(6), 8, "outdated", Some("layerfs store upgrade fx"))
        );
        let fresh = format!("{db}_fresh");
        server.drop_database(&fresh);
        server
            .client("postgres")
            .batch_execute(&format!("CREATE DATABASE {fresh}"))
            .unwrap();
        let (url, user) = server.store_url(&fresh);
        ok(
            &home,
            "store.connect",
            &[
                ("store", t("cur")),
                ("url", t(&url)),
                ("user", t(&user)),
                ("password", t("unused")),
            ],
        );
        let got = ok(
            &home,
            "store.get",
            &[("store", t("cur")), with(&["format"]), DETAIL],
        );
        assert_eq!(
            got.get("format"),
            Some(&section(Some(8), 8, "current", None))
        );
        layerfs_api::close_idle(std::time::Duration::ZERO);
        server.drop_database(&fresh);
    }
    layerfs_api::close_idle(std::time::Duration::ZERO);
    server.drop_database(&db);
    let _ = std::fs::remove_dir_all(home.parent().unwrap());
}
