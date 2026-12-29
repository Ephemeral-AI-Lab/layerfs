//! The public Windows share has no Workspace handle or enumerable children.
use super::{client, config, Client, Fixture, Server, TcpListener};
use layerfs_nfs::protocol::xdr::{Reader, Writer};
use std::io;

const SHARE: &str = "/layerfs";
const CHILD: &str = "0123456789abcdef0123456789abcdef";

fn start(fixture: &Fixture, path: String, read_only: bool) -> io::Result<Server> {
    let mut export = config();
    export.windows_client = true;
    export.read_only = read_only;
    export.path = path;
    Server::start_windows_unc(
        TcpListener::bind(("127.0.0.1", 0))?,
        fixture.services.clone(),
        fixture.mount,
        export,
    )
}

#[test]
fn listed_directory_never_grants_or_enumerates_a_workspace() {
    let fixture = Fixture::open("listed");
    let path = format!("{SHARE}/{CHILD}");
    let mut server = start(&fixture, path.clone(), false).unwrap();
    let mut peer = Client::connect(server.local_addr(), 501, 20);
    let (accept, bytes) = peer.call(client::MOUNT, 5, &[]);
    assert_eq!(accept, 0);
    let mut exports = Reader::new(&bytes);
    assert!(exports.bool().unwrap());
    assert_eq!(exports.opaque(1024).unwrap(), SHARE.as_bytes());
    assert!(!exports.bool().unwrap());
    assert!(!exports.bool().unwrap());
    assert_eq!(exports.remaining(), 0);
    assert_eq!(peer.call(client::MOUNT, 2, &[]), (0, vec![0; 4]));
    assert_eq!(peer.try_mnt(&format!("/{CHILD}")), Err(client::NOENT));
    assert_eq!(peer.try_mnt(&format!("{path}x")), Err(client::NOENT));
    let outer = peer.mnt(SHARE);
    let attr = peer.getattr(&outer).unwrap();
    assert_eq!((attr.kind, attr.mode, attr.fileid), (2, 0o555, 0));
    assert_eq!(peer.access(&outer, 63), Ok(3));
    for op in [18, 19, 20] {
        let mut a = Writer::new();
        a.opaque(&outer);
        let (accept, data) = peer.call(client::NFS, op, a.as_bytes());
        assert_eq!(accept, 0);
        assert_eq!(Reader::new(&data).u32(), Ok(client::OK));
    }
    for plus in [false, true] {
        let (entries, verifier, eof) = peer.readdir(&outer, 0, 0, 4096, plus).unwrap();
        assert!(entries.is_empty() && eof && verifier == 0);
        assert!(matches!(
            peer.readdir(&outer, 1, 0, 4096, plus),
            Err(client::BAD_COOKIE)
        ));
    }
    for name in [b".".as_slice(), b".."] {
        assert_eq!(peer.lookup(&outer, name).unwrap().0, outer);
    }
    for name in [
        "workspace",
        "data",
        &CHILD[..31],
        &CHILD.to_ascii_uppercase(),
        &format!("{CHILD}x"),
    ] {
        assert!(matches!(
            peer.lookup(&outer, name.as_bytes()),
            Err(client::NOENT)
        ));
    }
    let mut invalid = Writer::new();
    invalid.opaque(&outer).opaque(CHILD.as_bytes()).u32(1);
    assert_eq!(peer.call(client::NFS, 3, invalid.as_bytes()).0, 4);
    assert!(matches!(
        peer.touch(&outer, b"data", 0o600),
        Err(client::ROFS)
    ));
    assert!(matches!(peer.write(&outer, 0, b"x"), Err(client::ROFS)));
    assert!(matches!(
        peer.rename(&outer, b"data", &outer, b"other"),
        Err(client::ROFS)
    ));
    let mut other = outer.clone();
    other[0] ^= 1;
    assert!(matches!(peer.getattr(&other), Err(client::BADHANDLE)));
    let mut probe = Writer::new();
    probe.opaque(SHARE.as_bytes());
    assert_eq!(
        peer.call(client::MOUNT, 3, probe.as_bytes()),
        (0, Vec::new())
    );
    assert_eq!(peer.call(client::MOUNT, 0, &[]), (0, Vec::new()));
    assert_eq!(server.unmount_replies(), 0);
    assert!(!server.mount_reply_pending_or_sent());
    assert!(!server.mount_replied());
    // Only the complete original path returns a real Workspace handle.
    let real = peer.mnt(&path);
    assert_ne!(real, outer);
    assert_eq!(peer.call(client::MOUNT, 0, &[]), (0, Vec::new()));
    assert!(server.mount_replied());
    for (name, extra, expected) in [
        ("/another", false, 0),
        (SHARE, true, 0),
        (SHARE, false, 1),
        (&path, false, 2),
    ] {
        let mut a = Writer::new();
        a.opaque(name.as_bytes());
        if extra {
            a.u32(0);
        }
        assert_eq!(peer.call(client::MOUNT, 3, a.as_bytes()), (0, Vec::new()));
        assert_eq!(peer.call(client::MOUNT, 0, &[]), (0, Vec::new()));
        assert_eq!(server.unmount_replies(), expected);
    }
    drop(peer);
    server.shutdown();
    assert!(server.joined());
    fixture.finish();
}

#[test]
fn paired_names_are_only_for_writable_windows_unc() {
    let fixture = Fixture::open("paired");
    let path = format!("{SHARE}/{CHILD}");
    for bad in [
        SHARE.to_owned(),
        format!("{SHARE}{SHARE}"),
        format!("/{CHILD}/{CHILD}"),
        format!("/other/{CHILD}"),
        format!("{SHARE}//{CHILD}"),
        path.to_ascii_uppercase(),
        format!("{path}/x"),
        format!("{SHARE}/x"),
        format!("/x/{CHILD}"),
    ] {
        assert!(
            matches!(start(&fixture,bad,false),Err(e) if e.kind()==io::ErrorKind::InvalidInput)
        );
    }
    assert!(
        matches!(start(&fixture,path.clone(),true), Err(e) if e.kind()==io::ErrorKind::InvalidInput)
    );
    let mut export = config();
    export.path = path;
    for windows in [false, true] {
        export.windows_client = windows;
        assert!(
            matches!(fixture.start(export.clone()), Err(e) if e.kind()==io::ErrorKind::InvalidInput)
        );
    }
    for ro in [false, true] {
        let mut server = start(&fixture, format!("/{CHILD}"), ro).unwrap();
        let mut peer = Client::connect(server.local_addr(), 501, 20);
        assert_eq!(peer.call(client::MOUNT, 5, &[]), (0, vec![0; 4]));
        assert_eq!(peer.call(client::MOUNT, 2, &[]), (0, vec![0; 4]));
        drop(peer);
        server.shutdown();
        assert!(server.joined());
    }
    fixture.finish();
}

#[test]
fn public_listing_and_handle_are_independent_of_the_private_child() {
    let fixture = Fixture::open("hidden");
    let mut listing = None;
    for private in [CHILD, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"] {
        let path = format!("{SHARE}/{private}");
        let mut server = start(&fixture, path.clone(), false).unwrap();
        let mut peer = Client::connect(server.local_addr(), 501, 20);
        let (accept, bytes) = peer.call(client::MOUNT, 5, &[]);
        assert_eq!(accept, 0);
        let outer = peer.mnt(SHARE);
        if let Some((old_bytes, old_handle)) = listing {
            assert_eq!(bytes, old_bytes);
            assert_eq!(outer, old_handle);
        }
        assert!(matches!(peer.lookup(&outer, b"other"), Err(client::NOENT)));
        assert!(!server.mount_reply_pending_or_sent());
        // The real root LOOKUP reads its attributes. Exercise that path
        // on the daemon fixture, which has a bound Workspace.
        let root = peer.mnt(&path);
        assert_ne!(root, outer);
        assert_eq!(peer.call(client::MOUNT, 0, &[]), (0, Vec::new()));
        assert!(server.mount_replied());
        listing = Some((bytes, outer));
        drop(peer);
        server.shutdown();
        assert!(server.joined());
    }
    fixture.finish();
}
