//! Older homes kept a `generation` file. This build recognises it in a
//! home's layout and moves it as an own entry, but never creates or updates
//! it.
use layerfs_home::disk::layout::Layout;
use layerfs_home::disk::{detect, ensure, open, write_entity};
use layerfs_protocol::sdk::SdkValue;
use std::path::PathBuf;

static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "layerfs-legacy-generation-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn a_legacy_generation_file_opens_and_marks_a_markerless_home() {
    let home = tempdir("home");
    let file = ensure(&home).unwrap();
    std::fs::write(home.join("generation"), "41").unwrap();
    assert_eq!(detect(&home).unwrap(), Layout::Current(file.clone()));
    assert_eq!(open(&home).unwrap(), file);
    // a record write leaves the legacy file alone, and no new one is made
    write_entity(
        &home.join("machine/docker/record.json"),
        &SdkValue::map([("name", SdkValue::text("docker"))]),
    )
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(home.join("generation")).unwrap(),
        "41"
    );
    // a home that lost its marker but still holds the legacy file and a
    // record is DataWithoutMarker, and the marker is not written by a read
    std::fs::remove_file(home.join("layerfs.json")).unwrap();
    assert_eq!(detect(&home).unwrap(), Layout::DataWithoutMarker);
    let refused = ensure(&home).unwrap_err();
    assert_eq!(refused.code, "Unsupported");
    assert_eq!(
        refused.detail.get_text("fix"),
        Some("layerfs home init --adopt")
    );
    assert!(!home.join("layerfs.json").exists());
    std::fs::remove_dir_all(&home).unwrap();
}

/// Only a `generation` file is a home's legacy data: a folder of that name
/// beside a record is foreign, and a folder holding only client folders is
/// a LayerFS root, both told from the one listing.
#[test]
fn a_generation_folder_is_not_home_data() {
    let home = tempdir("folder");
    write_entity(
        &home.join("machine/docker/record.json"),
        &SdkValue::map([("name", SdkValue::text("docker"))]),
    )
    .unwrap();
    std::fs::create_dir(home.join("generation")).unwrap();
    assert_eq!(detect(&home).unwrap(), Layout::Foreign);
    std::fs::remove_dir(home.join("generation")).unwrap();
    std::fs::write(home.join("generation"), "3").unwrap();
    assert_eq!(detect(&home).unwrap(), Layout::DataWithoutMarker);
    std::fs::remove_dir_all(&home).unwrap();
    let root = tempdir("root");
    std::fs::create_dir(root.join("dsh")).unwrap();
    std::fs::create_dir(root.join("home")).unwrap();
    assert_eq!(detect(&root).unwrap(), Layout::Container);
    std::fs::create_dir(root.join("generation")).unwrap();
    assert_eq!(detect(&root).unwrap(), Layout::Foreign);
    std::fs::remove_dir_all(&root).unwrap();
}
