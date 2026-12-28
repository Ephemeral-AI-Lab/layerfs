//! Old bytes committed again after a compaction, on SQLite and PostgreSQL.
//!
//! A compaction keeps an extent page that only a delta base reaches, and
//! drops the chunks that page names. A Commit that builds the same page again
//! finds it stored and reuses it, so it has to store the page's chunks
//! itself: a Save does not check that a reused object's children are there.
//! The file then reads back whole, and a full audit finds nothing missing,
//! before and after another compaction. The PostgreSQL half needs
//! `LAYERFS_TEST_POSTGRES_URL` and reports NOT_RUN without it.
use crate::adversary;

use adversary::{commit, random_bytes, verdict, write, Node, TestStore, Verdict, CURSOR};
use layerfs_persistence::{CompactReceipt, CompactRequest, Handles, SqliteHandles, StoreSelection};
use layerfs_protocol::sdk::SdkValue;

fn compact(store: &TestStore, op: u8) -> CompactReceipt {
    let request = CompactRequest {
        op_id: [op; 16],
        ..CompactRequest::default()
    };
    match &store.selection {
        StoreSelection::Sqlite(config) => {
            SqliteHandles::open_writable(config.clone(), &store.binding, CURSOR)
                .unwrap()
                .compact(&request)
                .unwrap()
        }
        StoreSelection::Postgres(_) => {
            let Handles::Postgres(handles) = store.handles() else {
                unreachable!()
            };
            let receipt = handles.compact(&request);
            handles.close();
            receipt.unwrap()
        }
    }
}

#[test]
fn old_bytes_committed_after_a_compaction_dropped_them_read_back_whole() {
    let old = random_bytes(41, 2 << 20);
    let mut new = old.clone();
    new[1 << 20..(1 << 20) + (1 << 18)].copy_from_slice(&random_bytes(7, 1 << 18));
    for store in TestStore::both("recommit", &[("/seed", b"seed\n")]) {
        let committed = |workspace: &_| {
            assert!(matches!(verdict(&commit(workspace)), Verdict::Committed(_)));
        };
        let service = store.open();
        let gone = service.bind(store.fork("gone"));
        write(&gone, "/file", &old);
        // Only this Branch holds it: enough for the compaction to rebuild.
        write(&gone, "/trash", &random_bytes(99, 4 << 20));
        committed(&gone);
        write(&gone, "/file", &new);
        committed(&gone);
        service.unmount(gone);
        let kept = store.fork("kept");
        let workspace = service.bind(kept);
        write(&workspace, "/file", &new);
        committed(&workspace);
        service.unmount(workspace);
        service
            .call("branch.remove", vec![("branch", SdkValue::text("gone"))])
            .unwrap();
        service.stop();

        let receipt = compact(&store, 1);
        assert_eq!(receipt.path.as_str(), "rebuild");
        assert!(receipt.kept_waste.delta_bases_bytes > 0, "no delta base");
        assert_eq!(store.integrity_failures(), Vec::<String>::new());

        let service = store.open();
        let workspace = service.bind(kept);
        write(&workspace, "/file", &old);
        committed(&workspace);
        service.unmount(workspace);
        service.stop();
        assert_eq!(store.integrity_failures(), Vec::<String>::new());
        compact(&store, 2);
        assert_eq!(store.integrity_failures(), Vec::<String>::new());
        let tree = store.tree(kept);
        assert!(matches!(tree.get("/file"), Some(Node::File(bytes)) if *bytes == old));
    }
}
