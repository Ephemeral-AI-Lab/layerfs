//! What left the doctor for `get --with live` (layerfs-project#227 §5),
//! read where it lives: a sqlite Store's retained done audit (`store get`'s
//! `gc_audit`) through a real worker's `store.diagnose` and in this
//! process, and a machine's `network` and `volumes` sections, which answer
//! null where they do not apply and never fail the call.
use crate::worker_store::{placed, SECRET};
use layerfs_home::names::StoreName;
use layerfs_protocol::sdk::SdkValue;

fn items(page: &SdkValue) -> &[SdkValue] {
    match page.get("items") {
        Some(SdkValue::List(items)) => items,
        _ => panic!("no audit page: {page:?}"),
    }
}

#[test]
fn the_done_audit_is_read_where_the_store_lives() {
    let placed = placed("gc-audit", |listener, root| {
        std::thread::spawn(move || {
            layerfs_api::worker::serve::serve(listener, SECRET.to_owned(), root)
        });
    });
    let home = placed.home.clone();
    // through machine `box`'s worker, under its root
    let page = layerfs_inspect::store_gc_audit(&home, "shop");
    assert!(items(&page).is_empty(), "{page:?}");
    // in this process, for a Store on the host machine
    let here = StoreName::parse("here").unwrap();
    layerfs_store::backend::sqlite::create::create(&home, &here, None).unwrap();
    let page = layerfs_inspect::store_gc_audit(&home, "here");
    assert!(items(&page).is_empty(), "{page:?}");
    // no such Store: not read
    assert_eq!(
        layerfs_inspect::store_gc_audit(&home, "nope"),
        SdkValue::Null
    );
    // a lima machine has no volumes this build lists (host builds only)
    #[cfg(feature = "machine")]
    machine(&home);
    placed.remove();
}

#[cfg(feature = "machine")]
fn machine(home: &std::path::Path) {
    assert_eq!(
        layerfs_inspect::machine_volumes(home, "box"),
        SdkValue::Null
    );
    // its worker reads its network, or it is null where it cannot be read
    let network = layerfs_inspect::machine_network(home, "box");
    if network != SdkValue::Null {
        let SdkValue::Map(fields) = &network else {
            panic!("{network:?}")
        };
        let keys: Vec<&str> = fields.iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!(keys, ["table", "forwarding", "links", "leftovers"]);
    }
}
