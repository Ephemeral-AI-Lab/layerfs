//! The Node front end of the `layerfs` package (#533 step 14): one entry,
//! [`Calls`], that runs the library's call on a native thread of its own;
//! [`table`], the call table the package builds its families from; and
//! [`close`], the top-level `layerfs.close()`. Arguments, events and answers
//! cross as JSON text. Each call's events arrive in order before its answer.
//! Nothing is retried here.
mod call;
mod control;

use layerfs_api::{call_json_cancellable, table_json};

pub use call::{close, table, Calls, Cancellation};
