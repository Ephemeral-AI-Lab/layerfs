//! Protocol discovery is separate from the controller's device observation.
//! No system mount, drive reassignment or unmount is attempted.
#![cfg(windows)]
use layerfs_history::WorkspaceId;
use layerfs_protocol::daemon::{WindowsNfsEndpoint, WindowsNfsReply, WorkspaceToken};
use layerfs_sandbox::{WindowsDriveError, WindowsNfsDrive};
use std::{ffi::OsStr, io, os::windows::ffi::OsStringExt};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

fn offer(letter: Option<u8>) -> WindowsNfsReply {
    WindowsNfsReply {
        token: WorkspaceToken {
            workspace: WorkspaceId::from_authority([3; 32]).unwrap(),
            namespace: 4,
        },
        mount: 7,
        cleaned: false,
        unmount_replies: None,
        endpoint: Some(WindowsNfsEndpoint {
            unc: false,
            letter,
            read_only: false,
            port: 4421,
            path: format!("/{TOKEN}"),
        }),
    }
}

#[test]
fn exact_provider_drive_logon_address_and_share_are_required() {
    for letter in [b'Z', b'Y', b'X', b'W', b'D'] {
        let mut e = offer(Some(letter)).endpoint.unwrap();
        let ip = 1 + b'Z' - letter;
        let good = format!(
            r"\Device\MRxNfs\;{}:000000000000cad1\127.0.0.{ip}\{TOKEN}",
            char::from(letter)
        );
        for mode in [false, true] {
            e.read_only = mode;
            for target in [good.clone(), good.to_lowercase(), format!("{good}\\")] {
                assert!(WindowsNfsDrive::matches(&e, OsStr::new(&target)));
            }
            for bad in [
                good.replace("MRxNfs", "Mup"),
                good.replace("Device", "DosDevices"),
                good.replace("000000000000cad1", ""),
                good.replace("cad1", "bad id"),
                good.replace("cad1", "bad/id"),
                good.replace(&format!(";{}:", char::from(letter)), ";C:"),
                good.replace("127.0.", "127.1."),
                good.replace(&format!("127.0.0.{ip}"), "127.0.0.55"),
                good.replace(TOKEN, "0123456789abcdef"),
                good[..good.len() - 1].to_owned() + "0",
                good.clone() + r"\child",
                good.clone() + r"\\",
                format!("{good}\0{good}"),
                format!(r"\\127.0.0.{ip}\{TOKEN}"),
            ] {
                assert!(!WindowsNfsDrive::matches(&e, OsStr::new(&bad)));
            }
            let invalid = std::ffi::OsString::from_wide(&[0xd800]);
            assert!(!WindowsNfsDrive::matches(&e, &invalid));
        }
    }
}

#[test]
fn direct_finished_and_invalid_offers_never_reach_the_operation() {
    let normal = offer(Some(b'Y'));
    let mut offers = vec![
        offer(None),
        offer(Some(b'A')),
        offer(Some(b'y')),
        offer(Some(0)),
    ];
    let mut missing = normal.clone();
    missing.endpoint = None;
    offers.push(missing);
    let mut stale = normal.clone();
    stale.mount = 0;
    offers.push(stale);
    let mut no_port = normal.clone();
    no_port.endpoint.as_mut().unwrap().port = 0;
    offers.push(no_port);
    for path in [
        TOKEN.to_owned(),
        format!("/{TOKEN}/"),
        format!("/{}", TOKEN.to_uppercase()),
        format!("/{TOKEN}\0"),
        format!("/{}g", &TOKEN[..31]),
    ] {
        let mut bad = normal.clone();
        bad.endpoint.as_mut().unwrap().path = path;
        offers.push(bad);
    }
    for reply in offers {
        assert!(matches!(
            WindowsNfsDrive::attach(&reply, |_| panic!("no mount")),
            Err(WindowsDriveError::InvalidOffer)
        ));
    }
    for d in [0, b'A', b'C', b'z', b':', b'['] {
        assert_eq!(
            layerfs_os::windows_drive::target(d).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
}

#[test]
fn caller_failure_or_a_missing_device_never_proves_a_mapping() {
    let reply = offer(Some(b'Y'));
    // Query an existing slot without changing it. An occupied letter blocks
    // even these inert callbacks. Neither callback launches a system command.
    for success in [false, true] {
        let mut calls = 0;
        let result = WindowsNfsDrive::attach(&reply, |e| {
            calls += 1;
            assert_eq!(e.letter, Some(b'Y'));
            if success {
                Ok(())
            } else {
                Err(io::Error::other(TOKEN))
            }
        });
        match result {
            Err(WindowsDriveError::Occupied) => assert_eq!(calls, 0),
            Err(WindowsDriveError::MountUnknown) => assert_eq!(calls, 1),
            _ => panic!("unverified mapping"),
        }
    }
}
