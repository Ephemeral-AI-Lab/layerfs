//! PostgreSQL Stores (#533 steps 10a and 10b; owner, 2026-11-24): connect
//! makes the `layerfs` schema in an empty database and records it as a
//! Store with its user, its password saved in the home's secret folder and
//! put into the URL per call; Init writes a project into it; Store calls
//! then run on it; a connect of the connected Store keeps its login, and
//! records a project another home made in it since (#1372);
//! disconnect forgets it and its password and keeps its data, and a second
//! connect finds the project. The same database under a second name is
//! `Exists`, by the id in its schema. A Store of schema version 6
//! answers `Unsupported` (raised `OldStore`) with `store upgrade` as its
//! fix (#804), one of version 3 with no fix, and each blocks its projects `outdated`. Needs
//! LAYERFS_TEST_PG_URL (a server URL with its user and no password, to a
//! database with no `layerfs` schema; the test leaves one behind) and
//! LAYERFS_TEST_PG_PASSWORD (the user's password); without them the test
//! says so and passes.
use layerfs_api::home::{self, paths};
use layerfs_protocol::sdk::SdkValue;
use std::path::{Path, PathBuf};

pub(super) fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("layerfs-pg-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

pub(super) fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

pub(super) fn call(
    home: &Path,
    name: &str,
    args: &[(&str, SdkValue)],
) -> Result<SdkValue, (String, String)> {
    let args = SdkValue::Map(
        args.iter()
            .map(|(n, v)| ((*n).to_owned(), v.clone()))
            .collect(),
    );
    layerfs_api::call(Some(crate::root::root_of(home)), name, args, &mut |_| {})
        .map_err(|r| (r.code, r.message))
}

pub(super) fn ok(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> SdkValue {
    call(home, name, args).unwrap_or_else(|e| panic!("{name}: {e:?}"))
}

/// `url`'s address without its user, and the login: its user with
/// LAYERFS_TEST_PG_PASSWORD.
pub(super) fn login(url: &str) -> (String, [(&'static str, SdkValue); 2]) {
    let (scheme, rest) = url.split_once("://").unwrap();
    let (user, address) = rest.split_once('@').unwrap();
    let password = std::env::var("LAYERFS_TEST_PG_PASSWORD").unwrap();
    (
        format!("{scheme}://{address}"),
        [("user", t(user)), ("password", t(&password))],
    )
}

#[test]
fn connect_read_and_disconnect() {
    let (Ok(url), Ok(_)) = (
        std::env::var("LAYERFS_TEST_PG_URL"),
        std::env::var("LAYERFS_TEST_PG_PASSWORD"),
    ) else {
        eprintln!("NOT_RUN: LAYERFS_TEST_PG_URL / LAYERFS_TEST_PG_PASSWORD unset");
        return;
    };
    let home = tempdir("home");
    home::open(&home).unwrap();

    let (address, login) = login(&url);
    let with_login = |args: &[(&'static str, SdkValue)]| {
        let mut args = args.to_vec();
        args.extend(login.iter().cloned());
        args
    };
    // a URL naming its user is refused before any effect
    let refused = call(
        &home,
        "store.connect",
        &with_login(&[("store", t("pg")), ("url", t(&url))]),
    );
    assert_eq!(refused.unwrap_err().0, "InvalidInput");
    let url = address;
    // an empty database: connect makes the schema, with no project yet
    let connected = ok(
        &home,
        "store.connect",
        &with_login(&[
            ("store", t("pg")),
            ("url", t(&url)),
            ("detail", SdkValue::Bool(true)),
        ]),
    );
    assert_eq!(connected.get("projects"), Some(&SdkValue::List(vec![])));
    assert_eq!(connected.get_text("outcome"), Some("connected"));
    assert_eq!(connected.get("user"), Some(&login[0].1));
    assert_eq!(connected.get_text("url"), Some(url.as_str()));
    assert!(connected.get("password").is_none(), "{connected:?}");
    assert_eq!(connected.get_text("synchronous_commit"), Some("local"));
    // Init into it, with progress on the call's stream
    let folder = tempdir("folder");
    std::fs::write(folder.join("README.md"), "hello pg\n").unwrap();
    let made = ok(
        &home,
        "project.init",
        &[
            ("project", t("pg/api")),
            ("folder", t(&folder.display().to_string())),
            ("detail", SdkValue::Bool(true)),
        ],
    );
    assert_eq!(made.get_text("project"), Some("pg/api"));
    // a PostgreSQL Store is on no machine
    assert_eq!(made.get("machine"), Some(&SdkValue::Null));
    assert!(paths::project_record(&home, "pg", "api").is_file());
    let same = ok(
        &home,
        "project.init",
        &[
            ("project", t("pg/api")),
            ("folder", t(&folder.display().to_string())),
            ("detail", SdkValue::Bool(true)),
        ],
    );
    assert_eq!(
        same.get("unchanged"),
        Some(&SdkValue::Bool(true)),
        "{same:?}"
    );
    assert_eq!(same.get_text("outcome"), Some("unchanged"), "{same:?}");
    let other_folder = tempdir("other-folder");
    std::fs::write(other_folder.join("OTHER.md"), "other\n").unwrap();
    assert_eq!(
        call(
            &home,
            "project.init",
            &[
                ("project", t("pg/api")),
                ("folder", t(&other_folder.display().to_string())),
            ],
        )
        .unwrap_err()
        .0,
        "Exists"
    );
    let _ = std::fs::remove_dir_all(&other_folder);
    let record = std::fs::read_to_string(paths::store_record(&home, "pg")).unwrap();
    assert!(
        !record.contains(&std::env::var("LAYERFS_TEST_PG_PASSWORD").unwrap()),
        "no password on disk"
    );
    // a connect of the connected Store with no login keeps the saved one
    let updated = ok(
        &home,
        "store.connect",
        &[
            ("store", t("pg")),
            ("url", t(&url)),
            ("detail", SdkValue::Bool(true)),
        ],
    );
    assert_eq!(updated.get_text("outcome"), Some("updated"), "{updated:?}");
    assert_eq!(
        updated.get("projects"),
        Some(&SdkValue::Null),
        "{updated:?}"
    );
    // a second home on the same database makes a project (#1372): this home
    // has no record of it until it connects the Store again
    let other_home = tempdir("other-home");
    home::open(&other_home).unwrap();
    ok(
        &other_home,
        "store.connect",
        &with_login(&[("store", t("pg")), ("url", t(&url))]),
    );
    let made_folder = tempdir("made-folder");
    std::fs::write(made_folder.join("MADE.md"), "made by the other home\n").unwrap();
    ok(
        &other_home,
        "project.init",
        &[
            ("project", t("pg/made")),
            ("folder", t(&made_folder.display().to_string())),
        ],
    );
    let read_made = [
        ("project", t("pg/made")),
        ("branch", t("main")),
        ("path", t("/MADE.md")),
    ];
    assert_eq!(
        call(&home, "file.read", &read_made).unwrap_err().0,
        "NotFound"
    );
    assert!(!paths::project_record(&home, "pg", "made").exists());
    let api_record = std::fs::read(paths::project_record(&home, "pg", "api")).unwrap();
    let again = ok(
        &home,
        "store.connect",
        &[
            ("store", t("pg")),
            ("url", t(&url)),
            ("detail", SdkValue::Bool(true)),
        ],
    );
    assert_eq!(again.get_text("outcome"), Some("updated"), "{again:?}");
    assert_eq!(
        again.get("projects"),
        Some(&SdkValue::List(vec![t("made")])),
        "{again:?}"
    );
    assert_eq!(
        ok(&home, "file.read", &read_made).get_text("text"),
        Some("made by the other home\n")
    );
    // a project already recorded is left as it is
    assert_eq!(
        std::fs::read(paths::project_record(&home, "pg", "api")).unwrap(),
        api_record
    );
    ok(&other_home, "store.disconnect", &[("store", t("pg"))]);
    let _ = std::fs::remove_dir_all(&other_home);
    let _ = std::fs::remove_dir_all(&made_folder);
    // the same database under a second name (#533 review P1-15): by the
    // id in its schema, whatever the address says
    let alias = if url.contains("127.0.0.1") {
        Some(url.replace("127.0.0.1", "localhost"))
    } else if url.contains("localhost") {
        Some(url.replace("localhost", "127.0.0.1"))
    } else {
        eprintln!("NOT_RUN: the alias case needs a URL host of 127.0.0.1 or localhost");
        None
    };
    for second in std::iter::once(url.clone()).chain(alias) {
        let refused = call(
            &home,
            "store.connect",
            &with_login(&[("store", t("pg-again")), ("url", t(&second))]),
        )
        .unwrap_err();
        assert_eq!(refused.0, "Exists", "{second}: {refused:?}");
        assert!(refused.1.contains("Store pg "), "{refused:?}");
        assert!(!paths::store_dir(&home, "pg-again").exists());
    }

    let read = ok(
        &home,
        "file.read",
        &[
            ("project", t("pg/api")),
            ("branch", t("main")),
            ("path", t("/README.md")),
        ],
    );
    assert_eq!(read.get_text("text"), Some("hello pg\n"));
    ok(
        &home,
        "branch.fork",
        &[
            ("project", t("pg/api")),
            ("name", t("fix")),
            ("from", t("main")),
        ],
    );
    ok(
        &home,
        "file.write",
        &[
            ("project", t("pg/api")),
            ("branch", t("fix")),
            ("path", t("/NEW.md")),
            ("content", t("written\n")),
        ],
    );
    let status = ok(
        &home,
        "store.get",
        &[
            ("store", t("pg")),
            ("with", t("live")),
            ("detail", SdkValue::Bool(true)),
        ],
    );
    assert_eq!(status.get_text("state"), Some("ready"), "{status:?}");
    assert!(
        status
            .get("live")
            .and_then(|live| live.get_text("server_version"))
            .is_some(),
        "{status:?}"
    );

    let export_dir = tempdir("export").join("out");
    let exported = ok(
        &home,
        "project.export",
        &[
            ("project", t("pg/api")),
            ("destination", t(&export_dir.display().to_string())),
            ("branch", t("fix")),
            ("detail", SdkValue::Bool(true)),
        ],
    );
    assert_eq!(exported.get_int("file_count"), Some(2), "{exported:?}");
    assert!(exported.get_text("commit").is_some(), "{exported:?}");
    assert_eq!(
        std::fs::read_to_string(export_dir.join("README.md")).unwrap(),
        "hello pg\n"
    );
    assert_eq!(
        std::fs::read_to_string(export_dir.join("NEW.md")).unwrap(),
        "written\n"
    );
    let _ = std::fs::remove_dir_all(export_dir.parent().unwrap());

    assert_eq!(
        call(&home, "store.remove", &[("store", t("pg"))])
            .unwrap_err()
            .0,
        "InvalidInput"
    );
    // this process's own open copy does not block a disconnect
    ok(&home, "store.disconnect", &[("store", t("pg"))]);
    assert!(!paths::store_dir(&home, "pg").exists());
    // its password goes with it
    let saved = layerfs_api::home::secrets::dir(&home).join("login");
    assert!(
        !std::fs::read_dir(&saved).is_ok_and(|mut files| files.next().is_some()),
        "{}",
        saved.display()
    );
    let again = ok(
        &home,
        "store.connect",
        &with_login(&[("store", t("pg2")), ("url", t(&url))]),
    );
    assert_eq!(
        again.get("projects"),
        Some(&SdkValue::List(vec![t("api"), t("made")])),
        "the data stayed"
    );
    let kept = ok(
        &home,
        "file.read",
        &[
            ("project", t("pg2/api")),
            ("branch", t("fix")),
            ("path", t("/NEW.md")),
        ],
    );
    assert_eq!(kept.get_text("text"), Some("written\n"));
    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(folder);
}

/// A database the server does not have is a session the server refused,
/// not a server that took no connection (#535 terminal pass, lane K3): it
/// is refused at the connection step `database`, in the server's words.
#[test]
fn a_missing_database_is_a_refused_session() {
    let (Ok(url), Ok(_)) = (
        std::env::var("LAYERFS_TEST_PG_URL"),
        std::env::var("LAYERFS_TEST_PG_PASSWORD"),
    ) else {
        eprintln!("NOT_RUN: LAYERFS_TEST_PG_URL / LAYERFS_TEST_PG_PASSWORD unset");
        return;
    };
    let home = tempdir("missing");
    home::open(&home).unwrap();
    let (url, login) = login(&url);
    // the same server and query (`sslmode`, say), another database
    let (path, query) = url.split_once('?').unwrap_or((url.as_str(), ""));
    let (server, _) = path.rsplit_once('/').unwrap();
    let missing = match query {
        "" => format!("{server}/lfs_no_such_database"),
        query => format!("{server}/lfs_no_such_database?{query}"),
    };
    let mut args = vec![("store", t("gone")), ("url", t(&missing))];
    args.extend(login);
    let args = SdkValue::Map(
        args.iter()
            .map(|(n, v)| ((*n).to_owned(), v.clone()))
            .collect(),
    );
    let refusal = layerfs_api::call(
        Some(crate::root::root_of(&home)),
        "store.connect",
        args,
        &mut |_| {},
    )
    .unwrap_err();
    let message = &refusal.message;
    assert_eq!(refusal.code, "Unavailable", "{message}");
    assert!(message.contains("refused the connection"), "{message}");
    assert!(message.contains("lfs_no_such_database"), "{message}");
    let next = refusal.detail.get("next").cloned().unwrap_or_default();
    assert_eq!(next.get_text("step"), Some("database"), "{refusal:?}");
    assert!(!paths::store_dir(&home, "gone").exists());
    std::fs::remove_dir_all(&home).unwrap();
}

/// A PostgreSQL Store of an older schema version, in a database of its own
/// (dropped at the end), is refused at open by its version: `store get
/// --with stats` answers `Unsupported` (raised `OldStore`) with that refusal
/// as its message, and its project is `blocked` by it `outdated`. Version 6,
/// which LayerFS 2.0.0 wrote, has `store upgrade` as its fix (#804). Version
/// 3 (#776 R1: before each Commit recorded its attempt) was written before
/// 2.0.0: its message names the release that upgrades it, and it has no fix.
#[test]
fn an_old_format_store_answers_outdated_with_the_way_to_upgrade_it() {
    let (Ok(url), Ok(password)) = (
        std::env::var("LAYERFS_TEST_PG_URL"),
        std::env::var("LAYERFS_TEST_PG_PASSWORD"),
    ) else {
        eprintln!("NOT_RUN: LAYERFS_TEST_PG_URL / LAYERFS_TEST_PG_PASSWORD unset");
        return;
    };
    let database = format!("lfs_outdated_{}", std::process::id());
    let sql = |url: &str, sql: &str| {
        let mut config: postgres::Config = url.parse().unwrap();
        config.password(&password);
        let mut client = config.connect(postgres::NoTls).unwrap();
        client.batch_execute(sql).unwrap();
    };
    sql(
        &url,
        &format!("DROP DATABASE IF EXISTS {database} WITH (FORCE)"),
    );
    sql(&url, &format!("CREATE DATABASE {database}"));
    let (base, query) = url
        .split_once('?')
        .map_or((url.as_str(), ""), |(b, q)| (b, q));
    let (server, _) = base.rsplit_once('/').unwrap();
    let own = match query {
        "" => format!("{server}/{database}"),
        query => format!("{server}/{database}?{query}"),
    };
    let home = tempdir("outdated");
    home::open(&home).unwrap();
    let (address, login) = login(&own);
    let mut args = vec![("store", t("old")), ("url", t(&address))];
    args.extend(login);
    ok(&home, "store.connect", &args);
    let folder = tempdir("outdated-folder");
    std::fs::write(folder.join("README.md"), "hello pg\n").unwrap();
    let folder_text = t(&folder.display().to_string());
    ok(
        &home,
        "project.init",
        &[("project", t("old/api")), ("folder", folder_text)],
    );
    sql(
        &own,
        "ALTER TABLE layerfs.history_meta DROP CONSTRAINT history_meta_schema_version_check; \
         ALTER TABLE layerfs.store_policy DROP CONSTRAINT store_policy_schema_version_check",
    );
    for (version, begins, holds, fix) in [
        (
            3,
            "PostgreSQL Store schema version 3 (before each Commit recorded",
            layerfs_persistence::OLD_STORE_UPGRADER,
            None,
        ),
        (
            6,
            "PostgreSQL Store schema version 6 (before object_location enforced",
            "upgrade it in place with `layerfs store upgrade <store>`",
            Some("layerfs store upgrade old"),
        ),
    ] {
        layerfs_api::close_idle(std::time::Duration::ZERO);
        sql(
            &own,
            &format!(
                "UPDATE layerfs.history_meta SET schema_version={version}; \
                 UPDATE layerfs.store_policy SET schema_version={version}"
            ),
        );
        let args = SdkValue::map([
            ("store", t("old")),
            ("with", SdkValue::List(vec![t("stats")])),
            ("detail", SdkValue::Bool(true)),
        ]);
        let stats = layerfs_api::call(
            Some(crate::root::root_of(&home)),
            "store.get",
            args,
            &mut |_| {},
        )
        .unwrap_err();
        assert_eq!(stats.code, "Unsupported", "{stats:?}");
        assert!(stats.message.starts_with(begins), "{stats:?}");
        assert!(stats.message.contains(holds), "{stats:?}");
        assert_eq!(stats.detail.get_text("code"), Some("OldStore"), "{stats:?}");
        assert_eq!(stats.detail.get_text("fix"), fix, "{stats:?}");
        let got = ok(&home, "project.get", &[("project", t("old/api"))]);
        let by = SdkValue::map([("store", t("old")), ("reason", t("outdated"))]);
        assert_eq!(got.get("blocked_by"), Some(&by), "{got:?}");
    }
    // a connect of it again is saved, records no projects and answers as
    // before (#1372): `store upgrade` records them
    let again = ok(
        &home,
        "store.connect",
        &[
            ("store", t("old")),
            ("url", t(&address)),
            ("detail", SdkValue::Bool(true)),
        ],
    );
    assert_eq!(again.get_text("outcome"), Some("updated"), "{again:?}");
    assert_eq!(again.get("projects"), Some(&SdkValue::Null), "{again:?}");
    layerfs_api::close_idle(std::time::Duration::ZERO);
    sql(
        &url,
        &format!("DROP DATABASE IF EXISTS {database} WITH (FORCE)"),
    );
    let _ = std::fs::remove_dir_all(home);
    let _ = std::fs::remove_dir_all(folder);
}
