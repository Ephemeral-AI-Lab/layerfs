use crate::common;
use crate::harness;
use common::name;
use harness::*;
use layerfs_content::filesystem::SymlinkTarget;
use layerfs_overlay::MaintenanceCursor;
use layerfs_vfs::Operation;
fn drain(b: &Bench) {
    let mut cursor = MaintenanceCursor::default();
    for _ in 0..2000 {
        let Some(step) = b.overlay.maintain(cursor).unwrap() else {
            return;
        };
        assert!(step.work.rows <= 64 && step.work.data_bytes <= 65536);
        cursor = step.cursor;
    }
    panic!("maintenance stalled");
}
#[test]
fn linked_symlink_targets_follow_effective_layers_through_repeated_failed_captures() {
    let b = Bench::new("symlink-fold");
    let target = SymlinkTarget::new(b"../.git/index\nbyte-target".to_vec()).unwrap();
    let sym = b
        .applied(
            Operation::Symlink {
                parent: 1,
                name: name("local-link"),
                target: target.clone(),
            },
            T1,
        )
        .unwrap();
    for round in 0..20 {
        let capture = b.overlay.capture().unwrap();
        let reader = b
            .overlay
            .acquire_captured_reader(capture, round + 1)
            .unwrap();
        b.window(|view| assert_eq!(view.readlink(&b.overlay, sym.serial).unwrap(), target));
        b.overlay.resolve_failed_capture(capture).unwrap();
        drain(&b);
        b.overlay.release_captured_reader(reader).unwrap();
        drain(&b);
        b.window(|view| assert_eq!(view.readlink(&b.overlay, sym.serial).unwrap(), target));
    }
}

#[test]
fn failed_name_composition_drops_only_whiteouts_over_proven_absent_base_names() {
    let b = Bench::new("whiteout-fold");
    b.applied(create(1, "temporary"), T1);
    let capture = b.overlay.capture().unwrap();
    b.applied(unlink(1, "temporary"), T2);
    let row = b.overlay.directory_entry(1, b"temporary").unwrap().unwrap();
    assert_eq!((row.serial, row.inherited), (None, true));
    b.overlay.resolve_failed_capture(capture).unwrap();
    drain(&b);
    assert_eq!(b.overlay.directory_entry(1, b"temporary").unwrap(), None);
    assert_eq!(b.overlay.state().unwrap().dirty_directory_entries, 0);
    assert_eq!(b.lookup(1, "temporary"), None);
    // A base alias still needs its whiteout after a locally recreated name is
    // removed from the upper domain and the captured domain is composed.
    b.applied(unlink(1, "alias"), T1);
    let capture = b.overlay.capture().unwrap();
    b.applied(create(1, "alias"), T2);
    b.applied(unlink(1, "alias"), T2);
    b.overlay.resolve_failed_capture(capture).unwrap();
    drain(&b);
    let row = b.overlay.directory_entry(1, b"alias").unwrap().unwrap();
    assert_eq!((row.serial, row.inherited), (None, true));
    assert_eq!(b.lookup(1, "alias"), None);
    assert_eq!(b.lookup(1, "file").unwrap().namespace_refs, 1);
}
