//! #506 E3/E9: one listing finds every Store copy under a remote, with its
//! size, sha256 and heads, pieced ones at their whole size, and skips other
//! files.
use layerfs_store::backup::bucket::{pieces, Limits, Metadata};
use layerfs_store::backup::copy::{list_stores, HEADS};
use layerfs_store::backup::providers::local_folder::LocalFolder;
use std::fs;
use std::path::PathBuf;

#[test]
fn sending_recognizes_only_its_target_with_or_without_legacy_fields() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    use layerfs_protocol::sdk::SdkValue;
    use layerfs_store::backup::copy::link::StoreLink;

    let last = StoreLink::new("old", "create", 12, &[1; 32], None);
    let compact = StoreLink::with_sending(Some(last), "new", 42, &[2; 32]);
    let mut legacy = compact.to_record().clone();
    let marker = legacy.get("sending").unwrap().clone();
    let marker = layerfs_home::disk::with_field(marker, "at", SdkValue::Int(17));
    let marker = layerfs_home::disk::with_field(marker, "bytes", SdkValue::Int(42));
    legacy = layerfs_home::disk::with_field(legacy, "sending", marker);
    for link in [compact, StoreLink::from_record(legacy)] {
        assert_eq!(link.sending("new"), Some([2; 32]));
        assert_eq!(link.sending("old"), None);
        assert_eq!(link.file(), Some("old"));
        assert_eq!(link.bytes(), Some(12));
        assert_eq!(link.sha256(), Some([1; 32]));
    }
}

#[test]
fn list_store_copies() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("remote-copies-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("remote")).unwrap();
    let remote = LocalFolder::new(
        &root.join("remote"),
        Limits {
            max_file: 1000,
            max_request: 1000,
            piece_size: 400,
        },
    )
    .unwrap();
    fs::write(root.join("small"), vec![1u8; 600]).unwrap();
    fs::write(root.join("big"), vec![2u8; 1500]).unwrap();
    let heads = Metadata::from([(HEADS.to_owned(), "ab".repeat(32))]);
    let team = pieces::upload(&remote, "team/store.sqlite", &root.join("small"), &heads).unwrap();
    let big = pieces::upload(
        &remote,
        "big/store.sqlite",
        &root.join("big"),
        &Metadata::new(),
    )
    .unwrap();
    assert_eq!(big.pieces, 4);
    pieces::upload(&remote, "team/notes", &root.join("small"), &Metadata::new()).unwrap();
    pieces::upload(&remote, "loose", &root.join("small"), &Metadata::new()).unwrap();

    let listed = list_stores(&remote).unwrap();
    let shown: Vec<_> = listed
        .iter()
        .map(|c| (c.file.as_str(), c.bytes, c.sha256, c.heads))
        .collect();
    assert_eq!(
        shown,
        [
            ("big", 1500, Some(big.sha256), None),
            ("team", 600, Some(team.sha256), Some([0xab; 32]))
        ]
    );
    fs::remove_dir_all(root).unwrap();
}
