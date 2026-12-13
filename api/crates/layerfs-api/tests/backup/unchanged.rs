//! `backup.create` of a Store unchanged since its link last moved that
//! file answers `unchanged` and sends nothing (#1240), in its default answer
//! too. A path the project hides since then, and an earlier create that
//! failed (its `last_op`) or a link that records a failed transfer
//! (`attempt`) are sent again, and the create that works clears them. Needs the LAYERFS_REMOTE_* variables
//! tests/minio_service.sh prints; without them it says NOT_RUN and passes.
use layerfs_api::home::{self, paths, read_record, write_record};
use layerfs_protocol::sdk::SdkValue;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "layerfs-backup-unchanged-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

fn ok(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> SdkValue {
    let args = SdkValue::Map(
        args.iter()
            .map(|(n, v)| ((*n).to_owned(), v.clone()))
            .collect(),
    );
    layerfs_api::call(Some(crate::root::root_of(home)), name, args, &mut |_| {})
        .unwrap_or_else(|r| panic!("{name}: {} {}", r.code, r.message))
}

/// `backup.create` of Store `shop` to bucket `b1`, in its default answer:
/// whether it answered `unchanged`.
fn create(home: &Path) -> bool {
    let made = ok(
        home,
        "backup.create",
        &[("store", t("shop")), ("bucket", t("b1"))],
    );
    assert_eq!(made.get_text("file"), Some("shop"), "{made:?}");
    match made.get("unchanged") {
        None => false,
        Some(SdkValue::Bool(true)) => true,
        other => panic!("unchanged: {other:?}"),
    }
}

fn last_op(home: &Path) -> Option<SdkValue> {
    let record = read_record(&paths::store_record(home, "shop"))
        .unwrap()
        .unwrap();
    record.get("last_op").cloned()
}

/// The record's `backups` with `attempt` set on bucket `b1`'s link.
fn with_attempt(record: &SdkValue, attempt: SdkValue) -> SdkValue {
    let Some(SdkValue::Map(backups)) = record.get("backups") else {
        panic!("no backups: {record:?}");
    };
    let mut backups = backups.clone();
    let (_, SdkValue::Map(link)) = backups.iter_mut().find(|(name, _)| name == "b1").unwrap()
    else {
        panic!("b1 is no link: {backups:?}");
    };
    link.retain(|(key, _)| key != "attempt");
    link.push(("attempt".to_owned(), attempt));
    SdkValue::Map(backups)
}

fn has_attempt(home: &Path) -> bool {
    let record = read_record(&paths::store_record(home, "shop"))
        .unwrap()
        .unwrap();
    record
        .get("backups")
        .and_then(|backups| backups.get("b1"))
        .and_then(|link| link.get("attempt"))
        .is_some()
}

#[test]
fn an_unchanged_create_skips_only_a_clean_copy() {
    let (Ok(endpoint), Ok(bucket)) = (
        std::env::var("LAYERFS_REMOTE_ENDPOINT"),
        std::env::var("LAYERFS_REMOTE_BUCKET"),
    ) else {
        eprintln!("NOT_RUN: LAYERFS_REMOTE_ENDPOINT / LAYERFS_REMOTE_BUCKET unset");
        return;
    };
    let home = tempdir("home");
    home::open(&home).unwrap();
    let folder = tempdir("folder");
    std::fs::write(folder.join("README.md"), "kept\n").unwrap();
    std::fs::write(folder.join("secret.txt"), "hidden later\n").unwrap();
    ok(&home, "store.create", &[("name", t("shop"))]);
    ok(
        &home,
        "project.init",
        &[
            ("project", t("shop/api")),
            ("folder", t(&folder.display().to_string())),
        ],
    );
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let read = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} unset"));
    ok(
        &home,
        "backup.connect",
        &[
            ("name", t("b1")),
            ("url", t(&format!("{endpoint}/{bucket}/lfs1240-{stamp}"))),
            ("access_key", t(&read("LAYERFS_REMOTE_ACCESS_KEY"))),
            ("secret_key", t(&read("LAYERFS_REMOTE_SECRET_KEY"))),
        ],
    );
    assert!(!create(&home), "the first create sends the Store");
    assert!(create(&home), "nothing changed: the default answer says so");

    // a hidden path moves no head, yet the copy must lose it
    ok(
        &home,
        "project.hide_path",
        &[("project", t("shop/api")), ("path", t("/secret.txt"))],
    );
    assert!(!create(&home), "a newly hidden path is sent");
    assert!(create(&home));

    // an earlier create that failed: sent again, and its `last_op` cleared
    let path = paths::store_record(&home, "shop");
    let record = read_record(&path).unwrap().unwrap();
    let failed = SdkValue::map([
        ("name", t("backup.create")),
        ("phase", t("snapshot")),
        ("at", SdkValue::Int(1)),
        ("outcome", t("stopped")),
    ]);
    write_record(&path, &home::with_field(record, "last_op", failed)).unwrap();
    assert!(!create(&home), "a create after a failed one is sent");
    assert_eq!(last_op(&home), None, "the create that worked cleared it");
    assert!(create(&home));

    // a failed transfer on this bucket's link (`attempt`), with no
    // `last_op`: as a create on another bucket that worked leaves it
    let record = read_record(&path).unwrap().unwrap();
    let attempt = SdkValue::map([("call", t("create")), ("error", t("stopped in phase send"))]);
    write_record(
        &path,
        &home::with_field(record.clone(), "backups", with_attempt(&record, attempt)),
    )
    .unwrap();
    assert!(!create(&home), "a link with an attempt is sent");
    assert!(
        !has_attempt(&home),
        "the create that worked wrote a clean link"
    );
    assert!(create(&home));
    for dir in [home, folder] {
        let _ = std::fs::remove_dir_all(dir);
    }
}
