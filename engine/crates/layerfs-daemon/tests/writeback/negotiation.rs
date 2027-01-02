//! A writeback mount selects `FUSE_WRITEBACK_CACHE` (bit 16) with the
//! named background limit; a default mount of the same daemon does not, and
//! selects `FUSE_NO_OPEN_SUPPORT` (bit 17) in its place.
//! The default profile's exact flag set stays asserted by
//! `negotiation_flags`.
#![cfg(target_os = "linux")]
use crate::rig::Rig;
use layerfs_fuse::mount::WRITEBACK_BACKGROUND;
use layerfs_protocol::daemon::WRITEBACK_CACHE;
use std::fs;

/// `FUSE_NO_OPEN_SUPPORT`: OPEN may be refused once for all.
const NO_OPEN: u64 = 1 << 17;

#[test]
fn a_writeback_mount_selects_the_cache_and_a_default_mount_does_not() {
    let rig = Rig::built("wb-negotiation", |source| {
        fs::write(source.join("a"), b"a").unwrap();
    });
    let writeback = rig.mount_writeback(1);
    let default = rig.mount(2);
    let (on, off) = (writeback.receipt, default.receipt);
    println!(
        "WRITEBACK_NEGOTIATION offered={:#x} writeback={:#x} default={:#x}",
        on.offered, on.selected, off.selected
    );
    assert_eq!(WRITEBACK_CACHE, 1 << 16);
    assert_ne!(on.offered & WRITEBACK_CACHE, 0, "the kernel offers it");
    assert!(on.writeback(), "writeback mount: {:#x}", on.selected);
    assert!(!off.writeback(), "default mount: {:#x}", off.selected);
    let pair = (1 << 13) | (1 << 14);
    let plus = if off.offered & pair == pair { pair } else { 0 };
    assert_eq!(on.selected & pair, 0, "no PLUS on a writeback mount");
    assert_eq!(
        (on.selected & !WRITEBACK_CACHE) | NO_OPEN | plus,
        off.selected
    );
    assert_eq!(on.selected & NO_OPEN, 0, "a writeback mount is asked OPEN");
    assert_eq!(
        (on.max_background, on.congestion_threshold),
        (WRITEBACK_BACKGROUND, WRITEBACK_BACKGROUND)
    );
    assert_eq!((off.max_background, off.congestion_threshold), (1, 1));
    rig.unmount(&writeback);
    rig.unmount(&default);
    rig.finish();
}
