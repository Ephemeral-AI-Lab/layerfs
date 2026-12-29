//! The races of `unsettled_bases.rs` and `unsettled_pages.rs` with every check
//! of selection off (`Storage::set_save_settles`): the last check
//! (`save/publish/backstop.rs`) alone keeps every object readable. It asks that
//! a record's base is stored before the record is packed or noted to land, and
//! reads the record back before its pack is sent. A record on a base in flight
//! is noted and stored again whole where it must be (`save/publish/unsettled.rs`),
//! which refuses nothing (#1439). Where the read of a winner ends the Save
//! first, its words are the ones expected.
//!
//! On real SQLite and PostgreSQL:
//! `layerfs-persistence/tests/postgresql/unsettled_not_sent.rs`.
use crate::unsettled_bases::{self as bases, backstop_alone, kept_across_a_landing, Alone};
use crate::unsettled_pages as pages;

/// A record on a base in flight is noted and checked before it is sent
/// (`save/publish/unsettled.rs`): not a check of selection. The Save succeeds.
const NOTED: Alone = Alone::Restored;
/// An inode leaf made on a leaf this Save has not stored.
const UNSTORED: Alone = Alone::Refused("delta base not stored yet");
/// A record that would not read back: its stored chain is too deep or has too
/// many bytes, or a leaf was made on this Save's body of a base that lost.
const UNREADABLE: Alone = Alone::Refused("delta does not read back on its stored chain");

/// A leaf's chain read through this Save's own body of an element, whose
/// ordinals are not the stored ones: the rows do not match their identity.
const OTHER_BODY: Alone = Alone::Refused("pooled canonical identity");
/// A chain read through this Save's own record of an element: too deep there,
/// though not as stored. A reader's limit ends the Save while it reads a winner.
const DEEP_CHUNK: Alone = Alone::Refused("storage integrity: dependency chain depth");

macro_rules! races {
    ($run:ident: $($name:ident: $race:path, $end:expr;)*) => {
        $(#[test]
        fn $name() {
            $run($race, $end);
        })*
    };
}
races! { backstop_alone:
    a_file_on_a_file_in_flight: bases::a_declared_base_in_flight_that_loses_to_a_full_chain_is_not_built_on, NOTED;
    a_chunk_on_a_chunk_in_flight: bases::a_chunk_is_not_built_on_a_chunk_in_flight_that_loses_to_a_full_chain, NOTED;
    a_file_on_a_file_not_sent: bases::an_index_read_late_proposes_a_file_not_sent_yet, Alone::Stored;
    a_file_on_a_chain_through_one_not_sent: bases::an_index_read_late_proposes_a_file_whose_chain_passes_through_one_not_sent_yet, UNREADABLE;
    a_directory_page_on_a_page_in_flight: pages::a_directory_page_is_not_built_on_a_page_in_flight_that_loses, NOTED;
    an_extent_page_on_a_page_in_flight: pages::an_extent_page_is_not_built_on_a_page_in_flight_that_loses, NOTED;
    an_inode_leaf_on_a_leaf_in_flight: pages::an_inode_leaf_is_not_built_on_a_leaf_in_flight_that_loses, UNSTORED;
    a_directory_page_on_a_chain_through_one: pages::a_directory_page_is_not_built_on_a_chain_through_a_page_in_flight, UNREADABLE;
    an_extent_page_on_a_chain_through_one: pages::an_extent_page_is_not_built_on_a_chain_through_a_page_in_flight, UNREADABLE;
    an_inode_leaf_on_a_chain_through_one: pages::an_inode_leaf_is_not_built_on_a_chain_through_a_leaf_in_flight, OTHER_BODY;
    a_leaf_on_a_base_with_other_ordinals: pages::an_inode_leaf_keeps_its_values_on_a_base_with_other_ordinals, UNSTORED;
    a_leaf_rebuilt_ahead: pages::an_inode_leaf_is_not_built_on_a_leaf_rebuilt_ahead_that_loses, UNSTORED;
    a_leaf_rebuilt_ahead_below_the_cap: pages::an_inode_leaf_rebuilt_ahead_that_loses_below_the_cap_reads_back, UNSTORED;
    two_leaves_rebuilt_ahead: pages::two_inode_leaves_rebuilt_ahead_that_lose_read_back, UNSTORED;
    a_directory_chain_only_this_save_sees: pages::a_directory_page_does_not_fail_on_a_chain_only_this_save_sees, Alone::Passes;
    a_leaf_chain_only_this_save_sees: pages::an_inode_leaf_does_not_fail_on_a_chain_only_this_save_sees, Alone::Passes;
    a_leaf_chain_rebuilt_ahead_only_this_save_sees: pages::a_leaf_chain_too_deep_only_for_this_save_is_rebuilt_ahead, Alone::Passes;
    a_winner_on_a_chunk_of_a_later_wave: bases::a_winner_on_a_chunk_of_a_later_wave_does_not_fail_the_save, DEEP_CHUNK;
    a_winners_chain_through_a_chunk_not_sent: bases::a_winners_chain_is_not_read_through_a_chunk_not_sent_yet, NOTED;
    a_chunk_on_one_whose_base_in_flight_loses: bases::a_chunk_is_not_built_on_one_whose_base_in_flight_loses, UNREADABLE;
    a_chunk_on_a_root_in_flight: bases::a_chunk_rebased_onto_a_root_in_flight_that_loses_is_noted_and_kept, Alone::Passes;
    a_file_on_a_root_in_flight: bases::a_file_rebased_onto_a_root_in_flight_that_loses_is_noted_and_kept, Alone::Passes;
    a_file_on_a_root_not_sent: bases::an_index_read_late_proposes_a_file_whose_root_is_not_sent_yet, Alone::Passes;
}
// Each choice is older than the landing its base, or one below it, is lost in.
races! { kept_across_a_landing:
    kept_a_file_on_a_file_in_flight: bases::a_declared_base_in_flight_that_loses_to_a_full_chain_is_not_built_on, NOTED;
    kept_a_large_file: bases::a_large_file_is_not_built_on_one_in_flight_that_loses_to_a_chain_full_of_bytes, Alone::Passes;
    kept_a_rewritten_file: bases::a_rewritten_file_is_not_built_on_one_in_flight_that_loses_to_a_chain_full_of_bytes, Alone::Passes;
    kept_a_large_page: pages::a_large_page_is_not_built_on_one_in_flight_that_loses_to_a_chain_full_of_bytes, NOTED;
    kept_a_chunk_on_a_chunk_in_flight: bases::a_chunk_is_not_built_on_a_chunk_in_flight_that_loses_to_a_full_chain, NOTED;
    kept_a_chunk_on_one_whose_base_in_flight_loses: bases::a_chunk_is_not_built_on_one_whose_base_in_flight_loses, UNREADABLE;
    kept_a_file_on_a_file_not_sent: bases::an_index_read_late_proposes_a_file_not_sent_yet, Alone::Stored;
    kept_a_file_on_a_chain_through_one_not_sent: bases::an_index_read_late_proposes_a_file_whose_chain_passes_through_one_not_sent_yet, UNREADABLE;
    kept_a_directory_page_on_a_page_in_flight: pages::a_directory_page_is_not_built_on_a_page_in_flight_that_loses, NOTED;
    kept_an_extent_page_on_a_page_in_flight: pages::an_extent_page_is_not_built_on_a_page_in_flight_that_loses, NOTED;
    kept_a_directory_page_on_a_chain_through_one: pages::a_directory_page_is_not_built_on_a_chain_through_a_page_in_flight, UNREADABLE;
    kept_an_extent_page_on_a_chain_through_one: pages::an_extent_page_is_not_built_on_a_chain_through_a_page_in_flight, UNREADABLE;
    kept_an_inode_leaf_on_a_leaf_in_flight: pages::an_inode_leaf_is_not_built_on_a_leaf_in_flight_that_loses, UNREADABLE;
    kept_a_leaf_rebuilt_ahead_below_the_cap: pages::an_inode_leaf_rebuilt_ahead_that_loses_below_the_cap_reads_back, Alone::Passes;
    kept_a_leaf_on_a_base_with_other_ordinals: pages::an_inode_leaf_keeps_its_values_on_a_base_with_other_ordinals, UNREADABLE;
}
