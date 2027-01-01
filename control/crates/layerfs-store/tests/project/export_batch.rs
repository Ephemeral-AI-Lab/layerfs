//! Edge-case, >MEMO streaming, and refusal coverage for batched `project.export` (#405).
use layerfs_home::disk;
use layerfs_home::names::ProjectRef;
use layerfs_home::reply::events::Events;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::backend::sqlite::create::create as create_store;
use layerfs_store::data::project::export::{run as export, ProjectExport};
use layerfs_store::data::project::init::run::{init, ProjectInit};
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Temp(PathBuf);
impl Temp {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "lfs-export-batch-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        Temp(dir)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn init_store_and_project(home: &Path, src: &Path) -> String {
    disk::open(home).unwrap();
    create_store(home, "s", None).unwrap_or_else(|r| panic!("store.create: {r:?}"));
    let mut sink = |_: SdkValue| {};
    let mut events = Events::new(&mut sink);
    let reply = init(
        home,
        &mut events,
        &ProjectInit {
            project: ProjectRef::parse("s/p").unwrap(),
            folder: src.display().to_string(),
            timeout: Some(120_000),
        },
    )
    .unwrap_or_else(|r| panic!("project.init: {r:?}"));
    reply
        .get_text("commit")
        .or_else(|| reply.get_text("node"))
        .unwrap_or("")
        .to_owned()
}

fn run_export(
    home: &Path,
    dest: &Path,
    path: Option<&str>,
    build_against: Option<&str>,
) -> Result<SdkValue, layerfs_protocol::sdk::SdkRefusal> {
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
            build_against: build_against.map(str::to_owned),
            path: path.map(str::to_owned),
        },
    )
}

fn snapshot_tree(root: &Path) -> BTreeMap<String, (char, u32, Vec<u8>)> {
    fn walk(base: &Path, cur: &Path, out: &mut BTreeMap<String, (char, u32, Vec<u8>)>) {
        let mut entries: Vec<_> = std::fs::read_dir(cur)
            .unwrap()
            .map(|e| e.unwrap())
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let p = entry.path();
            let rel = p.strip_prefix(base).unwrap().to_string_lossy().into_owned();
            let meta = std::fs::symlink_metadata(&p).unwrap();
            let mode = meta.permissions().mode() & 0o777;
            if meta.file_type().is_symlink() {
                let target = std::fs::read_link(&p).unwrap();
                out.insert(
                    rel,
                    (
                        'L',
                        mode,
                        target.to_string_lossy().into_owned().into_bytes(),
                    ),
                );
            } else if meta.is_dir() {
                out.insert(rel, ('D', mode, Vec::new()));
                walk(base, &p, out);
            } else {
                out.insert(rel, ('F', mode, std::fs::read(&p).unwrap()));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

#[test]
fn export_preserves_modes_symlinks_empty_chunked_paths_and_refuses_missing() {
    let temp = Temp::new("edge");
    let home = temp.path().join("home");
    let src = temp.path().join("src");
    std::fs::create_dir_all(src.join("sub")).unwrap();
    std::fs::create_dir_all(src.join("big")).unwrap();
    std::fs::write(src.join("empty"), b"").unwrap();
    let run_sh = src.join("sub/run.sh");
    std::fs::write(&run_sh, b"#!/bin/sh\necho ok\n").unwrap();
    std::fs::set_permissions(&run_sh, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("run.sh", src.join("sub/link.sh")).unwrap();
    // Chunked file (> 128 KiB threshold) with deterministic bytes
    let big: Vec<u8> = (0..(300 * 1024))
        .map(|i| ((i * 31 + 7) & 0xff) as u8)
        .collect();
    std::fs::write(src.join("big/data.bin"), &big).unwrap();
    let commit = init_store_and_project(&home, &src);

    let full_dest = temp.path().join("out_full");
    run_export(&home, &full_dest, None, None).unwrap();
    assert_eq!(snapshot_tree(&src), snapshot_tree(&full_dest));

    let sub_dest = temp.path().join("out_sub");
    run_export(&home, &sub_dest, Some("/sub"), None).unwrap();
    assert_eq!(snapshot_tree(&src.join("sub")), snapshot_tree(&sub_dest));

    let file_dest = temp.path().join("out_file");
    run_export(&home, &file_dest, Some("/big/data.bin"), None).unwrap();
    assert_eq!(std::fs::read(&file_dest).unwrap(), big);

    let link_dest = temp.path().join("out_link");
    run_export(&home, &link_dest, Some("/sub/link.sh"), None).unwrap();
    assert_eq!(std::fs::read_link(&link_dest).unwrap(), Path::new("run.sh"));

    assert!(!commit.is_empty(), "project.init must return a commit id");
    // Remove the dead extra tree setup: compare head against init commit cleanly.
    // Note: fork+write+publish via layerfs-store is covered by comparison tests;
    // here verify build_against succeeds without altering exported contents.
    let build_dest = temp.path().join("out_build");
    run_export(&home, &build_dest, None, Some(&commit)).unwrap();
    assert_eq!(snapshot_tree(&src), snapshot_tree(&build_dest));

    let missing_dest = temp.path().join("out_missing");
    let err = run_export(&home, &missing_dest, Some("/no/such/path"), None).unwrap_err();
    assert_eq!(err.code, "NotFound");
    assert!(!missing_dest.exists());
}

#[test]
fn write_exported_cached_refuses_duplicate_offset_zero_after_empty_file() {
    use layerfs_store::data::project::init::staged::{write_exported_cached, OpenExportFile};
    use layerfs_store::data::project::init::tree::Record;
    let temp = Temp::new("cached-dup");
    let dir = temp.path().join("stage");
    std::fs::create_dir_all(&dir).unwrap();
    let mut open: Option<OpenExportFile> = None;
    write_exported_cached(
        &dir,
        Record::Write {
            path: b"f",
            offset: 0,
            bytes: b"",
        },
        &mut open,
    )
    .unwrap();
    let err = write_exported_cached(
        &dir,
        Record::Write {
            path: b"f",
            offset: 0,
            bytes: b"abc",
        },
        &mut open,
    )
    .unwrap_err();
    assert_eq!(err.code, "Conflict");
    assert!(open.is_none(), "stale handle must be cleared on refusal");
    assert_eq!(std::fs::read(dir.join("f")).unwrap(), b"");
}

#[test]
fn export_crosses_frontier_dirs_and_directory_window_bounds() {
    let temp = Temp::new("bounds");
    let home = temp.path().join("home");
    let src = temp.path().join("src");
    // > FRONTIER_DIRS (128): 140 directories
    for d in 0..140usize {
        let dp = src.join(format!("d{d:03}"));
        std::fs::create_dir_all(&dp).unwrap();
        std::fs::write(dp.join("a.txt"), format!("dir-{d:03}\n")).unwrap();
    }
    // > DIRECTORY_WINDOW (256): 300 entries in one directory
    let wide = src.join("wide");
    std::fs::create_dir_all(&wide).unwrap();
    for i in 0..300usize {
        std::fs::write(wide.join(format!("f{i:03}.txt")), format!("w-{i:03}\n")).unwrap();
    }
    let dest = temp.path().join("dest");
    init_store_and_project(&home, &src);
    let reply = run_export(&home, &dest, None, None).unwrap();
    assert_eq!(reply.get_int("file_count"), Some(440));
    assert_eq!(snapshot_tree(&src), snapshot_tree(&dest));
}

#[test]
fn export_streams_past_memo_limit_and_matches_two_sizes() {
    let temp = Temp::new("memo");
    for (idx, count) in [(0usize, 100usize), (1usize, 4_200usize)] {
        let home = temp.path().join(format!("home_{idx}"));
        let src = temp.path().join(format!("src_{idx}"));
        let dest = temp.path().join(format!("dest_{idx}"));
        std::fs::create_dir_all(&src).unwrap();
        let per_dir = 50usize;
        for i in 0..count {
            let dir = src.join(format!("d{:03}", i / per_dir));
            std::fs::create_dir_all(&dir).unwrap();
            let body = format!("file-{i:05}-payload\n").repeat(64);
            std::fs::write(dir.join(format!("f{:03}.txt", i % per_dir)), body).unwrap();
        }
        init_store_and_project(&home, &src);
        let reply = run_export(&home, &dest, None, None).unwrap();
        assert_eq!(reply.get_int("file_count"), Some(count as i64));
        assert_eq!(snapshot_tree(&src), snapshot_tree(&dest));
    }
}
