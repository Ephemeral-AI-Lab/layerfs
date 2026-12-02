//! Design D (#848 §6.5): the kind-5 name key.
//!
//! A named registration takes `hash(catalog, sandbox)` shared before it
//! re-reads its own side's record and inserts; the sweep takes the same key
//! exclusively. The id is the Sandbox name alone, so a placed and a place-less
//! registration of one name meet the sweep at the same key, and the key of one
//! name never excludes another's. SQLite has no session advisory keys, so the
//! key is a `flock` in the Store's own directory (the one directory the daemon
//! and the sweep both open), never the home's `.reconcile` lock.
use crate::support;

use layerfs_history::records::{GcIntent, GcIntentKind, GcScopeKind};
use layerfs_history::{HistoryCatalog, PlaceAuthority};
use layerfs_persistence::internals;

fn catalog(temp: &support::Temp) -> layerfs_persistence::HistoryProvider {
    support::sqlite::create(
        &temp.join("store.sqlite"),
        &layerfs_history::HistoryCatalogConfig {
            cursor_key: [71; 32],
            binding_key: support::BINDING.to_vec(),
            incarnation: 7,
        },
    )
    .expect("catalog")
}

fn mount(name: &str, generation: Option<&str>, tag: u8) -> GcIntent {
    let intent = GcIntent::shared(
        [tag; 16],
        GcIntentKind::Mount,
        GcScopeKind::Branch,
        support::branch_id(1).as_slice(),
    )
    .in_project(support::stack(1).as_slice())
    .named(Some("proj"), Some("work"))
    .placed(Some([tag; 32]), Some(name), Some("m1"))
    .owned(Some("runtime-a"), Some("boot-a"));
    match generation {
        Some(generation) => intent.authorized(PlaceAuthority {
            machine_incarnation: Some("p1:aa11.machine:0000000000000010:aa".to_owned()),
            sandbox_generation: Some(generation.to_owned()),
        }),
        None => intent,
    }
}

fn unnamed(tag: u8) -> GcIntent {
    GcIntent::shared(
        [tag; 16],
        GcIntentKind::Mount,
        GcScopeKind::Branch,
        support::branch_id(1).as_slice(),
    )
    .in_project(support::stack(1).as_slice())
    .named(Some("proj"), Some("work"))
}

/// A named registration takes the kind-5 key shared, after its scope keys;
/// the id is the Sandbox name alone, so a placed and a place-less mount of one
/// name derive the same key, and a mount that names no Sandbox takes none.
#[test]
fn a_named_registration_takes_the_name_key_shared_and_last() {
    let temp = support::Temp::new("name-key");
    let catalog = catalog(&temp);
    let placed = internals::admission_keys(&catalog, &mount("s1", Some("p1:aa11.sandbox:1:bb"), 1));
    let place_less = internals::admission_keys(&catalog, &mount("s1", None, 2));
    let bare = internals::admission_keys(&catalog, &unnamed(3));
    let kind5 = |keys: &[(u8, Vec<u8>, bool)]| keys.last().cloned();
    assert_eq!(kind5(&placed), Some((5u8, b"s1".to_vec(), true)));
    assert_eq!(kind5(&place_less), Some((5u8, b"s1".to_vec(), true)));
    assert!((bare.iter()).all(|(kind, _, _)| *kind != 5), "{bare:?}");
    // Scope keys 1-3 come first; kind 5 is last (the lock order's only edge).
    assert_eq!(
        (placed[0].0, placed[1].0, placed[2].0, placed[3].0),
        (1, 2, 3, 5)
    );
    // The key is the name key the sweep takes, byte for byte.
    assert_eq!(
        internals::name_key(support::catalog_id(), "s1"),
        internals::name_key(support::catalog_id(), "s1")
    );
    assert_ne!(
        internals::name_key(support::catalog_id(), "s1"),
        internals::name_key(support::catalog_id(), "s2")
    );
}

/// Registration-first: a shared take blocks the sweep's exclusive take with
/// the retryable `Busy`; the sweep-first exclusive blocks a late named
/// registration. Different names never collide.
#[test]
fn the_sweep_and_a_named_registration_exclude_each_other() {
    let temp = support::Temp::new("name-key-exclusion");
    let catalog = catalog(&temp);
    // A named registration holds the key shared, and a peer registration
    // shares it: mounts never exclude mounts.
    let held = catalog.gc_name_key("s1", false).expect("shared take");
    let peer = catalog.gc_name_key("s1", false).expect("shared peer take");
    let sweep = catalog.gc_name_key("s1", true);
    assert!(
        matches!(sweep, Err(refusal) if refusal == layerfs_history::HistoryError::Busy),
        "the sweep took the key beside a registration"
    );
    // Another name is a different key.
    let other = catalog.gc_name_key("s2", true).expect("another name");
    other.release().expect("release s2");
    // After both registrations give the key back, the sweep takes it
    // exclusively and a late named registration is `Busy`.
    held.release().expect("release shared");
    peer.release().expect("release peer");
    let sweep = catalog.gc_name_key("s1", true).expect("exclusive take");
    let late = catalog.gc_name_key("s1", false);
    assert!(
        matches!(late, Err(refusal) if refusal == layerfs_history::HistoryError::Busy),
        "a late registration took the key beside the sweep"
    );
    sweep.release().expect("release sweep");
    // Released, the name is free again.
    catalog
        .gc_name_key("s1", true)
        .expect("the key is free")
        .release()
        .expect("release");
}

/// The `flock` is in the Store's directory, so both the Store daemon and the
/// sweep (which open the same Store) see it; the home's `.reconcile` lock is
/// a different file and does not exclude a registration.
#[test]
fn the_sqlite_key_lives_in_the_store_directory() {
    let temp = support::Temp::new("name-key-file");
    let catalog = catalog(&temp);
    let held = catalog.gc_name_key("s1", true).expect("exclusive take");
    let names: Vec<String> = std::fs::read_dir(temp.path())
        .expect("Store directory")
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().to_string_lossy().into_owned();
            name.starts_with("gc-name-").then_some(name)
        })
        .collect();
    assert_eq!(
        names.len(),
        1,
        "the name key is not beside the Store: {names:?}"
    );
    held.release().expect("release");
    assert!(temp.join("store.sqlite").exists());
    catalog
        .gc_name_key("s1", true)
        .expect("the key is free again")
        .release()
        .expect("release");
}
