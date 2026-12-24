//! Damage where a chain could also be too long or too heavy (#1439). Too much
//! is no candidate and the Save goes past it; damage the walk meets refuses the
//! Save each time, in the words of the walk that met it, except a gap below a
//! file, a chunk or a lone leaf and a wrong role past the limit of one: those
//! are passed over and the object is stored whole. Every pack here is damaged
//! with its digest written anew, so that no check before the walk finds it.
use super::*;
use layerfs_storage::port::ObjectKey;

/// Each Save of version `at` on the one before it is refused with these words.
fn refuses(store: &Store, at: usize, words: &str) {
    for captured in [false, true, false] {
        let storage = Storage::new(store.open().storage.clone()).unwrap();
        let ended = save(&storage, Knows::TheList, at, captured).map(drop);
        println!("DAMAGE {} {ended:?}", name_of(KIND.get()));
        let error = ended.expect_err("damage was passed over").to_string();
        assert!(error.contains(words), "{error}, not {words}");
    }
}
fn unguarded(store: &Store) -> postgres::Client {
    let mut admin = store.admin();
    let off = "SET session_replication_role = replica";
    admin.batch_execute(off).unwrap();
    admin
}
/// Overwrites the one record of version `at`, or its group where that is
/// compressed, and writes the pack's new digest.
fn overwrite(store: &Store, at: usize) {
    let location = row(store, version(at).id()).location;
    let mut admin = unguarded(store);
    let body = "SELECT body FROM pack WHERE pack_id = $1";
    let mut body: Vec<u8> = admin.query_one(body, &[&location.pack_id]).unwrap().get(0);
    let header = layout::parse_header(&body).unwrap();
    let group = layout::group_view(&body, header, location.group_number).unwrap();
    // A group of whole files is the record itself.
    let (mut from, mut to) = (group.start, group.end);
    let one = header.lane != layout::PackLane::WholeFile;
    if one && group.codec == layout::GroupCodec::Raw {
        let framed = &body[group.start..group.end];
        let count = u32::from_le_bytes(framed[..4].try_into().unwrap()) as usize;
        let ends = &framed[4..4 + 4 * count];
        let record = layout::record_range(count, ends, framed.len(), location.record_number);
        let (start, end) = record.unwrap();
        (from, to) = (group.start + start, group.start + end);
    }
    body[from..to].fill(0xa5);
    let digest = ObjectKey::for_bytes(&body);
    let sql = "UPDATE pack SET body = $2, digest = $3 WHERE pack_id = $1";
    let digest = digest.as_bytes().as_slice();
    let changed = admin.execute(sql, &[&location.pack_id, &body, &digest]);
    assert_eq!(changed.unwrap(), 1);
}
/// The base's record cannot be read, on a chain one past the longest, or over
/// the byte budgets.
fn a_record(kind: usize, size: Size, words: &str) {
    let Some(url) = url() else { return };
    KIND.set(kind);
    sized(size, || {
        let theirs = match size {
            Size::Small => LONGEST,
            _ => heavy_below(kind),
        };
        let tag = format!("sl_damaged_{kind}_{size:?}").to_lowercase();
        let store = a_list_of_another_chain(&url, &tag, 0, theirs);
        overwrite(&store, BASE);
        refuses(&store, CHILD + 1, words);
        let fresh = Storage::new(store.open().storage.clone()).unwrap();
        let read = fresh.reader().unwrap().read_objects(&[version(BASE).id()]);
        assert!(read.is_err());
    });
}
/// Versions that stand on each other in a ring of `length`: `BASE` on the one
/// before it, and so on down to the first, which stands on `BASE`. Made by
/// hand: a base's row is committed before the record on it or with it, and the
/// first row of an id stays, so no two writers leave one.
fn ring(url: &str, tag: &str, length: usize) -> Store {
    let first = BASE - (length - 1);
    let up = with_base(url, &format!("{tag}_up"), 1_000, length - 1);
    let back = Store::with_policy(url, &format!("{tag}_back"), StoragePolicy::default());
    let reserved = Reserve {
        packs: 2_000,
        ordinals: 20_000,
    };
    back.handles.storage.reserve(reserved).unwrap();
    let storage = Storage::new(back.handles.storage.clone()).unwrap();
    crate::chains::save(&storage, vec![version(BASE)]);
    crate::chains::save(&storage, vec![hinted(version(first), &version(BASE))]);
    assert_eq!(lengths(&back, first).1, 1, "fixture: not a delta");
    let store = Store::with_policy(url, tag, StoragePolicy::default());
    let reserved = Reserve {
        packs: 3_000,
        ordinals: 60_000,
    };
    store.handles.storage.reserve(reserved).unwrap();
    let mut admin = store.admin();
    for from in [&up.name, &back.name] {
        let copy = |table| format!("INSERT INTO {table} SELECT * FROM {from}.{table};");
        let copies = ["pack", "inode_value_block"].map(copy).concat();
        admin.batch_execute(&copies).unwrap();
    }
    for (from, theirs) in [(&up.name, "<>"), (&back.name, "=")] {
        let sql = format!(
            "INSERT INTO object_location SELECT * FROM {from}.object_location \
             WHERE object_id {theirs} $1"
        );
        let id = version(first).id();
        assert!(admin.execute(&sql, &[&id.as_bytes().as_slice()]).unwrap() > 0);
    }
    store
}
const KINDS: [usize; 8] = [0, 2, 4, 6, 7, 8, 9, 10];
fn is_page(kind: usize) -> bool {
    (4..=9).contains(&kind)
}
fn a_ring(length: usize, page: &str) {
    let Some(url) = url() else { return };
    sized(Size::Small, || {
        for kind in KINDS {
            KIND.set(kind);
            let store = ring(&url, &format!("sl_ring_{kind}_{length}"), length);
            let words = "integrity: dependency cycle";
            refuses(&store, CHILD, if is_page(kind) { page } else { words });
        }
    });
}
#[test]
fn a_ring_of_two() {
    a_ring(2, "integrity: branch dependency cycle");
}
/// More than a page's walk reads: it ends at the cap before the ring closes,
/// and the walk for the root of the chain finds it.
#[test]
fn a_ring_longer_than_the_cap_of_a_page() {
    a_ring(12, "integrity: dependency cycle");
}
/// Changes the row of version `at`.
fn change(store: &Store, at: usize, change: &str) {
    let id = version(at).id();
    let sql = format!("{change} WHERE object_id = $1");
    let changed = unguarded(store).execute(&sql, &[&id.as_bytes().as_slice()]);
    assert_eq!(changed.unwrap(), 1);
}
const OTHER_ROLE: &str = "UPDATE object_location SET role = CASE role WHEN 3 THEN 4 \
                          WHEN 1 THEN 2 WHEN 2 THEN 1 ELSE 3 END";
fn another_role(kinds: &[usize], theirs: usize, at: usize, words: impl Fn(usize) -> &'static str) {
    let Some(url) = url() else { return };
    sized(Size::Small, || {
        for &kind in kinds {
            KIND.set(kind);
            let tag = format!("sl_role_{kind}_{at}");
            let store = a_list_of_another_chain(&url, &tag, 0, theirs);
            change(&store, at, OTHER_ROLE);
            refuses(&store, CHILD + 1, words(kind));
        }
    });
}
#[test]
fn another_role_near_the_child() {
    another_role(&[0, 2, 10], 2, BASE - 1, |kind| match kind {
        10 => "integrity: pooled chain role",
        _ => "integrity: dependency role",
    });
}
/// On a chain one past the longest, the length of a file's, a chunk's or a lone
/// leaf's is counted before any role is asked: the base is passed over. The
/// damage is still there for a reader.
#[test]
fn another_role_in_a_files_long_chain() {
    let Some(url) = url() else { return };
    sized(Size::Small, || {
        for kind in [0, 2, 10] {
            KIND.set(kind);
            let tag = format!("sl_role_long_{kind}");
            let store = a_list_of_another_chain(&url, &tag, 0, LONGEST);
            // Deep in the chain, where a chain of its own is within the cap.
            change(&store, 1_002, OTHER_ROLE);
            let storage = Storage::new(store.open().storage.clone()).unwrap();
            save(&storage, Knows::TheList, CHILD + 1, false).unwrap();
            assert_eq!(lengths_of_whole(&store, CHILD + 1), 0);
            let sql = "UPDATE object_location SET ancestors = NULL";
            store.admin().batch_execute(sql).unwrap();
            let fresh = Storage::new(store.open().storage.clone()).unwrap();
            let read = fresh.reader().unwrap().read_objects(&[version(1_003).id()]);
            let refused = read.expect_err("a damaged base was read").to_string();
            println!("DAMAGE {} reads {refused}", name_of(kind));
            assert!(refused.contains("role"), "{refused}");
        }
    });
}
/// On a chain one past the longest: the role is asked before the length.
#[test]
fn another_role_in_a_pages_long_chain() {
    another_role(&KINDS[2..7], LONGEST, BASE - 1, |_| {
        "integrity: branch chain role"
    });
}
/// Below what a page's walk reads: the walk for the root finds it.
#[test]
fn another_role_deep_in_a_pages_long_chain() {
    another_role(&KINDS[2..7], LONGEST, BASE - 15, |_| {
        "integrity: dependency role"
    });
}
/// The Store does not have a base that a stored record names. A page refuses,
/// wherever the gap is; a file, a chunk or a lone leaf takes the candidate as
/// not stored and is stored whole, as before #1439.
#[test]
fn a_missing_base() {
    let Some(url) = url() else { return };
    sized(Size::Small, || {
        for (kind, at) in KINDS.into_iter().flat_map(|kind| [(kind, 1), (kind, 15)]) {
            KIND.set(kind);
            let tag = format!("sl_gap_{kind}_{at}");
            let store = a_list_of_another_chain(&url, &tag, 0, LONGEST);
            change(&store, BASE - at, "DELETE FROM object_location");
            if is_page(kind) {
                refuses(&store, CHILD + 1, "is not stored");
                continue;
            }
            let storage = Storage::new(store.open().storage.clone()).unwrap();
            save(&storage, Knows::TheList, CHILD + 1, false).unwrap();
            assert_eq!(lengths_of_whole(&store, CHILD + 1), 0);
        }
    });
}
/// The deltas below version `at`, which has none: read back, as its chain must
/// not be walked by `lists` where another one has a gap.
fn lengths_of_whole(store: &Store, at: usize) -> usize {
    let fresh = Storage::new(store.open().storage.clone()).unwrap();
    let read = fresh.reader().unwrap().read_objects(&[version(at).id()]);
    assert!(read.unwrap()[0] == version(at).canonical());
    let list = row(store, version(at).id()).ancestors;
    list.expect("a whole record has an empty list").len()
}
macro_rules! records { ($($name:ident: $kind:expr, $size:ident, $words:expr;)*) => { $(
    #[test] fn $name() { a_record($kind, Size::$size, $words); }
)* } }
records! {
    a_file_past_the_longest: 0, Small, "integrity: group record directory";
    a_chunk_past_the_longest: 2, Small, "integrity: chunk record tag";
    a_directory_leaf_past_the_longest: 4, Small, "integrity: branch record tag";
    a_directory_branch_past_the_longest: 6, Small, "integrity: branch record tag";
    an_extent_leaf_past_the_longest: 7, Small, "integrity: Zstandard frame header";
    an_extent_branch_past_the_longest: 8, Small, "integrity: Zstandard frame header";
    an_inode_branch_past_the_longest: 9, Small, "integrity: branch record tag";
    an_inode_leaf_past_the_longest: 10, Small, "integrity: Zstandard frame header";
    a_file_too_heavy: 1, Full, "integrity: group record directory";
    a_directory_leaf_too_heavy: 5, Full, "integrity: branch record tag";
    a_directory_branch_too_heavy: 6, Full, "integrity: branch record tag";
    an_inode_branch_too_heavy: 9, Full, "integrity: branch record tag";
    an_inode_leaf_too_heavy: 11, Full, "integrity: Zstandard frame header";
}
