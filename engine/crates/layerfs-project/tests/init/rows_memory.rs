//! What an import keeps in memory of the entries of its source.
use crate::support::{self, memory_history::MemoryHistory, memory_metadata, Fixture};
use layerfs_project::NamespaceWork;
use std::{fs, sync::Arc};

/// Names of one file that are safe on every file system the tests run on.
const LINKS: usize = 50_000;

/// Imports `files` names, `folder` in each folder. They are names of few
/// files, which are fast to make: a row is one for each name, whether the
/// file has another or not.
fn import(files: usize, folder: usize) -> NamespaceWork {
    let fixture = Fixture::new(0);
    let mut one = fixture.path.join("none");
    for n in 0..files {
        let directory = fixture.source.join(format!("d{:06}", n / folder));
        if n % folder == 0 {
            fs::create_dir(&directory).unwrap();
        }
        let name = directory.join(format!("name-of-{n:07}"));
        if n % LINKS == 0 {
            fs::write(&name, n.to_string()).unwrap();
            one = name;
        } else {
            fs::hard_link(&one, name).unwrap();
        }
    }
    let storage = support::storage(Arc::new(memory_metadata::MemoryMetadata::default()));
    let work = (fixture.run(&storage, &MemoryHistory::default())).namespace_work;
    assert_eq!(work.entries, 1 + files.div_ceil(folder) + files);
    assert_eq!(work.unique_files + work.regular_aliases, files);
    assert_eq!(work.directory_bindings, work.entries - 1);
    assert_eq!(work.directory_children, folder.max(files.div_ceil(folder)));
    println!("ROWS files={files} folder={folder} {work:?}");
    work
}

#[test]
fn a_file_takes_less_than_200_bytes() {
    for (files, folder) in [(30_000, 100), (100_000, 100_000)] {
        let work = import(files, folder);
        assert!(work.rows_bytes < 200 * files, "{work:?}");
    }
}

/// The same for a million files, in folders and in one, with the sorts.
#[test]
#[ignore = "load: two million names"]
fn a_million_files_take_less_than_200_mb() {
    for folder in [100, 1_000_000] {
        let work = import(1_000_000, folder);
        assert!(work.rows_bytes < 200_000_000, "{work:?}");
    }
}
