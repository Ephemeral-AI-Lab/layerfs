mod aborted_commit;
mod acquisition;
mod alone_message;
mod captured_save_fault;
#[path = "../../../../../core/crates/layerfs-storage/tests/support/chain_counts.rs"]
mod chain_count_script;
mod chain_counts;
#[path = "../support/pg/chains.rs"]
mod chains;
mod commit_round_trips;
mod history_scaling;
mod identical_ids;
mod import_rival;
#[path = "../../../../../core/crates/layerfs-storage/tests/support/import_rival.rs"]
mod import_rival_script;
mod kept_plans;
mod leaf_ordinals;
mod own_reads;
#[path = "../../../../../core/crates/layerfs-storage/tests/support/race_script.rs"]
mod race_script;
mod random_races;
mod range_rows;
mod reserve_message;
mod save_flight_fault;
mod stale_lists;
#[path = "../support/mod.rs"]
mod support;
mod unsettled_bases;
mod unsettled_not_sent;
mod value_block_plans;
mod vanished_bases;

use support::pg::fault_proxy::take;
