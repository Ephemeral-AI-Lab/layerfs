//! How each read-only open is answered under read passthrough
//! (layerfs-project#413), and the change counts an open compares before it
//! registers a copy, content mutations in flight among them.
use layerfs_fuse::passthrough::{choose, Choice, OpenTable};

const A: [u8; 32] = [1; 32];
const SERIAL: u64 = 7;

#[test]
fn unchanged_reader_registers_only_with_a_copy_no_cached_open_and_no_change() {
    assert_eq!(choose(0, 0, None, true, Some(&A), true), Choice::Register);
    assert_eq!(choose(0, 0, None, true, Some(&A), false), Choice::Cached);
    // A cached open (a writer among them) keeps the inode cached.
    assert_eq!(choose(1, 0, None, true, Some(&A), true), Choice::Cached);
    // Something changed the inode while the open decided.
    assert_eq!(choose(0, 0, None, false, Some(&A), true), Choice::Cached);
}
#[test]
fn a_content_mutation_in_flight_keeps_every_open_cached() {
    // A WRITE or size SETATTR arrived and not yet replied: neither a
    // registration nor the backing is answered.
    assert_eq!(choose(0, 1, None, true, Some(&A), true), Choice::Cached);
    assert_eq!(
        choose(0, 1, Some(true), true, Some(&A), true),
        Choice::Cached
    );
}
#[test]
fn changed_files_never_register() {
    assert_eq!(choose(0, 0, None, true, None, true), Choice::Cached);
}
#[test]
fn a_backing_passes_through_until_the_inode_is_written() {
    // Decided on the inode's record: no content is needed (a chmod wrote a
    // metadata row), and a change that wrote nothing (a writer the kernel
    // refused) does not matter.
    assert_eq!(
        choose(0, 0, Some(true), false, None, false),
        Choice::Through
    );
    // Written since the backing was registered, or a cached open beside
    // it: the kernel already left passthrough mode (its last RELEASE is on
    // its way), so the open is the ordinary one, never the old copy.
    assert_eq!(
        choose(0, 0, Some(false), true, Some(&A), true),
        Choice::Cached
    );
    assert_eq!(
        choose(1, 0, Some(true), true, Some(&A), true),
        Choice::Cached
    );
}

fn registers(table: &OpenTable, mark: layerfs_fuse::passthrough::Mark) -> bool {
    table.choice(SERIAL, mark, Some(&A), true) == Choice::Register
}

#[test]
fn an_open_registers_only_when_nothing_changed_its_inode_since_it_began() {
    let mut table = OpenTable::default();
    // Nothing in between.
    let mark = table.begin(SERIAL);
    assert!(registers(&table, mark));
    table.finish(SERIAL);

    // A writer opened, wrote and closed while the open read the content
    // (H1): no cached open is left, but the open must not register.
    let mark = table.begin(SERIAL);
    table.admit(SERIAL, 1, true);
    table.start(SERIAL);
    table.done(SERIAL);
    assert!(table.release(1));
    assert!(!registers(&table, mark));
    table.finish(SERIAL);

    // A writer admitted and closed without a write: refused all the same.
    let mark = table.begin(SERIAL);
    table.admit(SERIAL, 2, true);
    assert!(table.release(2));
    assert!(!registers(&table, mark));
    table.finish(SERIAL);

    // A writer already open when the open began, closed before it decided.
    table.admit(SERIAL, 3, true);
    let mark = table.begin(SERIAL);
    assert!(!registers(&table, mark), "a cached open beside it");
    assert!(table.release(3));
    assert!(!registers(&table, mark), "its writes came after the mark");
    table.finish(SERIAL);

    // A path truncate (a write with no handle) or a CREATE's writer.
    let mark = table.begin(SERIAL);
    table.start(SERIAL);
    table.done(SERIAL);
    assert!(!registers(&table, mark));
    table.finish(SERIAL);

    // A read-only cached open and its RELEASE change nothing.
    let mark = table.begin(SERIAL);
    table.admit(SERIAL, 4, false);
    assert!(table.release(4));
    assert!(registers(&table, mark));
    table.finish(SERIAL);

    // Another inode's change is not this one's.
    let mark = table.begin(SERIAL);
    table.admit(SERIAL + 1, 5, true);
    table.start(SERIAL + 1);
    table.done(SERIAL + 1);
    assert!(table.release(5));
    assert!(registers(&table, mark));
    table.finish(SERIAL);

    // A change while no open of the inode decides leaves nothing behind,
    // and a later open starts clean.
    table.start(SERIAL);
    table.done(SERIAL);
    let mark = table.begin(SERIAL);
    assert!(registers(&table, mark));
    table.finish(SERIAL);
    assert!(!table.release(1), "a handle released twice");
}
#[test]
fn two_opens_deciding_at_once_each_keep_their_own_mark() {
    let mut table = OpenTable::default();
    let first = table.begin(SERIAL);
    table.admit(SERIAL, 1, true);
    assert!(table.release(1));
    let second = table.begin(SERIAL);
    // The first saw the writer, the second began after it.
    assert!(!registers(&table, first));
    assert!(registers(&table, second));
    table.finish(SERIAL);
    // The counts survive while the second still decides.
    table.start(SERIAL);
    table.done(SERIAL);
    assert!(!registers(&table, second));
    table.finish(SERIAL);
}
#[test]
fn a_truncate_in_flight_across_an_open_keeps_its_copy_unregistered() {
    let mut table = OpenTable::default();
    // A path truncate admitted before the open began, queued behind a
    // Commit's mutation hold: the open reads the old content and sees no
    // row, and its mark equals the inode's change count.
    table.start(SERIAL);
    let mark = table.begin(SERIAL);
    assert!(!registers(&table, mark), "a mutation in flight");
    // Applied and replied while the open still decides.
    table.done(SERIAL);
    assert!(!registers(&table, mark), "replied after the mark");
    table.finish(SERIAL);
    // The next open reads the truncated content: registered as usual.
    let mark = table.begin(SERIAL);
    assert!(registers(&table, mark));
    table.finish(SERIAL);

    // In flight with no open deciding: the inode's record is kept, so an
    // open that begins later still sees it.
    table.start(SERIAL);
    let later = table.begin(SERIAL);
    assert!(!registers(&table, later), "in flight since before it began");
    table.finish(SERIAL);
    table.done(SERIAL);
    let mark = table.begin(SERIAL);
    assert!(registers(&table, mark));
    table.finish(SERIAL);
}
