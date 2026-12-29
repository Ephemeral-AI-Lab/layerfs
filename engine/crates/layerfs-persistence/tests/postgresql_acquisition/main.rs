#[allow(dead_code)] // only `with_option` is used here
#[path = "../support/pg/conninfo.rs"]
mod conninfo;
mod flights;
mod locate_each;
mod placement_fault;
mod placement_reads;
mod reads;
mod removal;
#[path = "../support/mod.rs"]
mod support;
mod units;
