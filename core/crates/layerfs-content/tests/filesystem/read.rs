//! Logical reads: resolve, stat, list, readlink and bounded pagination.

use crate::support;

use layerfs_content::file::mapping::{emit_file_state, ExtentBuilder};
use layerfs_content::filesystem::name::symlink::SymlinkTarget;
use layerfs_content::filesystem::root::{
    profile_id, scope_for_seed, FilesystemRoot, FilesystemRootId,
};
use layerfs_content::filesystem::tree::directory::codec::{encode_directory_page, DirectoryPage};
use layerfs_content::filesystem::tree::directory::read::{
    lookup_directories, lookup_many, DirectoryReadWork,
};
use layerfs_content::filesystem::tree::inode::codec::{encode_inode_page, InodePage};
use layerfs_content::filesystem::tree::pages::decoded::DecodedPages;
use layerfs_content::filesystem::{
    DirectoryRoot, DirectoryUpdate, FilesystemRead, InodeUpdate, LogicalPath, PathName,
};
use layerfs_content::object::inode_leaf::{InodeKind, InodeValue};
use layerfs_content::{
    read_range, AuthenticatedObjects, ConstructionPolicy, ContentError, ContentResult, ObjectId,
    ObjectRole,
};
use std::cell::Cell;
use support::filesystem::{synthetic, value, Session, TreeStore};

fn name(value: &str) -> PathName {
    PathName::new(value).expect("name")
}

fn file(content: &str) -> InodeValue {
    value(
        InodeKind::RegularFile,
        synthetic(content),
        synthetic("read/meta"),
    )
}

fn directory() -> InodeValue {
    value(
        InodeKind::Directory,
        synthetic("read/unused"),
        synthetic("read/dir-meta"),
    )
}

/// A directory with `count` files named `e0000..`, plus one symlink.
fn wide(count: usize) -> (Session, u64, Vec<u64>) {
    let mut session = Session::new(1).expect("empty");
    let d = session.allocate();
    let mut serials = Vec::new();
    for _ in 0..count {
        serials.push(session.allocate());
    }
    let link = session.allocate();
    let mut changes = vec![(name("d"), Some(d)), (name("z-link"), Some(link))];
    changes.sort_by(|left, right| left.0.cmp(&right.0));
    let mut inodes = vec![InodeUpdate {
        serial: d,
        value: directory(),
    }];
    let mut new = vec![d];
    for (index, serial) in serials.iter().enumerate() {
        inodes.push(InodeUpdate {
            serial: *serial,
            value: file(&format!("read/content-{index:04}")),
        });
        new.push(*serial);
    }
    inodes.push(InodeUpdate {
        serial: link,
        value: value(
            InodeKind::Symlink,
            synthetic("read/link-target"),
            synthetic("read/link-meta"),
        ),
    });
    new.push(link);
    inodes.sort_by_key(|update| update.serial);
    new.sort_unstable();
    let mut directories = vec![
        DirectoryUpdate { parent: 1, changes },
        DirectoryUpdate {
            parent: d,
            changes: serials
                .iter()
                .enumerate()
                .map(|(index, serial)| (name(&format!("e{index:04}")), Some(*serial)))
                .collect(),
        },
    ];
    directories.sort_by_key(|update| update.parent);
    session
        .apply(&directories, &inodes, &new)
        .expect("wide tree");
    (session, d, serials)
}

#[test]
fn resolve_stat_and_list_agree_on_the_same_tree() {
    let (session, d, serials) = wide(7);
    let mut read = session.read().expect("reader");
    assert_eq!(
        read.stat(&LogicalPath::root()).expect("root").kind,
        InodeKind::Directory
    );
    assert_eq!(
        read.resolve(&LogicalPath::new("d").unwrap())
            .expect("resolve d")
            .serial,
        d
    );
    let page = read
        .list(&LogicalPath::new("d").unwrap(), None, 3, 8192)
        .expect("first page");
    assert_eq!(page.entries.len(), 3);
    assert_eq!(page.entries[0].0.as_str(), "e0000");
    assert!(page.continuation.is_some());
    let next = read
        .list(
            &LogicalPath::new("d").unwrap(),
            page.continuation.as_ref(),
            3,
            8192,
        )
        .expect("second page");
    assert_eq!(next.entries[0].0.as_str(), "e0003");
    assert_eq!(
        page.entries
            .iter()
            .chain(next.entries.iter())
            .map(|(_, serial)| *serial)
            .collect::<Vec<_>>(),
        serials[..6].to_vec()
    );
    assert!(matches!(
        read.list(&LogicalPath::new("d/e0000").unwrap(), None, 3, 8192),
        Err(ContentError::WrongLogicalRole)
    ));
    // An unbound name is a *logical* absence and never provider absence: the
    // tree was read successfully and the name is not in it. `MissingObject` here
    // would collapse "this path does not exist" into "the provider does not hold
    // an object this tree names", which the provider contract forbids.
    assert!(matches!(
        read.stat(&LogicalPath::new("d/absent").unwrap()),
        Err(ContentError::PathNotFound)
    ));
    assert!(matches!(
        read.stat(&LogicalPath::new("d/e0000/deeper").unwrap()),
        Err(ContentError::InvalidRecord(_))
    ));
}

/// The two absences are different answers, and this is the test that says so.
///
/// A name no directory binds is a **logical** absence: the tree was read
/// successfully and the name is not in it. A provider that does not hold an
/// object the tree names is a **provider** absence. `object::access`,
/// `cas::provider`, `error::MissingObject` and `architecture/01-boundary.md` all
/// state that these must stay distinguishable - "the object is not here" and
/// "this path does not exist" must not collapse into one error, because only the
/// first is a legitimate reason for a caller to choose a different
/// representation. Before this test, `FilesystemRead::resolve` answered both with
/// `MissingObject`.
#[test]
fn an_unbound_name_is_not_provider_absence() {
    let (session, _d, _serials) = wide(3);

    // The tree reads fine and the name is simply not bound.
    let mut read = session.read().expect("reader");
    let unbound = read
        .stat(&LogicalPath::new("d/absent").unwrap())
        .expect_err("an unbound name must not resolve");
    assert_eq!(unbound, ContentError::PathNotFound);

    // A provider that does not hold the tree's own root object is the other
    // class, and it is not the answer above.
    let empty = support::filesystem::TreeStore::new();
    // Matched rather than `expect_err`: `FilesystemRead` is deliberately not
    // `Debug`, and a reader that printed its own state would be a second way to
    // read the tree.
    let missing = match layerfs_content::filesystem::FilesystemRead::new(
        &empty,
        layerfs_content::filesystem::FilesystemRootId(session.root),
    ) {
        Ok(_) => panic!("an empty provider cannot serve the root"),
        Err(error) => error,
    };
    assert_eq!(missing, ContentError::MissingObject);
    assert_ne!(
        missing, unbound,
        "provider absence and an unbound name must not be the same answer"
    );
}

/// A serial a directory binds and the inode table does not hold is a **logical**
/// absence, and this is the test that says which class it is.
///
/// `FilesystemRead::inode` answered it with `MissingObject`, which `error.rs`
/// reserves for the provider and for nothing else. The two classes come from
/// different layers and they are not the same answer:
///
/// * a serial the table does not hold is a **lookup miss** — `inode::read::lookup`
///   returns `Ok(None)` for it, and its own module doc says so: *"an absent serial is
///   reported as absent rather than as a missing object"*;
/// * a provider that does not hold an object the walk names is `Err(MissingObject)`
///   from the reader itself, and it never reaches the line this test is about.
///
/// The tree is built by hand because no public operation can produce it:
/// `validate.rs` refuses a directory binding with no inode record
/// (`InvalidRecord("directory bindings missing")`), which is why this class had to be
/// pinned by a test rather than observed. The reference tree answers the analogous
/// site the same way (`tree/inode/table.rs`: `inode_record_lookup(...)?`
/// `.ok_or(CoreError::PathNotFound)?`).
#[test]
fn a_serial_the_table_lacks_is_not_provider_absence() {
    // The directory binds `x` to a serial the inode table will not hold. The table
    // holds the root inode and nothing else, so the miss is a serial above its
    // maximum rather than a page that could not be read.
    const BOUND: u64 = 7;
    let scope = scope_for_seed([0x5a; 32]);
    let mut store = TreeStore::new();
    let directory_root = store.insert(
        ObjectRole::DirectoryLeaf,
        encode_directory_page(&DirectoryPage::Leaf {
            entries: vec![(name("x"), BOUND)],
        })
        .expect("a one-row directory page encodes"),
    );
    let table_root = store.insert(
        ObjectRole::InodeLeaf,
        encode_inode_page(&InodePage::Leaf {
            entries: vec![(
                1,
                value(
                    InodeKind::Directory,
                    directory_root,
                    synthetic("read/root-metadata"),
                ),
            )],
        })
        .expect("a one-row inode page encodes"),
    );
    let root = store.insert(
        ObjectRole::FilesystemRoot,
        FilesystemRoot::new(profile_id(), scope, 1, table_root)
            .expect("a root over its own table")
            .encode()
            .expect("the root encodes"),
    );

    // The walk reads the root, finds `x` bound, and demands an inode record the
    // table does not hold. That is an absent inode, not an absent object.
    let mut read = layerfs_content::filesystem::FilesystemRead::new(&store, FilesystemRootId(root))
        .expect("the root is present, so the reader opens");
    let absent = read
        .stat(&LogicalPath::new("x").unwrap())
        .expect_err("a serial the table lacks must not resolve");
    assert_eq!(
        absent,
        ContentError::PathNotFound,
        "a serial the inode table does not hold is a logical absence"
    );

    // The other class, in the same test: a provider that does not hold the tree's
    // own root object. Matched rather than `expect_err`, because `FilesystemRead`
    // is deliberately not `Debug`.
    let empty = TreeStore::new();
    let missing =
        match layerfs_content::filesystem::FilesystemRead::new(&empty, FilesystemRootId(root)) {
            Ok(_) => panic!("an empty provider cannot serve the root"),
            Err(error) => error,
        };
    assert_eq!(missing, ContentError::MissingObject);
    assert_ne!(
        missing, absent,
        "provider absence and an inode the table lacks must not be the same answer"
    );
}

#[test]
fn listing_is_bounded_by_bytes_as_well_as_count() {
    let (session, _d, _serials) = wide(20);
    let mut read = session.read().expect("reader");
    let path = LogicalPath::new("d").unwrap();
    let by_count = read.list(&path, None, 5, 8192).expect("count bound");
    assert_eq!(by_count.entries.len(), 5);
    // Each name is `e0000` (5 bytes) plus a 2-byte prefix and an 8-byte serial.
    let by_bytes = read.list(&path, None, 64, 15).expect("byte bound");
    assert_eq!(by_bytes.entries.len(), 1, "one 15-byte row fits exactly");
    // A byte bound that cannot fit one row is a refusal, not an exhausted
    // directory: an empty page with no continuation is what the end of a
    // listing looks like, and returning it here would be indistinguishable
    // from it. The 15-byte case above fits exactly and must keep working.
    assert!(matches!(
        read.list(&path, None, 64, 1),
        Err(ContentError::ObjectLimitExceeded { limit: 1, .. })
    ));
    for bound in 1..15_usize {
        assert!(
            matches!(
                read.list(&path, None, 64, bound),
                Err(ContentError::ObjectLimitExceeded { limit, .. }) if limit == bound
            ),
            "a {bound}-byte bound cannot fit one row and must be refused"
        );
    }
    assert!(matches!(
        read.list(&path, None, 0, 8192),
        Err(ContentError::InvalidRecord("listing limit"))
    ));
    // A resumed listing never repeats or skips an entry.
    let mut after = None;
    let mut observed = Vec::new();
    loop {
        let page = read.list(&path, after.as_ref(), 4, 8192).expect("page");
        observed.extend(
            page.entries
                .iter()
                .map(|(name, _)| name.as_str().to_owned()),
        );
        match page.continuation {
            Some(next) => after = Some(next),
            None => break,
        }
    }
    assert_eq!(observed.len(), 20);
    assert!(observed.windows(2).all(|pair| pair[0] < pair[1]));
}

#[test]
fn repeated_and_shared_demands_keep_order_and_cardinality() {
    let (session, _d, serials) = wide(60);
    let mut read = session.read().expect("reader");
    let names = vec![
        name("e0000"),
        name("e0030"),
        name("e0000"),
        name("absent"),
        name("e0059"),
    ];
    let found = read
        .lookup_names(&LogicalPath::root(), &names)
        .expect("batch lookup");
    assert_eq!(found.len(), names.len());
    assert_eq!(found[0], None, "the names live in /d, not in the root");
    let found = read
        .lookup_names(&LogicalPath::new("d").unwrap(), &names)
        .expect("batch lookup");
    assert_eq!(found[0], Some(serials[0]));
    assert_eq!(found[2], Some(serials[0]), "a duplicate demand repeats");
    assert_eq!(found[3], None);
    assert_eq!(found[4], Some(serials[59]));
    // A batch of inode demands shares its waves and keeps order.
    let order = vec![serials[5], serials[0], serials[59], 999_999];
    let values = read.lookup_inodes(&order).expect("inode batch");
    assert_eq!(
        values[0].expect("value").content_root,
        synthetic("read/content-0005")
    );
    assert_eq!(
        values[1].expect("value").content_root,
        synthetic("read/content-0000")
    );
    assert_eq!(values[3], None, "an absent serial is absent, not missing");
}

/// Counts demands, and refuses one that names a page twice.
struct Once<'a> {
    inner: &'a TreeStore,
    pages: Cell<usize>,
    demands: Cell<usize>,
}
impl AuthenticatedObjects for Once<'_> {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        let distinct: std::collections::BTreeSet<_> = ids.iter().collect();
        assert_eq!(distinct.len(), ids.len(), "a page asked for twice at once");
        self.pages.set(self.pages.get() + ids.len());
        self.demands.set(self.demands.get() + 1);
        self.inner.read_canonical_batch(ids)
    }
}

#[test]
fn names_of_several_directories_descend_together_and_share_pages() {
    const COUNT: usize = 3_000;
    let (mut session, d, serials) = wide(COUNT);
    // A second directory with the same names and one more: other pages at
    // its end and root, the same ones before.
    let twin = session.allocate();
    let mut changes: Vec<_> = serials
        .iter()
        .enumerate()
        .map(|(index, serial)| (name(&format!("e{index:04}")), Some(*serial)))
        .collect();
    changes.push((name("f"), Some(serials[7])));
    session
        .apply(
            &[
                DirectoryUpdate {
                    parent: 1,
                    changes: vec![(name("twin"), Some(twin))],
                },
                DirectoryUpdate {
                    parent: twin,
                    changes,
                },
            ],
            &[InodeUpdate {
                serial: twin,
                value: directory(),
            }],
            &[twin],
        )
        .expect("twin");
    let roots: Vec<DirectoryRoot> = {
        let mut read = session.read().expect("reader");
        let found = read.lookup_inodes(&[d, twin]).expect("directories");
        let root = |value: Option<InodeValue>| DirectoryRoot(value.expect("value").content_root);
        found.into_iter().map(root).collect()
    };
    assert_ne!(roots[0], roots[1]);
    let once = |inner| Once {
        inner,
        pages: Cell::new(0),
        demands: Cell::new(0),
    };
    let work = &mut DirectoryReadWork::default();
    // Unsorted, repeated, absent and past the last name, in both.
    let demands: Vec<(DirectoryRoot, PathName)> = vec![
        (roots[1], name("f")),
        (roots[0], name("e0001")),
        (roots[1], name("e0001")),
        (roots[0], name("f")),
        (roots[1], name("e0001")),
        (roots[0], name("absent")),
        (roots[1], name("zzz")),
        (roots[0], name("e2999")),
    ];
    let reader = once(&session.store);
    let found = lookup_directories(&reader, &demands, work).expect("lookup");
    let expected = [
        Some(serials[7]),
        Some(serials[1]),
        Some(serials[1]),
        None,
        Some(serials[1]),
        None,
        None,
        Some(serials[2_999]),
    ];
    assert_eq!(found, expected);
    assert_eq!(work.names_resolved, demands.len() as u64);
    // The same answers as one directory at a time, for fewer demands; the
    // first leaf, which both hold, is read once.
    let apart = once(&session.store);
    for ((root, name), found) in demands.iter().zip(&found) {
        let names = std::slice::from_ref(name);
        let work = &mut DirectoryReadWork::default();
        let single = lookup_many(&apart, *root, names, work).expect("lookup");
        assert_eq!(single, [*found]);
    }
    assert_eq!(reader.demands.get() as u64, work.read_waves);
    assert!(reader.demands.get() < 4, "one demand a level");
    let first = [(roots[0], name("e0001")), (roots[1], name("e0001"))];
    let reader = once(&session.store);
    lookup_directories(&reader, &first, &mut DirectoryReadWork::default()).expect("lookup");
    assert_eq!((reader.demands.get(), reader.pages.get()), (2, 3));
    // The wave cap counts distinct pages, not names. Both edges into the
    // shared leaf still count as visits, even with more than a wave of names.
    let repeated: Vec<_> = first.iter().cycle().take(4097).cloned().collect();
    let shared = once(&session.store);
    let mut work = DirectoryReadWork::default();
    let found = lookup_directories(&shared, &repeated, &mut work).expect("shared leaf");
    assert_eq!(found, vec![Some(serials[1]); repeated.len()]);
    assert_eq!((shared.demands.get(), shared.pages.get()), (2, 3));
    assert_eq!((work.pages_read, work.names_resolved), (4, 4097));
    assert_eq!(
        lookup_directories(&reader, &[], &mut DirectoryReadWork::default()).expect("none"),
        []
    );
}

#[test]
fn a_symlink_reads_back_its_exact_stored_target() {
    let mut session = Session::new(1).expect("empty");
    let link = session.allocate();
    let mut target_bytes = vec![0x2f];
    target_bytes.extend_from_slice("target/path".as_bytes());
    let target = SymlinkTarget::new(target_bytes.clone()).expect("target");
    let canonical = target.encode().expect("encode");
    let id = session
        .store
        .insert(layerfs_content::ObjectRole::Symlink, canonical);
    session
        .apply(
            &[DirectoryUpdate {
                parent: 1,
                changes: vec![(name("s"), Some(link))],
            }],
            &[InodeUpdate {
                serial: link,
                value: value(InodeKind::Symlink, id, synthetic("read/meta")),
            }],
            &[link],
        )
        .expect("symlink");
    let mut read = session.read().expect("reader");
    let observed = read
        .readlink(&LogicalPath::new("s").unwrap())
        .expect("readlink");
    assert_eq!(observed.as_bytes(), target_bytes.as_slice());
    // A non-symlink is refused, and a malformed stored target is rejected.
    assert!(matches!(
        read.readlink(&LogicalPath::root()),
        Err(ContentError::WrongLogicalRole)
    ));
    let mut damaged = vec![0_u8; 8];
    damaged.extend_from_slice(b"LFS4LNK\0");
    assert!(SymlinkTarget::decode(&damaged).is_err());
    assert!(SymlinkTarget::new(vec![0]).is_err());
    assert!(SymlinkTarget::new(vec![b'x'; 4097]).is_err());
    let _ = ObjectId::for_bytes(b"unused");
}

struct Keeping<'a>(Option<&'a TreeStore>, DecodedPages);

impl AuthenticatedObjects for Keeping<'_> {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        let store = self.0.expect("unexpected cache miss");
        store.read_canonical_batch(ids)
    }

    fn decoded_pages(&self) -> Option<&DecodedPages> {
        Some(&self.1)
    }
}

#[test]
fn one_inode_checks_the_shared_batch_before_decoding() {
    use layerfs_content::filesystem::tree::entries::TreeTable;
    use std::sync::Arc;

    struct Replies {
        root: ObjectId,
        count: usize,
        called: Cell<bool>,
    }

    impl AuthenticatedObjects for Replies {
        fn read_canonical_batch(&self, _: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
            panic!("expected the shared batch override")
        }

        fn read_canonical_shared(&self, _: ObjectId) -> ContentResult<Arc<Vec<u8>>> {
            panic!("expected a batch even for one serial")
        }

        fn read_canonical_shared_batch(
            &self,
            ids: &[ObjectId],
        ) -> ContentResult<Vec<Arc<Vec<u8>>>> {
            assert_eq!(ids, &[self.root]);
            assert!(!self.called.replace(true));
            // Malformed pages must not hide a wrong reply count.
            Ok((0..self.count).map(|_| Arc::default()).collect())
        }
    }

    let (session, _, serials) = wide(1);
    let table = TreeTable::open(&session.store, FilesystemRootId(session.root)).unwrap();
    for returned in [0, 2] {
        let reader = Replies {
            root: table.table.root,
            count: returned,
            called: Cell::new(false),
        };
        assert_eq!(
            table.value(&reader, 0),
            Err(ContentError::InvalidRecord("inode serial"))
        );
        assert!(!reader.called.get());
        assert_eq!(
            table.value(&reader, serials[0]),
            Err(ContentError::BatchCardinality {
                requested: 1,
                returned,
            })
        );
        assert!(reader.called.get());
    }
}

#[test]
fn concurrent_point_and_batch_hits_share_the_warm_inode_pages() {
    use layerfs_content::filesystem::tree::entries::TreeTable;

    let (session, _, serials) = wide(200);
    let table = TreeTable::open(&session.store, FilesystemRootId(session.root)).unwrap();
    let mut reader = Keeping(Some(&session.store), DecodedPages::new(192_000));
    let ids = [serials[199], serials[0], serials[199], u64::MAX];
    let values = table.values(&reader, &ids).unwrap();
    let first = synthetic("read/content-0000");
    let last = synthetic("read/content-0199");
    assert_eq!(values[0].unwrap().content_root, last);
    assert_eq!(values[1].unwrap().content_root, first);
    assert_eq!(values[2], values[0]);
    assert_eq!(values[3], None);
    let mut expected = reader.1.work();
    assert_eq!((expected.pages, expected.misses, expected.hits), (3, 3, 0));
    assert!(expected.charged > 0);
    reader.0 = None;

    let start = std::sync::RwLock::new(());
    std::thread::scope(|scope| {
        // Release readers together, even if spawning a later worker unwinds.
        let _gate = start.write().unwrap();
        for _ in 0..4 {
            scope.spawn(|| {
                if start.read().is_err() {
                    return; // The parent is already unwinding.
                }
                for _ in 0..32 {
                    assert_eq!(table.value(&reader, ids[0]).unwrap(), values[0]);
                    assert_eq!(table.value(&reader, u64::MAX).unwrap(), None);
                    assert_eq!(table.values(&reader, &ids).unwrap(), values);
                }
            });
        }
    });
    // One root and leaf, one root-only miss past the last serial, then root and two leaves.
    expected.hits += 4 * 32 * (2 + 1 + 3);
    assert_eq!(reader.1.work(), expected);
}

#[test]
fn alternating_inode_leaves_keep_the_hot_root() {
    use layerfs_content::filesystem::tree::entries::TreeTable;

    let (session, _, serials) = wide(200);
    let table = TreeTable::open(&session.store, FilesystemRootId(session.root)).unwrap();
    let ids = [serials[0], serials[199]];
    let reader = |budget| Keeping(Some(&session.store), DecodedPages::new(budget));
    let warm = reader(192_000);
    let values = table.values(&warm, &ids).unwrap();
    let full = warm.1.work();
    assert_eq!(full.pages, 3);

    // One byte short, the newly touched root must outlive the previous leaf.
    for (budget, misses, evictions) in [(full.charged, 3, 0), (full.charged - 1, 5, 3)] {
        let mut pages = reader(budget);
        for i in [0, 1, 0, 1] {
            assert_eq!(table.value(&pages, ids[i]).unwrap(), values[i]);
        }
        let work = pages.1.work();
        assert_eq!((work.misses, work.evictions), (misses, evictions));
        assert!(work.charged <= budget);

        pages.0 = None;
        assert_eq!(table.value(&pages, u64::MAX).unwrap(), None);
        assert_eq!(pages.1.work().hits, work.hits + 1);
    }
}

/// Decoded folder and inode pages fill what the pages of file mappings leave
/// of one budget, and release their own oldest, never a mapping page (#412).
#[test]
fn tree_pages_leave_the_mapping_pages_their_share() {
    let (mut session, _, serials) = wide(3_000);
    let policy = ConstructionPolicy::frozen_default();
    let mut builder = ExtentBuilder::new(&policy.capacities());
    let bytes: Vec<u8> = (0..200_u32).flat_map(u32::to_be_bytes).collect();
    for chunk in bytes.chunks(4) {
        builder.push_chunk(chunk, None, &mut session.store).unwrap();
    }
    let mapping = builder.finish(&mut session.store).unwrap().root.unwrap();
    let file = emit_file_state(&mut session.store, mapping).unwrap();

    const BUDGET: usize = 192_000;
    let reader = Keeping(Some(&session.store), DecodedPages::new(BUDGET));
    // The mapping pages one read of the whole file asks the store for.
    let read_file = || {
        let mut out = Vec::new();
        let read = support::disabled_scope(|scope| {
            read_range(&reader, file, 0..800, &mut out, scope.child("file"))
        });
        assert_eq!(out, bytes);
        read.unwrap().nodes_read
    };
    let mut tree = FilesystemRead::new(&reader, FilesystemRootId(session.root)).unwrap();
    let mut stat_all = || {
        for (index, serial) in serials.iter().enumerate() {
            let path = LogicalPath::new(&format!("d/e{index:04}")).unwrap();
            assert_eq!(tree.resolve(&path).unwrap().serial, *serial);
            let work = reader.1.work();
            assert!(work.charged <= BUDGET && work.mapping_bytes <= BUDGET / 8);
        }
        reader.1.work()
    };
    // The trees' pages alone fill the budget, then make room for the file's.
    let alone = stat_all();
    assert!(alone.evictions > 0 && alone.mapping_bytes == 0, "{alone:?}");
    assert_eq!((read_file(), read_file()), (3, 0));
    let both = stat_all();
    assert!(both.evictions > alone.evictions && both.mapping_bytes > 0);
    assert_eq!(read_file(), 0);
}
