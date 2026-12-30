#[cfg(unix)]
mod family;
mod host_names;
#[cfg(unix)]
mod nameless_records;
#[cfg(unix)]
mod platforms_setup;
mod provider_names;
#[cfg(unix)]
mod refusal_order;
#[cfg(unix)]
mod removed_platforms;
#[path = "../support/root.rs"]
mod root;

#[cfg(all(unix, feature = "machine"))]
#[path = "../support/env.rs"]
mod env;
#[cfg(all(unix, feature = "machine"))]
use env::env_lock;
