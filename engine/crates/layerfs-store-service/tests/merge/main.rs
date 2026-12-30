mod by_serial;
#[cfg(unix)]
mod folder_times;
mod forms_fixture;
#[allow(dead_code)]
#[path = "../support/installed_store.rs"]
mod installed;
mod large_text;
mod merged_twice;
mod metadata_only;
mod mixed_forms;
mod paths;
mod replay_merges;
mod root_oracle;
mod scale;
#[allow(dead_code)]
#[path = "../support/sdk.rs"]
mod support;
mod units;
#[allow(dead_code)]
#[path = "../support/view.rs"]
mod view;
