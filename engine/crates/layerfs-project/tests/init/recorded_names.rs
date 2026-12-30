//! Init records every name of its tree in batches of one hint transaction, and
//! a refused batch ends it with the Store's own reason and no project.
use crate::support::{
    self, memory_acquisition::MemoryAcquisition, memory_history::MemoryHistory, memory_metadata,
    Fixture,
};
use layerfs_history::{HistoryCatalog, HistoryError, HistoryName, LayerStackId};
use layerfs_persistence::HINT_BATCH_ROWS;
use layerfs_project::{init, InitRequest, Initialized, ProjectError};
use layerfs_telemetry::timer::Timing;
use std::sync::Arc;
use std::time::{Duration, Instant};

const STACK: [u8; 16] = [19; 16];

fn import(fixture: &Fixture, history: &MemoryHistory) -> Result<Initialized, ProjectError> {
    let storage = support::storage(Arc::new(memory_metadata::MemoryMetadata::default()));
    Timing::disabled("project.init", |scope| {
        init(
            &storage,
            history,
            InitRequest {
                source: &fixture.source,
                acquisition: &MemoryAcquisition::default(),
                stack: LayerStackId::from_authority(STACK),
                name: HistoryName::new("main").unwrap(),
                scope_seed: [29; 32],
                deadline: Instant::now() + Duration::from_secs(60),
            },
            scope,
        )
    })
    .0
}

#[test]
fn names_are_recorded_in_batches_and_a_refused_one_ends_init() {
    let fixture = Fixture::new(0);
    // Many names of one file: two whole batches and a part of a third.
    let names: Vec<String> = (0..2 * HINT_BATCH_ROWS + 100)
        .map(|n| format!("n{n:05}"))
        .collect();
    std::fs::write(fixture.source.join(&names[0]), "one\n").unwrap();
    for name in &names[1..] {
        std::fs::hard_link(fixture.source.join(&names[0]), fixture.source.join(name)).unwrap();
    }

    let whole = MemoryHistory::default();
    import(&fixture, &whole).unwrap();
    let batches = whole.bindings.into_inner().unwrap();
    let sizes: Vec<usize> = batches.iter().map(Vec::len).collect();
    assert_eq!(sizes, [HINT_BATCH_ROWS, HINT_BATCH_ROWS, 100]);
    assert!((batches.iter().flatten())
        .map(|row| row.name.as_slice())
        .eq(names.iter().map(String::as_bytes)));

    for batch in 0..batches.len() {
        let mut history = MemoryHistory::default();
        history.refuse_batch = Some(batch);
        let error = import(&fixture, &history).unwrap_err();
        assert!(
            matches!(error, ProjectError::History(HistoryError::Busy)),
            "batch {batch}: {error:?}"
        );
        assert_eq!(*history.bindings.lock().unwrap(), batches[..batch]);
        let stack = LayerStackId::from_authority(STACK);
        assert!(history.layer_stack(stack).unwrap().is_none());
    }
}
