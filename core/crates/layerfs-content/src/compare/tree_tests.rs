use std::cell::RefCell;

use super::*;
use crate::filesystem::tree::attribute::{
    build_attribute_tree, emit_value, AttributeEntry, AttributeKey, PortableMetadata,
};
use crate::filesystem::FilesystemObjects;
use crate::object::inode_leaf::InodeMetadata;
use crate::object::{FinalizedConsumer, FinalizedObject};

#[derive(Default)]
struct Objects(RefCell<BTreeMap<ObjectId, Vec<u8>>>);

impl AuthenticatedObjects for Objects {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        let objects = self.0.borrow();
        ids.iter()
            .map(|id| objects.get(id).cloned().ok_or(ContentError::MissingObject))
            .collect()
    }
}

impl FinalizedConsumer for &Objects {
    fn accept(&mut self, object: FinalizedObject) -> ContentResult<()> {
        let parts = object.into_parts();
        self.0.borrow_mut().insert(parts.id, parts.canonical);
        Ok(())
    }
}

#[test]
fn opaque_attribute_changes_make_inodes_different() {
    let store = Objects::default();
    let mut sink = &store;
    let mut objects = FilesystemObjects::new(&store, &mut sink);
    let kind = InodeKind::RegularFile;
    let portable = PortableMetadata {
        mode: 0o644,
        mtime_seconds: 7,
        mtime_nanoseconds: 9,
    };
    let mode = portable.mode_bytes(kind).unwrap();
    let mtime = portable.mtime_bytes().unwrap();
    let mut rooted = |opaque: Option<&[u8]>| {
        let mut fields = vec![
            ("portable", b"mode".as_slice(), mode.as_slice()),
            ("portable", b"mtime".as_slice(), mtime.as_slice()),
        ];
        if let Some(value) = opaque {
            fields.push(("user", b"label", value));
        }
        let entries = fields
            .into_iter()
            .map(|(domain, name, value)| {
                Ok(AttributeEntry {
                    key: AttributeKey::new(domain.into(), name.to_vec())?,
                    value_root: emit_value(&mut objects, value)?,
                })
            })
            .collect::<ContentResult<Vec<_>>>()
            .unwrap();
        InodeMetadata::Root(
            build_attribute_tree(&mut objects, entries.into_iter().map(Ok))
                .unwrap()
                .0,
        )
    };
    let plain = rooted(None);
    let first = rooted(Some(b"first"));
    let second = rooted(Some(b"second"));
    let inline = InodeMetadata::Inline(portable);
    let inode = |metadata_root| InodeValue {
        kind,
        namespace_ref_count: 1,
        content_root: ObjectId::for_bytes(b"content"),
        metadata_root,
    };
    for (left, right, equal) in [
        (plain, inline, true),
        (first, first, true),
        (first, inline, false),
        (inline, first, false),
        (plain, first, false),
        (first, second, false),
    ] {
        let mut work = crate::filesystem::tree::attribute::AttributeReadWork::default();
        assert_eq!(
            same_inode(&store, &inode(left), &inode(right), &mut work).unwrap(),
            equal,
            "metadata comparison for {left:?} and {right:?}"
        );
    }
}
