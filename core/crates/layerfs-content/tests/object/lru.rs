//! ObjectLru: deterministic least-recently-used eviction that never evicts an
//! entry of the current epoch (#272).

use layerfs_content::object::ObjectLru;

fn held(lru: &ObjectLru<u32, &'static str>, keys: &[u32]) -> Vec<u32> {
    keys.iter()
        .copied()
        .filter(|key| lru.peek(key).is_some())
        .collect()
}

#[test]
fn the_oldest_entry_goes_first_and_equal_stamps_go_in_key_order() {
    let mut lru = ObjectLru::new(3);
    lru.begin();
    lru.admit(vec![(30, "c"), (10, "a"), (20, "b")]);
    lru.begin();
    assert_eq!(lru.touch(&10), Some(&"a"));
    lru.begin();
    lru.admit(vec![(40, "d")]);
    assert_eq!(
        held(&lru, &[10, 20, 30, 40]),
        [10, 30, 40],
        "20 is the lowest key of the oldest"
    );
    lru.begin();
    lru.admit(vec![(50, "e"), (60, "f")]);
    assert_eq!(
        held(&lru, &[10, 30, 40, 50, 60]),
        [40, 50, 60],
        "10 was touched before 40 was admitted"
    );
    assert_eq!(
        lru.peek(&40),
        Some(&"d"),
        "peek reads without changing recency"
    );
}

#[test]
fn entries_of_the_current_epoch_stay_and_the_incoming_fill_what_is_left() {
    let mut lru = ObjectLru::new(2);
    lru.begin();
    lru.admit(vec![(1, "a"), (2, "b")]);
    lru.begin();
    assert!(lru.touch(&1).is_some());
    lru.admit(vec![(3, "c"), (4, "d")]);
    assert_eq!(
        held(&lru, &[1, 2, 3, 4]),
        [1, 3],
        "1 is in use; 4 finds no room"
    );
    lru.admit(vec![(5, "e")]);
    assert_eq!(held(&lru, &[1, 3, 5]), [1, 3], "everything held is in use");
    lru.begin();
    lru.admit(vec![(5, "e")]);
    assert_eq!(
        held(&lru, &[1, 3, 5]),
        [3, 5],
        "in a new epoch the lower key of equal stamps goes"
    );
}
