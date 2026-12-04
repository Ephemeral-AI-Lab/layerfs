//! Control preserves confirmed header corruption despite schema-open refusal.
use {
    layerfs_persistence::diagnostic::{Options, Outcome},
    layerfs_store::{
        admin::record::identity::{Identity, Kind},
        backend::sqlite::diagnostic,
    },
};

/// A private (`0700`) scratch directory for one Store file: the kernel guard
/// admits a Store's own directory only, as in a home.
fn scratch(label: &str) -> std::path::PathBuf {
    use std::os::unix::fs::DirBuilderExt;
    let directory =
        std::env::temp_dir().join(format!("layerfs-doctor-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&directory)
        .unwrap();
    directory
}

#[test]
fn selected_malformed_store_has_structural_failure_and_incomplete_access() {
    let path = scratch("header").join("store.sqlite");
    std::fs::write(&path, vec![0xA5; 8192]).unwrap();
    let before = std::fs::read(&path).unwrap();
    let mut observations = Vec::new();
    let result = diagnostic::verify(
        &path,
        &Identity {
            kind: Kind::Sqlite,
            binding: b"raw-fixture".to_vec(),
            cursor_key: [71; 32],
        },
        None,
        Options::default(),
        &mut |o| observations.push(o),
    );
    assert!(result.is_err());
    assert!(
        observations
            .iter()
            .any(|o| o.id == "store.database.structure" && o.outcome == Outcome::Fail),
        "{observations:?}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[test]
fn binding_mismatch_keeps_logical_access_unavailable_without_corruption() {
    use layerfs_persistence::{PersistenceConfig, SqliteHandles, SqlitePersistenceProfile};
    use layerfs_storage::StoragePolicy;
    let path = scratch("binding").join("store.sqlite");
    let handles = SqliteHandles::create(
        PersistenceConfig::sqlite(&path).with_sqlite_profile(SqlitePersistenceProfile::Normal),
        StoragePolicy::frozen_default(),
        &layerfs_history::HistoryCatalogConfig {
            binding_key: b"correct-binding".to_vec(),
            cursor_key: [71; 32],
            incarnation: 7,
        },
    )
    .unwrap();
    handles.seal().unwrap();
    let before = std::fs::read(&path).unwrap();
    let mut observations = Vec::new();
    let result = diagnostic::verify(
        &path,
        &Identity {
            kind: Kind::Sqlite,
            binding: b"wrong-binding".to_vec(),
            cursor_key: [71; 32],
        },
        None,
        Options::default(),
        &mut |o| observations.push(o),
    );
    let refusal = result.expect_err("another Store's file is refused");
    assert!(
        refusal.message.contains("records another Store's identity")
            && !refusal.message.contains("malformed"),
        "{refusal:?}"
    );
    assert!(
        !observations.iter().any(|o| o.outcome == Outcome::Fail),
        "{observations:?}"
    );
    assert!(
        observations
            .iter()
            .any(|o| o.id == "store.identity" && o.outcome == Outcome::Unknown),
        "{observations:?}"
    );
    assert!(
        observations
            .iter()
            .any(|o| o.id == "store.database.structure"
                && o.outcome == Outcome::Pass
                && o.message.contains("separate")),
        "{observations:?}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

/// A file that records this Store's id but fails schema validation is damage:
/// the id check must not hide it (layerfs-project#285).
#[test]
fn matching_identity_with_a_failing_schema_is_an_admission_failure() {
    use layerfs_persistence::{PersistenceConfig, SqliteHandles, SqlitePersistenceProfile};
    use layerfs_storage::StoragePolicy;
    const BINDING: &[u8] = b"schema-fails-binding";
    let path = scratch("schema").join("store.sqlite");
    let handles = SqliteHandles::create(
        PersistenceConfig::sqlite(&path).with_sqlite_profile(SqlitePersistenceProfile::Normal),
        StoragePolicy::frozen_default(),
        &layerfs_history::HistoryCatalogConfig {
            binding_key: BINDING.to_vec(),
            cursor_key: [71; 32],
            incarnation: 7,
        },
    )
    .unwrap();
    handles.seal().unwrap();
    // `history_meta` stores `binding_key` and then `identity_format` (3, a
    // one-byte integer) in its row; set the format to 4 in place, leaving
    // the id intact.
    let mut bytes = std::fs::read(&path).unwrap();
    let mut row = BINDING.to_vec();
    row.push(3);
    let at: Vec<usize> = (0..=bytes.len() - row.len())
        .filter(|&i| bytes[i..i + row.len()] == row[..])
        .collect();
    assert_eq!(at.len(), 1, "one history_meta row holds the binding");
    bytes[at[0] + BINDING.len()] = 4;
    std::fs::write(&path, &bytes).unwrap();
    let identity = Identity {
        kind: Kind::Sqlite,
        binding: BINDING.to_vec(),
        cursor_key: [71; 32],
    };
    assert!(diagnostic::sqlite_identity(&path, &identity).unwrap());
    let mut observations = Vec::new();
    let result = diagnostic::verify(&path, &identity, None, Options::default(), &mut |o| {
        observations.push(o)
    });
    let refusal = result.expect_err("a failing schema is refused");
    assert!(!refusal.message.contains("another Store"), "{refusal:?}");
    assert!(
        observations
            .iter()
            .any(|o| o.id == "store.schema.admission" && o.outcome == Outcome::Fail),
        "{observations:?}"
    );
    assert!(
        !observations.iter().any(|o| o.id == "store.identity"),
        "{observations:?}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}
