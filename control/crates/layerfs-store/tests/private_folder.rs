//! A Store service's private folder (its overlay template and merge spill),
//! in `TMPDIR` or the home's `tmp/`: each live one is locked by its process,
//! and the next process that makes one in the same folder removes those
//! whose process was killed, never a live one (in any PID namespace: the
//! lock, not the pid, decides).
// Exercises Unix private mode and process ownership checks.
#![cfg(unix)]
use layerfs_store::admin::open::args::OpenArgs;
use layerfs_store::admin::open::service::{overlay_directory, private_in};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// Set in a child: the folder it makes its private folder in.
const CHILD: &str = "LAYERFS_PRIVATE_FOLDER_CHILD";

/// Set in a child too: it makes its folder as a Store open does
/// ([`overlay_directory`]), its `TMPDIR` being that folder.
const VIA_OPEN: &str = "LAYERFS_PRIVATE_FOLDER_VIA_OPEN";

/// With [`VIA_OPEN`]: the home that open names (else a missing `no-home`).
const HOME: &str = "LAYERFS_PRIVATE_FOLDER_HOME";

/// In a child only: makes a private folder in the named parent, prints it,
/// and holds it until killed.
#[test]
fn private_child() {
    let Some(parent) = std::env::var_os(CHILD) else {
        return;
    };
    let private = if std::env::var_os(VIA_OPEN).is_some() {
        let home = std::env::var_os(HOME)
            .map(PathBuf::from)
            .unwrap_or_else(|| Path::new(&parent).join("no-home"));
        overlay_directory(&OpenArgs::in_root(&home, "shop", None)).unwrap()
    } else {
        private_in(Path::new(&parent)).unwrap()
    };
    println!("PRIVATE {}", private.directory.display());
    std::io::Write::flush(&mut std::io::stdout()).unwrap();
    loop {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
}

/// A child holding a private folder in `parent`, and that folder; with
/// `via_open`, made as a Store open makes it, `parent` being its `TMPDIR`.
fn child(parent: &Path, via_open: bool) -> (Child, PathBuf) {
    let mut command = Command::new(std::env::current_exe().unwrap());
    if via_open {
        command.env(VIA_OPEN, "1").env("TMPDIR", parent);
    }
    spawn(command, parent)
}

/// A child holding the private folder a Store open of `home` makes, its
/// `TMPDIR` being `tmpdir`, and that folder.
fn open_child(tmpdir: &Path, home: &Path) -> (Child, PathBuf) {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .env(VIA_OPEN, "1")
        .env("TMPDIR", tmpdir)
        .env(HOME, home);
    spawn(command, tmpdir)
}

fn spawn(mut command: Command, parent: &Path) -> (Child, PathBuf) {
    command.args([
        "--exact",
        "private_child",
        "--nocapture",
        "--test-threads",
        "1",
    ]);
    let mut child = command
        .env(CHILD, parent)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let folder = loop {
        let line = lines.next().expect("the child names its folder").unwrap();
        // the harness's "test private_child ... " may start the line
        if let Some((_, folder)) = line.split_once("PRIVATE ") {
            break PathBuf::from(folder);
        }
    };
    (child, folder)
}

fn kill(mut child: Child) {
    child.kill().unwrap();
    child.wait().unwrap();
}

/// A new, empty parent of this test, private to this user (`mode`), on a
/// local disk: in the system's temporary directory when that is on one,
/// else in this target's temporary directory. Neither on a local disk fails
/// the test rather than skip it.
fn fresh_parent(name: &str, mode: u32) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let root = [
        std::env::temp_dir(),
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")),
    ]
    .into_iter()
    .find(|root| layerfs_persistence::local_filesystem(root).is_ok())
    .expect("the system's or the target's temporary directory is on a local disk");
    let parent = root.join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&parent);
    std::fs::create_dir_all(&parent).unwrap();
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(mode)).unwrap();
    parent
}

#[test]
fn a_killed_process_folder_is_removed_by_the_next_and_a_live_one_kept() {
    let parent = fresh_parent("layerfs-private", 0o700);
    let (first, killed) = child(&parent, false);
    std::fs::write(killed.join("overlay.sqlite"), b"template").unwrap();
    kill(first);
    assert!(killed.is_dir(), "a kill leaves the folder");

    // The next process sweeps the killed one's folder as it makes its own.
    let (second, live) = child(&parent, false);
    assert!(
        !killed.exists(),
        "the next process removes a killed one's folder"
    );
    assert!(live.is_dir());

    // A sweep while that process lives keeps its folder; so does one by
    // this process of its own folder that it still holds.
    let mine = private_in(&parent).unwrap();
    assert!(live.is_dir(), "a live process's folder is kept");
    let again = private_in(&parent).unwrap();
    assert!(mine.directory.is_dir() && again.directory.is_dir());
    kill(second);
    drop(again);
    let last = private_in(&parent).unwrap();
    assert!(!live.exists(), "killed: swept");
    assert!(mine.directory.is_dir(), "still held: kept");
    let names: Vec<_> = std::fs::read_dir(&parent).unwrap().flatten().collect();
    assert_eq!(names.len(), 2, "{names:?}");
    drop((mine, last));
    std::fs::remove_dir_all(&parent).unwrap();
}

/// A Store open whose `TMPDIR` is on a local disk makes its folder there, and
/// the next open removes a killed process's folder there as in the home's
/// `tmp/`, keeping a live one's, and an older build's folder, which is never
/// locked though its process may live.
#[test]
fn a_killed_process_folder_in_tmpdir_is_removed_by_the_next_open() {
    let parent = fresh_parent("layerfs-private-tmpdir", 0o700);
    let older = parent.join(format!(
        "layerfs-store-{}-0123456789abcdef01234567",
        std::process::id()
    ));
    std::fs::create_dir(&older).unwrap();
    std::fs::write(older.join("overlay.sqlite"), b"an older build's template").unwrap();
    let (first, killed) = child(&parent, true);
    assert_eq!(killed.parent(), Some(parent.as_path()), "made in TMPDIR");
    kill(first);
    assert!(killed.is_dir(), "a kill leaves the folder");

    let (second, live) = child(&parent, true);
    assert!(
        !killed.exists(),
        "the next open removes a killed one's folder"
    );
    let (third, other) = child(&parent, true);
    assert!(live.is_dir(), "a live process's folder is kept");
    assert!(other.is_dir());
    assert!(
        older.join("overlay.sqlite").is_file(),
        "an older build's folder is kept"
    );
    kill(second);
    kill(third);
    std::fs::remove_dir_all(&parent).unwrap();
}

/// A sweep runs only where no other user can rename the folder's entries: a
/// parent private to this user, or a sticky one; in one any user may write
/// and that is not sticky, a dead folder is left.
#[test]
fn a_sweep_runs_only_where_no_other_user_can_rename() {
    use std::os::unix::fs::PermissionsExt;
    let parent = fresh_parent("layerfs-private-modes", 0o700);
    assert!(layerfs_persistence::one_kernel(&parent), "a local disk is");
    let dead = parent.join("layerfs-store-v2-1-000000000000000000000000");
    for (mode, swept) in [(0o700, true), (0o777, false), (0o1777, true)] {
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(mode)).unwrap();
        std::fs::create_dir_all(&dead).unwrap();
        let made = private_in(&parent).unwrap();
        assert_eq!(!dead.exists(), swept, "mode {mode:o}");
        drop(made);
    }
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::remove_dir_all(&parent).unwrap();
}

/// What a sweep in a parent it trusts removes, and what it keeps: a dead
/// folder goes; a live holder's folder, a link named like a private folder
/// with the folder it points to and its file, and a file named like one stay.
#[test]
fn a_sweep_keeps_live_folders_links_and_files() {
    let parent = fresh_parent("layerfs-private-kept", 0o700);
    let target = fresh_parent("layerfs-private-target", 0o700);
    std::fs::write(target.join("data"), b"protected").unwrap();
    let link = parent.join("layerfs-store-v2-1-111111111111111111111111");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let file = parent.join("layerfs-store-v2-1-222222222222222222222222");
    std::fs::write(&file, b"a file").unwrap();
    let (holder, live) = child(&parent, false);
    let dead = parent.join("layerfs-store-v2-1-000000000000000000000000");
    std::fs::create_dir(&dead).unwrap();
    let made = private_in(&parent).unwrap();
    assert!(!dead.exists(), "the sweep ran: a dead folder is removed");
    assert!(live.is_dir(), "a live holder's folder is kept");
    let linked = std::fs::symlink_metadata(&link).unwrap();
    assert!(linked.file_type().is_symlink(), "the link is kept");
    assert_eq!(
        std::fs::read(target.join("data")).unwrap(),
        b"protected",
        "the folder it points to keeps its file"
    );
    assert_eq!(std::fs::read(&file).unwrap(), b"a file", "a file is kept");
    kill(holder);
    drop(made);
    std::fs::remove_dir_all(&parent).unwrap();
    std::fs::remove_dir_all(&target).unwrap();
}

/// A sweep never opens a folder still under its pending name: one a process
/// left between its creation and its rename stays with its contents, while
/// a dead `layerfs-store-v2-*` folder in the same sweep goes.
#[test]
fn a_sweep_keeps_a_pending_folder() {
    let parent = fresh_parent("layerfs-private-pending", 0o700);
    let pending = parent.join(".layerfs-store-pending-1-333333333333333333333333");
    std::fs::create_dir(&pending).unwrap();
    std::fs::write(pending.join("data"), b"pending").unwrap();
    let dead = parent.join("layerfs-store-v2-1-000000000000000000000000");
    std::fs::create_dir(&dead).unwrap();
    let made = private_in(&parent).unwrap();
    assert!(!dead.exists(), "the sweep ran: a dead folder is removed");
    assert_eq!(
        std::fs::read(pending.join("data")).unwrap(),
        b"pending",
        "a pending folder is kept with its file"
    );
    drop(made);
    std::fs::remove_dir_all(&parent).unwrap();
}

/// A Store open whose `TMPDIR` is a tmpfs makes its folder in the home's
/// `tmp/` (0700) when the home is one of this build's, and in that `TMPDIR`
/// when the folder named as its home is not a home, making no `tmp/` there.
///
/// It needs a tmpfs to be `TMPDIR`: on a system whose `/proc/mounts` lists
/// no tmpfs at `/dev/shm` (macOS has no `/proc/mounts`, and the Store tells
/// tmpfs by name on Linux only) it prints NOT RUN and passes.
#[test]
fn a_tmpfs_tmpdir_puts_the_folder_in_an_initialized_home_only() {
    use std::os::unix::fs::PermissionsExt;
    let shm = Path::new("/dev/shm");
    if !shm_is_tmpfs() {
        eprintln!("NOT RUN: /proc/mounts lists no tmpfs at /dev/shm to be TMPDIR");
        return;
    }
    assert!(
        layerfs_persistence::local_filesystem(shm).is_err(),
        "a tmpfs is not a local disk"
    );
    let tmpdir = shm.join(format!("layerfs-private-shm-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmpdir);
    std::fs::create_dir(&tmpdir).unwrap();
    let base = fresh_parent("layerfs-private-homes", 0o700);
    let bare = base.join("not-a-home");
    std::fs::create_dir(&bare).unwrap();
    std::fs::write(bare.join("notes.txt"), b"not a home").unwrap();
    let (first, folder) = open_child(&tmpdir, &bare);
    assert_eq!(
        folder.parent(),
        Some(tmpdir.as_path()),
        "not a home: TMPDIR"
    );
    assert!(
        !bare.join("tmp").exists(),
        "no tmp/ in a folder that is not a home"
    );

    let home = base.join("home");
    std::fs::create_dir(&home).unwrap();
    layerfs_home::disk::layout::ensure(&home).unwrap();
    let (second, folder) = open_child(&tmpdir, &home);
    let tmp = home.join("tmp");
    assert_eq!(folder.parent(), Some(tmp.as_path()), "a home: its tmp/");
    let mode = std::fs::metadata(&tmp).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700, "{mode:o}");
    kill(first);
    kill(second);
    std::fs::remove_dir_all(&tmpdir).unwrap();
    std::fs::remove_dir_all(&base).unwrap();
}

/// Whether `/proc/mounts` lists a tmpfs mounted at `/dev/shm`.
fn shm_is_tmpfs() -> bool {
    std::fs::read_to_string("/proc/mounts").is_ok_and(|mounts| {
        mounts.lines().any(|line| {
            let mut fields = line.split_whitespace().skip(1);
            fields.next() == Some("/dev/shm") && fields.next() == Some("tmpfs")
        })
    })
}

/// Concurrent opens in one parent each keep their folder: none sweeps a
/// folder another is still making, since a folder is locked before it takes
/// the name a sweep reads.
#[test]
fn concurrent_opens_in_one_parent_each_keep_their_folder() {
    const THREADS: usize = 8;
    const ROUNDS: usize = 25;
    let parent = fresh_parent("layerfs-private-concurrent", 0o700);
    let start = std::sync::Barrier::new(THREADS);
    let made: Vec<_> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..THREADS)
            .map(|_| {
                scope.spawn(|| {
                    start.wait();
                    (0..ROUNDS).map(|_| private_in(&parent)).collect::<Vec<_>>()
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().unwrap())
            .collect()
    });
    let made: Vec<_> = made
        .into_iter()
        .map(|private| private.expect("every concurrent open makes its folder"))
        .collect();
    for private in &made {
        assert!(
            private.directory.is_dir(),
            "{}",
            private.directory.display()
        );
    }
    let mut names: Vec<_> = std::fs::read_dir(&parent)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names.len(), THREADS * ROUNDS, "{names:?}");
    assert!(
        names
            .iter()
            .all(|name| name.starts_with("layerfs-store-v2-")),
        "no pending folder is left: {names:?}"
    );
    drop(made);
    std::fs::remove_dir_all(&parent).unwrap();
}
