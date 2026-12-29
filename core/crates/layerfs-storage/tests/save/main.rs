mod backstop_alone;
mod base_places;
mod canonical_lengths;
mod captured_payload_retention;
mod carried_pages;
#[path = "../support/chain_counts.rs"]
mod chain_count_script;
mod chain_counts;
#[path = "../support/chain_provider.rs"]
mod chains;
mod chunks_counted_short;
mod concurrent_winner_chain;
mod demand_locality;
mod edited_chunks;
mod encode_workers;
mod encoder_reuse;
mod exact_reuse_trust;
mod files_counted_short;
mod kept_ids_pooled_chains;
mod kept_reads;
mod leaves_counted_short;
mod memo_lookup;
#[path = "../support/memory_metadata.rs"]
mod metadata;
mod one_writer;
mod overlapped_waves;
mod own_index;
mod own_packs;
mod own_records;
mod pack_spill;
mod paged_reads;
#[path = "../support/race_script.rs"]
mod race_script;
mod random_races;
mod resolved_reads;
mod ring_prefix_admission;
mod root_to_restore;
mod settle_faults;
#[path = "../support/mod.rs"]
mod support;
mod trials_ahead;
mod trials_and_waiting_records;
#[allow(dead_code)]
#[path = "../support/turn.rs"]
mod turn;
mod turns;
mod unsettled_bases;

#[test]
#[ignore = "load: tools/run_tests.py load"]
fn a_chain_stored_before_each_publication() {
    unsettled_bases::chain_before_publication(0..12);
}

mod unsettled_pages;
mod unsettled_points;
mod unsettled_restore;
mod unsettled_roots;
mod wave_reference_locates;
