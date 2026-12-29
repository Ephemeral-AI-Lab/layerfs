//! What a Save tells the provider of each delta (#1439): where its base is
//! stored, and how many deltas lie from it down to the FULL record. PostgreSQL
//! compares the one with the base's row and the other with the Store's cap.
use crate::race_script::{name_of, version_of};
use crate::unsettled_bases::{empty, on};
use layerfs_content::{FinalizedConsumer, ObjectId};
use layerfs_storage::{location::ObjectLocation, Storage};
use std::collections::BTreeMap;

fn depth(rows: &BTreeMap<ObjectId, ObjectLocation>, id: ObjectId) -> u8 {
    rows[&id].base.map_or(0, |base| 1 + depth(rows, base))
}

#[test]
fn every_delta_goes_with_the_place_of_its_base_and_its_depth() {
    for (kind, captured) in (0..12).flat_map(|kind| [(kind, false), (kind, true)]) {
        let store = empty();
        // One version by Save, on one handle for all or on one each.
        let kept = Storage::new(store.clone()).unwrap();
        for at in 0..6 {
            let fresh = Storage::new(store.clone()).unwrap();
            let storage = if at % 3 == 2 { &fresh } else { &kept };
            let mut object = version_of(kind, 7, at);
            if at > 0 {
                object = on(object, &version_of(kind, 7, at - 1));
            }
            let save = storage.begin_save().unwrap();
            match captured {
                true => assert!(save.captured_sink().accept(object).is_ok()),
                false => save.accept(object).unwrap(),
            }
            save.finish().unwrap();
        }
        let state = store.state.lock().unwrap();
        let mut deltas = 0;
        for batch in &state.registrations {
            assert_eq!(batch.bases.len(), batch.objects.len());
            assert_eq!(batch.depths.len(), batch.objects.len());
            let sent = batch.bases.iter().zip(&batch.depths);
            for (row, (place, counted)) in batch.objects.iter().zip(sent) {
                let stored = row.base.map(|base| state.objects[&base]);
                deltas += usize::from(stored.is_some());
                let stored = stored.map(|at| (at.pack_id, at.group_number, at.record_number));
                assert_eq!(*place, stored, "{} captured {captured}", name_of(kind));
                assert_eq!(*counted, depth(&state.objects, row.object_id));
            }
        }
        println!(
            "PLACES {} captured {captured}: {deltas} deltas",
            name_of(kind)
        );
        assert!(deltas >= 3, "{}: {deltas} deltas", name_of(kind));
    }
}
