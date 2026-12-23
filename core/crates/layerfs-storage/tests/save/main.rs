mod canonical_lengths;
mod captured_payload_retention;
mod carried_pages;
#[path = "../support/chain_provider.rs"]
mod chains;
mod concurrent_winner_chain;
mod demand_locality;
mod encode_workers;
mod encoder_reuse;
mod exact_reuse_trust;
mod kept_ids_pooled_chains;
#[path = "../support/memory_metadata.rs"]
mod metadata;
mod overlapped_waves;
mod own_index;
mod own_packs;
mod pack_spill;
mod paged_reads;
mod resolved_reads;
mod ring_prefix_admission;
#[path = "../support/mod.rs"]
mod support;
mod wave_reference_locates;
