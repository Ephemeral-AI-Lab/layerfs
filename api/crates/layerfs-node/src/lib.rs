//! The Node front end of the `layerfs` package (#533 step 14): one entry,
//! [`call`], that makes exactly the library's `layerfs_api::call_json` on
//! its own OS thread (layerfs-project#210); [`table`], the call table the
//! package builds its families from; and [`close`], the top-level
//! `layerfs.close()`. Arguments, results and events cross as JSON text,
//! bytes as `{ "base64": … }`. The Promise always resolves, to
//! `{ events, answer }` with `answer` `{ value }` or
//! `{ refused: { error, message, ... } }`. Nothing is retried here.
mod call;
mod run;

pub use call::{call, close, table, Cancellation};
