//! The bundled SQLite is compiled as `.cargo/config.toml` says.
use crate::support::fixture::Temp;
use layerfs_overlay::{Overlay, ProfileConfig};

/// cargo keeps the SQLite a target has when only `LIBSQLITE3_FLAGS` changed;
/// the root `Cargo.toml` says what makes it compile SQLite again.
#[test]
fn sqlite_is_compiled_with_the_options_of_the_repository() {
    let temp = Temp::new();
    let db = Overlay::create(&temp.0.join("overlay.sqlite"), ProfileConfig::default()).unwrap();
    let options = &db.profile().compile_options;
    for option in [
        "DEFAULT_MEMSTATUS=0",
        "DISABLE_PAGECACHE_OVERFLOW_STATS",
        "OMIT_DECLTYPE",
        "OMIT_PROGRESS_CALLBACK",
        "OMIT_SHARED_CACHE",
        "USE_ALLOCA",
    ] {
        assert!(options.iter().any(|o| o == option), "without {option}");
    }
    for option in ["ENABLE_COLUMN_METADATA", "ENABLE_MEMORY_MANAGEMENT"] {
        assert!(!options.iter().any(|o| o == option), "with {option}");
    }
}
