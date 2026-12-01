//! `project delete`'s removal of a home entry with no record: a real folder
//! with no record goes, under the home lock; an entry on record (valid or
//! unreadable), a symlink and a missing entry are left alone.
use layerfs_home::disk::{paths, private_dir, write_record};
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::data::project::record::intent::remove_unrecorded_entry;
use std::path::{Path, PathBuf};

static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

struct Home(PathBuf);
impl Home {
    fn new(tag: &str) -> Self {
        let home = std::env::temp_dir().join(format!(
            "layerfs-project-unrecorded-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&home);
        layerfs_home::disk::layout::create(&home).unwrap();
        Home(home)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn entry(home: &Path, name: &str) -> PathBuf {
    let entry = paths::project_dir(home, "shop", name);
    private_dir(&entry).unwrap();
    std::fs::write(entry.join("leftover"), b"x").unwrap();
    entry
}

#[test]
fn a_real_folder_with_no_record_is_removed() {
    let home = Home::new("remove");
    let orphan = entry(home.path(), "orphan");
    assert!(remove_unrecorded_entry(home.path(), "shop", "orphan").unwrap());
    assert!(!orphan.exists(), "the entry is gone");
}

#[test]
fn an_entry_on_record_valid_or_unreadable_is_left_alone() {
    let home = Home::new("record");
    let held = entry(home.path(), "held");
    let record = paths::project_record(home.path(), "shop", "held");
    write_record(&record, &SdkValue::map([("name", SdkValue::text("held"))])).unwrap();
    assert!(!remove_unrecorded_entry(home.path(), "shop", "held").unwrap());
    assert!(held.exists());
    std::fs::write(&record, "{not json").unwrap();
    assert!(!remove_unrecorded_entry(home.path(), "shop", "held").unwrap());
    assert!(held.exists(), "an unreadable record is still on record");
}

#[test]
fn a_symlink_and_a_missing_entry_are_left_alone() {
    let home = Home::new("link");
    let target = home.path().join("target");
    private_dir(&target).unwrap();
    let linked = paths::project_dir(home.path(), "shop", "linked");
    private_dir(linked.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&target, &linked).unwrap();
    assert!(!remove_unrecorded_entry(home.path(), "shop", "linked").unwrap());
    assert!(linked.exists() && target.exists());
    assert!(!remove_unrecorded_entry(home.path(), "shop", "none").unwrap());
}
