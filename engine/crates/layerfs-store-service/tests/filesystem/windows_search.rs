//! Assemble the search test inputs by committing to a real Windows
//! Store. Exercise the same saved main Layer and open a fresh reader.
//! This fixture models only the regular files and directories below.
use crate::support::{self, Fixture};
use layerfs_protocol::sdk::SdkValue;
use std::{collections::VecDeque, fs, os::windows::fs::MetadataExt, path::Path};

#[path = "../support/windows_namespace.rs"]
mod windows_namespace;

pub(super) fn populated(label: &str, build: impl FnOnce(&Path) -> usize) -> Fixture {
    let root = std::env::temp_dir();
    assert!(root.is_absolute());
    let directory = root.join(format!("layerfs-walk-{}-{label}", std::process::id()));
    let seed = windows_namespace::empty(directory);
    let source = seed.host.directory.join("tree");
    fs::create_dir(&source).unwrap();
    let count = build(&source);
    let mut changes = Vec::new();
    collect(&source, &mut changes);
    assert_eq!(changes.len(), count);
    seed.fork("seed");
    seed.apply("seed", changes);
    seed.call("branch.publish", vec![("branch", SdkValue::text("seed"))]);

    // Leave the first owner's template alone. The new owner reads the
    // same Store with its own overlay and empty in-process caches.
    let mut host = seed.close();
    host.count = count;
    host.directory = host.directory.join("reader");
    fs::create_dir(&host.directory).unwrap();
    Fixture::open(host)
}

// Follow Project Init's breadth-first order. Assigning serials to an
// entire subtree before its siblings would change the inode page reads
// these cases count. All names in these fixtures are ASCII.
fn collect(source: &Path, changes: &mut Vec<SdkValue>) {
    let mut pending = VecDeque::from([(source.to_owned(), String::new())]);
    while let Some((dir, parent)) = pending.pop_front() {
        let mut entries = fs::read_dir(dir)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name().into_string().unwrap();
            assert!(name.is_ascii());
            let path = format!("{parent}/{name}");
            let meta = entry.metadata().unwrap();
            assert_eq!(
                meta.file_attributes() & 0x400,
                0,
                "reparse point in fixture"
            );
            if meta.is_dir() {
                changes.push(support::operation("mkdir", &path));
                pending.push_back((entry.path(), path));
            } else {
                assert!(meta.is_file());
                changes.push(support::write(&path, fs::read(entry.path()).unwrap()));
            }
        }
    }
}
