//! Frozen matched component screens for publication accounting (#327), one
//! module per format version, selected by `SCREEN_SCENARIO`. No SDK/FUSE
//! timing claim.
#[cfg(unix)]
mod v2;
#[cfg(unix)]
mod v3;
#[cfg(unix)]
mod v4;
#[cfg(unix)]
mod v5;

#[cfg(unix)]
fn main() {
    match std::env::var("SCREEN_SCENARIO").as_deref() {
        Ok("issue327-publication-totals-v2") => v2::main(),
        Ok("issue327-publication-totals-v3") => v3::main(),
        Ok("issue327-publication-totals-v4") => v4::main(),
        Ok("issue327-publication-totals-v5") => v5::main(),
        other => panic!("unknown SCREEN_SCENARIO {other:?}"),
    }
}

#[cfg(not(unix))]
fn main() -> std::process::ExitCode {
    eprintln!("publication_counters requires Unix allocated-block counts");
    std::process::ExitCode::FAILURE
}
