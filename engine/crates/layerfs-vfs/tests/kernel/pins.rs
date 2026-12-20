//! Kernel pins of read passthrough (layerfs-project#413): counted per
//! serial, ordered against merged installs' fences (which may overlap),
//! and against installs an open did not see.
use layerfs_vfs::KernelPins;
use std::sync::Arc;

#[test]
fn a_serial_stays_pinned_until_its_last_pin_drops() {
    let pins = Arc::new(KernelPins::default());
    let first = pins.pin(4).expect("unfenced");
    let second = pins.pin(4).expect("unfenced");
    let other = pins.pin(9).expect("unfenced");
    assert_eq!(pins.pinned(&[1, 4, 9]), vec![4, 9]);
    drop(first);
    assert_eq!(pins.pinned(&[4]), vec![4], "one open still holds it");
    drop(second);
    assert!(pins.pinned(&[4]).is_empty());
    assert_eq!(pins.pinned(&[4, 9]), vec![9]);
    drop(other);
    assert!(pins.pinned(&[4, 9]).is_empty());
}

#[test]
fn a_fence_refuses_a_pinned_serial_and_refuses_pins_until_it_drops() {
    let pins = Arc::new(KernelPins::default());
    // A pin taken first refuses the fence, naming it.
    let reader = pins.pin(5).unwrap();
    assert_eq!(pins.fence(&[2, 5, 8], &[]).unwrap_err(), vec![5]);
    // Exempt (its content stays), the fence is set over the others.
    let fence = pins.fence(&[2, 5, 8], &[5]).expect("exempt reader");
    assert!(pins.pin(2).is_none(), "a pin of a fenced serial");
    assert!(pins.pin(8).is_none(), "a pin of a fenced serial");
    let again = pins.pin(5).expect("an exempt serial stays pinnable");
    assert!(pins.pin(3).is_some(), "a serial the merge leaves");
    // The install's last look sees no pin among the fenced serials.
    assert!(pins.pinned_fenced().is_empty());
    drop(fence);
    assert!(pins.pinned_fenced().is_empty(), "no fence, nothing fenced");
    // The fence lifted: the serials pin again.
    let late = pins.pin(2).expect("after the install");
    assert_eq!(pins.pinned(&[2, 5]), vec![2, 5]);
    drop((reader, again, late));
    assert!(pins.pinned(&[2, 5]).is_empty());
}

#[test]
fn overlapping_fences_each_lift_only_their_own() {
    let pins = Arc::new(KernelPins::default());
    // Mutation holds nest: a second fence while the first is held.
    let outer = pins.fence(&[2, 3], &[]).expect("nothing pinned");
    let inner = pins.fence(&[3, 7], &[]).expect("nothing pinned");
    assert!(pins.pin(2).is_none() && pins.pin(3).is_none() && pins.pin(7).is_none());
    // The inner one lifted: the outer one still holds its serials.
    drop(inner);
    assert!(pins.pin(2).is_none(), "the outer fence cleared");
    assert!(pins.pin(3).is_none(), "the outer fence cleared");
    let seven = pins.pin(7).expect("only the inner fence held it");
    drop(outer);
    let two = pins.pin(2).expect("no fence left");
    assert!(pins.pinned_fenced().is_empty());
    drop((seven, two));
}

#[test]
fn an_install_shows_to_an_open_that_read_the_base_before_it() {
    let pins = Arc::new(KernelPins::default());
    // An open counts installs, reads the base, pins, and counts again.
    let before = pins.installs();
    pins.installed();
    let pin = pins.pin(4).expect("unfenced");
    assert_ne!(pins.installs(), before, "the base it read may be gone");
    drop(pin);
    let before = pins.installs();
    let pin = pins.pin(4).expect("unfenced");
    assert_eq!(pins.installs(), before, "no install in between");
    drop(pin);
}
