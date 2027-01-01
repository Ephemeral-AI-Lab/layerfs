//! A restore in place does not replace a Store whose path visibility
//! changed since its link was written, though no head moved: the heads a
//! link records cover each project's hidden paths. The install step of
//! `backup.restore` is driven as its download ends, so no bucket is needed:
//! a refused install moves nothing, and an accepted one takes the staged
//! file alone.
use layerfs_api::home::{self, paths, read_record, write_record};
use layerfs_home::record::token;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store::admin::record::store::StoreRecord;
use layerfs_store::backup::copy::heads;
use layerfs_store::backup::jobs::restore::install;
use layerfs_store::Related;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "layerfs-backup-visibility-{tag}-{}",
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

fn call(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> Result<SdkValue, (String, String)> {
    let args = SdkValue::Map(
        args.iter()
            .map(|(n, v)| ((*n).to_owned(), v.clone()))
            .collect(),
    );
    layerfs_api::call(Some(crate::root::root_of(home)), name, args, &mut |_| {})
        .map_err(|r| (r.code, r.message))
}

fn ok(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> SdkValue {
    call(home, name, args).unwrap_or_else(|e| panic!("{name}: {e:?}"))
}

fn project() -> (&'static str, SdkValue) {
    ("project", t("shop/api"))
}

fn hidden_path() -> (&'static str, SdkValue) {
    ("path", t("/secret.txt"))
}

/// `file.read` of the project's `secret.txt` on `main`.
fn read_secret(home: &Path) -> Result<SdkValue, (String, String)> {
    call(
        home,
        "file.read",
        &[project(), ("branch", t("main")), hidden_path()],
    )
}

/// Hides `secret.txt`, and checks that the call wrote a marker.
fn hide_secret(home: &Path) {
    let hidden = ok(
        home,
        "project.hide_path",
        &[project(), hidden_path(), ("detail", SdkValue::Bool(true))],
    );
    assert_eq!(hidden.get_text("outcome"), Some("hidden"));
}

/// Closes this process's copy of Store `shop`, as a restore does before it
/// reads the file.
fn close(home: &Path) {
    layerfs_store::admin::open::close::close(&paths::store_file(home, "shop")).unwrap();
}

/// The Store file `file` holds everything written to it: its write-ahead
/// log is empty.
fn settled(file: &Path) {
    let log = format!("{}-wal", file.display());
    let written = std::fs::metadata(&log).map_or(0, |log| log.len());
    assert_eq!(written, 0, "{log} holds writes the file does not");
}

/// Links Store `shop` to file `shop` of bucket `dead` at `heads`.
fn link(home: &Path, heads: &[u8; 32]) {
    let path = paths::store_record(home, "shop");
    let record = read_record(&path).unwrap().unwrap();
    let link = SdkValue::map([
        ("file", t("shop")),
        ("heads", SdkValue::Bytes(heads.to_vec())),
    ]);
    let linked = SdkValue::map([("dead", link)]);
    write_record(&path, &home::with_field(record, "backups", linked)).unwrap();
}

/// The install of `staged` as Store `store` over `existing`, as
/// `backup.restore` runs it once its download ended.
fn install_as(
    home: &Path,
    store: &str,
    existing: Option<&StoreRecord>,
    record: &StoreRecord,
    staged: &Path,
) -> Result<(), SdkRefusal> {
    let related = Related {
        store_idle: |_, _| Ok(()),
        store_idle_except: None,
        can_remove_project: |_, _| Ok(()),
    };
    install(home, store, "dead", existing, record, staged, related)
}

/// Store `shop` with project `shop/api`, imported from a folder holding
/// `secret.txt`: its file copied where a restore's download leaves one, and
/// the heads that copy has.
fn backed_up(tag: &str) -> (PathBuf, PathBuf, [u8; 32]) {
    let home = tempdir(&format!("home-{tag}"));
    home::open(&home).unwrap();
    let folder = tempdir(&format!("folder-{tag}"));
    std::fs::write(folder.join("secret.txt"), "kept\n").unwrap();
    ok(&home, "store.create", &[("name", t("shop"))]);
    ok(
        &home,
        "project.init",
        &[project(), ("folder", t(&folder.display().to_string()))],
    );
    close(&home);
    let file = paths::store_file(&home, "shop");
    settled(&file);
    let staging = home.join("store").join(format!(".restore-{tag}"));
    layerfs_home::disk::private_dir(&staging).unwrap();
    let staged = staging.join("store.sqlite");
    std::fs::copy(&file, &staged).unwrap();
    let _ = std::fs::remove_dir_all(&folder);
    let heads = heads(&staged).unwrap();
    (home, staged, heads)
}

/// A hidden path moved no head, so the link still names the heads the Store
/// has: the install is refused `Conflict`, the Store's file and its marker
/// stay, and the path is still hidden. A link written at the heads the
/// Store has now, as a new backup writes it, allows a newly admitted install,
/// and the backup, which hid nothing, shows the path again.
#[test]
fn an_in_place_restore_is_refused_over_a_path_hidden_since_its_link() {
    let (home, staged, before) = backed_up("refused");
    link(&home, &before);
    let file = paths::store_file(&home, "shop");

    hide_secret(&home);
    close(&home);
    settled(&file);
    let kept = std::fs::read(&file).unwrap();

    let record = StoreRecord::of(&home, "shop").unwrap();
    let refusal = install_as(&home, "shop", Some(&record), &record, &staged).unwrap_err();
    assert_eq!(refusal.code, "Conflict", "{}", refusal.message);
    assert!(
        refusal.message.contains("changed since"),
        "{}",
        refusal.message
    );
    assert_eq!(std::fs::read(&file).unwrap(), kept, "not replaced");
    assert!(staged.is_file(), "the staged file stays");
    assert_eq!(
        read_secret(&home).unwrap_err().0,
        "NotFound",
        "the path is still hidden"
    );

    link(&home, &heads(&file).unwrap());
    close(&home);
    let stale = install_as(&home, "shop", Some(&record), &record, &staged).unwrap_err();
    assert_eq!(stale.code, "Conflict");
    assert_eq!(std::fs::read(&file).unwrap(), kept);
    let record = StoreRecord::of(&home, "shop").unwrap();
    install_as(&home, "shop", Some(&record), &record, &staged).unwrap();
    assert!(
        !staged.exists(),
        "the staged file is installed by one rename"
    );
    assert_eq!(
        read_secret(&home).unwrap().get_text("text"),
        Some("kept\n"),
        "the backup hid nothing"
    );
    std::fs::remove_dir_all(home).unwrap();
}

/// A restore under a new name asks no link: the backup is installed as its
/// own Store with the visibility it had, whatever the Store it came from
/// hid since.
#[test]
fn a_restore_under_a_new_name_takes_the_backup_as_it_was() {
    let (home, staged, before) = backed_up("new-name");
    hide_secret(&home);
    close(&home);

    let shop = StoreRecord::of(&home, "shop").unwrap();
    let Some(SdkValue::Bytes(binding)) = shop.field("binding") else {
        panic!("a sqlite Store's binding is bytes")
    };
    let copy = StoreRecord::restored(
        "copy",
        layerfs_machine::in_process().unwrap(),
        binding,
        &token::random().unwrap(),
    );
    install_as(&home, "copy", None, &copy, &staged).unwrap();

    assert!(StoreRecord::of(&home, "copy").is_ok());
    assert_eq!(
        heads(&paths::store_file(&home, "copy")).unwrap(),
        before,
        "the new Store has the visibility of the backup"
    );
    assert_ne!(
        heads(&paths::store_file(&home, "shop")).unwrap(),
        before,
        "the Store it came from keeps its marker"
    );
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn an_orphan_sweep_removes_only_the_named_stores_link() {
    let home = tempdir("orphan");
    home::open(&home).unwrap();
    let staging = home.join("store/.restore-dead");
    layerfs_home::disk::private_dir(&staging).unwrap();
    std::fs::write(staging.join("lock"), b"").unwrap();
    let marker = staging.join("store-name");
    std::fs::create_dir(&marker).unwrap();
    let staged = staging.join("store.sqlite");
    std::fs::write(&staged, b"orphan").unwrap();
    for name in ["shop", "other"] {
        let dir = paths::store_dir(&home, name);
        layerfs_home::disk::private_dir(&dir).unwrap();
        std::fs::hard_link(&staged, paths::store_file(&home, name)).unwrap();
        std::fs::create_dir(dir.join("project")).unwrap();
    }
    // A read error must keep the only evidence that links the orphan to this restore.
    let refused = call(&home, "store.create", &[("name", t("shop"))]).unwrap_err();
    assert_eq!(refused.0, "Exists");
    assert_eq!(std::fs::read(&staged).unwrap(), b"orphan");
    assert!(paths::store_file(&home, "shop").exists());
    let log = std::fs::read_to_string(paths::log_dir(&home).join("sweep.jsonl")).unwrap();
    assert!(log
        .lines()
        .any(|line| line.contains("failed") && line.contains("store-name")));
    std::fs::remove_dir(&marker).unwrap();
    std::fs::write(&marker, b"shop").unwrap();
    ok(&home, "store.create", &[("name", t("shop"))]);
    assert!(!staging.exists());
    assert_eq!(
        std::fs::read(paths::store_file(&home, "other")).unwrap(),
        b"orphan"
    );
    assert!(paths::store_dir(&home, "other").join("project").is_dir());
    close(&home);
    std::fs::remove_dir_all(home).unwrap();
}
