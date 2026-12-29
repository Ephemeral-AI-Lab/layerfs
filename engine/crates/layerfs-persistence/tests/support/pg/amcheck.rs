//! The `amcheck` extension, which the doctor's physical checks need: without
//! it they answer `Unknown`, so a test that wants a clean Store installs it.
#![allow(dead_code)] // binaries that audit no Store

/// Installs it in the database of `url`, unless it is there. Two sessions that
/// create it at once race (one fails 23505), so each takes the lock that
/// layerfs-store-service's tests take for it.
pub fn install(url: &str) {
    install_on(&mut postgres::Client::connect(url, postgres::NoTls).expect("amcheck client"));
}

/// Install on the fixture's direct session when it already owns one.
pub fn install_on(client: &mut postgres::Client) {
    client
        .batch_execute(
            "BEGIN; SELECT pg_advisory_xact_lock(768, 1); \
             CREATE EXTENSION IF NOT EXISTS amcheck WITH SCHEMA public; COMMIT",
        )
        .expect("amcheck");
}
