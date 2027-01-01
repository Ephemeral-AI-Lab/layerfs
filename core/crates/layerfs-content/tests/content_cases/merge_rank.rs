//! Check the private spill boundary without exporting a test hook.
use layerfs_content::{
    ContentResult, EditRecordApply, EditRecordChange, EditRecordKey, IndexedEditBacking,
    IndexedRecordPage,
};
#[allow(dead_code)]
#[path = "../../src/merge/plan/spill.rs"]
mod spill;

#[test]
fn membership_uses_the_attempts_single_index() -> ContentResult<()> {
    use spill::{single, Resident, Spill, FRESH};
    let mut records = Resident::default();
    let spill = Spill::attempt(&mut records, 1);
    for serial in (0..=64).rev() {
        spill.insert(FRESH, single(serial), Vec::new())?;
    }
    let keys = spill.keys_after(FRESH, None)?;
    assert_eq!(keys, (0..64).map(single).collect::<Vec<_>>());
    assert_eq!(spill.keys_after(FRESH, Some(keys[63]))?, [single(64)]);
    for serial in 0..=64 {
        assert_eq!(spill.get(FRESH, single(serial))?, Some(Vec::new()));
    }
    assert!(records.keys_after(FRESH, None)?.is_empty());
    assert_eq!(records.keys_after(FRESH + 256, None)?, keys);
    Ok(())
}

#[test]
fn decision_release_preserves_construction_and_other_walks() -> ContentResult<()> {
    use spill::{single, Resident, Spill, ASSIGNED, VALUE};
    let mut records = Resident::default();
    let key = single(1);
    for attempt in 0..=1 {
        let spill = Spill::attempt(&mut records, attempt);
        spill.insert(ASSIGNED, key, vec![1])?;
        spill.insert(VALUE, key, vec![2])?;
        assert!(spill.replace(ASSIGNED, key, vec![0], vec![2; 2]).is_err());
        assert_eq!(spill.get(ASSIGNED, key)?, Some(vec![1]));
        spill.replace(ASSIGNED, key, vec![1], vec![3; 3])?;
        assert_eq!(spill.get(ASSIGNED, key)?, Some(vec![3; 3]));
    }
    Spill::new(&mut records).release_decisions(true)?;
    // Inspect the test provider directly after release.
    assert!(records.keys_after(ASSIGNED, None)?.is_empty());
    assert!(records.keys_after(VALUE, None)?.is_empty());
    assert_eq!(records.keys_after(ASSIGNED + 256, None)?, [key]);
    Spill::attempt(&mut records, 1).release_decisions(false)?;
    assert!(records.keys_after(ASSIGNED + 256, None)?.is_empty());
    assert_eq!(records.keys_after(VALUE + 256, None)?, [key]);
    Ok(())
}

#[test]
fn deferred_entries_are_borrowed_then_reclaimed_chunk_by_chunk() -> ContentResult<()> {
    use spill::{pair, Resident, RunReader, RunWriter, Spill, CHUNK_BYTES, RUN};
    let mut records = Resident::default();
    let spill = Spill::new(&mut records);
    let mut writer = RunWriter::new(&spill);
    let first = vec![1; CHUNK_BYTES - 4];
    writer.push(&spill, &first)?;
    writer.push(&spill, b"second")?;
    writer.push(&spill, b"third")?;
    let run = writer.finish(&spill)?;
    let mut peek = RunReader::new(run, false);
    assert_eq!(peek.next(&spill)?, Some(first.as_slice()));
    assert_eq!(peek.next(&spill)?, Some(b"second".as_slice()));
    assert_eq!(peek.next(&spill)?, Some(b"third".as_slice()));
    assert!(peek.next(&spill)?.is_none());
    assert_eq!(spill.keys_after(RUN, None)?, [pair(0, 0), pair(0, 1)]);
    let mut drain = RunReader::new(run, true);
    assert_eq!(drain.next(&spill)?, Some(first.as_slice()));
    assert_eq!(spill.keys_after(RUN, None)?, [pair(0, 1)]);
    assert_eq!(drain.next(&spill)?, Some(b"second".as_slice()));
    assert!(spill.keys_after(RUN, None)?.is_empty());
    assert_eq!(drain.next(&spill)?, Some(b"third".as_slice()));
    assert!(drain.next(&spill)?.is_none());
    Ok(())
}

#[test]
fn popped_stack_slots_can_be_reused_without_stale_entries() -> ContentResult<()> {
    use spill::{Resident, Spill, SpillStack, CHUNK_BYTES, STACK};
    let mut records = Resident::default();
    let spill = Spill::new(&mut records);
    let mut stack = SpillStack::new(&spill);
    let first = vec![7; CHUNK_BYTES - 4];
    stack.push(&spill, first.clone())?;
    for value in [42, 44] {
        stack.push(&spill, vec![value])?;
        assert_eq!(stack.pop(&spill)?, Some(vec![value]));
        assert_eq!(stack.pop(&spill)?, Some(first.clone()));
        assert!(spill.keys_after(STACK, None)?.is_empty());
        stack.push(&spill, first.clone())?;
    }
    assert_eq!(stack.pop(&spill)?, Some(first));
    assert_eq!(stack.pop(&spill)?, None);
    Ok(())
}

#[test]
fn construction_receives_pages_and_preserves_the_first_refusal() -> ContentResult<()> {
    struct Pages;
    impl IndexedEditBacking for Pages {
        fn get(&mut self, _: EditRecordKey) -> ContentResult<Option<Vec<u8>>> {
            panic!("point read")
        }
        fn apply(&mut self, _: Vec<EditRecordChange>) -> ContentResult<EditRecordApply> {
            panic!("write")
        }
        fn entries_after(
            &mut self,
            kind: u32,
            after: Option<[u8; 32]>,
        ) -> ContentResult<Option<IndexedRecordPage>> {
            assert_eq!(kind, 9);
            match after {
                None => Ok(Some((vec![([0; 32], vec![42])], false))),
                Some(key) => {
                    assert_eq!(key, [0; 32]);
                    Err(layerfs_content::ContentError::InvalidRecord("page refused"))
                }
            }
        }
    }
    let mut pages = Pages;
    let spill = spill::Spill::attempt(&mut pages, 1);
    let mut backing = spill.backing();
    assert_eq!(
        backing.entries_after(9, None)?,
        Some((vec![([0; 32], vec![42])], false))
    );
    assert!(matches!(
        backing.entries_after(9, Some([0; 32])),
        Err(layerfs_content::ContentError::InvalidRecord("page refused"))
    ));
    Ok(())
}

#[test]
fn decision_probes_begin_only_after_a_successful_insert_in_this_walk() -> ContentResult<()> {
    use crate::filesystem::name::path::PathName;
    use spill::{placed, single, Resident, Spill, ABSORB, DROP, NAMED};

    #[derive(Default)]
    struct Count {
        reads: Vec<u32>,
        inner: Resident,
    }
    impl IndexedEditBacking for Count {
        fn get(&mut self, key: EditRecordKey) -> ContentResult<Option<Vec<u8>>> {
            self.reads.push(key.kind);
            self.inner.get(key)
        }
        fn apply(&mut self, changes: Vec<EditRecordChange>) -> ContentResult<EditRecordApply> {
            self.inner.apply(changes)
        }
    }

    let mut records = Count::default();
    let name = PathName::new("link")?;
    for attempt in 0..=1 {
        let walk = Spill::attempt(&mut records, attempt);
        let key = single(7);
        assert_eq!(walk.get(ABSORB, key)?, None);
        assert_eq!(walk.get(DROP, key)?, None);
        assert_eq!(walk.named(2, &name)?, None);
        walk.insert(ABSORB, key, vec![1])?;
        assert_eq!(walk.get(ABSORB, key)?, Some(vec![1]));
        assert_eq!(walk.get(DROP, key)?, None);
        walk.insert(DROP, key, vec![])?;
        assert_eq!(walk.get(DROP, key)?, Some(vec![]));
        assert_eq!(walk.get(DROP, single(8))?, None);
        assert_eq!(walk.named(2, &name)?, None);
        walk.insert(NAMED, placed(2, &name), vec![0])?;
        assert_eq!(walk.named(2, &name)?, Some(vec![0]));
        assert_eq!(walk.named(3, &name)?, None);
        assert_eq!(
            records.reads,
            [ABSORB, DROP, DROP, NAMED, NAMED].map(|kind| kind + (attempt << 8))
        );
        records.reads.clear();
    }
    Ok(())
}
