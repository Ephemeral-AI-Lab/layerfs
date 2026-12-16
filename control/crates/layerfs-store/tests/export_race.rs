//! stopfix A5: `project.export`'s staging tracking against a concurrent
//! export and the dead-staging sweep on one Store and one destination
//! parent. The `store-fault` hook runs a sweep at the two points such a race
//! can reach: once the shared exports folder exists (a sweep or an export
//! that just ended used to remove it, failing this export's tracking file
//! with `Failed`), and between creating the `.tmp-<id>` tracking file and
//! locking it (a sweep used to take or unlink it). Both exports must succeed.
//! `cargo test -p layerfs-store --features store-fault --test export_race`
#![cfg(feature = "store-fault")]

use layerfs_home::disk;
use layerfs_home::disk::paths;
use layerfs_home::names::ProjectRef;
use layerfs_home::reply::events::Events;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::admin::fault::{on_export_race, sweep_export_staging, ExportRace};
use layerfs_store::backend::sqlite::create::create as create_store;
use layerfs_store::data::project::export::{run as export, ProjectExport};
use layerfs_store::data::project::init::run::{init, ProjectInit};
use std::cell::Cell;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lfs-export-race-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

/// A home with Store `s` and project `s/p` holding one file.
fn setup(tag: &str) -> (PathBuf, PathBuf) {
    let home = tempdir(&format!("{tag}-home"));
    disk::open(&home).unwrap();
    create_store(&home, "s", None).unwrap_or_else(|r| panic!("store.create: {r:?}"));
    let source = tempdir(&format!("{tag}-src"));
    std::fs::write(source.join("a.txt"), b"exported\n").unwrap();
    let mut sink = |_: SdkValue| {};
    let mut events = Events::new(&mut sink);
    init(
        &home,
        &mut events,
        &ProjectInit {
            project: ProjectRef::parse("s/p").unwrap(),
            folder: source.display().to_string(),
            timeout: Some(60_000),
        },
    )
    .unwrap_or_else(|r| panic!("project.init: {r:?}"));
    (home, source)
}

fn export_to(home: &Path, dest: &Path) -> Result<SdkValue, String> {
    let mut sink = |_: SdkValue| {};
    let mut events = Events::new(&mut sink);
    export(
        home,
        &mut events,
        &ProjectExport {
            project: ProjectRef::parse("s/p").unwrap(),
            destination: dest.display().to_string(),
            branch: None,
            at: None,
            build_against: None,
            path: None,
        },
    )
    .map_err(|r| format!("{}: {}", r.code, r.message))
}

/// Both destinations hold the export; no staging folder is left beside
/// them and no tracking file in the Store's exports folder.
fn assert_exported(home: &Path, parent: &Path, names: &[&str]) {
    for name in names {
        assert_eq!(
            std::fs::read(parent.join(name).join("a.txt")).unwrap(),
            b"exported\n"
        );
    }
    let staging: Vec<_> = std::fs::read_dir(parent)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".layerfs-export-"))
        .collect();
    assert!(staging.is_empty(), "{staging:?}");
    let tracking: Vec<_> =
        match std::fs::read_dir(paths::store_dir(home, "s").join("export-staging")) {
            Ok(entries) => entries
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect(),
            Err(_) => Vec::new(),
        };
    assert!(tracking.is_empty(), "{tracking:?}");
}

/// A sweep at the point where the shared exports folder exists and this
/// export has no tracking file yet: the folder must stay.
#[test]
fn a_sweep_never_removes_the_exports_folder_from_a_starting_export() {
    let (home, source) = setup("folder");
    let parent = tempdir("folder-out");
    let fired = Rc::new(Cell::new(0));
    let (hook_home, hook_fired) = (home.clone(), Rc::clone(&fired));
    let hook = on_export_race(move |point| {
        if point == ExportRace::FolderReady {
            sweep_export_staging(&hook_home, "s");
            hook_fired.set(hook_fired.get() + 1);
        }
    });
    let first = export_to(&home, &parent.join("a"));
    drop(hook);
    assert_eq!(fired.get(), 1, "the race point was not reached");
    first.unwrap_or_else(|e| panic!("export a: {e}"));
    export_to(&home, &parent.join("b")).unwrap_or_else(|e| panic!("export b: {e}"));
    assert_exported(&home, &parent, &["a", "b"]);
    for dir in [home, source, parent] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Two exports into one parent, the second on another thread, while a
/// sweep runs between the first export creating its `.tmp-<id>` tracking
/// file and locking it: both exports succeed.
#[test]
fn two_exports_and_a_sweep_racing_on_one_parent_both_succeed() {
    let (home, source) = setup("tmp");
    let parent = tempdir("tmp-out");
    let fired = Rc::new(Cell::new(0));
    let (hook_home, hook_fired) = (home.clone(), Rc::clone(&fired));
    let hook = on_export_race(move |point| {
        if point == ExportRace::TmpCreated {
            sweep_export_staging(&hook_home, "s");
            hook_fired.set(hook_fired.get() + 1);
        }
    });
    let (other_home, other_dest) = (home.clone(), parent.join("b"));
    let other = std::thread::spawn(move || export_to(&other_home, &other_dest));
    let first = export_to(&home, &parent.join("a"));
    drop(hook);
    let second = other.join().expect("the second export's thread");
    assert_eq!(fired.get(), 1, "the race point was not reached");
    first.unwrap_or_else(|e| panic!("export a: {e}"));
    second.unwrap_or_else(|e| panic!("export b: {e}"));
    assert_exported(&home, &parent, &["a", "b"]);
    for dir in [home, source, parent] {
        let _ = std::fs::remove_dir_all(dir);
    }
}
