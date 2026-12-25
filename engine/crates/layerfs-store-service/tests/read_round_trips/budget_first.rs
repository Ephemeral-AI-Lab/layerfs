//! A read over its budget is refused before anything is fetched (#272), also
//! through the reader of a diff page (layerfs-project#448), ahead of what the
//! page answers or not. Ahead, the refusal is not the page's.
use crate::rt;
use layerfs_content::{AuthenticatedObjects, ContentError};
use layerfs_history::HistoryName;
use layerfs_store_service::filesystem::{cache::Together, root};
use layerfs_telemetry::timer::Timing;
use rt::Store;

#[test]
fn a_diff_page_refuses_a_read_over_its_budget_before_it_fetches() {
    let mut store = Store::sqlite("budget-first");
    let source = store.dir.join("source");
    rt::build_tree(&source);
    store.init(&source, &mut |_, _| {});
    let opened = store.open("budget-first");
    let service = &opened.service;
    let name = HistoryName::new(rt::PROJECT).unwrap();
    let stack = (service
        .store
        .published(|h| h.layer_stack_named(&name))
        .unwrap())
    .unwrap();
    // A refused budget is the operation's failure: each read has its own ports.
    let ports = || root::open(&service.store, &stack, "main").unwrap();
    let refused = |over: &dyn AuthenticatedObjects, id| {
        let before = opened.work();
        let answer = Timing::disabled("test.read", |scope| {
            over.read_canonical_batch_within(&[id], 1, scope.child("read"))
        })
        .0;
        let work = rt::total(&rt::since(&opened.work(), &before));
        (work.statements, format!("{:?}", answer.unwrap_err()))
    };
    let (reader, snap) = ports();
    let alone = refused(&*reader, snap.root);

    let (reader, snap) = ports();
    let page = Together::new(&reader);
    assert_eq!(refused(&page, snap.root), alone);
    assert!(!page.failed());

    let (reader, snap) = ports();
    let page = Together::new(&reader);
    let ahead = page.ahead(|| match refused(&page, snap.root) {
        (statements, _) if statements <= alone.0 => Err::<(), _>(ContentError::UnexpectedEof),
        more => panic!("fetched ahead of the refusal: {more:?} against {alone:?}"),
    });
    assert!(ahead.is_err() && page.failed());
    // The page goes on: what it needs is read as if nothing had been ahead.
    page.read_canonical_batch(&[snap.root]).unwrap();
    opened.stop();
}
