mod caller_delete;
mod dead_daemon;
mod destroy;
#[cfg(unix)]
mod failure_words;
mod forced_close;
mod half_created;
#[cfg(unix)]
mod handed_intents;
mod host_daemon;
#[cfg(unix)]
mod installed_repair;
mod machine_close;
#[cfg(unix)]
mod place_evidence;
#[cfg(unix)]
#[path = "../support/script.rs"]
mod script;
#[cfg(unix)]
mod shown_owner;
mod uncertain_failure;
mod unreachable_store;
