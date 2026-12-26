//! Native Store creation, Project Init and Branch fork through the existing engine.
use super::local::{component, hex, project, random, read, write_new, Home, Result};
use layerfs_history::{
    BranchId, ForkRequest, ForkSource, HistoryCatalog, HistoryCatalogConfig, HistoryName,
    LayerStackId,
};
use layerfs_persistence::{
    PersistenceConfig, SqliteHandles, SqlitePersistenceProfile, StoreSelection,
};
use layerfs_project::{
    store::{AddRequest, CreateRequest, ProjectApi},
    InitCounters,
};
use layerfs_storage::StoragePolicy;
use layerfs_telemetry::timer::Timing;
use layerfs_win32::private;
use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

pub(crate) struct Store {
    pub selection: StoreSelection,
    pub binding: Vec<u8>,
    pub cursor: [u8; 32],
}

fn sqlite(path: &Path) -> StoreSelection {
    StoreSelection::Sqlite(
        PersistenceConfig::sqlite(path.join("store.sqlite"))
            .with_sqlite_profile(SqlitePersistenceProfile::Normal),
    )
}

pub(crate) fn open(home: &Home, name: &str) -> Result<Store> {
    let path = home.store(name)?;
    private::check(&path)?;
    let bytes = read(&path.join("authority"))?;
    if bytes.len() != 64 {
        return Err("invalid native Store authority".into());
    }
    let selection = sqlite(&path);
    Ok(Store {
        selection,
        binding: bytes[..32].to_vec(),
        cursor: bytes[32..].try_into()?,
    })
}

pub fn create(home: &Home, name: &str) -> Result<String> {
    let path = home.store(name)?;
    let authority = random::<64>()?;
    let catalog = HistoryCatalogConfig {
        binding_key: authority[..32].to_vec(),
        cursor_key: authority[32..].try_into()?,
        incarnation: 1,
    };
    private::create(&path)?;
    private::check(&path)?;
    let policy = StoragePolicy::frozen_default();
    ProjectApi::new()
        .create_store(CreateRequest {
            store: sqlite(&path),
            policy,
            catalog,
        })
        .map_err(|e| format!("create: {e:?}"))?;

    write_new(&path.join("authority"), &authority)?;
    Ok(format!("created {name} sqlite normal WAL"))
}

pub fn initialize(home: &Home, id: &str, source: &Path, branch: &str) -> Result<String> {
    let (name, project) = project(id)?;
    let store = open(home, name)?;
    let stack = LayerStackId::from_authority(random()?);
    let branch_name = HistoryName::new(component(branch)?)?;
    if branch == "main" {
        return Err("main is reserved".into());
    }
    let source = std::path::absolute(source)?;
    layerfs_win32::ntfs::local(&source)?;
    if home
        .directory()
        .canonicalize()?
        .starts_with(source.canonicalize()?)
    {
        return Err("source must not contain the LayerFS home".into());
    }
    let input = AddRequest {
        source,
        store: store.selection,
        binding: store.binding,
        cursor_key: store.cursor,
        stack,
        stack_name: HistoryName::new(project)?,
        branch: BranchId::named(stack, &branch_name),
        branch_name,
        scope_seed: random()?,
        commands: Default::default(),
        deadline: Instant::now() + Duration::from_secs(3600),
    };
    let result = Timing::disabled("init", |t| {
        ProjectApi::new().add_project(input, t, Arc::new(InitCounters::new()))
    })
    .0
    .map_err(|e| e.to_string())?;
    Ok(format!(
        "initialized {id} branch={branch} entries={} root={:?}",
        result.initialized.entries, result.initialized.root
    ))
}

fn with_history<T>(store: Store, op: impl FnOnce(&dyn HistoryCatalog) -> Result<T>) -> Result<T> {
    match store.selection {
        StoreSelection::Sqlite(config) => {
            let h = SqliteHandles::open_writable(config, &store.binding, store.cursor)?;
            op(&h.history)
        }
        StoreSelection::Postgres(_) => return Err("expected SQLite".into()),
    }
}

pub fn fork(home: &Home, id: &str, branch: &str, from: &str) -> Result<String> {
    let (name, project) = project(id)?;
    let store = open(home, name)?;
    let name = HistoryName::new(component(branch)?)?;
    if branch == "main" {
        return Err("main is reserved".into());
    }
    with_history(store, |history| {
        let stack = history
            .layer_stack_named(&HistoryName::new(project)?)?
            .ok_or("no such project")?;
        let source = if from == "main" {
            ForkSource::Layer(stack.head_layer)
        } else {
            let branch = BranchId::named(stack.id, &HistoryName::new(component(from)?)?);
            let record = history.branch(branch)?.ok_or("no such source branch")?;
            match record.head_commit {
                Some(commit) => ForkSource::Commit { branch, commit },
                None => ForkSource::Layer(record.base_layer),
            }
        };
        let target = BranchId::named(stack.id, &name);
        history.fork(&ForkRequest {
            stack: stack.id,
            branch: target,
            name,
            source,
        })?;
        Ok(format!("forked {id} {branch} {}", hex(&target.to_bytes())))
    })
}
pub fn doctor(home: &Home, name: &str) -> Result<String> {
    let store = open(home, name)?;
    let engine = match &store.selection {
        StoreSelection::Sqlite(config) => {
            let h = SqliteHandles::open_read_only(config.clone(), &store.binding, store.cursor)?;
            let _ = layerfs_project::store::projects(&h.history)?;
            let p = h.profile();
            if !p.journal_mode.eq_ignore_ascii_case("wal")
                || p.synchronous != 1
                || p.busy_timeout != 0
                || p.wal_autocheckpoint != 0
            {
                return Err("unexpected SQLite profile".into());
            }
            "sqlite normal WAL NTFS synchronous=1 busy_timeout=0 wal_autocheckpoint=0"
        }
        StoreSelection::Postgres(_) => return Err("expected SQLite".into()),
    };
    Ok(format!("ok {name} {engine}"))
}
