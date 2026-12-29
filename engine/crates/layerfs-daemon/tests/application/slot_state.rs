//! Regression coverage for flat control-connection admission (`Slots`).
use layerfs_daemon::application::internals::{SlotCounts, SlotTicket, Slots, Table};
use std::{sync::Arc, thread};

const LIMIT: usize = 32;

#[test]
fn admits_up_to_limit_and_refuses_next() {
    let mut slots = Slots::new(LIMIT);
    let mut tickets = Vec::new();
    for _ in 0..LIMIT {
        tickets.push(slots.admit().expect("within limit"));
    }
    assert_eq!(slots.admit(), None, "admitted beyond limit");
    assert_eq!(
        slots.counts(),
        SlotCounts {
            open: LIMIT,
            limit: LIMIT,
        }
    );
    assert!(slots.finish(tickets.pop().unwrap()));
    assert_eq!(
        slots.counts(),
        SlotCounts {
            open: LIMIT - 1,
            limit: LIMIT,
        }
    );
    let replacement = slots.admit().expect("slot freed");
    assert_eq!(replacement.index, LIMIT - 1);
    assert_eq!(slots.admit(), None);
}

#[test]
fn duplicate_or_out_of_range_finish_changes_nothing() {
    let mut slots = Slots::new(LIMIT);
    let ticket = slots.admit().unwrap();
    assert!(slots.finish(ticket));
    assert!(!slots.finish(ticket));
    assert!(!slots.finish(SlotTicket { index: LIMIT }));
    assert_eq!(
        slots.counts(),
        SlotCounts {
            open: 0,
            limit: LIMIT,
        }
    );
}

#[test]
fn a_panic_in_one_holder_leaves_the_table_whole_for_the_next() {
    let table = Arc::new(Table::new(Slots::new(LIMIT)));
    let holder = {
        let table = table.clone();
        thread::spawn(move || {
            let mut slots = table.lock();
            slots.admit().unwrap();
            panic!("holder panic");
        })
    };
    assert!(holder.join().is_err());

    let mut slots = table.lock();
    assert_eq!(slots.counts().open, 1);
    let next = slots.admit().unwrap();
    assert_eq!(next.index, 1);
    assert!(slots.finish(SlotTicket { index: 0 }));
    assert!(slots.finish(next));
    assert_eq!(
        slots.counts(),
        SlotCounts {
            open: 0,
            limit: LIMIT,
        }
    );
}

#[test]
fn reserved_socket_is_separate_and_charged_until_its_worker_finishes() {
    let mut slots = Slots::new(LIMIT);
    for _ in 0..LIMIT {
        slots.admit().unwrap();
    }
    let reserved = slots.reserve().unwrap();
    assert!(slots.admit().is_none());
    assert!(slots.reserve().is_none());
    assert_eq!(slots.counts().open, LIMIT);
    assert!(slots.finish(reserved));
    assert_eq!(slots.counts().open, LIMIT);
    assert!(slots.reserve().is_some());
}
