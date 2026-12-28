//! The daemon's private config: its Store kind, route and redacted Debug.
use layerfs_protocol::provision::daemon_setup::{DaemonLimits, DaemonSetup, IdleExit};
use layerfs_protocol::provision::manifest::{ProviderKind, StoreManifest, StoreProfile};
use layerfs_protocol::{DaemonStore, KernelRoute, StoreAuthority};

// The manifest format also requires a leading slash. A UNC literal
// satisfies both checks on Windows. These tests never open a Store.
fn manifest_path() -> String {
    if cfg!(windows) {
        "//localhost/fixture/layerfs-store/global/store.sqlite".into()
    } else {
        "/layerfs-store/global/store.sqlite".into()
    }
}

fn manifest() -> StoreManifest {
    StoreManifest {
        provider: ProviderKind::Sqlite,
        locator: manifest_path(),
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
        overlay: super::host_path("/layerfs-local/overlay/overlay.sqlite"),
        mounts: super::host_path("/workspaces"),
        command_uid: 501,
        command_gid: 20,
        limits: DaemonLimits {
            connections: 8,
            handshake_ms: 2000,
            idle_ttl_ms: 60_000,
            request_deadline_ms: 60_000,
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
                locator: manifest_path(),
                install: None,
            },
            DaemonStore::Sqlite {
                locator: manifest_path(),
                install: Some(manifest()),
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
    assert!(value.opens_existing());
    assert!(!printed.contains("secret-pw"), "{printed}");
    assert!(printed.contains("lfc_team"));
}

#[test]
fn an_install_manifest_must_match_the_locator_and_be_disposable() {
    let mut m = manifest();
    m.locator = manifest_path().replace("/global/", "/other/");
    m.check().unwrap();
    assert_ne!(m.locator, manifest_path());
    for store in [
        DaemonStore::Sqlite {
            locator: manifest_path(),
            install: Some(m),
        },
        {
            let mut m = manifest();
            m.profile = StoreProfile::Durable;
            DaemonStore::Sqlite {
                locator: manifest_path(),
                install: Some(m),
            }
        },
    ] {
        assert!(setup(store, KernelRoute::Fuse).encode().is_err());
    }
}

#[test]
fn unknown_route_or_store_bytes_and_the_old_magic_are_refused() {
    let value = setup(
        DaemonStore::Sqlite {
            locator: super::host_path("/x/store.sqlite"),
            install: None,
        },
        KernelRoute::Fuse,
    );
    let bytes = value.encode().unwrap();
    // The final byte is the absent install flag. The locator has a
    // two-byte size preceded by the route and Store discriminants.
    let path = super::host_path("/x/store.sqlite");
    let start = bytes.len() - 1 - path.len();
    assert_eq!(&bytes[start..bytes.len() - 1], path.as_bytes());
    assert_eq!(&bytes[start - 4..start - 2], &[0, 0]);
    let mut bad_route = bytes.clone();
    bad_route[start - 4] = 9;
    assert!(DaemonSetup::decode(&bad_route).is_err());
    let mut bad_kind = bytes.clone();
    bad_kind[start - 3] = 9;
    assert!(DaemonSetup::decode(&bad_kind).is_err());
    // Preserve the old length and path corruption cases as well.
    for index in [start - 1, start] {
        let mut malformed = bytes.clone();
        malformed[index] = 9;
        assert!(DaemonSetup::decode(&malformed).is_err());
    }
    let mut old = bytes;
    old[4] = 8;
    assert!(DaemonSetup::decode(&old).is_err());
}

/// The idle ending is an optional trailing section: absent, a setup has the
/// bytes it had before the field existed; present, it round-trips; a zero
/// period, a relative guard and an unknown section tag are refused.
#[test]
fn the_idle_exit_section_is_optional_and_checked() {
    let store = || DaemonStore::Sqlite {
        locator: super::host_path("/x/store.sqlite"),
        install: None,
    };
    let plain = setup(store(), KernelRoute::Nfs);
    let without = plain.encode().unwrap();
    assert!(without.ends_with(b"/x/store.sqlite\x00"));
    let mut idle = plain.clone();
    idle.idle_exit = Some(IdleExit {
        after_ms: 60_000,
        guard: super::host_path("/home/u/.layerfs/sandbox/host/lock"),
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
            guard: super::host_path("/lock"),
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
