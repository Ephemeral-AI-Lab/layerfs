//! The counts of one writer on a Store in memory (`support/chain_counts.rs`,
//! #1477). SQLite and PostgreSQL: `layerfs-persistence`,
//! `tests/postgresql/chain_counts.rs`.
use crate::chain_count_script::{
    climb, each, emptied, evicted, made_again, none, random, randoms, Alone, DEEP, KINDS, TABLED,
};
use crate::take::Take;
use crate::unsettled_bases::empty;

/// With `peers`, captured waves are in flight while the Save goes on.
fn alone(peers: bool) -> Alone {
    Alone::new(empty(), peers)
}

#[test]
fn a_chain_past_its_cap_is_counted_as_stored() {
    none(each(0..KINDS, |kind, captured| {
        climb(alone(captured), kind, captured)
    }));
}
#[test]
fn a_save_made_again_counts_as_stored() {
    none(each(0..DEEP, |kind, captured| {
        made_again(alone(captured), kind, captured)
    }));
}
/// Every place of a walk, in two halves for each role: these are the longest.
mod a_table_emptied_within_a_walk {
    use super::*;
    macro_rules! emptied_at { ($($name:ident: $role:expr, $places:expr, $take:expr;)*) => { $(#[test]
    fn $name() {
        none(emptied(alone(true), TABLED[$role], $places, $take));
    })* } }
    emptied_at! {
        files_1: 0, 0..9, Take::Whole;
        files_2: 0, 9..18, Take::Whole;
        chunks_1: 1, 0..9, Take::Whole;
        chunks_2: 1, 9..18, Take::Whole;
        leaves_1: 2, 0..9, Take::Listed;
        leaves_2: 2, 9..18, Take::Listed;
    }
}
#[test]
fn a_memo_smaller_than_the_chains_counts_as_stored() {
    none(
        Take::Whole
            .of("evicted", 4..DEEP)
            .into_iter()
            .flat_map(|kind| evicted(alone(true), kind))
            .collect(),
    );
}
#[test]
fn random_histories_count_as_stored() {
    randoms("memory", 0..24, Take::Whole, |seed| {
        random(alone(seed % 2 == 0), seed, None)
    });
}
