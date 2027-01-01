//! A `machine stop` closes the Sandboxes on its machine twice: through its
//! worker, then by the records once it stopped. Both skip the same
//! leftover (a Sandbox folder whose record cannot be read), which the
//! answer's `left` names once (`Closed::absorb`; E2E case 5 named it twice).
use layerfs_machine::Closed;

#[test]
fn a_leftover_both_closes_skip_is_named_once() {
    let junk = "Sandbox folder junk: its record could not be read (bad), so it was kept";
    let mut closed = Closed {
        closed: vec!["s5".to_owned()],
        left: vec![junk.to_owned()],
    };
    closed.absorb(Closed {
        closed: vec!["s1".to_owned(), "s5".to_owned()],
        left: vec![junk.to_owned(), "Sandbox s2 was not closed".to_owned()],
    });
    assert_eq!(closed.closed, ["s1", "s5"]);
    assert_eq!(closed.left, [junk, "Sandbox s2 was not closed"]);
}
