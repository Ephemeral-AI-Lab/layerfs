//! Check the private spill boundary without exporting a test hook.
use layerfs_content::{
    error, filesystem, ContentResult, EditRecordApply, EditRecordChange, EditRecordExpected,
    EditRecordKey, IndexedEditBacking,
};

#[allow(dead_code)]
#[path = "../src/merge/plan/spill.rs"]
mod spill;

#[test]
fn ranking_keeps_room_for_the_last_point() -> ContentResult<()> {
    use spill::{single, Resident, Spill, FRESH, HELD_BYTES, VALUE};

    let mut records = Resident::default();
    let spill = Spill::attempt(&mut records, 1);
    // Reserve one entry using a point we can take back after ranking.
    for serial in (1..=64).rev() {
        spill.insert(FRESH, single(serial), Vec::new())?;
    }
    spill.insert(VALUE, single(1), vec![0; HELD_BYTES - 66 * 64])?;
    spill.insert(VALUE, single(2), Vec::new())?;
    spill.insert(FRESH, single(0), Vec::new())?;
    let keys = spill.keys_after(FRESH, None)?;
    assert_eq!(keys, (0..64).map(single).collect::<Vec<_>>());
    assert_eq!(spill.keys_after(FRESH, Some(keys[63]))?, [single(64)]);
    for serial in 0..=64 {
        let key = single(serial);
        let rank = if serial == 64 { u64::MAX } else { serial };
        spill.set_rank(key, rank)?;
        assert!(spill.set_rank(key, 1).is_err());
        assert_eq!(spill.get(FRESH, key)?, Some(rank.to_be_bytes().to_vec()));
    }
    assert_eq!(spill.take(VALUE, single(2))?, Some(Vec::new()));
    spill.insert(VALUE, single(3), Vec::new())?;
    drop(spill);
    assert!(records.keys_after(VALUE + 256, None)?.is_empty());
    assert_eq!(records.keys_after(FRESH + 256, None)?, [single(0)]);
    Ok(())
}
