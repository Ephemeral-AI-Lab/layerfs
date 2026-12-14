//! #1254: the one kernel inode number rule both kernel routes show.
use layerfs_vfs::{inode_number, inode_serial, InodeNumberRefusal, ROOT_INODE};

#[test]
fn the_root_is_one_and_any_other_serial_is_one_above_itself() {
    for root in [1, 2, 71] {
        assert_eq!(inode_number(root, root), Ok(ROOT_INODE));
        for serial in [1, 2, 3, 15, 70, 71, 72, 1 << 62, u64::MAX - 1] {
            if serial == root {
                continue;
            }
            assert_eq!(
                inode_number(root, serial),
                Ok(serial + 1),
                "{root} {serial}"
            );
        }
        assert_eq!(inode_number(root, 0), Err(InodeNumberRefusal::Stale));
        assert_eq!(
            inode_number(root, u64::MAX),
            Err(InodeNumberRefusal::Overflow)
        );
    }
    // The measured case: a host index held `Cargo.toml` as 15, a Sandbox
    // showed 16; both routes now show 16.
    assert_eq!(inode_number(1, 15), Ok(16));
}

#[test]
fn every_number_maps_back_to_its_serial_and_no_other_is_accepted() {
    for root in [1, 2, 71] {
        for serial in [1, 2, 3, 70, 71, 72, 1 << 62, u64::MAX - 1] {
            let number = inode_number(root, serial).unwrap();
            assert_eq!(inode_serial(root, number), Ok(serial), "{root} {serial}");
        }
        assert_eq!(inode_serial(root, 0), Err(InodeNumberRefusal::Stale));
        // One above the root's own serial is no serial's number.
        assert_eq!(inode_serial(root, root + 1), Err(InodeNumberRefusal::Stale));
    }
    // With the root at serial 1, number 2 would be serial 1 again.
    assert_eq!(inode_serial(1, 2), Err(InodeNumberRefusal::Stale));
}
