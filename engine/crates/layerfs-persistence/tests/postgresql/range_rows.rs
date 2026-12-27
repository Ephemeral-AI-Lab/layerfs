//! The multi-range reader's statement answers its rows in no order (#412):
//! each goes to the place its ordinal names. One that comes twice or names
//! no place is malformed, and a reply that lacks one is not whole.
use layerfs_persistence::internals::postgresql_placed as placed;
use layerfs_storage::port::PersistenceError;

#[test]
fn a_range_row_goes_to_the_place_it_names() {
    let take = |ordinals: &[i32]| placed(ordinals.iter().map(|n| Ok((*n, *n))), 3);
    assert_eq!(take(&[3, 1, 2]).unwrap(), Some(vec![1, 2, 3]));
    assert_eq!(take(&[3, 1]).unwrap(), None);
    assert_eq!(take(&[]).unwrap(), None);
    for wrong in [
        [1, 2, 2],
        [0, 1, 2],
        [1, 2, 4],
        [2, -1, 3],
        [i32::MIN, 1, 2],
    ] {
        let answer = take(&wrong);
        assert!(
            matches!(answer, Err(PersistenceError::Malformed)),
            "{wrong:?}: {answer:?}"
        );
    }
    let failed = [Ok((1, 1)), Err(PersistenceError::Missing)];
    let answer = placed(failed.into_iter(), 2);
    assert!(
        matches!(answer, Err(PersistenceError::Missing)),
        "{answer:?}"
    );
}
