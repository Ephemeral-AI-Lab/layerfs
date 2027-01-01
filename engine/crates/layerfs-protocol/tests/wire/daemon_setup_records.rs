//! The daemon's private config: its Store kind, route and redacted Debug.
use layerfs_protocol::provision::daemon_setup::{DaemonLimits, DaemonSetup, IdleExit};
use layerfs_protocol::provision::manifest::{ProviderKind, StoreManifest, StoreProfile};
use layerfs_protocol::{DaemonStore, KernelRoute, StoreAuthority};

fn manifest() -> StoreManifest {
    StoreManifest {
        provider: ProviderKind::Sqlite,
        locator: "/layerfs-store/global/store.sqlite".into(),
        profile: StoreProfile::Normal,
        binding: vec![7; 32],
        cursor_key: [9; 32],
        stack: [0; 17],
        branch: [0; 17],
        root: [0; 32],
        bytes: 1,
        host_sqlite: "3.50.4".into(),
        daemon_sqlite: Some("3.50.4".into()),
    }
}

fn postgres() -> DaemonStore {
    DaemonStore::Postgres {
        url: "postgresql://lfs:secret-pw@host.docker.internal:5432/layerfs".into(),
        schema: "lfc_team".into(),
        synchronous_commit: "local".into(),
        authority: StoreAuthority {
            binding: vec![7; 32],
            cursor_key: [9; 32],
        },
    }
}

fn setup(store: DaemonStore, route: KernelRoute) -> DaemonSetup {
    DaemonSetup {
        listen: "0.0.0.0:30421".into(),
        private_key: [1; 32],
        control_peer: [2; 32],
        route,
        overlay: "/layerfs-local/overlay/overlay.sqlite".into(),
        mounts: "/workspaces".into(),
        command_uid: 501,
        command_gid: 20,
        limits: DaemonLimits {
            connections: 8,
            handshake_ms: 2000,
            cache_bytes: 1 << 20,
            namespaces: 16,
            pager_kib: 1024,
            serial_low_water: 256,
        },
        store,
        idle_exit: None,
    }
}

#[test]
fn each_store_and_route_round_trips() {
    for route in [KernelRoute::Fuse, KernelRoute::Nfs] {
        for store in [
            DaemonStore::Sqlite {
                locator: "/layerfs-store/global/store.sqlite".into(),
                install: manifest(),
            },
            postgres(),
        ] {
            let value = setup(store, route);
            assert_eq!(
                DaemonSetup::decode(&value.encode().unwrap()).unwrap(),
                value
            );
        }
    }
}

#[test]
fn a_postgresql_setup_never_prints_its_url_or_cursor_key() {
    let value = setup(postgres(), KernelRoute::Nfs);
    let printed = format!("{value:?}");
    assert!(!printed.contains("secret-pw"), "{printed}");
    assert!(printed.contains("lfc_team"));
}

#[test]
fn an_install_manifest_must_match_the_locator_and_be_disposable() {
    let mut m = manifest();
    m.locator = "/other/store.sqlite".into();
    for store in [
        DaemonStore::Sqlite {
            locator: "/layerfs-store/global/store.sqlite".into(),
            install: m,
        },
        {
            let mut m = manifest();
            m.profile = StoreProfile::Durable;
            DaemonStore::Sqlite {
                locator: "/layerfs-store/global/store.sqlite".into(),
                install: m,
            }
        },
    ] {
        assert!(setup(store, KernelRoute::Fuse).encode().is_err());
    }
}

#[test]
fn unknown_route_or_store_bytes_and_the_old_magic_are_refused() {
    let mut m = manifest();
    m.locator = "/x/store.sqlite".into();
    let value = setup(
        DaemonStore::Sqlite {
            locator: "/x/store.sqlite".into(),
            install: m,
        },
        KernelRoute::Fuse,
    );
    let bytes = value.encode().unwrap();
    // the route byte sits after the fixed fields: flip it to an unknown value
    let store_field = bytes
        .windows(12)
        .position(|w| w == b"/x/store.sql")
        .unwrap();
    let mut bad_route = bytes.clone();
    bad_route[store_field - 4] = 9;
    assert!(DaemonSetup::decode(&bad_route).is_err());
    let mut bad_kind = bytes.clone();
    bad_kind[store_field - 3] = 9;
    assert!(DaemonSetup::decode(&bad_kind).is_err());
    // Presence byte 0 (absent manifest) is refused while keeping the legacy wire slot.
    let presence = store_field + "/x/store.sqlite".len();
    assert_eq!(bytes[presence], 1);
    let mut absent_manifest = bytes[..=presence].to_vec();
    absent_manifest[presence] = 0;
    assert!(DaemonSetup::decode(&absent_manifest).is_err());
    let mut old = bytes;
    old[4] = 9;
    assert!(DaemonSetup::decode(&old).is_err());
}

/// The idle ending is an optional trailing section: absent, a setup has the
/// bytes it had before the field existed; present, it round-trips; a zero
/// period, a relative guard and an unknown section tag are refused.
#[test]
fn the_idle_exit_section_is_optional_and_checked() {
    let mut m = manifest();
    m.locator = "/x/store.sqlite".into();
    let encoded_manifest = m.encode().unwrap();
    let plain = setup(
        DaemonStore::Sqlite {
            locator: "/x/store.sqlite".into(),
            install: m,
        },
        KernelRoute::Nfs,
    );
    let without = plain.encode().unwrap();
    let mut expected_tail =
        Vec::with_capacity(b"/x/store.sqlite".len() + 1 + 2 + encoded_manifest.len());
    expected_tail.extend_from_slice(b"/x/store.sqlite");
    expected_tail.push(1);
    expected_tail.extend_from_slice(&(encoded_manifest.len() as u16).to_be_bytes());
    expected_tail.extend_from_slice(&encoded_manifest);
    assert!(without.ends_with(&expected_tail));
    let mut idle = plain.clone();
    idle.idle_exit = Some(IdleExit {
        after_ms: 60_000,
        guard: "/home/u/.layerfs/sandbox/host/lock".into(),
    });
    let with = idle.encode().unwrap();
    assert!(with.starts_with(&without));
    assert_eq!(DaemonSetup::decode(&with).unwrap(), idle);
    let mut unknown = with.clone();
    unknown[without.len()] = 2;
    assert!(DaemonSetup::decode(&unknown).is_err());
    for bad in [
        IdleExit {
            after_ms: 0,
            guard: "/lock".into(),
        },
        IdleExit {
            after_ms: 1,
            guard: "relative/lock".into(),
        },
    ] {
        let mut value = plain.clone();
        value.idle_exit = Some(bad);
        assert!(value.encode().is_err());
    }
}
