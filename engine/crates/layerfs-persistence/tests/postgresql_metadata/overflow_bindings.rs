//! Overflow binding transactions preserve the ordinary append blocks and sequence numbers.
//! Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::chains;

#[test]
fn overflow_binding_appends_keep_three_ordered_acknowledgements_in_four_trips() {
    use layerfs_history::{BindingHint, HistoryCatalog};
    let Some(url) = chains::url() else {
        return;
    };
    let ordinary = chains::Store::new(&url, "ordinary_binding_batches");
    let overflow = chains::Store::new(&url, "overflow_binding_batches");
    let blocks = |store: &chains::Store| -> Vec<(i64, i64, Vec<u8>)> {
        store
            .admin()
            .query(
                "SELECT grp,seq,body FROM binding_hint_block ORDER BY grp,seq",
                &[],
            )
            .unwrap()
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect()
    };

    let rows: Vec<_> = (0..10_000)
        .map(|index| BindingHint {
            child: 64 + (index % 1024) as u64,
            parent: 1 + (index / 1024) as u64,
            name: format!("entry-{index:05}").into_bytes(),
        })
        .collect();
    let provider = &overflow.handles.storage;
    let before = provider.diagnostics().unwrap();
    for (index, rows) in rows.chunks(4096).enumerate() {
        ordinary.handles.history.record_bindings(rows).unwrap();
        let previous = provider.diagnostics().unwrap();
        overflow
            .handles
            .history
            .record_overflow_bindings(rows)
            .unwrap();
        let work = provider.diagnostics().unwrap().since(&previous);
        assert_eq!(work.round_trips, if index == 0 { 2 } else { 1 });
        assert_eq!(work.prepares, u64::from(index == 0));
        assert_eq!(work.write_commits, 1);
        assert_eq!(blocks(&overflow), blocks(&ordinary));
    }
    let work = provider.diagnostics().unwrap().since(&before);
    assert_eq!(
        (
            work.round_trips,
            work.prepares,
            work.write_transactions,
            work.write_commits
        ),
        (4, 1, 3, 3)
    );
    println!("BINDING_OVERFLOW_PARITY trips=4 prepares=1 committed=3 rows=10000");
}

/// 1,024 groups with nine blocks each: more than the 8,192 blocks that one
/// statement reads, so the rest follows in a second one.
#[test]
fn the_hints_of_many_inodes_are_read_in_parts() {
    use layerfs_history::{BindingHint, HistoryCatalog};
    let Some(url) = chains::url() else {
        return;
    };
    let store = chains::Store::new(&url, "binding_parts");
    let hint = |group: u64, parent: u64| BindingHint {
        child: group * 64 + 5,
        parent,
        name: b"name".to_vec(),
    };
    for parent in 1..=9 {
        let hints: Vec<_> = (1..=1024).map(|group| hint(group, parent)).collect();
        store.handles.history.record_bindings(&hints).unwrap();
    }
    let provider = &store.handles.storage;
    let read = |groups: u64| {
        let asked: Vec<u64> = (1..=groups).map(|group| group * 64 + 5).collect();
        let before = provider.diagnostics().unwrap();
        let found = store.handles.history.bindings_of_many(&asked).unwrap();
        let work = provider.diagnostics().unwrap().since(&before);
        assert_eq!(found.len() as u64, groups);
        for (group, hints) in (1..=groups).zip(found.into_values()) {
            let all: Vec<_> = (1..=9).map(|parent| hint(group, parent)).collect();
            assert_eq!(hints, all, "group {group}");
        }
        work.round_trips - work.prepares
    };
    assert_eq!(read(100), 1);
    assert_eq!(read(1024), 2);
}

/// Each part of a read of recent bindings is one statement: it starts with the
/// newest blocks of every group and goes on below those it gave.
#[test]
fn recent_bindings_take_one_statement_a_part() {
    use layerfs_history::{BindingHint, HistoryCatalog, RecentBindings};
    let Some(url) = chains::url() else {
        return;
    };
    let store = chains::Store::new(&url, "binding_recent");
    let hint = |group: u64, project: u64, child: u64| BindingHint {
        child: group * 64 + child,
        parent: project,
        name: format!("{child}-of-{project}").into_bytes(),
    };
    for project in 1..=100 {
        let hints: Vec<_> = (1..=3)
            .flat_map(|group| (0..60).map(move |child| (group, child)))
            .map(|(group, child)| hint(group, project, child))
            .collect();
        store.handles.history.record_bindings(&hints).unwrap();
    }
    let provider = &store.handles.storage;
    let asked: Vec<u64> = [1, 2, 3, 70].map(|group| group * 64 + 7).to_vec();
    let (mut read, mut given, mut parts) = (RecentBindings::default(), vec![0; 4], Vec::new());
    while !read.ended() {
        let before = provider.diagnostics().unwrap();
        let found = (store.handles.history)
            .recent_bindings(&asked, &mut read)
            .unwrap();
        let work = provider.diagnostics().unwrap().since(&before);
        assert_eq!(work.round_trips - work.prepares, 1);
        for ((index, given), hints) in given.iter_mut().enumerate().zip(found.values()) {
            let last = 100 - *given;
            let first = last - hints.len() as u64;
            let newest: Vec<_> = (first + 1..=last)
                .map(|project| hint(index as u64 + 1, project, 7))
                .collect();
            assert_eq!(*hints, newest, "group {index}");
            *given += hints.len() as u64;
        }
        parts.push(given.clone());
    }
    assert_eq!(given, [100, 100, 100, 0]);
    assert!(
        (4..20).contains(&parts[0][0]) && parts.len() == 2,
        "{parts:?}"
    );
}
