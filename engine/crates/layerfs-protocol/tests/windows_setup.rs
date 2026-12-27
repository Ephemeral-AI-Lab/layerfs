//! Test the private pipe independently of a driver or database.
#![forbid(unsafe_code)]

use layerfs_protocol::{provision::windows::WindowsSetup, DaemonStore, StoreAuthority};
fn authority() -> StoreAuthority {
    StoreAuthority {
        binding: vec![3; 32],
        cursor_key: [4; 32],
    }
}
fn pg() -> WindowsSetup {
    WindowsSetup {
        store: DaemonStore::Postgres {
            url: "postgresql://me:private@localhost/data".into(),
            schema: "layerfs".into(),
            synchronous_commit: "local".into(),
            authority: authority(),
        },
        local: None,
    }
}
fn sqlite() -> WindowsSetup {
    WindowsSetup {
        store: DaemonStore::Sqlite {
            locator: if cfg!(windows) {
                r"C:\native\store.sqlite"
            } else {
                "/native/store.sqlite"
            }
            .into(),
            install: None,
        },
        local: Some(authority()),
    }
}
#[test]
fn pipe_requires_exactly_one_complete_setup() {
    for setup in [pg(), sqlite()] {
        let mut bytes = setup.encode().unwrap();
        let got = WindowsSetup::decode(&bytes).unwrap();
        assert_eq!(got.store, setup.store);
        assert_eq!(got.local, setup.local);
        assert!(!format!("{:?}", got.store).contains("private"));
        for n in 0..bytes.len() {
            assert!(WindowsSetup::decode(&bytes[..n]).is_err());
        }
        bytes.push(0);
        assert!(WindowsSetup::decode(&bytes).is_err());
        bytes.pop();
        bytes[7] = b'0';
        assert!(WindowsSetup::decode(&bytes).is_err());
    }
}
#[test]
fn never_mix_authorities() {
    let (mut a, mut b) = (sqlite(), pg());
    b.local = a.local.take();
    assert!(a.encode().is_err());
    assert!(b.encode().is_err());
    let mut malformed = sqlite().encode().unwrap();
    let end = malformed.len();
    malformed[end - 32..].fill(0);
    assert!(WindowsSetup::decode(&malformed).is_err());
    assert!(WindowsSetup::decode(&vec![0; WindowsSetup::LIMIT + 1]).is_err());
}
