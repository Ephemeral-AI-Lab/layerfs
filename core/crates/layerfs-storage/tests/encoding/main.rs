mod base_budget;
mod candidate_ring_recency;
mod chain_budget_scaling;
mod codec_frames;
mod codec_region_reuse;
mod content_signature;
mod counted_short;
mod depth_counts;
mod inode_pages;
mod lazy_candidate_ring;
mod losing_chunk_bases;
mod mapped_admission_flag;
#[path = "../support/memory_metadata.rs"]
mod metadata;
mod program_pages;
mod rebased_fraction;
mod region_pool;
mod sparse_edges;
#[path = "../support/mod.rs"]
mod support;
#[path = "../../../layerfs-content/tests/support/versions.rs"]
mod versions;
