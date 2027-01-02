//! `project.export`: exports a project's committed Branch snapshot from its
//! Store to a local folder on the caller's host (#53).
//!
//! Covers:
//! 1. Tree fidelity across nested directories, empty directories, `.git/`,
//!    ignored files, binary files, Unicode filenames, multi-chunk (> 8 MiB)
//!    regular files, symlinks, executable modes (`0o755`), read-only
//!    directories (`0o555`) and nanosecond mtimes;
//! 2. Branch selection (`main` default vs explicit Branch) and pinned snapshot
//!    isolation during concurrent `file.write` / `branch.publish`;
//! 3. Worker-backed SQLite streaming (`Executor::Worker`), offline worker
//!    `Unavailable` refusal without creating local directories, and mid-stream
//!    failure cleanup of `.layerfs-export-*` staging folders (including
//!    `0o555` subdirectories);
//! 4. Pre-effect destination checks (`InvalidInput` for relative, `/`, `..`,
//!    or inside the Store home; `NotFound` for missing parent; `Exists` for
//!    existing file/symlink; `NotEmpty` for non-empty directory; allowed
//!    export into an existing empty directory) and live `prepare` / `export` /
//!    `finalize` progress;
//! 5. Symlink names that share one inode (hard-linked aliases after #580) and
//!    names that only share a target: each name is its own exported entry with
//!    the original target and its own `symlinks` count, an absolute target
//!    outside the tree is never followed, and no hard-link identity is asserted
//!    because the contract promises none;
//! 6. A schema version 1 SQLite Store (before #91) is refused at the Store
//!    open: no `prepare` event, no staging directory, an existing empty
//!    destination and the source Store left untouched.
use layerfs_api::home::{self, paths, read_record, write_record};
use layerfs_api::worker;
use layerfs_protocol::sdk::SdkValue;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lfs-exp-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn private_home(tag: &str) -> PathBuf {
    let home = tempdir(tag);
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    home::open(&home).unwrap();
    home
}

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

fn call_with_events(
    home: &Path,
    name: &str,
    args: &[(&str, SdkValue)],
    events: &mut dyn FnMut(SdkValue),
) -> Result<SdkValue, (String, String)> {
    let mut args: Vec<(String, SdkValue)> = args
        .iter()
        .map(|(n, v)| ((*n).to_owned(), v.clone()))
        .collect();
    // an export's counts beyond `file_count` and `size` are its long form's
    if name == "project.export" {
        args.push(("detail".to_owned(), SdkValue::Bool(true)));
    }
    let args = SdkValue::Map(args);
    layerfs_api::call(Some(crate::root::root_of(home)), name, args, events)
        .map_err(|r| (r.code, r.message))
}

fn call(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> Result<SdkValue, (String, String)> {
    call_with_events(home, name, args, &mut |_| {})
}

fn ok(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> SdkValue {
    call(home, name, args).unwrap_or_else(|e| panic!("{name}: {e:?}"))
}

fn big_bytes() -> Vec<u8> {
    (0..(9u32 << 20) + 321)
        .map(|i| (i.wrapping_mul(37) % 251) as u8)
        .collect()
}

/// Sets only an entry's modification time, without following a symlink.
fn set_mtime(p: &Path, sec: i64, nsec: i64) {
    use nix::sys::stat::{utimensat, UtimensatFlags};
    use nix::sys::time::TimeSpec;
    let ts = TimeSpec::new(sec, nsec as _);
    utimensat(
        nix::fcntl::AT_FDCWD,
        p,
        &TimeSpec::UTIME_OMIT,
        &ts,
        UtimensatFlags::NoFollowSymlink,
    )
    .unwrap();
}

/// Builds a rich source folder and sets deterministic permissions and
/// nanosecond modification times on every entry, root last.
fn populate_sample(folder: &Path) -> Vec<u8> {
    std::fs::create_dir_all(folder.join("src/nested")).unwrap();
    std::fs::create_dir_all(folder.join("empty_dir")).unwrap();
    std::fs::create_dir_all(folder.join(".git/objects")).unwrap();
    std::fs::write(folder.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(folder.join(".gitignore"), "*.log\nbuild/\n").unwrap();
    std::fs::write(folder.join("debug.log"), "ignored but in LayerFS\n").unwrap();
    std::fs::write(folder.join("README.md"), "# Sample\n").unwrap();
    std::fs::write(folder.join("zero.txt"), b"").unwrap();
    std::fs::write(
        folder.join("src/nested/数据-🚀.bin"),
        [0x00, 0xff, 0x7f, 0x80],
    )
    .unwrap();
    std::os::unix::fs::symlink("src/nested/数据-🚀.bin", folder.join("link_to_bin")).unwrap();
    std::os::unix::fs::symlink("../nonexistent_target", folder.join("src/dangling_link")).unwrap();
    std::fs::write(folder.join("run.sh"), "#!/bin/sh\necho ok\n").unwrap();
    std::fs::set_permissions(
        folder.join("run.sh"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();

    let big = big_bytes();
    std::fs::write(folder.join("src/big.bin"), &big).unwrap();

    std::fs::create_dir_all(folder.join("readonly/sub")).unwrap();
    std::fs::write(folder.join("readonly/sub/locked.txt"), "locked content\n").unwrap();

    // Set explicit nanosecond mtimes before closing readonly/sub
    set_mtime(&folder.join("README.md"), 1_700_000_100, 111_222_333);
    set_mtime(&folder.join("run.sh"), 1_700_000_200, 444_555_666);
    set_mtime(&folder.join("link_to_bin"), 1_700_000_300, 777_888_999);
    set_mtime(
        &folder.join("readonly/sub/locked.txt"),
        1_700_000_400,
        123_000_456,
    );
    std::fs::set_permissions(
        folder.join("readonly/sub"),
        std::fs::Permissions::from_mode(0o555),
    )
    .unwrap();
    set_mtime(&folder.join("readonly/sub"), 1_700_000_500, 654_321_000);
    set_mtime(folder, 1_700_000_600, 987_654_321);
    big
}

fn unlock_readonly(root: &Path) {
    let sub = root.join("readonly/sub");
    if sub.exists() {
        let _ = std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755));
    }
}

/// Verifies that `source` and `exported` have identical entry types,
/// permissions (except symlinks), nanosecond mtimes, symlink targets and
/// regular file bytes.
fn assert_same_tree(source: &Path, exported: &Path) {
    let (a, b) = (
        std::fs::symlink_metadata(source).unwrap(),
        std::fs::symlink_metadata(exported).unwrap(),
    );
    let shown = source.display();
    assert_eq!(a.file_type(), b.file_type(), "{shown}");
    assert_eq!(
        (a.mtime(), a.mtime_nsec()),
        (b.mtime(), b.mtime_nsec()),
        "mtime mismatch at {shown}"
    );
    if a.file_type().is_symlink() {
        assert_eq!(
            std::fs::read_link(source).unwrap(),
            std::fs::read_link(exported).unwrap(),
            "symlink target mismatch at {shown}"
        );
        return;
    }
    assert_eq!(
        a.mode() & 0o7777,
        b.mode() & 0o7777,
        "mode mismatch at {shown}"
    );
    if a.is_file() {
        assert_eq!(a.len(), b.len(), "size mismatch at {shown}");
        assert!(
            std::fs::read(source).unwrap() == std::fs::read(exported).unwrap(),
            "content mismatch at {shown}"
        );
        return;
    }
    let children = |dir: &Path| {
        let mut v: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        v.sort();
        v
    };
    let names = children(source);
    assert_eq!(names, children(exported), "entries mismatch at {shown}");
    for name in names {
        assert_same_tree(&source.join(&name), &exported.join(&name));
    }
}

#[test]
fn export_fidelity_progress_and_empty_destination_on_local_sqlite() {
    let home = private_home("local-home");
    ok(&home, "store.create", &[("name", t("shop"))]);
    let source = tempdir("source");
    let big = populate_sample(&source);

    ok(
        &home,
        "project.init",
        &[
            ("project", t("shop/app")),
            ("folder", t(&source.display().to_string())),
        ],
    );

    let out_parent = tempdir("out-parent");
    let dest = out_parent.join("exported");
    let mut events = Vec::new();
    let res = call_with_events(
        &home,
        "project.export",
        &[
            ("project", t("shop/app")),
            ("destination", t(&dest.display().to_string())),
        ],
        &mut |ev| events.push(ev),
    )
    .unwrap();

    assert_eq!(res.get_text("commit").unwrap_or("").len(), 66);
    assert_eq!(res.get_text("root").unwrap_or("").len(), 64);
    assert_eq!(res.get_int("file_count"), Some(9));
    assert_eq!(res.get_int("dir_count"), Some(7));
    assert_eq!(res.get_int("symlink_count"), Some(2));
    assert!(res.get_int("size").unwrap() > big.len() as i64);

    assert_same_tree(&source, &dest);

    // Check progress events: prepare -> export (monotonic, >= 2 events for > 9 MiB) -> finalize
    let phases: Vec<String> = events
        .iter()
        .map(|e| {
            let p = e.get("progress").expect("progress event");
            // H1: a tree with no hard link or hidden path: exact throughout
            assert_eq!(p.get_int("total"), res.get_int("size"), "{e:?}");
            p.get_text("phase").unwrap().to_owned()
        })
        .collect();
    assert_eq!(phases.first().map(String::as_str), Some("prepare"));
    assert_eq!(phases.last().map(String::as_str), Some("finalize"));
    // each event is the public shape and nothing else: `{ phase, done, total }`
    for event in &events {
        let SdkValue::Map(fields) = event.get("progress").unwrap() else {
            panic!("{event:?}")
        };
        let keys: Vec<&str> = fields.iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!(keys, ["phase", "done", "total"], "{event:?}");
    }
    let prepare_prog = events.first().and_then(|e| e.get("progress")).unwrap();
    assert_eq!(prepare_prog.get("done"), Some(&SdkValue::Null));

    let export_events: Vec<&SdkValue> = events
        .iter()
        .filter_map(|e| e.get("progress"))
        .filter(|p| p.get_text("phase") == Some("export"))
        .collect();
    assert!(
        export_events.len() >= 2,
        "expected multiple export progress updates for >9 MiB tree: {export_events:?}"
    );
    let mut prev = 0i64;
    for p in &export_events {
        let cur = p.get_int("done").unwrap();
        assert!(cur >= prev, "non-monotonic progress: {prev} -> {cur}");
        prev = cur;
    }
    assert_eq!(prev, res.get_int("size").unwrap());

    let finalize_prog = events.last().and_then(|e| e.get("progress")).unwrap();
    assert_eq!(finalize_prog.get_int("done"), res.get_int("size"));

    // Exporting into an already existing empty directory succeeds too
    let empty_dest = out_parent.join("preexisting-empty");
    std::fs::create_dir(&empty_dest).unwrap();
    let res2 = ok(
        &home,
        "project.export",
        &[
            ("project", t("shop/app")),
            ("destination", t(&empty_dest.display().to_string())),
        ],
    );
    assert_eq!(res2.get_int("file_count"), Some(9));
    assert_same_tree(&source, &empty_dest);

    unlock_readonly(&source);
    unlock_readonly(&dest);
    unlock_readonly(&empty_dest);
    for d in [home, source, out_parent] {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// Several names may bind one symlink inode inside a Workspace (#580); export
/// walks directory bindings, so each name becomes its own destination entry
/// with the original target and its own `symlinks` count. Two names that only
/// share a target string (and so a canonical symlink content root) must not be
/// collapsed into one entry either. The contract promises no hard-link
/// identity on the caller's filesystem, so identity is deliberately not
/// asserted: `rel_a` and `rel_alias` are one inode in the source and are not
/// required to be one inode in the destination.
#[test]
fn symlink_aliases_keep_targets_and_never_follow_outside_staging() {
    let outside = tempdir("sym-outside");
    std::fs::write(outside.join("keep.txt"), "keep it\n").unwrap();

    let source = tempdir("sym-src");
    std::fs::write(source.join("target.txt"), "target\n").unwrap();
    std::os::unix::fs::symlink("target.txt", source.join("rel_a")).unwrap();
    // A second name for the same symlink inode: `linkat` without
    // `AT_SYMLINK_FOLLOW` links the symlink itself on both Linux and macOS.
    nix::unistd::linkat(
        nix::fcntl::AT_FDCWD,
        &source.join("rel_a"),
        nix::fcntl::AT_FDCWD,
        &source.join("rel_alias"),
        nix::fcntl::AtFlags::empty(),
    )
    .unwrap();
    // A separate symlink inode with the same target.
    std::os::unix::fs::symlink("target.txt", source.join("rel_dup")).unwrap();
    // The fixture really is one symlink inode under two names, never a
    // followed link to `target.txt`.
    let shared = std::fs::symlink_metadata(source.join("rel_a")).unwrap();
    let alias = std::fs::symlink_metadata(source.join("rel_alias")).unwrap();
    assert_eq!(shared.ino(), alias.ino(), "fixture: one symlink inode");
    assert_eq!(shared.nlink(), 2, "fixture: two names for that inode");
    // An absolute target outside the tree: never followed into staging.
    std::os::unix::fs::symlink(outside.join("keep.txt"), source.join("rel_outside")).unwrap();
    // One mtime on the shared symlink inode; both exported names carry it.
    set_mtime(&source.join("rel_a"), 1_700_000_700, 246_813_579);
    set_mtime(&source, 1_700_000_800, 135_792_468);

    let home = private_home("sym-home");
    ok(&home, "store.create", &[("name", t("shop"))]);
    ok(
        &home,
        "project.init",
        &[
            ("project", t("shop/app")),
            ("folder", t(&source.display().to_string())),
        ],
    );

    let out_parent = tempdir("sym-out");
    let dest = out_parent.join("exported");
    let res = ok(
        &home,
        "project.export",
        &[
            ("project", t("shop/app")),
            ("destination", t(&dest.display().to_string())),
        ],
    );
    assert_eq!(res.get_int("file_count"), Some(1));
    assert_eq!(res.get_int("dir_count"), Some(0));
    assert_eq!(res.get_int("symlink_count"), Some(4));
    assert_eq!(res.get_int("size"), Some(7));

    for name in ["rel_a", "rel_alias", "rel_dup"] {
        let path = dest.join(name);
        assert!(
            std::fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink(),
            "{name} must stay a symlink"
        );
        assert_eq!(
            std::fs::read_link(&path).unwrap(),
            Path::new("target.txt"),
            "{name} must keep its original target"
        );
    }
    assert_eq!(
        std::fs::read_link(dest.join("rel_outside")).unwrap(),
        outside.join("keep.txt"),
        "an absolute target is preserved verbatim, never followed"
    );
    assert_eq!(
        std::fs::read_dir(&dest).unwrap().count(),
        5,
        "every name is its own entry: one file and four symlinks"
    );
    for name in ["rel_a", "rel_alias"] {
        let meta = std::fs::symlink_metadata(dest.join(name)).unwrap();
        assert_eq!(
            (meta.mtime(), meta.mtime_nsec()),
            (1_700_000_700, 246_813_579),
            "{name} keeps the shared symlink inode's mtime"
        );
    }

    assert_same_tree(&source, &dest);
    // Nothing was written through the absolute link, inside or outside staging.
    assert_eq!(
        std::fs::read_to_string(outside.join("keep.txt")).unwrap(),
        "keep it\n"
    );
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1);

    for d in [home, source, outside, out_parent] {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// Offset of the SQLite header's 4-byte big-endian `user_version` field.
const USER_VERSION_OFFSET: u64 = 60;

/// Reads a closed SQLite file's `user_version` from its header.
fn read_user_version(path: &Path) -> u32 {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).unwrap();
    let mut magic = [0u8; 16];
    file.read_exact(&mut magic).unwrap();
    assert!(magic.starts_with(b"SQLite format 3\0"), "{path:?}");
    file.seek(SeekFrom::Start(USER_VERSION_OFFSET)).unwrap();
    let mut bytes = [0u8; 4];
    file.read_exact(&mut bytes).unwrap();
    u32::from_be_bytes(bytes)
}

/// Rewrites a closed SQLite file's `user_version`, the field the Store open
/// reads to choose the schema. This crate has no `rusqlite` dev-dependency (it
/// could not be added without a lockfile change), so the test patches the
/// header field directly; the caller asserts the value it wrote back through
/// [`read_user_version`], and a Store the open did not recognise as version 1
/// would let the export succeed and fail this test.
fn write_user_version(path: &Path, version: u32) {
    use std::io::{Seek, SeekFrom, Write};
    let mut file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    file.seek(SeekFrom::Start(USER_VERSION_OFFSET)).unwrap();
    file.write_all(&version.to_be_bytes()).unwrap();
    file.sync_all().unwrap();
}

/// A schema version 1 SQLite Store (one row per inode value and binding hint,
/// before #91) is refused by the same Store open every export route uses. The
/// refusal therefore arrives before `prepare` and before any staging directory
/// exists: the caller's already-present empty destination stays as it was and
/// the source Store is not touched.
#[test]
fn schema_version_1_store_is_refused_before_prepare_and_keeps_destination() {
    let home = private_home("v1-home");
    ok(&home, "store.create", &[("name", t("shop"))]);
    let source = tempdir("v1-src");
    std::fs::write(source.join("a.txt"), "hello\n").unwrap();
    ok(
        &home,
        "project.init",
        &[
            ("project", t("shop/app")),
            ("folder", t(&source.display().to_string())),
        ],
    );

    // Rewrite the Store's own format version while this process holds no
    // callable handle on it: `project.init` releases the Store when it returns.
    let store_file = paths::store_file(&home, "shop");
    let current = read_user_version(&store_file);
    assert!(
        (96..=104).contains(&current),
        "expected a schema version 5 Store, read user_version {current}"
    );
    write_user_version(&store_file, 22);
    assert_eq!(read_user_version(&store_file), 22);
    let store_bytes = std::fs::metadata(&store_file).unwrap().len();

    // An existing empty destination is allowed in general, so it proves the
    // refusal came from the Store format rather than from the destination.
    let out_parent = tempdir("v1-out");
    let dest = out_parent.join("exported");
    std::fs::create_dir(&dest).unwrap();

    let mut events = Vec::new();
    let refusal = call_with_events(
        &home,
        "project.export",
        &[
            ("project", t("shop/app")),
            ("destination", t(&dest.display().to_string())),
        ],
        &mut |e| events.push(e),
    );
    let (code, message) = match refusal {
        Err(refusal) => refusal,
        Ok(_) => {
            panic!("fixture: the user_version rewrite did not reach the Store this call opened")
        }
    };
    assert_eq!(code, "Failed", "{message}");
    assert!(
        message.contains("schema version 1"),
        "refusal must name the Store format: {message}"
    );
    // #804 removed the offline conversion: the refusal names no tool
    assert!(
        !message.contains("store_blocks.py"),
        "refusal must name no conversion tool: {message}"
    );

    assert!(
        events.is_empty(),
        "no progress, so no `prepare`, before the Store opens: {events:?}"
    );
    assert!(dest.is_dir(), "the existing empty destination is preserved");
    assert_eq!(
        std::fs::read_dir(&dest).unwrap().count(),
        0,
        "nothing may be written into the existing destination"
    );
    let entries: Vec<_> = std::fs::read_dir(&out_parent)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        entries,
        vec!["exported"],
        "no staging directory was created"
    );

    assert_eq!(read_user_version(&store_file), 22, "source Store untouched");
    assert_eq!(std::fs::metadata(&store_file).unwrap().len(), store_bytes);

    for d in [home, source, out_parent] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn destination_and_argument_refusals_have_no_side_effects() {
    let home = private_home("neg-home");
    ok(&home, "store.create", &[("name", t("shop"))]);
    let source = tempdir("neg-src");
    std::fs::write(source.join("a.txt"), "hello\n").unwrap();
    ok(
        &home,
        "project.init",
        &[
            ("project", t("shop/app")),
            ("folder", t(&source.display().to_string())),
        ],
    );

    let area = tempdir("neg-area");

    // 1. Relative destination
    let (code, _) = call(
        &home,
        "project.export",
        &[
            ("project", t("shop/app")),
            ("destination", t("relative/out")),
        ],
    )
    .unwrap_err();
    assert_eq!(code, "InvalidInput");

    // 2. Root path `/` or path with `..`
    for bad in ["/", "/tmp/a/../b"] {
        let (code, _) = call(
            &home,
            "project.export",
            &[("project", t("shop/app")), ("destination", t(bad))],
        )
        .unwrap_err();
        assert_eq!(code, "InvalidInput", "{bad}");
    }

    // 3. Inside the Store home (neutral wording, no LAYERFS_ROOT)
    let in_home = home.join("exported");
    let (code, msg) = call(
        &home,
        "project.export",
        &[
            ("project", t("shop/app")),
            ("destination", t(&in_home.display().to_string())),
        ],
    )
    .unwrap_err();
    assert_eq!(code, "InvalidInput");
    assert!(msg.contains("inside the Store home"), "{msg}");
    assert!(!msg.contains("LAYERFS_ROOT"), "{msg}");
    assert!(!in_home.exists());

    // 4. Missing parent directory
    let missing_parent = area.join("no-such-parent/out");
    let (code, _) = call(
        &home,
        "project.export",
        &[
            ("project", t("shop/app")),
            ("destination", t(&missing_parent.display().to_string())),
        ],
    )
    .unwrap_err();
    assert_eq!(code, "NotFound");

    // 5. Existing regular file at destination
    let existing_file = area.join("file.txt");
    std::fs::write(&existing_file, "keep me\n").unwrap();
    let (code, _) = call(
        &home,
        "project.export",
        &[
            ("project", t("shop/app")),
            ("destination", t(&existing_file.display().to_string())),
        ],
    )
    .unwrap_err();
    assert_eq!(code, "Exists");
    assert_eq!(
        std::fs::read_to_string(&existing_file).unwrap(),
        "keep me\n"
    );

    // 6. Existing symlink to an empty directory at destination
    let real_empty = area.join("real-empty");
    std::fs::create_dir(&real_empty).unwrap();
    let link_dest = area.join("link-dest");
    std::os::unix::fs::symlink(&real_empty, &link_dest).unwrap();
    let (code, _) = call(
        &home,
        "project.export",
        &[
            ("project", t("shop/app")),
            ("destination", t(&link_dest.display().to_string())),
        ],
    )
    .unwrap_err();
    assert_eq!(code, "Exists");
    assert_eq!(std::fs::read_dir(&real_empty).unwrap().count(), 0);

    // 7. Existing non-empty directory at destination
    let non_empty = area.join("non-empty");
    std::fs::create_dir(&non_empty).unwrap();
    std::fs::write(non_empty.join("existing.txt"), "untouched\n").unwrap();
    let (code, _) = call(
        &home,
        "project.export",
        &[
            ("project", t("shop/app")),
            ("destination", t(&non_empty.display().to_string())),
        ],
    )
    .unwrap_err();
    assert_eq!(code, "InvalidInput");
    assert_eq!(
        std::fs::read_to_string(non_empty.join("existing.txt")).unwrap(),
        "untouched\n"
    );
    assert!(!non_empty.join("a.txt").exists());

    // 8. 66-hex Commit/Layer identity passed as `branch` is rejected as InvalidInput
    let fake_id = "01".repeat(33);
    let valid_dest = area.join("out");
    let (code, _) = call(
        &home,
        "project.export",
        &[
            ("project", t("shop/app")),
            ("destination", t(&valid_dest.display().to_string())),
            ("branch", t(&fake_id)),
        ],
    )
    .unwrap_err();
    assert_eq!(code, "InvalidInput");
    assert!(!valid_dest.exists());

    // 9. Non-existent branch is rejected as NoSuchBranch and creates no directory
    let (code, _) = call(
        &home,
        "project.export",
        &[
            ("project", t("shop/app")),
            ("destination", t(&valid_dest.display().to_string())),
            ("branch", t("missing")),
        ],
    )
    .unwrap_err();
    assert_eq!(code, "NotFound");
    assert!(!valid_dest.exists());

    // 10. Folder scope refuses `project.export` as out of scope
    let scoped = layerfs_api::Scope::parse(&SdkValue::map([
        ("project", t("shop/app")),
        ("folder", t("/sub")),
    ]))
    .unwrap();
    let scoped_err = layerfs_api::call_scoped(
        Some(crate::root::root_of(&home)),
        Some(&scoped),
        "project.export",
        SdkValue::map([
            ("project", t("shop/app")),
            ("destination", t(&valid_dest.display().to_string())),
        ]),
        &mut |_| {},
        layerfs_api::Client::Rust,
    )
    .unwrap_err();
    assert_eq!(scoped_err.code, "InvalidInput");
    assert!(
        scoped_err.message.contains("out of scope: project.export"),
        "{scoped_err:?}"
    );
    assert!(!valid_dest.exists());

    for d in [home, source, area] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn branch_selection_and_pinned_snapshot_under_concurrent_writes() {
    let home = private_home("pin-home");
    ok(&home, "store.create", &[("name", t("shop"))]);
    let source = tempdir("pin-src");
    std::fs::write(source.join("base.txt"), "v1\n").unwrap();
    ok(
        &home,
        "project.init",
        &[
            ("project", t("shop/app")),
            ("folder", t(&source.display().to_string())),
        ],
    );
    ok(
        &home,
        "branch.fork",
        &[
            ("project", t("shop/app")),
            ("name", t("feat")),
            ("from", t("main")),
        ],
    );
    ok(
        &home,
        "file.write",
        &[
            ("project", t("shop/app")),
            ("branch", t("feat")),
            ("path", t("/base.txt")),
            ("content", t("v2-on-feat\n")),
        ],
    );
    // Write a large file on `feat` so export takes multiple streaming steps
    let big = vec![b'x'; 5 << 20];
    ok(
        &home,
        "file.write",
        &[
            ("project", t("shop/app")),
            ("branch", t("feat")),
            ("path", t("/large.bin")),
            ("content", SdkValue::Bytes(big)),
        ],
    );

    let area = tempdir("pin-out");
    let main_out = area.join("main");
    let feat_out = area.join("feat");

    // Export default (`main`) vs explicit (`feat`)
    let main_res = ok(
        &home,
        "project.export",
        &[
            ("project", t("shop/app")),
            ("destination", t(&main_out.display().to_string())),
        ],
    );
    let main_head = ok(
        &home,
        "branch.get",
        &[("project", t("shop/app")), ("branch", t("main"))],
    );
    assert_eq!(main_res.get_text("commit"), main_head.get_text("commit"));
    assert_eq!(
        std::fs::read_to_string(main_out.join("base.txt")).unwrap(),
        "v1\n"
    );
    assert!(!main_out.join("large.bin").exists());

    // During `feat` export's first progress callback, mutate `feat` and publish
    // it to `main`; the in-flight export must still produce the pinned snapshot!
    let mut mutated_mid_export = false;
    let feat_res = call_with_events(
        &home,
        "project.export",
        &[
            ("project", t("shop/app")),
            ("destination", t(&feat_out.display().to_string())),
            ("branch", t("feat")),
        ],
        &mut |ev| {
            if !mutated_mid_export
                && ev.get("progress").and_then(|p| p.get_text("phase")) == Some("export")
            {
                mutated_mid_export = true;
                ok(
                    &home,
                    "file.write",
                    &[
                        ("project", t("shop/app")),
                        ("branch", t("feat")),
                        ("path", t("/base.txt")),
                        ("content", t("v3-mutated-during-export\n")),
                    ],
                );
                ok(
                    &home,
                    "file.write",
                    &[
                        ("project", t("shop/app")),
                        ("branch", t("feat")),
                        ("path", t("/intruder.txt")),
                        ("content", t("should not appear\n")),
                    ],
                );
            }
        },
    )
    .unwrap();
    assert!(mutated_mid_export);
    assert_ne!(feat_res.get_text("commit"), main_res.get_text("commit"));
    assert_eq!(
        std::fs::read_to_string(feat_out.join("base.txt")).unwrap(),
        "v2-on-feat\n"
    );
    assert!(!feat_out.join("intruder.txt").exists());

    for d in [home, source, area] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn warm_cargo_rebuilds_when_exporting_an_older_snapshot_for_build() {
    let home = private_home("cargo-home");
    let source = tempdir("cargo-src");
    let output = tempdir("cargo-out");
    let dest = output.join("src");
    let target = output.join("target");
    let project = "shop/app";
    let manifest = "[package]\nname = \"export-clock\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    let older = "fn main() { println!(\"older\"); }\n";
    let newer = "fn main() { println!(\"newer\"); }\n";
    std::fs::create_dir(source.join("src")).unwrap();
    std::fs::write(source.join("src/main.rs"), older).unwrap();
    std::fs::write(source.join("Cargo.toml"), manifest).unwrap();
    std::fs::write(
        source.join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"export-clock\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    set_mtime(&source.join("src/main.rs"), 123, 456);
    set_mtime(&source.join("Cargo.toml"), 789, 123);
    ok(&home, "store.create", &[("name", t("shop"))]);
    ok(
        &home,
        "project.init",
        &[
            ("project", t(project)),
            ("folder", t(source.to_str().unwrap())),
        ],
    );
    ok(
        &home,
        "branch.fork",
        &[("project", t(project)), ("name", t("current"))],
    );
    for (path, contents) in [
        ("/src/main.rs", newer),
        ("/Cargo.toml", "[temporary]\n"),
        ("/Cargo.toml", manifest),
    ] {
        ok(
            &home,
            "file.write",
            &[
                ("project", t(project)),
                ("branch", t("current")),
                ("path", t(path)),
                ("content", t(contents)),
            ],
        );
    }
    let export = |branch, build_against: Option<&str>| {
        let mut args = vec![
            ("project", t(project)),
            ("branch", t(branch)),
            ("destination", t(dest.to_str().unwrap())),
        ];
        args.extend(build_against.map(|id| ("build_against", t(id))));
        ok(&home, "project.export", &args)
    };
    let build = || {
        let result = std::process::Command::new(env!("CARGO"))
            .args([
                "build",
                "--locked",
                "--offline",
                "--quiet",
                "-j",
                "4",
                "--target-dir",
            ])
            .arg(&target)
            .current_dir(&dest)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let result = std::process::Command::new(target.join("debug/export-clock"))
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        String::from_utf8(result.stdout).unwrap()
    };
    let modified = |path: &Path| std::fs::metadata(path).unwrap().modified().unwrap();
    let manifest_path = dest.join("Cargo.toml");
    let source_path = dest.join("src/main.rs");
    let baseline = export("current", None);
    let baseline_id = baseline.get_text("commit").unwrap();
    assert_eq!(build(), "newer\n");
    let built = modified(&target.join("debug/export-clock"));
    let unchanged_time = modified(&manifest_path);
    std::fs::remove_dir_all(&dest).unwrap();

    let historical = export("main", None);
    let recorded_source = modified(&source_path);
    let recorded_manifest = modified(&manifest_path);
    assert!(recorded_source < built);
    assert_ne!(recorded_manifest, unchanged_time);
    assert_eq!(std::fs::read_to_string(&source_path).unwrap(), older);
    assert_eq!(
        build(),
        "newer\n",
        "faithful export reproduces the stale build"
    );
    std::fs::remove_dir_all(&dest).unwrap();

    let build_export = export("main", Some(baseline_id));
    assert_eq!(
        build_export, historical,
        "both calls identify the stored snapshot"
    );
    assert_eq!(std::fs::read_to_string(&source_path).unwrap(), older);
    assert_eq!(
        build(),
        "older\n",
        "Cargo must rebuild for the older source"
    );
    assert!(modified(&source_path) > built);
    assert_eq!(modified(&manifest_path), unchanged_time);
    std::fs::remove_dir_all(&dest).unwrap();

    assert_eq!(export("main", None), historical);
    assert_eq!(modified(&source_path), recorded_source);
    assert_eq!(modified(&manifest_path), recorded_manifest);
    for directory in [home, source, output] {
        std::fs::remove_dir_all(directory).unwrap();
    }
}

fn move_store_file(from: &Path, to: &Path, store: &str) {
    let source = paths::store_dir(from, store);
    let target = paths::store_dir(to, store);
    home::private_dir(&target).unwrap();
    for entry in std::fs::read_dir(&source).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("store.sqlite") {
            std::fs::rename(entry.path(), target.join(&name)).unwrap();
        }
    }
}

fn place_store(home: &Path, store: &str, machine: &str) {
    let record_path = paths::store_record(home, store);
    let record = read_record(&record_path).unwrap().unwrap();
    let record = home::with_field(record, "machine", t(machine));
    write_record(&record_path, &record).unwrap();
}

/// Stand-in proxy that drops the connection after forwarding `drop_after_events`
/// event frames for `project.export`.
fn drop_mid_export_proxy(listener: TcpListener, real: SocketAddr, drop_after_events: usize) {
    let seen = AtomicUsize::new(0);
    std::thread::spawn(move || {
        for client in listener.incoming().flatten() {
            let mut client = client;
            let Ok(Some(hello)) = worker::read_frame_within(&mut client, worker::MAX_HELLO) else {
                continue;
            };
            let mut upstream = TcpStream::connect(real).unwrap();
            worker::write_frame(&mut upstream, &hello).unwrap();
            let ready = worker::read_frame(&mut upstream).unwrap().unwrap();
            worker::write_frame(&mut client, &ready).unwrap();
            let Some(request) = worker::read_frame(&mut client).unwrap() else {
                continue;
            };
            let is_export = request.get_text("op") == Some("project.export");
            worker::write_frame(&mut upstream, &request).unwrap();
            while let Some(frame) = worker::read_frame(&mut upstream).unwrap() {
                let is_event = frame.get("event").is_some();
                worker::write_frame(&mut client, &frame).unwrap();
                if is_export
                    && is_event
                    && seen.fetch_add(1, Ordering::SeqCst) + 1 >= drop_after_events
                {
                    break;
                }
                if !is_event {
                    break;
                }
            }
        }
    });
}

#[test]
fn worker_sqlite_export_and_midstream_disconnect_cleanup() {
    let home = private_home("wk-home");
    let root = tempdir("wk-guest");
    write_record(
        &paths::machine_record(&home, "box"),
        &SdkValue::map([
            ("name", t("box")),
            ("platform", t("lima")),
            ("vm_name", t("layerfs-00000000-box")),
        ]),
    )
    .unwrap();

    ok(&home, "store.create", &[("name", t("shop"))]);
    let source = tempdir("wk-src");
    let _big = populate_sample(&source);
    let initialized = ok(
        &home,
        "project.init",
        &[
            ("project", t("shop/app")),
            ("folder", t(&source.display().to_string())),
        ],
    );
    // Ensure local Store handle is closed before moving file to worker root
    layerfs_api::close_idle(std::time::Duration::ZERO);
    move_store_file(&home, &root, "shop");
    place_store(&home, "shop", "box");

    let out_parent = tempdir("wk-out");
    let dest = out_parent.join("exported");

    // 1. Worker not running yet -> Unavailable, and no destination or staging directory left
    let (code, msg) = call(
        &home,
        "project.export",
        &[
            ("project", t("shop/app")),
            ("destination", t(&dest.display().to_string())),
        ],
    )
    .unwrap_err();
    assert_eq!(code, "Unavailable", "{msg}");
    assert!(!dest.exists());
    assert_eq!(std::fs::read_dir(&out_parent).unwrap().count(), 0);

    // 2. Start real worker and a proxy that drops mid-export after 2 event frames
    let real_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let real_addr = real_listener.local_addr().unwrap();
    let guest_root = root.clone();
    std::thread::spawn(move || worker::serve(real_listener, "k".to_owned(), guest_root));

    let proxy_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap().to_string();
    drop_mid_export_proxy(proxy_listener, real_addr, 2);
    write_record(
        &paths::worker_record(&home, "box"),
        &SdkValue::map([("address", t(&proxy_addr)), ("secret", t("k"))]),
    )
    .unwrap();

    let (code, _) = call(
        &home,
        "project.export",
        &[
            ("project", t("shop/app")),
            ("destination", t(&dest.display().to_string())),
        ],
    )
    .unwrap_err();
    assert_eq!(code, "Unknown");
    assert!(
        !dest.exists(),
        "destination must not be published on midstream failure"
    );
    assert_eq!(
        std::fs::read_dir(&out_parent).unwrap().count(),
        0,
        "staging directory (including 0o555 subdir) must be cleaned up on failure"
    );

    // 3. Point worker.json at the real worker and verify full worker export
    write_record(
        &paths::worker_record(&home, "box"),
        &SdkValue::map([("address", t(&real_addr.to_string())), ("secret", t("k"))]),
    )
    .unwrap();
    let mut events = Vec::new();
    let exported = call_with_events(
        &home,
        "project.export",
        &[
            ("project", t("shop/app")),
            ("destination", t(&dest.display().to_string())),
        ],
        &mut |e| events.push(e),
    )
    .unwrap();
    assert_eq!(exported.get_int("file_count"), Some(9));
    assert_eq!(exported.get_int("dir_count"), Some(7));
    assert_eq!(exported.get_int("symlink_count"), Some(2));
    assert_same_tree(&source, &dest);
    assert!(events.len() >= 4, "{events:?}");
    assert_eq!(
        std::fs::read_dir(&out_parent).unwrap().count(),
        1,
        "only the published destination directory remains"
    );

    let built = out_parent.join("worker-build");
    ok(
        &home,
        "project.export",
        &[
            ("project", t("shop/app")),
            ("destination", t(built.to_str().unwrap())),
            ("build_against", t(initialized.get_text("commit").unwrap())),
        ],
    );
    assert_same_tree(&source, &built);

    // 4. `path` through the worker: one folder, then one file
    let folder = out_parent.join("worker-src");
    let res = ok(
        &home,
        "project.export",
        &[
            ("project", t("shop/app")),
            ("destination", t(folder.to_str().unwrap())),
            ("path", t("/src")),
        ],
    );
    assert_eq!(res.get_int("file_count"), Some(2));
    assert_same_tree(&source.join("src"), &folder);
    let file = out_parent.join("worker-readme.md");
    let mut events = Vec::new();
    let res = call_with_events(
        &home,
        "project.export",
        &[
            ("project", t("shop/app")),
            ("destination", t(file.to_str().unwrap())),
            ("path", t("/README.md")),
        ],
        &mut |e| events.push(e),
    )
    .unwrap();
    assert_eq!(res.get_int("file_count"), Some(1));
    assert_same_tree(&source.join("README.md"), &file);
    for event in &events {
        let progress = event.get("progress").unwrap();
        assert_eq!(progress.get_int("total"), Some(9), "{event:?}");
    }

    unlock_readonly(&built);
    unlock_readonly(&source);
    unlock_readonly(&dest);
    for d in [home, root, source, out_parent] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn synthetic_case_or_duplicate_collision_maps_already_exists_to_conflict_and_cleans_staging() {
    let home = private_home("conf-home");
    ok(&home, "store.create", &[("name", t("shop"))]);
    write_record(
        &paths::machine_record(&home, "box"),
        &SdkValue::map([
            ("name", t("box")),
            ("platform", t("lima")),
            ("vm_name", t("layerfs-00000000-box")),
        ]),
    )
    .unwrap();
    place_store(&home, "shop", "box");
    write_record(
        &paths::project_record(&home, "shop", "app"),
        &SdkValue::map([("name", t("app"))]),
    )
    .unwrap();

    // Stand-in worker that emits a `prepare` event and a `part` containing two
    // offset-0 `Record::Write` entries that collide on the host filesystem
    // (`AlreadyExists` -> mapped to `Conflict`), inside a `0o555` directory so
    // `StagingGuard` Drop cleanup must also unlock and remove the staging tree.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let extra_parts_sent = std::sync::Arc::new(AtomicUsize::new(0));
    let worker_aborted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sent_clone = extra_parts_sent.clone();
    let aborted_clone = worker_aborted.clone();

    let worker_handle = std::thread::spawn(move || {
        // Connection 1: Part 1 collides locally -> client immediately closes connection
        // so the worker stops before sending all remaining parts.
        if let Some(Ok(mut stream)) = listener.incoming().next() {
            let _ = worker::read_frame_within(&mut stream, worker::MAX_HELLO).unwrap();
            worker::write_frame(&mut stream, &worker::Hello::own().to_frame()).unwrap();
            let _ = worker::read_frame(&mut stream).unwrap();
            worker::write_frame(
                &mut stream,
                &SdkValue::map([("event", SdkValue::map([("phase", t("prepare"))]))]),
            )
            .unwrap();
            let mut part = Vec::new();
            let push_str = |buf: &mut Vec<u8>, s: &[u8]| {
                buf.extend_from_slice(&(s.len() as u32).to_be_bytes());
                buf.extend_from_slice(s);
            };
            // D "sub"
            part.push(b'D');
            push_str(&mut part, b"sub");
            // W "sub/readme.txt" offset 0 "first\n"
            part.push(b'W');
            push_str(&mut part, b"sub/readme.txt");
            part.extend_from_slice(&0u64.to_be_bytes());
            push_str(&mut part, b"first\n");
            // M "sub" mode 0o555 (so StagingGuard::drop exercises permission recovery)
            part.push(b'M');
            push_str(&mut part, b"sub");
            part.extend_from_slice(&0o555u32.to_be_bytes());
            part.extend_from_slice(&1_700_000_000i64.to_be_bytes());
            part.extend_from_slice(&0u32.to_be_bytes());
            // Collide on top-level "Dup.txt" + "Dup.txt"
            part.push(b'W');
            push_str(&mut part, b"Dup.txt");
            part.extend_from_slice(&0u64.to_be_bytes());
            push_str(&mut part, b"one\n");
            part.push(b'W');
            push_str(&mut part, b"Dup.txt");
            part.extend_from_slice(&0u64.to_be_bytes());
            push_str(&mut part, b"two\n");

            worker::write_frame(
                &mut stream,
                &SdkValue::map([("event", SdkValue::map([("part", SdkValue::Bytes(part))]))]),
            )
            .unwrap();

            // Attempt to stream 32 more 1-MiB parts; client abort must break the stream early.
            let chunk = vec![b'x'; 1 << 20];
            for i in 0..32 {
                let mut follow = Vec::new();
                follow.push(b'W');
                push_str(&mut follow, format!("extra-{i}.bin").as_bytes());
                follow.extend_from_slice(&0u64.to_be_bytes());
                push_str(&mut follow, &chunk);
                if worker::write_frame(
                    &mut stream,
                    &SdkValue::map([("event", SdkValue::map([("part", SdkValue::Bytes(follow))]))]),
                )
                .is_err()
                {
                    aborted_clone.store(true, Ordering::SeqCst);
                    break;
                }
                sent_clone.fetch_add(1, Ordering::SeqCst);
            }
        }

        // Connection 2: Worker sends valid part (1 file, 6 bytes) but reports
        // mismatched counts in its final reply -> release check fails before publish
        // and cleans up staging.
        if let Some(Ok(mut stream)) = listener.incoming().next() {
            let _ = worker::read_frame_within(&mut stream, worker::MAX_HELLO).unwrap();
            worker::write_frame(&mut stream, &worker::Hello::own().to_frame()).unwrap();
            let _ = worker::read_frame(&mut stream).unwrap();
            worker::write_frame(
                &mut stream,
                &SdkValue::map([("event", SdkValue::map([("phase", t("prepare"))]))]),
            )
            .unwrap();
            let mut part = Vec::new();
            let push_str = |buf: &mut Vec<u8>, s: &[u8]| {
                buf.extend_from_slice(&(s.len() as u32).to_be_bytes());
                buf.extend_from_slice(s);
            };
            part.push(b'W');
            push_str(&mut part, b"ok.txt");
            part.extend_from_slice(&0u64.to_be_bytes());
            push_str(&mut part, b"hello\n");
            worker::write_frame(
                &mut stream,
                &SdkValue::map([("event", SdkValue::map([("part", SdkValue::Bytes(part))]))]),
            )
            .unwrap();
            worker::write_frame(
                &mut stream,
                &SdkValue::map([(
                    "value",
                    SdkValue::map([
                        ("snapshot", t("main@000000000000")),
                        ("node", t(&"01".repeat(33))),
                        ("root", t(&"02".repeat(32))),
                        ("files", SdkValue::Int(2)), // mismatch: LocalWriter wrote 1 file
                        ("directories", SdkValue::Int(0)),
                        ("symlinks", SdkValue::Int(0)),
                        ("bytes", SdkValue::Int(6)),
                    ]),
                )]),
            )
            .unwrap();
        }
    });
    write_record(
        &paths::worker_record(&home, "box"),
        &SdkValue::map([("address", t(&addr)), ("secret", t("k"))]),
    )
    .unwrap();

    let out_parent = tempdir("conf-out");
    let dest = out_parent.join("exported");
    let (code, message) = call(
        &home,
        "project.export",
        &[
            ("project", t("shop/app")),
            ("destination", t(&dest.display().to_string())),
        ],
    )
    .unwrap_err();
    assert_eq!(code, "Conflict", "{message}");
    assert!(
        !dest.exists(),
        "destination must not exist after Conflict refusal"
    );
    assert_eq!(
        std::fs::read_dir(&out_parent).unwrap().count(),
        0,
        "staging directory (including 0o555 subdir) must be cleaned up after Conflict"
    );

    // 2. Verify mismatched worker counts fail before publish and clean staging
    let (code2, message2) = call(
        &home,
        "project.export",
        &[
            ("project", t("shop/app")),
            ("destination", t(&dest.display().to_string())),
        ],
    )
    .unwrap_err();
    assert_eq!(code2, "Failed", "{message2}");
    assert!(
        message2.contains("do not match snapshot"),
        "expected count mismatch failure, got: {message2}"
    );
    assert!(
        !dest.exists(),
        "destination must not be published on count mismatch"
    );
    assert_eq!(
        std::fs::read_dir(&out_parent).unwrap().count(),
        0,
        "staging directory must be cleaned up on count mismatch"
    );

    worker_handle.join().unwrap();
    assert!(
        worker_aborted.load(Ordering::SeqCst),
        "worker stream must be aborted when local write fails"
    );
    assert!(
        extra_parts_sent.load(Ordering::SeqCst) < 32,
        "worker must stop before sending all remaining parts (sent {})",
        extra_parts_sent.load(Ordering::SeqCst)
    );

    for d in [home, out_parent] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn shared_store_lease_and_concurrent_remove_admission() {
    let home = private_home("adm-home");
    write_record(
        &paths::machine_record(&home, "box"),
        &SdkValue::map([
            ("name", t("box")),
            ("platform", t("lima")),
            ("vm_name", t("layerfs-00000000-box")),
        ]),
    )
    .unwrap();
    ok(&home, "store.create", &[("name", t("shop"))]);
    let source = tempdir("adm-src");
    std::fs::write(source.join("base.txt"), "pinned-content\n").unwrap();
    std::fs::write(source.join("large.bin"), vec![b'a'; 5 << 20]).unwrap();
    ok(
        &home,
        "project.init",
        &[
            ("project", t("shop/app")),
            ("folder", t(&source.display().to_string())),
        ],
    );

    let area = tempdir("adm-out");

    // 1. Another live process holding a shared Store lease (`open/1` for PID 1)
    // does NOT block `project.export` (Store leases are shared across readers/exports).
    let lease_dir = paths::lease_dir(&home, "shop");
    std::fs::create_dir_all(&lease_dir).unwrap();
    let other_lease = lease_dir.join("1");
    std::fs::write(&other_lease, "1\n").unwrap();

    // 2. During an in-flight `project.export`:
    //    - same-Store `file.read` and a second concurrent `project.export` succeed;
    //    - exclusive Store operations (`store.remove`, `store.move`) are refused `InUse`;
    //    - `project.delete` retires the Stack (its marker keeps packs/objects),
    //      leaving the in-flight pinned export intact while refusing later exports.
    let first_dest = area.join("first");
    let second_dest = area.join("second");
    let mut checked_mid_export = false;
    let first_res = call_with_events(
        &home,
        "project.export",
        &[
            ("project", t("shop/app")),
            ("destination", t(&first_dest.display().to_string())),
        ],
        &mut |ev| {
            if !checked_mid_export
                && ev.get("progress").and_then(|p| p.get_text("phase")) == Some("export")
            {
                checked_mid_export = true;

                // Same-Store read does not block on export's lease
                let read = ok(
                    &home,
                    "file.read",
                    &[
                        ("project", t("shop/app")),
                        ("branch", t("main")),
                        ("path", t("/base.txt")),
                    ],
                );
                assert_eq!(read.get_text("text"), Some("pinned-content\n"));

                // Same-Store concurrent export does not block on export's lease
                let second_res = ok(
                    &home,
                    "project.export",
                    &[
                        ("project", t("shop/app")),
                        ("destination", t(&second_dest.display().to_string())),
                    ],
                );
                assert_eq!(second_res.get_int("file_count"), Some(2));

                // Exclusive Store operations (`store.remove`, `store.move`) are refused `InUse`
                let (rm_code, rm_msg) =
                    call(&home, "store.remove", &[("store", t("shop"))]).unwrap_err();
                assert_eq!(rm_code, "InUse", "{rm_msg}");
                let (push_code, push_msg) = call(
                    &home,
                    "store.move",
                    &[("store", t("shop")), ("machine", t("box"))],
                )
                .unwrap_err();
                assert_eq!(push_code, "InUse", "{push_msg}");

                // `project.delete` retires the LayerStack and removes the home
                // entry; the already-pinned export continues without corruption.
                let removed = ok(&home, "project.delete", &[("project", t("shop/app"))]);
                assert_eq!(removed, SdkValue::map([("ok", SdkValue::Bool(true))]));
            }
        },
    )
    .unwrap();
    assert!(checked_mid_export);
    assert_eq!(first_res.get_int("file_count"), Some(2));
    assert_same_tree(&source, &first_dest);
    assert_same_tree(&source, &second_dest);
    let _ = std::fs::remove_file(&other_lease);

    // After `project.delete`, a new export is refused `NoSuchProject`
    let after_rm_dest = area.join("after-rm");
    let (code, _) = call(
        &home,
        "project.export",
        &[
            ("project", t("shop/app")),
            ("destination", t(&after_rm_dest.display().to_string())),
        ],
    )
    .unwrap_err();
    assert_eq!(code, "NotFound");
    assert!(!after_rm_dest.exists());

    // Re-init a new project (`shop/app` stays a retired name) and verify
    // Store-level `Busy` and `Unresolved` admission.
    ok(
        &home,
        "project.init",
        &[
            ("project", t("shop/app2")),
            ("folder", t(&source.display().to_string())),
        ],
    );
    let store_rec_path = paths::store_record(&home, "shop");
    let base_rec = read_record(&store_rec_path).unwrap().unwrap();

    // Active `op` by live PID 1 -> `Busy`
    let busy_rec = home::with_field(
        base_rec.clone(),
        "op",
        SdkValue::map([
            ("id", t("op-00000000000000ab")),
            ("name", t("store.move")),
            ("phase", t("record")),
            ("owner", SdkValue::map([("pid", SdkValue::Int(1))])),
            ("uncertain", SdkValue::Bool(false)),
        ]),
    );
    write_record(&store_rec_path, &busy_rec).unwrap();
    let busy_dest = area.join("busy-dest");
    let (busy_code, _) = call(
        &home,
        "project.export",
        &[
            ("project", t("shop/app2")),
            ("destination", t(&busy_dest.display().to_string())),
        ],
    )
    .unwrap_err();
    assert_eq!(busy_code, "Busy");
    assert!(!busy_dest.exists());

    // Dead uncertain `op` left by gone process does not refuse `Unresolved`:
    // `project.export` settles it to `last_op` under the Store lock and exports.
    let dead_rec = home::with_field(
        base_rec,
        "op",
        SdkValue::map([
            ("id", t("op-00000000000000ab")),
            ("name", t("store.move")),
            ("phase", t("record")),
            ("owner", SdkValue::map([("pid", SdkValue::Int(99_999_999))])),
            ("uncertain", SdkValue::Bool(true)),
        ]),
    );
    write_record(&store_rec_path, &dead_rec).unwrap();
    ok(
        &home,
        "project.export",
        &[
            ("project", t("shop/app2")),
            ("destination", t(&busy_dest.display().to_string())),
        ],
    );
    assert_same_tree(&source, &busy_dest);
    assert_eq!(read_record(&store_rec_path).unwrap().unwrap(), dead_rec);
    layerfs_store::admin::record::settle::settle_dead(&home, "shop").unwrap();
    let settled = read_record(&store_rec_path).unwrap().unwrap();
    assert!(settled.get("op").is_none(), "{settled:?}");
    let last_op = settled.get("last_op").expect("last_op written on settle");
    assert_eq!(last_op.get_text("name"), Some("store.move"));
    assert_eq!(last_op.get_text("phase"), Some("record"));
    assert_eq!(last_op.get_text("outcome"), Some("stopped"));
    assert!(last_op.get_int("at").is_some(), "{last_op:?}");

    for d in [home, source, area] {
        let _ = std::fs::remove_dir_all(d);
    }
}

fn phase_of(ev: &SdkValue) -> Option<String> {
    ev.get("progress")
        .and_then(|p| p.get_text("phase"))
        .map(str::to_owned)
}

fn export_args(dest: &Path) -> [(&'static str, SdkValue); 2] {
    [
        ("project", t("shop/app")),
        ("destination", t(&dest.display().to_string())),
    ]
}

/// The modes a snapshot can hold are what export writes: a Store holds no
/// setuid or setgid bit (Init refuses one, as every writer does), and a
/// directory's sticky bit, the one special bit it can hold, is kept.
#[test]
fn snapshots_hold_no_setuid_and_a_sticky_directory_is_kept() {
    let home = private_home("mode-home");
    ok(&home, "store.create", &[("name", t("shop"))]);
    let mode = |p: &Path, m: u32| {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
    };
    let refused = tempdir("mode-suid");
    std::fs::write(refused.join("tool"), b"#!/bin/sh\n").unwrap();
    mode(&refused.join("tool"), 0o4755);
    let (code, _) = call(
        &home,
        "project.init",
        &[
            ("project", t("shop/suid")),
            ("folder", t(&refused.display().to_string())),
        ],
    )
    .unwrap_err();
    assert_eq!(code, "InvalidInput");

    let source = tempdir("mode-src");
    std::fs::create_dir(source.join("shared")).unwrap();
    mode(&source.join("shared"), 0o1777);
    std::fs::write(source.join("tool"), b"#!/bin/sh\n").unwrap();
    mode(&source.join("tool"), 0o755);
    ok(
        &home,
        "project.init",
        &[
            ("project", t("shop/app")),
            ("folder", t(&source.display().to_string())),
        ],
    );
    let dest = tempdir("mode-out").join("exported");
    ok(&home, "project.export", &export_args(&dest));
    let got = |name: &str| std::fs::symlink_metadata(dest.join(name)).unwrap().mode() & 0o7777;
    assert_eq!(got("shared"), 0o1777);
    assert_eq!(got("tool"), 0o755);
    for d in [home, refused, source] {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// `finalize` is the last event and arrives only once the folder is in
/// place; a publish that fails (the destination filled meanwhile) emits
/// none, keeps the caller's file and leaves no staging folder.
#[test]
fn finalize_follows_publication_and_never_a_failed_publish() {
    let home = private_home("fin-home");
    ok(&home, "store.create", &[("name", t("shop"))]);
    let source = tempdir("fin-src");
    std::fs::write(source.join("a.txt"), b"a\n").unwrap();
    std::fs::write(source.join("b.txt"), b"b\n").unwrap();
    ok(
        &home,
        "project.init",
        &[
            ("project", t("shop/app")),
            ("folder", t(&source.display().to_string())),
        ],
    );
    let parent = tempdir("fin-out");

    let dest = parent.join("done");
    let mut placed_at_finalize = None;
    let mut phases = Vec::new();
    call_with_events(&home, "project.export", &export_args(&dest), &mut |ev| {
        if let Some(phase) = phase_of(&ev) {
            if phase == "finalize" {
                placed_at_finalize = Some(dest.join("a.txt").is_file());
            }
            phases.push(phase);
        }
    })
    .unwrap();
    assert_eq!(placed_at_finalize, Some(true));
    assert_eq!(phases.last().map(String::as_str), Some("finalize"));

    let taken = parent.join("taken");
    std::fs::create_dir(&taken).unwrap();
    let mut planted = false;
    let mut phases = Vec::new();
    let (code, _) = call_with_events(&home, "project.export", &export_args(&taken), &mut |ev| {
        if let Some(phase) = phase_of(&ev) {
            if phase == "export" && !planted {
                std::fs::write(taken.join("mine.txt"), b"mine\n").unwrap();
                planted = true;
            }
            phases.push(phase);
        }
    })
    .unwrap_err();
    assert_eq!(code, "InvalidInput");
    assert!(!phases.iter().any(|p| p == "finalize"), "{phases:?}");
    assert_eq!(std::fs::read(taken.join("mine.txt")).unwrap(), b"mine\n");
    let left: Vec<_> = std::fs::read_dir(&parent)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".layerfs-export-")
        })
        .collect();
    assert!(left.is_empty(), "staging left behind: {left:?}");
    for d in [home, source, parent] {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// Many small entries do not flood the callback: besides the first and
/// last, `export` events come at most once per 200 ms.
#[test]
fn export_progress_events_follow_time_not_entry_count() {
    let home = private_home("rate-home");
    ok(&home, "store.create", &[("name", t("shop"))]);
    let source = tempdir("rate-src");
    for d in 0..30 {
        let dir = source.join(format!("d{d:02}"));
        std::fs::create_dir(&dir).unwrap();
        for f in 0..100 {
            std::fs::write(dir.join(format!("f{f:03}")), b"x").unwrap();
        }
    }
    ok(
        &home,
        "project.init",
        &[
            ("project", t("shop/app")),
            ("folder", t(&source.display().to_string())),
        ],
    );
    let dest = tempdir("rate-out").join("exported");
    let mut exports = 0u128;
    let started = std::time::Instant::now();
    let res = call_with_events(&home, "project.export", &export_args(&dest), &mut |ev| {
        if phase_of(&ev).as_deref() == Some("export") {
            exports += 1;
        }
    })
    .unwrap();
    let elapsed = started.elapsed().as_millis();
    assert_eq!(res.get_int("file_count"), Some(3000));
    assert!(
        exports <= 2 + elapsed / 200,
        "{exports} export events in {elapsed} ms"
    );
    for d in [home, source] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn export_omits_a_path_hidden_by_hide_path() {
    let home = private_home("removed-home");
    ok(&home, "store.create", &[("name", t("shop"))]);
    let source = tempdir("removed-src");
    std::fs::write(source.join("a.txt"), "a\n").unwrap();
    std::fs::write(source.join("b.txt"), "b\n").unwrap();
    std::fs::create_dir(source.join("dir")).unwrap();
    std::fs::write(source.join("dir/c.txt"), "c\n").unwrap();
    ok(
        &home,
        "project.init",
        &[
            ("project", t("shop/app")),
            ("folder", t(&source.display().to_string())),
        ],
    );

    // The marker is written through the Store engine, the route the fs calls
    // use (the call `project.hide_path`, which the engine method of that name runs).
    layerfs_store::admin::open::service::with_service(
        &layerfs_store::admin::open::args::OpenArgs {
            home: Some(home.clone()),
            store: Some("shop".to_owned()),
            store_path: Some(paths::store_file(&home, "shop").display().to_string()),
            ..Default::default()
        },
        |service| {
            let call = layerfs_protocol::sdk::SdkCall {
                method: "project.hide_path".to_owned(),
                args: SdkValue::map([("project", t("app")), ("path", t("/a.txt"))]),
            };
            layerfs_store_service::methods::call(service, &call)
        },
    )
    .unwrap();

    let out_parent = tempdir("removed-out");
    let dest = out_parent.join("exported");
    let res = ok(
        &home,
        "project.export",
        &[
            ("project", t("shop/app")),
            ("destination", t(&dest.display().to_string())),
        ],
    );

    // §4.3: a hidden entry is omitted from the exported folder and counts.
    assert!(
        !dest.join("a.txt").exists(),
        "a hidden path must not be exported"
    );
    assert_eq!(std::fs::read_to_string(dest.join("b.txt")).unwrap(), "b\n");
    assert_eq!(
        std::fs::read_to_string(dest.join("dir/c.txt")).unwrap(),
        "c\n"
    );
    assert_eq!(res.get_int("file_count"), Some(2));
    assert_eq!(res.get_int("dir_count"), Some(1));
    assert_eq!(res.get_int("symlink_count"), Some(0));

    for d in [home, source, out_parent] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn killed_export_staging_is_swept_without_touching_unrelated_or_live_dirs() {
    let home = private_home("sweep-home");
    ok(&home, "store.create", &[("name", t("shop"))]);
    ok(&home, "store.create", &[("name", t("other"))]);
    let source = tempdir("sweep-src");
    std::fs::write(source.join("a.txt"), b"hello\n").unwrap();
    ok(
        &home,
        "project.init",
        &[
            ("project", t("shop/app")),
            ("folder", t(&source.display().to_string())),
        ],
    );
    let shop_binding = match read_record(&paths::store_record(&home, "shop"))
        .unwrap()
        .unwrap()
        .get("binding")
    {
        Some(SdkValue::Bytes(b)) => layerfs_protocol::sdk::hex(b),
        other => panic!("missing shop binding: {other:?}"),
    };
    let other_binding = match read_record(&paths::store_record(&home, "other"))
        .unwrap()
        .unwrap()
        .get("binding")
    {
        Some(SdkValue::Bytes(b)) => layerfs_protocol::sdk::hex(b),
        other => panic!("missing other binding: {other:?}"),
    };

    let parent = tempdir("sweep-out");
    let plant_record = |store: &str, binding: &str, id: &str, dir: &Path, pid: i64| {
        let meta = std::fs::symlink_metadata(dir).unwrap();
        let tracking_dir = paths::store_dir(&home, store).join("export-staging");
        home::private_dir(&tracking_dir).unwrap();
        let rec_path = tracking_dir.join(format!("{id}.json"));
        let val = SdkValue::map([
            ("v", SdkValue::Int(1)),
            ("store", t(store)),
            ("staging", t(&dir.display().to_string())),
            ("owner", SdkValue::map([("pid", SdkValue::Int(pid))])),
            ("binding", t(binding)),
            ("dev", t(&meta.dev().to_string())),
            ("ino", t(&meta.ino().to_string())),
        ]);
        std::fs::write(&rec_path, format!("{}\n", layerfs_home::json::print(&val))).unwrap();
        rec_path
    };

    // 1. Killed export owned by `shop` (including 0o555 subdir): must be swept.
    let dead_id = "0123456789abcdef";
    let dead_dir = parent.join(format!(".layerfs-export-{dead_id}"));
    std::fs::create_dir_all(dead_dir.join("locked")).unwrap();
    std::fs::set_permissions(
        dead_dir.join("locked"),
        std::fs::Permissions::from_mode(0o555),
    )
    .unwrap();
    let dead_rec = plant_record("shop", &shop_binding, dead_id, &dead_dir, 0);

    // 2. Unrelated `.layerfs-export-*` folder with no tracking record: must stay.
    let unrelated = parent.join(".layerfs-export-unrelated");
    std::fs::create_dir_all(&unrelated).unwrap();
    std::fs::write(unrelated.join("keep.txt"), b"keep").unwrap();

    // 3. Another Store's staging folder in the same parent: must stay.
    let other_id = "fedcba9876543210";
    let other_dir = parent.join(format!(".layerfs-export-{other_id}"));
    std::fs::create_dir_all(&other_dir).unwrap();
    let other_rec = plant_record("other", &other_binding, other_id, &other_dir, 0);

    // 4. Live concurrent export of `shop` holding its flock: must stay.
    let live_id = "1111222233334444";
    let live_dir = parent.join(format!(".layerfs-export-{live_id}"));
    std::fs::create_dir_all(&live_dir).unwrap();
    let live_rec = plant_record(
        "shop",
        &shop_binding,
        live_id,
        &live_dir,
        i64::from(std::process::id()),
    );
    let live_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&live_rec)
        .unwrap();
    assert!(home::flock::try_lock(&live_file, true).unwrap());

    // 5. Replaced directory whose (dev, ino) no longer matches `shop`'s tracking record: must stay.
    let stale_id = "aaaabbbbccccdddd";
    let stale_dir = parent.join(format!(".layerfs-export-{stale_id}"));
    std::fs::create_dir_all(&stale_dir).unwrap();
    let stale_rec = plant_record("shop", &shop_binding, stale_id, &stale_dir, 0);
    // Keep the original inode allocated while creating the replacement so the filesystem cannot reuse it.
    let held_inode = parent.join("held-inode");
    std::fs::rename(&stale_dir, &held_inode).unwrap();
    std::fs::create_dir_all(&stale_dir).unwrap();
    std::fs::remove_dir_all(&held_inode).unwrap();
    std::fs::write(stale_dir.join("new.txt"), b"new").unwrap();

    // Read-only calls leave the dead staging folder untouched.
    ok(&home, "project.list", &[("store", t("shop"))]);
    assert!(dead_dir.exists(), "read-only call must not sweep staging");

    // Run `project.export` on `shop/app`.
    let dest = parent.join("exported");
    ok(
        &home,
        "project.export",
        &[
            ("project", t("shop/app")),
            ("destination", t(&dest.display().to_string())),
        ],
    );

    assert!(!dead_dir.exists(), "killed export staging was not swept");
    assert!(!dead_rec.exists(), "killed tracking record remained");
    assert!(
        unrelated.join("keep.txt").is_file(),
        "unrelated dir removed"
    );
    assert!(other_dir.is_dir(), "other store staging removed");
    assert!(other_rec.is_file(), "other store tracking removed");
    assert!(live_dir.is_dir(), "live locked staging removed");
    assert!(live_rec.is_file(), "live tracking removed");
    assert!(
        stale_dir.join("new.txt").is_file(),
        "mismatched inode dir removed"
    );
    assert!(!stale_rec.exists(), "stale tracking record remained");

    home::flock::unlock(&live_file);
    drop(live_file);
    let _ = std::fs::remove_dir_all(dead_dir);
    for d in [home, source, parent] {
        let _ = std::fs::remove_dir_all(d);
    }
}

// The output callback checks cancellation at a part boundary. A later
// file in the same directory page must not fail an earlier full part.
#[test]
fn export_observes_a_later_body_failure_only_after_earlier_parts() {
    let home = private_home("ordered-home");
    ok(&home, "store.create", &[("name", t("shop"))]);
    let source = tempdir("ordered-src");
    let parent = tempdir("ordered-out");
    for folder in ["short", "full"] {
        let dir = source.join(folder);
        std::fs::create_dir(&dir).unwrap();
        for i in 0..31 {
            std::fs::write(dir.join(format!("{i:02}")), vec![i as u8; 64 << 10]).unwrap();
        }
        std::fs::write(dir.join("x"), vec![31; 56 << 10]).unwrap();
        if folder == "full" {
            std::fs::write(dir.join("y"), vec![32; 8 << 10]).unwrap();
        }
        std::fs::write(dir.join("z"), b"last").unwrap();
    }
    ok(
        &home,
        "project.init",
        &[
            ("project", t("shop/app")),
            ("folder", t(source.to_str().unwrap())),
        ],
    );
    // Only the shared last file is small. Damage its declared length in
    // this scratch Store, or lose the object, leaving the directory and
    // inode lookups intact.
    let role = layerfs_content::ObjectRole::WholeFile.code();
    let small = "WHERE role=?2 AND canonical_length<1024";
    let database = || rusqlite::Connection::open(paths::store_file(&home, "shop")).unwrap();
    let set = |column: &str, value: &dyn rusqlite::ToSql| {
        let sql = format!("UPDATE object_location SET {column}=?1 {small}");
        let changed = database().execute(&sql, rusqlite::params![value, role]);
        assert_eq!(changed.unwrap(), 1);
    };
    let (length, id): (i64, Vec<u8>) = database()
        .query_row(
            &format!("SELECT canonical_length, object_id FROM object_location {small} AND ?1"),
            rusqlite::params![true, role],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let dest = parent.join("result");
    let export = |path: &str, cancel: bool| {
        let stop = layerfs_api::Stop::new();
        layerfs_api::call_with_stop(
            Some(crate::root::root_of(&home)),
            "project.export",
            SdkValue::map([
                ("project", t("shop/app")),
                ("destination", t(dest.to_str().unwrap())),
                ("path", t(path)),
            ]),
            &mut |event| {
                if cancel && phase_of(&event).as_deref() == Some("export") {
                    stop.request();
                }
            },
            &stop,
        )
    };
    let damages: [(&str, &dyn rusqlite::ToSql, &dyn rusqlite::ToSql); 2] = [
        ("canonical_length", &(length + 1), &length),
        ("object_id", &vec![7u8; 32], &id),
    ];
    for (column, damage, right) in damages {
        set(column, damage);
        let damaged = export("/full", false).unwrap_err();
        assert_ne!(damaged.code, "Stopped", "{column}");
        let short = export("/short", true).unwrap_err();
        assert_eq!(short.code, damaged.code, "{column}");
        assert_eq!(short.message, damaged.message, "{column}");
        // With y, payload alone reaches 2 MiB. Even though y and z fit
        // together in 128 KiB, the stop at the flush comes before z.
        let full = export("/full", true).unwrap_err();
        assert_eq!(full.code, "Stopped", "{column}");
        assert_eq!(full.detail.get_text("phase"), Some("export"));
        assert_eq!(std::fs::read_dir(&parent).unwrap().count(), 0);
        set(column, right);
    }
    export("/full", false).unwrap();
    assert_same_tree(&source.join("full"), &dest);
    for dir in [home, source, parent] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

// A folder is read ahead of the entries before it, in the exported tree and
// in the comparison. Its damage is met in its place all the same: a stop
// asked for before it wins. It was so before the walk took windows, too.
#[test]
fn a_damaged_folder_refuses_after_the_entries_before_it() {
    let home = private_home("folder-home");
    ok(&home, "store.create", &[("name", t("shop"))]);
    let source = tempdir("folder-src");
    let parent = tempdir("folder-out");
    let project = ("project", t("shop/app"));
    // more than one part of files, then the folder
    for i in 0..40 {
        std::fs::write(source.join(format!("f{i:02}")), vec![i as u8; 64 << 10]).unwrap();
    }
    std::fs::create_dir(source.join("z")).unwrap();
    std::fs::write(source.join("z/q"), "q").unwrap();
    ok(
        &home,
        "project.init",
        &[project.clone(), ("folder", t(source.to_str().unwrap()))],
    );
    let database = || rusqlite::Connection::open(paths::store_file(&home, "shop")).unwrap();
    // the folders' pages, the shortest first
    let folders = || -> Vec<Vec<u8>> {
        let sql = "SELECT object_id FROM object_location WHERE role=?1 ORDER BY canonical_length";
        let role = layerfs_content::ObjectRole::DirectoryLeaf.code();
        let database = database();
        let mut rows = database.prepare(sql).unwrap();
        let ids = rows.query_map([role], |row| row.get(0)).unwrap();
        ids.map(Result::unwrap).collect()
    };
    let first = folders();
    assert_eq!(first.len(), 2);
    ok(
        &home,
        "branch.fork",
        &[project.clone(), ("name", t("work"))],
    );
    let work = ok(
        &home,
        "file.write",
        &[
            project.clone(),
            ("branch", t("work")),
            ("path", t("/z/new")),
            ("content", t("new")),
        ],
    );
    let mut second = folders();
    second.retain(|id| !first.contains(id));
    assert_eq!(second.len(), 1);
    let dest = parent.join("result");
    let named = |args: Vec<(&str, SdkValue)>| {
        SdkValue::Map(
            args.into_iter()
                .map(|(name, value)| (name.to_owned(), value))
                .collect(),
        )
    };
    let export = |against: Option<&str>, cancel: bool| {
        let stop = layerfs_api::Stop::new();
        let mut args = vec![project.clone(), ("destination", t(dest.to_str().unwrap()))];
        args.extend(against.map(|commit| ("build_against", t(commit))));
        layerfs_api::call_with_stop(
            Some(crate::root::root_of(&home)),
            "project.export",
            named(args),
            &mut |event| {
                if cancel && phase_of(&event).as_deref() == Some("export") {
                    stop.request();
                }
            },
            &stop,
        )
    };
    let gone = vec![7u8; 32];
    let set = |from: &[u8], to: &[u8]| {
        let sql = "UPDATE object_location SET object_id=?2 WHERE object_id=?1";
        assert_eq!(database().execute(sql, [from, to]).unwrap(), 1);
    };
    for (folder, against) in [(&first[0], None), (&second[0], work.get_text("commit"))] {
        set(folder, &gone);
        let damaged = export(against, false).unwrap_err();
        assert_ne!(damaged.code, "Stopped", "{against:?}");
        let stopped = export(against, true).unwrap_err();
        assert_eq!(stopped.code, "Stopped", "{against:?}: {}", stopped.message);
        assert_eq!(std::fs::read_dir(&parent).unwrap().count(), 0);
        set(&gone, folder);
    }
    export(work.get_text("commit"), false).unwrap();
    for dir in [home, source, parent] {
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// Entries of many windows: files, symlinks and folders that end together at
/// a window's edge. Their order shows in the folders' own times and modes,
/// which are set after their last entry.
fn populate_windows(folder: &Path) {
    let mut time = 1_600_000_000;
    let mut stamp = |path: &Path| {
        time += 1;
        set_mtime(path, time, time % 1_000);
    };
    for top in 0..4 {
        let deep = folder.join(format!("d{top}/x/y/z"));
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::create_dir(folder.join(format!("d{top}/empty"))).unwrap();
        for i in 0..17 {
            for dir in [&deep, deep.parent().unwrap()] {
                let file = dir.join(format!("f{i:02}"));
                // some contents repeat, one is empty
                std::fs::write(&file, format!("{}\n", i % 13).repeat(i * 40)).unwrap();
                stamp(&file);
            }
        }
        let link = deep.join("link");
        std::os::unix::fs::symlink("../f03", &link).unwrap();
        stamp(&link);
        for dir in ["x/y/z", "x/y", "x", "empty", ""] {
            let dir = folder.join(format!("d{top}")).join(dir);
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o750)).unwrap();
            stamp(&dir);
        }
    }
    stamp(folder);
}

// A guard: the walk that took one folder page at a time passes it too.
#[test]
fn a_tree_of_many_windows_keeps_its_folders_and_build_times() {
    let home = private_home("windows-home");
    ok(&home, "store.create", &[("name", t("shop"))]);
    let source = tempdir("windows-src");
    let output = tempdir("windows-out");
    let dest = output.join("tree");
    populate_windows(&source);
    let project = ("project", t("shop/app"));
    ok(
        &home,
        "project.init",
        &[project.clone(), ("folder", t(source.to_str().unwrap()))],
    );
    let export = |more: &[(&str, SdkValue)]| {
        let mut args = vec![project.clone(), ("destination", t(dest.to_str().unwrap()))];
        args.extend_from_slice(more);
        ok(&home, "project.export", &args)
    };
    let done = export(&[]);
    assert_same_tree(&source, &dest);
    assert_eq!(done.get_int("file_count"), Some(4 * 34));
    assert_eq!(done.get_int("symlink_count"), Some(4));
    assert_eq!(done.get_int("dir_count"), Some(4 * 5));

    // The comparison has other bytes in one file, the same bytes at a new
    // time in another, and lacks a folder.
    ok(
        &home,
        "branch.fork",
        &[project.clone(), ("name", t("work"))],
    );
    let write = |path: &str, content: &str| {
        ok(
            &home,
            "file.write",
            &[
                project.clone(),
                ("branch", t("work")),
                ("path", t(path)),
                ("content", t(content)),
            ],
        );
    };
    let (changed, rewritten, gone) = ("d0/x/y/z/f16", "d3/x/y/f05", "d2/x");
    let same = std::fs::read_to_string(source.join(rewritten)).unwrap();
    write(&format!("/{changed}"), "other\n");
    write(&format!("/{rewritten}"), "other\n");
    write(&format!("/{rewritten}"), &same);
    ok(
        &home,
        "file.rm",
        &[
            project.clone(),
            ("branch", t("work")),
            ("path", t(&format!("/{gone}"))),
            ("recursive", SdkValue::Bool(true)),
        ],
    );
    std::fs::remove_dir_all(&dest).unwrap();
    let against = export(&[("branch", t("work"))]);
    let time = |path: &Path| std::fs::symlink_metadata(path).unwrap().modified().unwrap();
    let kept = time(&dest.join(rewritten));
    assert_ne!(kept, time(&source.join(rewritten)));
    std::fs::remove_dir_all(&dest).unwrap();

    let before = std::time::SystemTime::now();
    export(&[("build_against", t(against.get_text("commit").unwrap()))]);
    let mut found = [0; 3];
    let mut folders = vec![PathBuf::new()];
    while let Some(folder) = folders.pop() {
        assert_eq!(time(&dest.join(&folder)), time(&source.join(&folder)));
        for entry in std::fs::read_dir(source.join(&folder)).unwrap() {
            let path = folder.join(entry.unwrap().file_name());
            if source.join(&path).symlink_metadata().unwrap().is_dir() {
                folders.push(path);
                continue;
            }
            let given = time(&dest.join(&path));
            let shown = path.display();
            if path == Path::new(changed) || path.starts_with(gone) {
                assert!(given >= before, "{shown} is new to the build");
                found[0] += 1;
            } else if path == Path::new(rewritten) {
                assert_eq!(given, kept, "{shown} keeps the comparison's time");
                found[1] += 1;
            } else {
                assert_eq!(given, time(&source.join(&path)), "{shown}");
                found[2] += 1;
            }
        }
    }
    assert_eq!(found, [1 + 35, 1, 4 * 35 - 37]);
    for dir in [home, source, output] {
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn cooperative_stop_before_and_at_export_commit() {
    let home = private_home("stop-commit-home");
    ok(&home, "store.create", &[("name", t("shop"))]);
    let source = tempdir("stop-commit-src");
    std::fs::write(source.join("big.bin"), big_bytes()).unwrap();
    ok(
        &home,
        "project.init",
        &[
            ("project", t("shop/app")),
            ("folder", t(&source.display().to_string())),
        ],
    );
    let parent = tempdir("stop-commit-out");

    // 1. Cooperative stop during `export` (before final flush / staging rename).
    let dest_before = parent.join("before");
    let stop_before = layerfs_api::Stop::new();
    let err_before = layerfs_api::call_with_stop(
        Some(crate::root::root_of(&home)),
        "project.export",
        SdkValue::map([
            ("project", t("shop/app")),
            ("destination", t(&dest_before.display().to_string())),
        ]),
        &mut |ev| {
            if ev.get("progress").and_then(|p| p.get_text("phase")) == Some("export") {
                stop_before.request();
            }
        },
        &stop_before,
    )
    .unwrap_err();
    assert_eq!(err_before.code, "Stopped", "{err_before:?}");
    assert_eq!(err_before.detail.get_text("phase"), Some("export"));
    assert_eq!(
        err_before.detail.get("committed"),
        Some(&SdkValue::Bool(false))
    );
    assert!(!dest_before.exists());

    // 2. Cooperative stop right at commit boundary (final `export` event, before staging rename).
    let dest_at = parent.join("at-commit");
    let stop_at = layerfs_api::Stop::new();
    let err_at = layerfs_api::call_with_stop(
        Some(crate::root::root_of(&home)),
        "project.export",
        SdkValue::map([
            ("project", t("shop/app")),
            ("destination", t(&dest_at.display().to_string())),
        ]),
        &mut |ev| {
            if let Some(p) = ev.get("progress") {
                if p.get_text("phase") == Some("export") && p.get_int("done").is_some_and(|d| d > 0)
                {
                    stop_at.request();
                }
            }
        },
        &stop_at,
    )
    .unwrap_err();
    assert_eq!(err_at.code, "Stopped", "{err_at:?}");
    assert_eq!(err_at.detail.get_text("phase"), Some("export"));
    assert_eq!(err_at.detail.get("committed"), Some(&SdkValue::Bool(false)));
    assert!(!dest_at.exists());

    // 3. Stop requested after staging rename (`finalize` event) completes normally.
    let dest_after = parent.join("after");
    let stop_after = layerfs_api::Stop::new();
    let done = layerfs_api::call_with_stop(
        Some(crate::root::root_of(&home)),
        "project.export",
        SdkValue::map([
            ("project", t("shop/app")),
            ("destination", t(&dest_after.display().to_string())),
        ]),
        &mut |ev| {
            if ev.get("progress").and_then(|p| p.get_text("phase")) == Some("finalize") {
                stop_after.request();
            }
        },
        &stop_after,
    )
    .unwrap();
    assert_eq!(done.get_int("file_count"), Some(1));
    assert!(dest_after.join("big.bin").is_file());

    for d in [home, source, parent] {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// `path` exports one folder (it becomes the destination folder) or one file
/// or symlink (it becomes the destination entry), with the same fidelity as
/// the whole tree; `/` is the whole tree.
#[test]
fn path_exports_one_folder_file_or_symlink() {
    let home = private_home("path-home");
    ok(&home, "store.create", &[("name", t("shop"))]);
    let source = tempdir("path-src");
    let big = populate_sample(&source);
    // Cross the listing window, then pop nested frames before shorter siblings.
    let nested = source.join("window");
    std::fs::create_dir_all(nested.join("a/long-folder/empty")).unwrap();
    std::fs::write(nested.join("a/long-folder/leaf"), "deep").unwrap();
    for n in 0..65 {
        std::fs::write(nested.join(format!("entry-{n:02}")), [n as u8]).unwrap();
    }
    std::fs::write(nested.join("z"), "last").unwrap();
    // names that are too long where the destination below still fits
    let long = ["f", "l"].map(|name| name.repeat(200));
    std::fs::write(source.join(&long[0]), "long\n").unwrap();
    std::os::unix::fs::symlink("run.sh", source.join(&long[1])).unwrap();
    ok(
        &home,
        "project.init",
        &[
            ("project", t("shop/app")),
            ("folder", t(&source.display().to_string())),
        ],
    );
    let out_parent = tempdir("path-out");
    let export = |dest: &Path, path: &str, events: &mut Vec<SdkValue>| {
        call_with_events(
            &home,
            "project.export",
            &[
                ("project", t("shop/app")),
                ("destination", t(dest.to_str().unwrap())),
                ("path", t(path)),
            ],
            &mut |e| events.push(e),
        )
    };

    // a folder: its entries, modes and times; `total` is null until
    // `finalize` (no record counts a folder), which is exact
    let folder = out_parent.join("src");
    let mut events = Vec::new();
    let res = export(&folder, "/src", &mut events).unwrap();
    assert_eq!(res.get_int("file_count"), Some(2));
    assert_eq!(res.get_int("dir_count"), Some(1));
    assert_eq!(res.get_int("symlink_count"), Some(1));
    assert_eq!(res.get_int("size"), Some(big.len() as i64 + 4));
    assert_same_tree(&source.join("src"), &folder);
    let (last, rest) = events.split_last().unwrap();
    for event in rest {
        let progress = event.get("progress").unwrap();
        assert_eq!(progress.get("total"), Some(&SdkValue::Null), "{event:?}");
    }
    let last = last.get("progress").unwrap();
    assert_eq!(last.get_text("phase"), Some("finalize"));
    assert_eq!(last.get_int("total"), res.get_int("size"));

    let window = out_parent.join("window");
    let result = export(&window, "/window", &mut Vec::new()).unwrap();
    assert_eq!(result.get_int("file_count"), Some(67));
    assert_eq!(result.get_int("dir_count"), Some(3));
    assert_same_tree(&nested, &window);

    // a folder below a read-only one, into an existing empty folder
    let sub = out_parent.join("sub");
    std::fs::create_dir(&sub).unwrap();
    export(&sub, "/readonly/sub", &mut Vec::new()).unwrap();
    assert_same_tree(&source.join("readonly/sub"), &sub);

    // a file: written as the destination itself, `total` exact throughout
    let readme = out_parent.join("README.copy.md");
    let mut events = Vec::new();
    let res = export(&readme, "/README.md", &mut events).unwrap();
    assert_eq!(res.get_int("file_count"), Some(1));
    assert_eq!(res.get_int("dir_count"), Some(0));
    assert_eq!(res.get_int("size"), Some(9));
    assert_same_tree(&source.join("README.md"), &readme);
    for event in &events {
        let progress = event.get("progress").unwrap();
        assert_eq!(progress.get_int("total"), Some(9), "{event:?}");
    }
    let phases: Vec<_> = events.iter().filter_map(phase_of).collect();
    assert_eq!(phases.first().map(String::as_str), Some("prepare"));
    assert_eq!(phases.last().map(String::as_str), Some("finalize"));

    // an executable, a file under a read-only folder, a large file, an empty one
    for (path, name) in [
        ("/run.sh", "run.sh"),
        ("/readonly/sub/locked.txt", "locked.txt"),
        ("/src/big.bin", "big.bin"),
        ("/zero.txt", "zero.txt"),
    ] {
        let dest = out_parent.join(format!("one-{name}"));
        let mut events = Vec::new();
        let answer = export(&dest, path, &mut events).unwrap();
        let original = source.join(&path[1..]);
        let size = std::fs::metadata(&original).unwrap().len() as i64;
        assert_eq!(answer.get_int("size"), Some(size));
        assert_eq!(answer.get_int("file_count"), Some(1));
        assert!(!events.is_empty());
        for event in &events {
            let progress = event.get("progress").unwrap();
            assert_eq!(progress.get_int("total"), Some(size), "{event:?}");
        }
        assert_same_tree(&original, &dest);
    }

    // a symlink: its target, never followed
    let link = out_parent.join("link");
    let res = export(&link, "/link_to_bin", &mut Vec::new()).unwrap();
    assert_eq!(res.get_int("symlink_count"), Some(1));
    assert_eq!(res.get_int("size"), Some(0));
    assert_same_tree(&source.join("link_to_bin"), &link);

    // a long name of its own, to a short one near the limit for a path
    let limit = if cfg!(target_os = "macos") {
        1024
    } else {
        4096
    };
    let mut deep = out_parent.join("deep");
    while deep.as_os_str().len() + 160 < limit {
        deep.push("p".repeat(99));
    }
    std::fs::create_dir_all(&deep).unwrap();
    for name in &long {
        let dest = deep.join(&name[..1]);
        export(&dest, &format!("/{name}"), &mut Vec::new()).unwrap();
        assert_same_tree(&source.join(name), &dest);
    }
    assert_eq!(std::fs::read_dir(&deep).unwrap().count(), 2);

    // `/` is the whole tree
    let whole = out_parent.join("whole");
    let res = export(&whole, "/", &mut Vec::new()).unwrap();
    assert_eq!(res.get_int("file_count"), Some(9 + 67 + 1));
    assert_same_tree(&source, &whole);

    // nothing but the destinations: no staging folder is left
    let mut left: Vec<_> = std::fs::read_dir(&out_parent)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert!(
        left.iter()
            .all(|name| !name.starts_with(".layerfs-export-")),
        "{left:?}"
    );

    unlock_readonly(&source);
    unlock_readonly(&whole);
    let _ = std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755));
    for d in [home, source, out_parent] {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// A bad, missing or hidden `path`, and a file exported onto an existing
/// folder, are refused before anything is written.
#[test]
fn path_refusals_write_nothing() {
    let home = private_home("pathno-home");
    ok(&home, "store.create", &[("name", t("shop"))]);
    let source = tempdir("pathno-src");
    std::fs::write(source.join("a.txt"), "a\n").unwrap();
    std::fs::create_dir(source.join("dir")).unwrap();
    std::fs::write(source.join("dir/c.txt"), "c\n").unwrap();
    ok(
        &home,
        "project.init",
        &[
            ("project", t("shop/app")),
            ("folder", t(&source.display().to_string())),
        ],
    );
    layerfs_store::admin::open::service::with_service(
        &layerfs_store::admin::open::args::OpenArgs {
            home: Some(home.clone()),
            store: Some("shop".to_owned()),
            store_path: Some(paths::store_file(&home, "shop").display().to_string()),
            ..Default::default()
        },
        |service| {
            let call = layerfs_protocol::sdk::SdkCall {
                method: "project.hide_path".to_owned(),
                args: SdkValue::map([("project", t("app")), ("path", t("/dir"))]),
            };
            layerfs_store_service::methods::call(service, &call)
        },
    )
    .unwrap();
    let out_parent = tempdir("pathno-out");
    let dest = out_parent.join("out");
    let refuse = |dest: &Path, path: &str| {
        call(
            &home,
            "project.export",
            &[
                ("project", t("shop/app")),
                ("destination", t(dest.to_str().unwrap())),
                ("path", t(path)),
            ],
        )
        .unwrap_err()
    };
    for path in ["dir", "/dir/", "/a.txt/../dir", "//a.txt", ""] {
        let (code, message) = refuse(&dest, path);
        assert_eq!(code, "InvalidInput", "{path}: {message}");
    }
    for path in ["/missing", "/a.txt/inside"] {
        let (code, message) = refuse(&dest, path);
        assert_eq!(code, "NotFound", "{path}: {message}");
    }
    // a hidden folder and what is under it are not part of the tree
    for path in ["/dir", "/dir/c.txt"] {
        let (code, message) = refuse(&dest, path);
        assert_eq!(code, "NotFound", "{path}: {message}");
        assert!(message.contains("removed"), "{path}: {message}");
        assert!(!dest.exists(), "{path}");
    }
    assert_eq!(std::fs::read_dir(&out_parent).unwrap().count(), 0);

    // a file needs an absent destination: an empty folder stays untouched
    let folder = out_parent.join("folder");
    std::fs::create_dir(&folder).unwrap();
    let (code, message) = refuse(&folder, "/a.txt");
    assert_eq!(code, "Exists", "{message}");
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);
    assert_eq!(std::fs::read_dir(&out_parent).unwrap().count(), 1);

    for d in [home, source, out_parent] {
        let _ = std::fs::remove_dir_all(d);
    }
}
