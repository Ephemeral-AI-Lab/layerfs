//! Folder times at publish and Branch merge follow the file rule. A Commit
//! saves a time-only change, files and folders (layerfs-project#387), but a
//! file whose bytes are unchanged and a folder whose listing is unchanged
//! (the same names bound to the same inodes) take the destination's time
//! when they are published or merged. An agent that touched source files
//! and folders once reached main with the folder times alone.
use crate::installed;
use crate::support;

use layerfs_persistence::diagnostic::{Observation, Options, Outcome};
use layerfs_persistence::{PersistenceConfig, SqliteHandles, SqlitePersistenceProfile};
use layerfs_protocol::sdk::SdkValue;
use std::collections::BTreeSet;
use std::fs;
use std::time::{Duration, Instant};
use support::{items, operation, write, Change, Fixture};

/// The folders and files `touch` sets a time on, the root included.
const TOUCHED: [&str; 5] = ["/", "/src", "/src/a.rs", "/tests", "/tests/t.rs"];

fn tree(source: &std::path::Path) -> usize {
    for dir in ["src", "tests"] {
        fs::create_dir(source.join(dir)).unwrap();
    }
    fs::write(source.join("src/a.rs"), "a\n").unwrap();
    fs::write(source.join("src/b.rs"), "b\n").unwrap();
    fs::write(source.join("tests/t.rs"), "t\n").unwrap();
    fs::write(source.join("README"), "readme\n").unwrap();
    // the mode `mkdir` gives a new folder, whatever the umask: a replaced
    // `/src` with the same listing and mode reads `identity` (#1233)
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(source.join("src"), fs::Permissions::from_mode(0o755)).unwrap();
    // two folders, four files
    6
}

fn text(value: &str) -> SdkValue {
    SdkValue::text(value)
}

fn head(fixture: &Fixture, branch: &str) -> String {
    let listed = fixture.call("branch.list", vec![("name", text(branch))]);
    items(&listed)[0].get_text("commit").unwrap().to_owned()
}

fn time(fixture: &Fixture, branch: &str, path: &str) -> i64 {
    fixture
        .call(
            "file.stat",
            vec![("branch", text(branch)), ("path", text(path))],
        )
        .get_int("modifiedMs")
        .unwrap()
}

/// `touch` on every path of [`TOUCHED`], committed from Workspace `id`.
fn touch(fixture: &Fixture, branch: &str, id: u8) {
    let changes: Vec<Change> = TOUCHED
        .iter()
        .map(|path| Change::Mtime(path, 2_000_000_000))
        .collect();
    fixture.workspace_commit(branch, &changes, id, || {});
}

/// The rows of `commit.diff` from `from` to `to`, as `(path, change)`.
fn diff(fixture: &Fixture, from: &str, to: &str) -> Vec<(String, String)> {
    let page = fixture.call(
        "commit.diff",
        vec![
            ("ref", text(to)),
            ("from", text(from)),
            ("limit", SdkValue::Int(1000)),
        ],
    );
    assert!(matches!(page.get("next"), None | Some(SdkValue::Null)));
    items(&page)
        .iter()
        .map(|row| {
            (
                row.get_text("path").unwrap().to_owned(),
                row.get_text("change").unwrap().to_owned(),
            )
        })
        .collect()
}

fn merge(fixture: &Fixture, branch: &str, with: &str, into: &str) -> SdkValue {
    let merged = fixture.call(
        "branch.merge",
        vec![
            ("branch", text(branch)),
            ("with", text(with)),
            ("name", text(into)),
        ],
    );
    assert_eq!(merged.get_text("kind"), Some("Merged"), "{merged:?}");
    merged
}

/// Every `Fail` of the Store's full audit, which qualifies each published
/// root against its source Commit (`verify_publication_times`).
fn audit_failures(fixture: &Fixture) -> Vec<String> {
    let config = PersistenceConfig::sqlite(&fixture.host.config.path)
        .with_sqlite_profile(SqlitePersistenceProfile::Normal);
    let handles =
        SqliteHandles::open_read_only(config, installed::BINDING, installed::CURSOR).unwrap();
    let mut failures = Vec::new();
    let options = Options {
        quick: false,
        deadline: Some(Instant::now() + Duration::from_secs(30)),
        ..Options::default()
    };
    handles
        .diagnose(options, &mut |o: Observation| {
            if o.outcome == Outcome::Fail {
                failures.push(format!("{}: {}", o.id, o.message));
            }
        })
        .unwrap();
    failures
}

/// The touched Branch differs from main in times alone, as #387 saves them.
fn assert_touched(fixture: &Fixture, branch: &str) {
    let rows = diff(fixture, "main", branch);
    let paths: BTreeSet<&str> = rows.iter().map(|(path, _)| path.as_str()).collect();
    let expected: BTreeSet<&str> = TOUCHED.into_iter().filter(|path| *path != "/").collect();
    assert_eq!(paths, expected, "{rows:?}");
    assert!(rows.iter().all(|(_, change)| change == "mtime"), "{rows:?}");
}

#[test]
fn a_publish_of_touched_files_and_folders_leaves_main_unchanged() {
    let fixture = Fixture::new("folder-times-publish", tree);
    fixture.fork("task");
    touch(&fixture, "task", 90);
    assert_touched(&fixture, "task");
    let before = head(&fixture, "main");

    let published = fixture.call("branch.publish", vec![("branch", text("task"))]);
    assert_eq!(
        published.get_text("kind"),
        Some("NoChanges"),
        "{published:?}"
    );
    assert_eq!(head(&fixture, "main"), before);
    assert_eq!(diff(&fixture, &before, "main"), vec![]);
    for path in TOUCHED {
        assert_ne!(time(&fixture, "main", path), 2_000_000_000_000, "{path}");
    }
    fixture.cleanup();
}

#[test]
fn a_merge_of_touched_files_and_folders_keeps_the_destination_tree() {
    let fixture = Fixture::new("folder-times-merge", tree);
    fixture.fork("task");
    fixture.fork("other");
    // a real change on the destination, so the merge is divergent
    fixture.apply("other", vec![write("/README", "other\n")]);
    touch(&fixture, "task", 91);
    assert_touched(&fixture, "task");

    merge(&fixture, "other", "task", "merged");
    assert_eq!(diff(&fixture, "other", "merged"), vec![]);
    fixture.cleanup();
}

#[test]
fn a_folder_whose_listing_changed_keeps_its_own_time() {
    let fixture = Fixture::new("folder-times-listing", tree);
    fixture.fork("task");
    fixture.fork("other");
    fixture.apply("other", vec![write("/README", "other\n")]);
    // `/src` gains a name; `/tests` is only touched
    fixture.workspace_commit(
        "task",
        &[
            Change::Create("/src/new.rs", b"new\n"),
            Change::Mtime("/src", 2_000_000_000),
            Change::Mtime("/tests", 2_000_000_000),
        ],
        92,
        || {},
    );
    let main = head(&fixture, "main");
    let changed = vec![
        ("/src".to_owned(), "mtime".to_owned()),
        ("/src/new.rs".to_owned(), "added".to_owned()),
    ];

    let answer = merge(&fixture, "other", "task", "merged");
    let created = fixture
        .call(
            "commit.get",
            vec![("commit", text(answer.get_text("commit").unwrap()))],
        )
        .get_int("createdMs")
        .unwrap();
    assert_eq!(diff(&fixture, "other", "merged"), changed);
    assert_eq!(time(&fixture, "merged", "/src/new.rs"), created);
    assert_eq!(time(&fixture, "merged", "/src"), 2_000_000_000_000);
    assert_eq!(
        time(&fixture, "merged", "/tests"),
        time(&fixture, "other", "/tests")
    );

    let published = fixture.call("branch.publish", vec![("branch", text("task"))]);
    assert_eq!(published.get_text("kind"), Some("Added"), "{published:?}");
    assert_eq!(diff(&fixture, &main, "main"), changed);
    assert_eq!(time(&fixture, "main", "/src"), 2_000_000_000_000);
    // main's `/tests` differs from the published Commit's in its time alone
    assert_eq!(
        time(&fixture, "main", "/tests"),
        time(&fixture, "other", "/tests")
    );
    assert_eq!(audit_failures(&fixture), Vec::<String>::new());
    fixture.cleanup();
}

#[test]
fn a_folder_replaced_by_one_with_the_same_listing_keeps_main_time_at_publish() {
    let fixture = Fixture::new("folder-times-replaced", tree);
    fixture.fork("task");
    let main = head(&fixture, "main");
    let before = time(&fixture, "main", "/src");
    let mv = |from: &str, to: &str| {
        SdkValue::map([("op", text("mv")), ("from", text(from)), ("to", text(to))])
    };
    // a new `/src` inode binding the same names to the same files
    fixture.apply(
        "task",
        vec![
            operation("mkdir", "/src2"),
            mv("/src/a.rs", "/src2/a.rs"),
            mv("/src/b.rs", "/src2/b.rs"),
            operation("rm", "/src"),
            mv("/src2", "/src"),
        ],
    );
    assert_ne!(time(&fixture, "task", "/src"), before);

    let published = fixture.call("branch.publish", vec![("branch", text("task"))]);
    assert_eq!(published.get_text("kind"), Some("Added"), "{published:?}");
    // a new inode with the same listing, and main's time: `identity` (#1233)
    assert_eq!(
        diff(&fixture, &main, "main"),
        vec![("/src".to_owned(), "identity".to_owned())]
    );
    assert_eq!(time(&fixture, "main", "/src"), before);
    assert_eq!(audit_failures(&fixture), Vec::<String>::new());
    fixture.cleanup();
}
