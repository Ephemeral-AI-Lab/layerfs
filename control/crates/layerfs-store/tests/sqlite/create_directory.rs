//! `store.create`'s directory (#570 P1): `make_empty` hands back whether this
//! call's own `mkdir` made `store/<name>`, and only that ownership may reclaim
//! the directory when nothing was published. The guard refuses tmpfs by
//! filesystem, after the `mkdir` succeeded, so it shows both sides; a `mkdir`
//! that fails on a taken name claims nothing and removes nothing.
use layerfs_home::disk::paths;
use layerfs_home::names::StoreName;
use std::path::{Path, PathBuf};

fn scratch(parent: &Path, label: &str) -> Option<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let directory = parent.join(format!(
        "layerfs-create-{label}-{}-{unique}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&directory);
    match std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)
    {
        Ok(()) => Some(directory),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => None,
        Err(error) => panic!("create scratch directory: {error:?}"),
    }
}

/// A `mkdir` that fails removes nothing: the Store's directory name is taken
/// already, by a dangling symbolic link here — `Path::exists` looks through
/// the link and sees nothing, so `make_empty` reaches its own `mkdir`, which
/// returns `AlreadyExists` and so claims no directory. The link, its target
/// and its surroundings stay as they were, and no Store is created.
#[cfg(unix)]
#[test]
fn a_mkdir_failure_removes_nothing() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let Some(home) = scratch(&std::env::temp_dir(), "taken-name") else {
        return;
    };
    layerfs_home::disk::layout::create(&home).unwrap();
    let name = StoreName::parse("taken").unwrap();
    let directory = paths::store_dir(&home, &name);
    let absent_target = home.join("link-target");
    std::fs::create_dir(home.join("store")).unwrap();
    std::os::unix::fs::symlink(&absent_target, &directory).unwrap();
    let refusal = layerfs_store::backend::sqlite::create::create(&home, &name, None).unwrap_err();
    assert_eq!(refusal.code, "Failed", "{}", refusal.message);
    assert!(
        refusal.message.contains("File exists"),
        "{}",
        refusal.message
    );
    let link = std::fs::symlink_metadata(&directory).unwrap();
    assert!(link.file_type().is_symlink(), "the taken name stays");
    assert_eq!(std::fs::read_link(&directory).unwrap(), absent_target);
    assert!(
        std::fs::symlink_metadata(&absent_target).is_err(),
        "the call creates no directory of its own"
    );
    std::fs::remove_dir_all(&home).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn a_refused_create_removes_only_the_directory_this_call_made() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    use std::os::unix::fs::DirBuilderExt;
    // a home on tmpfs: `make_empty`'s own `0700` mkdir succeeds and the kernel
    // guard then refuses the filesystem
    let Some(home) = scratch(Path::new("/dev/shm"), "tmpfs-home") else {
        eprintln!("NOT_RUN: /dev/shm is not writable for this test");
        return;
    };
    layerfs_home::disk::layout::create(&home).unwrap();
    let name = StoreName::parse("tmp").unwrap();
    let refusal = layerfs_store::backend::sqlite::create::create(&home, &name, None).unwrap_err();
    assert_eq!(refusal.code, "Unsupported", "{}", refusal.message);
    assert!(
        refusal.message.contains("ext4, xfs or btrfs"),
        "{}",
        refusal.message
    );
    let directory = paths::store_dir(&home, &name);
    assert!(
        !directory.exists(),
        "the empty directory this call made is reclaimed"
    );
    assert!(
        paths::store_dir(&home, &name).parent().unwrap().is_dir(),
        "store/ itself stays"
    );

    // a directory this call did not make, and what it holds, stay
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&directory)
        .unwrap();
    let marker = directory.join("another callers file");
    std::fs::write(&marker, b"another caller's file").unwrap();
    let refusal = layerfs_store::backend::sqlite::create::create(&home, &name, None).unwrap_err();
    assert_eq!(refusal.code, "Unsupported", "{}", refusal.message);
    assert!(directory.is_dir(), "the other caller's directory stays");
    assert_eq!(std::fs::read(&marker).unwrap(), b"another caller's file");
    std::fs::remove_dir_all(home).unwrap();
}

/// A Store folder with no record that holds project records refuses
/// `store.create` with `Exists` and names what the folder holds, never a
/// cause it did not find (layerfs-project#373 N1): here a Store partly
/// removed, its record gone first, and no restore folder anywhere in the
/// home. Nothing is made or deleted.
#[test]
fn a_folder_left_without_its_record_is_named_for_what_it_holds() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let Some(home) = scratch(&std::env::temp_dir(), "left") else {
        return;
    };
    layerfs_home::disk::layout::create(&home).unwrap();
    let name = StoreName::parse("left").unwrap();
    let project = paths::project_record(&home, &name, "p");
    std::fs::create_dir_all(project.parent().unwrap()).unwrap();
    std::fs::write(&project, br#"{"name":"p"}"#).unwrap();
    let folder = paths::store_dir(&home, &name).display().to_string();
    let refusal = layerfs_store::backend::sqlite::create::create(&home, &name, None).unwrap_err();
    assert_eq!(refusal.code, "Exists", "{}", refusal.message);
    assert!(refusal.message.contains(&folder), "{}", refusal.message);
    assert!(
        refusal.message.contains("1 project record (p)"),
        "{}",
        refusal.message
    );
    assert!(!refusal.message.contains("restore"), "{}", refusal.message);
    // a Store file left beside them is named too
    std::fs::write(paths::store_file(&home, &name), b"").unwrap();
    let refusal = layerfs_store::backend::sqlite::create::create(&home, &name, None).unwrap_err();
    assert_eq!(refusal.code, "Exists", "{}", refusal.message);
    assert!(
        refusal.message.contains("a Store file, store.sqlite"),
        "{}",
        refusal.message
    );
    assert!(!refusal.message.contains("restore"), "{}", refusal.message);
    assert!(project.exists(), "the project record was deleted");
    assert!(!paths::store_record(&home, &name).exists());
    std::fs::remove_dir_all(home).unwrap();
}
