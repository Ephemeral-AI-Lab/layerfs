//! #1217 private PostgreSQL fixture and one native mount. No CLI route.
use layerfs_history::{BranchId, HistoryName, LayerStackId};
use layerfs_persistence::PostgresSelection;
use std::env;

#[cfg(unix)]
const PROJECT: &str = "spike";
const STACK: [u8; 16] = [17; 16];

fn branch() -> BranchId {
    BranchId::named(
        LayerStackId::from_authority(STACK),
        &HistoryName::new("work").unwrap(),
    )
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let schema = env::args()
        .nth(1)
        .ok_or("expected a fresh fixture schema")?;
    if !schema.starts_with("spike1217_")
        || !schema
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_')
    {
        return Err("expected spike1217_<id>".into());
    }
    let mut secret = String::new();
    std::io::stdin().read_line(&mut secret)?;
    let password = secret.trim();
    if password.len() != 48 || !password.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err("expected the local fixture password on stdin".into());
    }
    let url = format!("postgresql://postgres:{password}@127.0.0.1:55417/layerfs?sslmode=disable");
    let selection = PostgresSelection::new(&url, &schema);
    // Private, throwaway fixture only. The cursor and binding never identify a real Store.
    run(selection, &schema, [17; 32])
}

#[cfg(unix)]
fn run(
    selection: PostgresSelection,
    schema: &str,
    cursor: [u8; 32],
) -> Result<(), Box<dyn std::error::Error>> {
    use layerfs_history::{ForkRequest, ForkSource, HistoryCatalog, HistoryCatalogConfig};
    use layerfs_persistence::PostgresHandles;
    use layerfs_project::{init, InitRequest};
    use layerfs_storage::{Storage, StoragePolicy};
    use layerfs_telemetry::timer::Timing;
    use std::time::{Duration, Instant};
    let source =
        std::path::PathBuf::from(env::args_os().nth(2).ok_or("expected source directory")?);
    let config = HistoryCatalogConfig {
        binding_key: schema.as_bytes().to_vec(),
        cursor_key: cursor,
        incarnation: 1,
    };
    let handles = PostgresHandles::create(&selection, StoragePolicy::frozen_default(), &config)?;
    let storage = Storage::new(handles.storage.clone())?;
    let stack = LayerStackId::from_authority(STACK);
    let initial = Timing::disabled("init", |timing| {
        init(
            &storage,
            &handles.history,
            InitRequest {
                source: &source,
                acquisition: &handles.acquisition,
                stack,
                name: HistoryName::new(PROJECT).unwrap(),
                scope_seed: cursor,
                deadline: Instant::now() + Duration::from_secs(90),
            },
            timing,
        )
    })
    .0
    .map_err(|e| format!("init: {e:?}"))?;
    handles.history.fork(&ForkRequest {
        stack,
        branch: branch(),
        name: HistoryName::new("work")?,
        source: ForkSource::Layer(initial.stack.head_layer),
    })?;
    println!("seeded {schema} {PROJECT}/work");
    Ok(())
}

#[cfg(windows)]
#[path = "winfsp_spike/mount.rs"]
mod mount;
#[cfg(windows)]
use mount::run;
