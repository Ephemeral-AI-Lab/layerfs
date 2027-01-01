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
    let session = store.open();
    for captured in [false, true, false] {
        let storage = Storage::new(session.storage.clone()).unwrap();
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
/// the byte budgets. The records of `kinds` lie in groups of their own: a group
/// that is compressed is overwritten as a whole.
fn a_record(tag: &str, kinds: &[usize], size: Size, words: impl Fn(usize) -> &'static str) {
    let Some(url) = url() else { return };
    sized(size, || {
        let theirs = || match size {
            Size::Small => LONGEST,
            _ => heavy_below(KIND.get()),
        };
        let store = a_list_of_another_chain(&url, tag, kinds, || [0, theirs()]);
        each(kinds, |kind| {
            overwrite(&store, BASE);
            refuses(&store, CHILD + 1, words(kind));
            assert!(read(&store, version(BASE).id()).is_err());
        });
    });
}
/// Versions of each of [`WITH_LEAF`] that stand on each other in a ring of
/// `length`: `BASE` on the one before it, and so on down to the first, which
/// stands on `BASE`. Made by hand: a base's row is committed before the record
/// on it or with it, and the first row of an id stays, so no two writers leave
/// one.
fn ring(url: &str, tag: &str, length: usize) -> Store {
    let first = BASE - (length - 1);
    let up = format!("{tag}_up");
    let up = with_base(url, &up, 1_000, &WITH_LEAF, || length - 1);
    let back = Store::with_policy(url, &format!("{tag}_back"), StoragePolicy::default());
    let reserved = Reserve {
        packs: 2_000,
        ordinals: 20_000,
    };
    back.handles.storage.reserve(reserved).unwrap();
    let storage = Storage::new(back.handles.storage.clone()).unwrap();
    crate::chains::save(&storage, each(&WITH_LEAF, |_| version(BASE)));
    let on_the_base = each(&WITH_LEAF, |_| hinted(version(first), &version(BASE)));
    crate::chains::save(&storage, on_the_base);
    each(&WITH_LEAF, |_| {
        assert_eq!(lengths(&back, first).1, 1, "fixture: not a delta");
    });
    let store = new_store(url, tag);
    let mut admin = store.admin();
    for from in [&up.name, &back.name] {
        let copy = |table| format!("INSERT INTO {table} SELECT * FROM {from}.{table};");
        let copies = ["pack", "inode_value_block"].map(copy).concat();
        admin.batch_execute(&copies).unwrap();
    }
    let ids = each(&WITH_LEAF, |_| version(first).id());
    let ids: Vec<&[u8]> = ids.iter().map(|id| id.as_bytes().as_slice()).collect();
    for (from, theirs) in [(&up.name, "<> ALL"), (&back.name, "= ANY")] {
        let sql = format!(
            "INSERT INTO object_location SELECT * FROM {from}.object_location \
             WHERE object_id {theirs}($1)"
        );
        assert!(admin.execute(&sql, &[&ids]).unwrap() > 0);
    }
    store
}
fn is_page(kind: usize) -> bool {
    (4..=9).contains(&kind)
}
fn a_ring(length: usize, page: &str) {
    let Some(url) = url() else { return };
    sized(Size::Small, || {
        let store = ring(&url, &format!("sl_ring_{length}"), length);
        each(&WITH_LEAF, |kind| {
            let words = "integrity: dependency cycle";
            refuses(&store, CHILD, if is_page(kind) { page } else { words });
        });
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
/// The pages.
const PAGES: [usize; 3] = [4, 7, 9];
/// Not pages: a gap below one of these is passed over.
const OTHERS: [usize; 3] = [0, 2, 10];
#[test]
fn another_role_near_the_child() {
    let Some(url) = url() else { return };
    sized(Size::Small, || {
        let store = a_list_of_another_chain(&url, "sl_role_near", &OTHERS, || [0, 2]);
        each(&OTHERS, |kind| {
            change(&store, BASE - 1, OTHER_ROLE);
            let words = match kind {
                10 => "integrity: pooled chain role",
                _ => "integrity: dependency role",
            };
            refuses(&store, CHILD + 1, words);
        });
    });
}
/// On a chain one past the longest, the length of a file's, a chunk's or a lone
/// leaf's is counted before any role is asked: the base is passed over. The
/// damage is still there for a reader.
#[test]
fn another_role_in_a_files_long_chain() {
    let Some(url) = url() else { return };
    sized(Size::Small, || {
        let store = a_list_of_another_chain(&url, "sl_role_file", &OTHERS, || [0, LONGEST]);
        each(&OTHERS, |_| {
            // Deep in the chain, where a chain of its own is within the cap.
            change(&store, 1_002, OTHER_ROLE);
            save(&fresh(&store), Knows::TheList, CHILD + 1, false).unwrap();
            assert_eq!(lengths_of_whole(&store, CHILD + 1), 0);
        });
        without_lists(&store);
        each(&OTHERS, |kind| {
            let read = read(&store, version(1_003).id());
            let refused = read.expect_err("a damaged base was read").to_string();
            println!("DAMAGE {} reads {refused}", name_of(kind));
            assert!(refused.contains("role"), "{refused}");
        });
    });
}
/// On a chain one past the longest: the role is asked before the length. Below
/// what a page's walk reads the walk for the root finds it.
#[test]
fn another_role_in_a_pages_long_chain() {
    let Some(url) = url() else { return };
    sized(Size::Small, || {
        let made = a_list_of_another_chain(&url, "sl_role_page", &PAGES, || [0, LONGEST]);
        let made = Made::new(made);
        for (at, words) in [
            (BASE - 1, "integrity: branch chain role"),
            (BASE - 15, "integrity: dependency role"),
        ] {
            let store = made.again();
            each(&PAGES, |_| {
                change(store, at, OTHER_ROLE);
                refuses(store, CHILD + 1, words);
            });
        }
    });
}
/// The Store does not have a base that a stored record names. A page refuses,
/// wherever the gap is; a file, a chunk or a lone leaf takes the candidate as
/// not stored and is stored whole, as before #1439.
#[test]
fn a_missing_base() {
    let Some(url) = url() else { return };
    sized(Size::Small, || {
        let made = a_list_of_another_chain(&url, "sl_gap", &WITH_LEAF, || [0, LONGEST]);
        let made = Made::new(made);
        for at in [1, 15] {
            let store = made.again();
            each(&WITH_LEAF, |kind| {
                change(store, BASE - at, "DELETE FROM object_location");
                if is_page(kind) {
                    return refuses(store, CHILD + 1, "is not stored");
                }
                save(&fresh(store), Knows::TheList, CHILD + 1, false).unwrap();
                assert_eq!(lengths_of_whole(store, CHILD + 1), 0);
            });
        }
    });
}
/// The deltas below version `at`, which has none: read back, as its chain must
/// not be walked by `lists` where another one has a gap.
fn lengths_of_whole(store: &Store, at: usize) -> usize {
    let read = read(store, version(at).id());
    assert!(read.unwrap()[0] == version(at).canonical());
    let list = row(store, version(at).id()).ancestors;
    list.expect("a whole record has an empty list").len()
}
fn words(kind: usize) -> &'static str {
    match kind {
        0 | 1 => "integrity: group record directory",
        2 => "integrity: chunk record tag",
        // Entries that are hashes alone, or a leaf's rows, are compressed.
        7 | 10 | 11 => "integrity: Zstandard frame header",
        _ => "integrity: branch record tag",
    }
}
#[test]
fn a_record_past_the_longest() {
    a_record("sl_record", &[0, 2, 4], Size::Small, words);
}
#[test]
fn a_leaf_past_the_longest() {
    a_record("sl_record_leaf", &[10], Size::Small, words);
}
#[test]
fn an_extent_page_past_the_longest() {
    a_record("sl_record_extent", &[7], Size::Small, words);
}
#[test]
fn an_inode_branch_past_the_longest() {
    a_record("sl_record_inode", &[9], Size::Small, words);
}
#[test]
fn a_record_too_heavy() {
    a_record("sl_heavy", &[1, 5], Size::Full, words);
}
#[test]
fn a_leaf_too_heavy() {
    a_record("sl_heavy_leaf", &[11], Size::Full, words);
}
#[test]
fn an_inode_branch_too_heavy() {
    a_record("sl_heavy_inode", &[9], Size::Full, words);
}
