// Exercises the Unix backup and bucket transports.
#![cfg(unix)]
mod doctor_connection;
mod doctor_deadline;
mod folder_pieces;
mod keep_alive;
mod minio;
mod outcomes;
#[path = "../support/doctor_s3.rs"]
mod peer;
mod progress_listing;
#[path = "../../../layerfs-machine/tests/support/shortened.rs"]
mod shortened;
mod span_words;
mod write_test;
