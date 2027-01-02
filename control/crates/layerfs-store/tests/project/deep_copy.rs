//! A worker adds a folder copy however deep it is: with 100 open files, one
//! of 300 folders in each other, counted on a small stack.
use layerfs_home::disk;
use layerfs_home::names::StoreName;
use layerfs_store::backend::sqlite::create::create;
use layerfs_store::data::project::frame::{CopyCounts, InitFrame};
use layerfs_store::data::project::init::{staged, worker::in_worker};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

const ROOT: &str = "LAYERFS_TEST_DEEP_COPY";

#[test]
fn a_deep_copy_is_added_with_few_open_files() {
    let Some(root) = std::env::var_os(ROOT).map(std::path::PathBuf::from) else {
        // the limit is the process's, so this test runs again in its own
        let root = std::env::temp_dir().join(format!("lfs-deep-copy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let status = Command::new("sh")
            .args([
                "-c",
                "ulimit -n 100; exec \"$0\" --exact \"$1\" --nocapture",
            ])
            .arg(std::env::current_exe().unwrap())
            .arg("deep_copy::a_deep_copy_is_added_with_few_open_files")
            .env(ROOT, &root)
            .status()
            .unwrap();
        fs::remove_dir_all(&root).unwrap();
        assert!(status.success());
        return;
    };
    disk::open(&root).unwrap();
    create(&root, "s", None).unwrap();
    let id = "0123456789abcdef";
    let copy = staged::folder(&root, id);
    let deep = copy.join(vec!["d"; 300].join("/"));
    fs::create_dir_all(&deep).unwrap();
    fs::write(deep.join("f"), b"deep").unwrap();
    let counts = CopyCounts {
        entries: 302,
        files: 1,
        bytes: 4,
    };
    let counted = {
        let copy = copy.clone();
        let small = std::thread::Builder::new().stack_size(64 << 10);
        small.spawn(move || staged::counts(&copy)).unwrap().join()
    };
    assert_eq!(counted.unwrap().unwrap(), counts);
    let frame = InitFrame {
        store: StoreName::parse("s").unwrap(),
        name: Some("p".to_owned()),
        staged: id.to_owned(),
        stack: None,
        timeout_ms: Some(60_000),
        store_record: None,
        counts: Some(counts),
    };
    in_worker(&root, &frame).unwrap();
    assert!(!copy.exists(), "the copy is removed");
}
