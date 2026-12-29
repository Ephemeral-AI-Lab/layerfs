//! A restore in place is refused when its file does not hold all that the
//! Store does: an older backup, the bucket's file rolled back to an earlier
//! version, a file that went another way on another computer. What stays
//! possible: the newest file over an unchanged Store, a newer one another
//! computer sent, any file under a new name, after a `store.remove`, and on
//! a new computer. The bucket tests need the LAYERFS_REMOTE_* variables
//! tests/minio_service.sh prints, and on Linux uid 0; without them they say
//! NOT_RUN and pass. What a compaction leaves of a removal is asked of
//! `layerfs_persistence::lost` itself, with no bucket.
use layerfs_api::home::{self, paths, read_record};
use layerfs_persistence::{lost, Lost};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store::backup::bucket::pieces;
use layerfs_store::backup::bucket::record::BucketRecord;
use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

fn tempdir(tag: &str) -> PathBuf {
    static MADE: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "layerfs-older-file-{tag}-{}-{}",
        std::process::id(),
        MADE.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn call(home: &Path, name: &str, args: &[(&str, &str)]) -> Result<SdkValue, SdkRefusal> {
    let args = args
        .iter()
        .map(|(name, value)| ((*name).to_owned(), SdkValue::text(*value)))
        .collect();
    let root = Some(crate::root::root_of(home));
    layerfs_api::call(root, name, SdkValue::Map(args), &mut |_| {})
}

fn ok(home: &Path, name: &str, args: &[(&str, &str)]) -> SdkValue {
    call(home, name, args).unwrap_or_else(|refusal| panic!("{name}: {refusal:?}"))
}

fn fork(home: &Path, project: &str, name: &str) {
    let args = [("project", project), ("name", name), ("from", "main")];
    ok(home, "branch.fork", &args);
}

fn remove(home: &Path, project: &str, branch: &str) {
    let args = [("project", project), ("branch", branch)];
    ok(home, "branch.remove", &args);
}

fn write(home: &Path, project: &str, branch: &str, path: &str) {
    let args = [
        ("project", project),
        ("branch", branch),
        ("path", path),
        ("content", path),
    ];
    ok(home, "file.write", &args);
}

fn init(home: &Path, project: &str) {
    let folder = tempdir("folder");
    std::fs::write(folder.join("README.md"), "backed up\n").unwrap();
    let args = [
        ("project", project),
        ("folder", &*folder.display().to_string()),
    ];
    ok(home, "project.init", &args);
    std::fs::remove_dir_all(folder).unwrap();
}

/// `(Branch, Commit)` of every Branch of `project`.
fn branches(home: &Path, project: &str) -> Vec<(String, String)> {
    let listed = ok(home, "branch.list", &[("project", project)]);
    let Some(SdkValue::List(items)) = listed.get("items") else {
        panic!("{listed:?}")
    };
    items
        .iter()
        .map(|item| {
            let text = |key: &str| item.get_text(key).unwrap().to_owned();
            (text("branch"), text("commit"))
        })
        .collect()
}

fn names(home: &Path, project: &str) -> Vec<String> {
    let listed = branches(home, project);
    listed.into_iter().map(|(name, _)| name).collect()
}

/// `home` closed in this process, its Store's file for a comparison.
fn closed(home: &Path, store: &str) -> PathBuf {
    let file = paths::store_file(home, store);
    layerfs_store::admin::open::close::close(&file).unwrap();
    file
}

struct Bucket {
    url: String,
    access: String,
    secret: String,
}

/// The bucket under a prefix of this test's own, or `None` where the test
/// cannot run.
fn bucket(tag: &str) -> Option<Bucket> {
    #[cfg(target_os = "linux")]
    if !nix::unistd::geteuid().is_root() {
        eprintln!("NOT_RUN: backup.restore on Linux needs uid 0");
        return None;
    }
    let read = |name: &str| std::env::var(name).ok();
    let found = (|| {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        Some(Bucket {
            url: format!(
                "{}/{}/older-{tag}-{stamp}",
                read("LAYERFS_REMOTE_ENDPOINT")?,
                read("LAYERFS_REMOTE_BUCKET")?
            ),
            access: read("LAYERFS_REMOTE_ACCESS_KEY")?,
            secret: read("LAYERFS_REMOTE_SECRET_KEY")?,
        })
    })();
    if found.is_none() {
        eprintln!("NOT_RUN: the LAYERFS_REMOTE_* variables are not all set");
    }
    found
}

fn connect(home: &Path, bucket: &Bucket) {
    let args = [
        ("name", "safe"),
        ("url", &*bucket.url),
        ("access_key", &*bucket.access),
        ("secret_key", &*bucket.secret),
    ];
    ok(home, "backup.connect", &args);
}

/// A new home connected to `bucket`: another computer.
fn computer(tag: &str, bucket: &Bucket) -> PathBuf {
    let home = tempdir(tag);
    home::open(&home).unwrap();
    connect(&home, bucket);
    home
}

fn create(home: &Path, store: &str, file: &str) -> SdkValue {
    let args = [("store", store), ("bucket", "safe"), ("file", file)];
    ok(home, "backup.create", &args)
}

fn restore(home: &Path, file: &str, store: &str) -> Result<SdkValue, SdkRefusal> {
    let args = [("bucket", "safe"), ("file", file), ("store", store)];
    call(home, "backup.restore", &args)
}

/// Store `team` with project `shop` and Branches `keep-me` (one Commit) and
/// `fix-login`, backed up as file `team`.
fn team(tag: &str, bucket: &Bucket) -> PathBuf {
    let home = computer(tag, bucket);
    ok(&home, "store.create", &[("name", "team")]);
    init(&home, "team/shop");
    fork(&home, "team/shop", "keep-me");
    write(&home, "team/shop", "keep-me", "/a.txt");
    fork(&home, "team/shop", "fix-login");
    create(&home, "team", "team");
    home
}

/// The Store moves on: `keep-me` gains a Commit, `look` is made and
/// `fix-login` removed.
fn moves_on(home: &Path) {
    write(home, "team/shop", "keep-me", "/b.txt");
    fork(home, "team/shop", "look");
    remove(home, "team/shop", "fix-login");
}

const MOVED_ON: [&str; 3] = [
    "Commits of Branch keep-me of project shop",
    "Branch look of project shop",
    "bring back Branch fix-login of project shop",
];

/// `file` over `team` is refused `Conflict`, naming each of `losses`, with
/// the Store as it was, and its fix keeps the Store and the bucket's files
/// and brings the file back beside them. Answers the new Store's name.
fn refused(home: &Path, file: &str, losses: &[&str]) -> String {
    let before = branches(home, "team/shop");
    // each file's name and content
    let copies = |home: &Path| {
        let bucket = ("bucket".to_owned(), SdkValue::text("safe"));
        let detail = ("detail".to_owned(), SdkValue::Bool(true));
        let args = SdkValue::Map(vec![bucket, detail]);
        let root = Some(crate::root::root_of(home));
        let listed = layerfs_api::call(root, "backup.list", args, &mut |_| {}).unwrap();
        let Some(SdkValue::List(items)) = listed.get("items") else {
            panic!("{listed:?}")
        };
        items
            .iter()
            .map(|item| {
                let text = |key: &str| item.get_text(key).unwrap().to_owned();
                (text("file"), text("sha256"))
            })
            .collect::<BTreeSet<_>>()
    };
    let listed = copies(home);
    let refusal = restore(home, file, "team").unwrap_err();
    assert_eq!(refusal.code, "Conflict", "{refusal:?}");
    for lost in losses {
        assert!(refusal.message.contains(lost), "{lost}: {refusal:?}");
    }
    // a backup under the file's own name would replace the file
    assert!(!refusal.message.contains("back it up"), "{refusal:?}");
    assert_eq!(
        branches(home, "team/shop"),
        before,
        "the Store is as it was"
    );
    let record = read_record(&paths::store_record(home, "team"))
        .unwrap()
        .unwrap();
    assert_eq!(record.get("op"), None, "{record:?}");
    let staging = std::fs::read_dir(paths::store_dir(home, "team").parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .find(|name| name.to_string_lossy().starts_with(".restore-"));
    assert_eq!(staging, None, "the download is gone");

    let fix = refusal.detail.get_text("fix").unwrap_or_default();
    let words: Vec<&str> = fix.split(' ').collect();
    let ["layerfs", "backup", "restore", "safe", from, name] = words[..] else {
        panic!("{refusal:?}")
    };
    assert_eq!(from, file);
    restore(home, from, name).unwrap();
    assert_eq!(branches(home, "team/shop"), before);
    assert_eq!(copies(home), listed, "the bucket's files");
    name.to_owned()
}

/// The case of the report: a newer Store, backed up under another name,
/// and the older file over it.
#[test]
fn an_older_file_does_not_replace_a_newer_store() {
    let Some(bucket) = bucket("older") else {
        return;
    };
    let home = team("older", &bucket);
    let older = branches(&home, "team/shop");
    moves_on(&home);
    // not backed up yet: refused by the link alone, with the same fix
    assert_eq!(refused(&home, "team", &["changed since"]), "team-restored");
    ok(&home, "store.remove", &[("store", "team-restored")]);

    create(&home, "team", "second");
    let newer = branches(&home, "team/shop");
    let copy = refused(&home, "team", &MOVED_ON);
    assert_eq!(copy, "team-restored");
    assert_eq!(branches(&home, "team-restored/shop"), older);
    // the name is taken now, and the next fix has another
    assert_eq!(refused(&home, "team", &MOVED_ON), "team-restored-2");

    // the newest file over the unchanged Store
    let args = [("bucket", "safe"), ("file", "second"), ("store", "team")];
    ok(&home, "backup.restore", &args);
    assert_eq!(branches(&home, "team/shop"), newer);

    // going back on purpose: the newer Store is in the bucket, and removed
    ok(&home, "store.remove", &[("store", "team")]);
    restore(&home, "team", "team").unwrap();
    assert_eq!(branches(&home, "team/shop"), older);
    // and forward again, by the newer file
    restore(&home, "second", "team").unwrap();
    assert_eq!(branches(&home, "team/shop"), newer);
    std::fs::remove_dir_all(home).unwrap();
}

/// The bucket's file put back to an earlier version, bytes and metadata, as
/// a bucket's versions do it: the Store is unchanged since it backed up to
/// that very name, and the file is older all the same.
#[test]
fn a_bucket_file_rolled_back_does_not_replace_the_store() {
    let Some(bucket) = bucket("rolled") else {
        return;
    };
    let home = team("rolled", &bucket);
    let driver = BucketRecord::of(&home, "safe")
        .unwrap()
        .driver(&home)
        .unwrap();
    let object = "team/store.sqlite";
    let kept = home.join("earlier");
    let mut metadata = driver.stat(object).unwrap().unwrap().metadata;
    let mut file = std::fs::File::create(&kept).unwrap();
    pieces::download(driver.as_ref(), object, &mut file).unwrap();
    // what an upload writes itself
    for key in [pieces::SHA256, pieces::LAYOUT, pieces::BYTES] {
        metadata.remove(key);
    }

    moves_on(&home);
    let secret = [("project", "team/shop"), ("path", "/README.md")];
    ok(&home, "project.hide_path", &secret);
    create(&home, "team", "team");
    pieces::upload(driver.as_ref(), object, &kept, &metadata).unwrap();
    refused(&home, "team", &MOVED_ON);
    refused(&home, "team", &["show again a path hidden in project shop"]);
    // the Store's link says what was tried
    let record = read_record(&paths::store_record(&home, "team"))
        .unwrap()
        .unwrap();
    let link = record.get("backups").and_then(|links| links.get("safe"));
    let tried = link.and_then(|link| link.get("attempt"));
    assert!(
        format!("{tried:?}").contains("nothing was replaced"),
        "{link:?}"
    );
    std::fs::remove_dir_all(home).unwrap();
}

/// Two computers: the backup becomes a Store on a new one; what that one
/// sends on is newer and replaces the unchanged Store it came from; and once
/// both went on, neither file replaces the other's Store.
#[test]
fn a_newer_file_of_another_computer_replaces_and_a_diverged_one_does_not() {
    let Some(bucket) = bucket("two") else {
        return;
    };
    let one = team("one", &bucket);
    let two = computer("two", &bucket);
    restore(&two, "team", "team").unwrap();
    assert_eq!(branches(&two, "team/shop"), branches(&one, "team/shop"));

    moves_on(&two);
    create(&two, "team", "from-two");
    restore(&one, "from-two", "team").unwrap();
    assert_eq!(branches(&one, "team/shop"), branches(&two, "team/shop"));
    assert_eq!(names(&one, "team/shop"), ["keep-me", "look", "main"]);

    write(&one, "team/shop", "look", "/one.txt");
    create(&one, "team", "from-one");
    write(&two, "team/shop", "look", "/two.txt");
    create(&two, "team", "from-two");
    let lost = ["Commits of Branch look of project shop"];
    refused(&one, "from-two", &lost);
    refused(&two, "from-one", &lost);
    for home in [one, two] {
        std::fs::remove_dir_all(home).unwrap();
    }
}

/// A Store of an older format, here by what its header says, cannot be
/// compared: it is left as it is, the message says how to upgrade it, and
/// the fix restores the file under a new name.
#[test]
fn a_store_of_an_older_format_is_left_as_it_is() {
    let Some(bucket) = bucket("format") else {
        return;
    };
    let Some(one) = crate::upgrade::sqlite_fixture_home("older-file") else {
        return;
    };
    connect(&one, &bucket);
    let file = paths::store_file(&one, "fx");
    create(&one, "fx", "fx");
    let two = computer("format-two", &bucket);
    restore(&two, "fx", "fx").unwrap();
    fork(&two, "fx/lib", "later");
    create(&two, "fx", "newer");

    // the Store's header says format 4, then format 5 again
    let says = |user_version: u32| {
        let file = closed(&one, "fx");
        let mut bytes = std::fs::read(&file).unwrap();
        bytes[60..64].copy_from_slice(&user_version.to_be_bytes());
        std::fs::write(&file, &bytes).unwrap();
        bytes
    };
    let old = says(82);
    let refusal = restore(&one, "newer", "fx").unwrap_err();
    assert_eq!(refusal.code, "Failed", "{refusal:?}");
    assert!(refusal.message.contains("schema version 4"), "{refusal:?}");
    assert!(
        refusal
            .message
            .contains(layerfs_persistence::OLD_STORE_UPGRADER),
        "{refusal:?}"
    );
    let fix = refusal.detail.get_text("fix").unwrap_or_default();
    assert!(fix.contains("backup restore"), "{refusal:?}");
    assert!(fix.contains("fx-restored"), "{refusal:?}");
    assert!(
        std::fs::read(&file).unwrap() == old,
        "the Store is as it was"
    );

    says(102);
    restore(&one, "newer", "fx").unwrap();
    assert_eq!(branches(&one, "fx/lib"), branches(&two, "fx/lib"));
    std::fs::remove_dir_all(one.parent().unwrap()).unwrap();
    std::fs::remove_dir_all(two).unwrap();
}

/// A compaction collects what the Store removed, names and all. An older
/// file that would bring it back is still told from a newer one that made a
/// project or a Branch the Store never had.
#[test]
fn a_collected_removal_is_not_taken_for_something_new() {
    let home = tempdir("collected");
    home::open(&home).unwrap();
    ok(&home, "store.create", &[("name", "team")]);
    init(&home, "team/shop");
    init(&home, "team/lab");
    for (branch, commit) in [("bare", false), ("done", true)] {
        fork(&home, "team/shop", branch);
        if commit {
            write(&home, "team/shop", branch, "/a.txt");
        }
    }
    let copy = |label: &str| {
        let file = closed(&home, "team");
        let copy = home.join(label);
        std::fs::copy(file, &copy).unwrap();
        copy
    };
    let older = copy("older");
    remove(&home, "team/shop", "bare");
    remove(&home, "team/shop", "done");
    ok(&home, "project.delete", &[("project", "team/lab")]);
    ok(&home, "store.compact", &[("store", "team")]);

    let store = closed(&home, "team");
    let removal = |branch: &str| Lost::BranchRemoval {
        project: "shop".to_owned(),
        branch: branch.to_owned(),
        collected: true,
    };
    let losses = lost(&store, &older).unwrap();
    assert_eq!(losses.count, 3, "{losses:?}");
    for expected in [
        removal("bare"),
        removal("done"),
        Lost::ProjectRemoval {
            project: "lab".to_owned(),
            collected: true,
        },
    ] {
        assert!(losses.first.contains(&expected), "{expected:?}: {losses:?}");
    }

    // the file removed another Branch than the Store did: as many removals,
    // and still `bare` and the others would come back
    let before = copy("before");
    std::fs::copy(&older, closed(&home, "team")).unwrap();
    for branch in ["mine", "too"] {
        fork(&home, "team/shop", branch);
        remove(&home, "team/shop", branch);
    }
    let other = copy("other");
    assert_eq!(lost(&before, &other).unwrap().count, 3);
    std::fs::copy(&before, closed(&home, "team")).unwrap();

    // the same Store later, with a Branch of each kind and a project more
    fork(&home, "team/shop", "bare-again");
    fork(&home, "team/shop", "done-again");
    write(&home, "team/shop", "done-again", "/b.txt");
    init(&home, "team/new");
    let newer = copy("newer");
    assert_eq!(lost(&before, &newer).unwrap().count, 0);

    // another computer went on from the older file and compacted once too:
    // the two counts are equal, and the removals come back unseen
    std::fs::copy(&older, closed(&home, "team")).unwrap();
    fork(&home, "team/shop", "other");
    fork(&home, "team/shop", "scratch");
    write(&home, "team/shop", "scratch", "/c.txt");
    remove(&home, "team/shop", "scratch");
    ok(&home, "store.compact", &[("store", "team")]);
    let other = closed(&home, "team");
    assert_eq!(lost(&before, &other).unwrap().count, 0);
    std::fs::remove_dir_all(home).unwrap();
}

/// A Branch is its project and its name: made again after a compaction
/// collected the first one, it is the Branch an older file calls removed. It
/// is no less a Branch the file lacks. One the file removed itself, and new
/// work in a file from before the compaction, are no loss.
#[test]
fn a_name_used_again_after_a_compaction_is_not_the_removed_branch() {
    let home = tempdir("again");
    home::open(&home).unwrap();
    ok(&home, "store.create", &[("name", "team")]);
    init(&home, "team/shop");
    for branch in ["bare", "kept", "done"] {
        fork(&home, "team/shop", branch);
    }
    write(&home, "team/shop", "kept", "/a.txt");
    // a compaction runs only when there is content to collect
    write(&home, "team/shop", "done", "/c.txt");
    remove(&home, "team/shop", "bare");
    remove(&home, "team/shop", "done");
    let copy = |label: &str| {
        let file = closed(&home, "team");
        let copy = home.join(label);
        std::fs::copy(file, &copy).unwrap();
        copy
    };
    let older = copy("older");
    ok(&home, "store.compact", &[("store", "team")]);
    let compacted = copy("compacted");
    fork(&home, "team/shop", "bare");
    let reused = copy("reused");

    let losses = lost(&reused, &older).unwrap();
    let bare = Lost::Branch {
        project: "shop".to_owned(),
        branch: "bare".to_owned(),
    };
    assert_eq!((losses.count, &losses.first[..]), (1, &[bare][..]));

    // another computer, not compacted, removed `kept` and made what is new
    std::fs::copy(&older, closed(&home, "team")).unwrap();
    remove(&home, "team/shop", "kept");
    fork(&home, "team/shop", "fresh");
    write(&home, "team/shop", "fresh", "/b.txt");
    init(&home, "team/lab");
    let newer = copy("newer");
    let losses = lost(&compacted, &newer).unwrap();
    assert_eq!(losses.count, 0, "{losses:?}");
    std::fs::remove_dir_all(home).unwrap();
}
