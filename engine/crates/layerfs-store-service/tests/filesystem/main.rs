mod bytes_scan;
mod glob_patterns;
mod grep_lines;
mod grep_reads;
mod grep_windows;
#[allow(dead_code)]
#[path = "../support/installed_store.rs"]
mod installed;
mod large_file_budget;
mod list_entries;
mod page_budget;
mod query;
mod reads_during_publish;
mod reads_under_publish;
mod root_batches;
mod search_demands;
mod stat_symlink;
#[allow(dead_code)]
#[path = "../support/sdk.rs"]
mod support;
mod text_scan;
mod written_back;
