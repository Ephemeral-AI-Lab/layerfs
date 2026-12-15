//! The one dispatcher (`call`) with its call log line (`call_log`), the
//! JSON-text entry for the bindings (`call_json`) and the public entry
//! points bound to the call table (`entry`).
pub(crate) mod call;
pub(crate) mod call_json;
pub(crate) mod call_log;
pub(crate) mod entry;
