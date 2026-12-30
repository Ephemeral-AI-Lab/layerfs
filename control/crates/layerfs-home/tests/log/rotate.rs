//! Log rotation (layerfs-project#180): a log past its size moves once to
//! `<name>.1.<extension>`, replacing an older one. `rotate` renames a log
//! no process holds, before its writer opens it. The size is the caller's
//! argument, so these use a small one; production passes `ROTATE_AT`.
#![cfg(unix)]
use layerfs_home::log::rotate::{rotate, rotated, ROTATE_AT};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

static NEXT: AtomicU32 = AtomicU32::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "layerfs-log-file-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn appender(path: &Path) -> fs::File {
    OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
        .unwrap()
}

fn text(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

#[test]
fn the_size_is_16_mib_and_the_rotated_name_keeps_the_extension() {
    assert_eq!(ROTATE_AT, 16 * 1024 * 1024);
    for (name, to) in [
        (
            "/layerfs/data/log/worker.log",
            "/layerfs/data/log/worker.1.log",
        ),
        ("log/leases.jsonl", "log/leases.1.jsonl"),
        ("run/lfs-x/daemon.log", "run/lfs-x/daemon.1.log"),
        ("trace/calls.jsonl", "trace/calls.1.jsonl"),
        ("plain", "plain.1"),
    ] {
        assert_eq!(rotated(Path::new(name)), Path::new(to));
    }
}

#[test]
fn a_log_rotates_once_past_its_size_and_replaces_the_older_rotated_file() {
    let scratch = Scratch::new("rename");
    let log = scratch.0.join("worker.log");
    let old = scratch.0.join("worker.1.log");
    // no log yet: nothing to rotate, nothing made
    assert!(!rotate(&log, 8).unwrap());
    assert!(!old.exists());
    // at the size, not past it
    fs::write(&log, "12345678").unwrap();
    fs::write(&old, "the oldest\n").unwrap();
    assert!(!rotate(&log, 8).unwrap());
    assert_eq!(text(&log), "12345678");
    assert_eq!(text(&old), "the oldest\n");
    // past it: one rename, the older rotated file replaced
    fs::write(&log, "123456789").unwrap();
    assert!(rotate(&log, 8).unwrap());
    assert!(!log.exists());
    assert_eq!(text(&old), "123456789");
    // once: the next start finds no log past the size
    assert!(!rotate(&log, 8).unwrap());
    assert_eq!(text(&old), "123456789");
    let names: Vec<_> = fs::read_dir(&scratch.0).unwrap().flatten().collect();
    assert_eq!(names.len(), 1, "a log and one rotated file, never a .2");
}

#[test]
fn a_log_is_renamed_before_its_writer_opens_it_never_under_it() {
    let scratch = Scratch::new("at-open");
    let log = scratch.0.join("daemon.log");
    fs::write(&log, "the run before, past the size\n").unwrap();
    let before = fs::metadata(&log).unwrap().ino();
    // the launcher's order: rotate, then open the writer's descriptor
    assert!(rotate(&log, 8).unwrap());
    let mut writer = appender(&log);
    let opened = writer.metadata().unwrap().ino();
    assert_ne!(opened, before, "the writer holds a new file");
    // however much it writes, nothing renames the file it holds: a later
    // look at the size by anyone but a starting launcher is not a rotation
    writer.write_all(b"this run, well past the size\n").unwrap();
    assert_eq!(fs::metadata(&log).unwrap().ino(), opened);
    assert_eq!(text(&log), "this run, well past the size\n");
    assert_eq!(
        text(&rotated(&log)),
        "the run before, past the size\n",
        "the run before is whole in the rotated file"
    );
}
