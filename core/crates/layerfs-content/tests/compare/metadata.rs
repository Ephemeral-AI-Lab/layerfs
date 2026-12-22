//! Metadata equality covers opaque attributes as well as mode and mtime.
//!
//! Two root forms are equal only as one canonical attribute tree; a root form
//! equals an inline row only when its tree holds just the two portable keys
//! with the inline values.

use crate::support::filesystem::{with_objects, CountingProvider, TreeStore};
use layerfs_content::compare::tree::same_inode;
use layerfs_content::filesystem::tree::attribute::{
    build_attribute_tree, emit_value, AttributeEntry, AttributeKey, AttributeReadWork,
    PortableMetadata,
};
use layerfs_content::object::inode_leaf::{InodeKind, InodeMetadata, InodeValue};
use layerfs_content::ObjectId;

const KIND: InodeKind = InodeKind::RegularFile;
const PORTABLE: PortableMetadata = PortableMetadata {
    mode: 0o644,
    mtime_seconds: 7,
    mtime_nanoseconds: 9,
};

/// A root form holding `portable`, plus `user.label` when `opaque` is given.
fn rooted(store: &mut TreeStore, portable: PortableMetadata, opaque: Option<&[u8]>) -> ObjectId {
    let (mode, mtime) = (
        portable.mode_bytes(KIND).unwrap(),
        portable.mtime_bytes().unwrap(),
    );
    let mut fields = vec![
        ("portable", b"mode".as_slice(), mode.as_slice()),
        ("portable", b"mtime".as_slice(), mtime.as_slice()),
    ];
    if let Some(value) = opaque {
        fields.push(("user", b"label", value));
    }
    with_objects(store, |objects| {
        let entries = fields
            .into_iter()
            .map(|(domain, name, value)| {
                Ok(AttributeEntry {
                    key: AttributeKey::new(domain.into(), name.to_vec())?,
                    value_root: emit_value(objects, value)?,
                })
            })
            .collect::<Vec<_>>();
        Ok(build_attribute_tree(objects, entries.into_iter())?.0)
    })
    .unwrap()
}

fn inode(metadata_root: InodeMetadata) -> InodeValue {
    InodeValue {
        kind: KIND,
        namespace_ref_count: 1,
        content_root: ObjectId::for_bytes(b"content"),
        metadata_root,
    }
}

#[test]
fn opaque_attribute_changes_make_inodes_different() {
    let mut store = TreeStore::new();
    let plain = rooted(&mut store, PORTABLE, None);
    let first = rooted(&mut store, PORTABLE, Some(b"first"));
    let second = rooted(&mut store, PORTABLE, Some(b"second"));
    let (plain, first, second) = (
        InodeMetadata::Root(plain),
        InodeMetadata::Root(first),
        InodeMetadata::Root(second),
    );
    let inline = InodeMetadata::Inline(PORTABLE);
    let touched = InodeMetadata::Inline(PortableMetadata {
        mtime_seconds: 8,
        ..PORTABLE
    });
    for (name, left, right, equal) in [
        ("plain root, equal inline", plain, inline, true),
        ("inline, plain root", inline, plain, true),
        ("plain root, other inline", plain, touched, false),
        ("same opaque root", first, first, true),
        ("opaque root, inline", first, inline, false),
        ("inline, opaque root", inline, first, false),
        ("plain root, opaque root", plain, first, false),
        ("two opaque values", first, second, false),
    ] {
        let reader = CountingProvider::new(&store);
        let mut work = AttributeReadWork::default();
        let same = same_inode(&reader, &inode(left), &inode(right), &mut work).unwrap();
        assert_eq!(same, equal, "{name}");
        // A root form's top page is read at most once per comparison.
        for root in [left, right] {
            if let InodeMetadata::Root(root) = root {
                let reads = reader
                    .calls()
                    .iter()
                    .filter(|call| call.contains(&root))
                    .count();
                assert!(reads <= 1, "{name}: {reads} reads of one root page");
            }
        }
        // A tree with an opaque key is unequal to an inline row unread.
        if matches!(
            (left, right),
            (InodeMetadata::Inline(_), _) | (_, InodeMetadata::Inline(_))
        ) && [left, right].contains(&first)
        {
            assert_eq!(work.values_read, 0, "{name}");
        }
    }
}
