//! `support/turn.rs`: the cases of [`TURNS`] turns are all the cases.
use crate::turn::{due, named, TURNS};

#[test]
fn the_turns_together_take_every_case_and_no_turn_none() {
    for count in 1..40usize {
        let turns: Vec<_> = (0..TURNS)
            .map(|turn| due((0..count).collect(), Some(turn)))
            .collect();
        assert!(turns.iter().all(|taken| !taken.is_empty()), "{count}");
        let mut all = turns.concat();
        assert!(count < TURNS || all.len() == count, "{count}: none twice");
        all.sort_unstable();
        all.dedup();
        assert_eq!(all, (0..count).collect::<Vec<_>>());
        assert_eq!(due(all.clone(), None), all);
    }
    assert!(due(Vec::<u8>::new(), Some(3)).is_empty());
}

#[test]
fn a_turn_is_named_from_one() {
    assert_eq!(
        (named("1"), named("5"), named("all")),
        (Some(0), Some(4), None)
    );
    for wrong in ["0", "6", "", "x"] {
        assert!(
            std::panic::catch_unwind(|| named(wrong)).is_err(),
            "{wrong}"
        );
    }
}
