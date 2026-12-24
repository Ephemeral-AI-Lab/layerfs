//! A SQLite Commit whose publication is refused for a record nobody could
//! read (#1439) keeps the Workspace's changes: made again, it succeeds and
//! reads back. A control: Commits kept their changes before the fix too, and
//! nothing here shows the check itself. In the product only another writer's race can bring the Save to
//! that refusal, so the writer here answers its first publication with it, in
//! the words of `layerfs-storage/src/save/publish/backstop.rs`. The refusals
//! themselves on real SQLite and PostgreSQL:
//! `layerfs-persistence/tests/postgresql/unsettled_not_sent.rs`.
use crate::installed;
use crate::support;
use layerfs_content::{filesystem::PathName, ObjectId};
use layerfs_history::{BranchId, CommitOutcome, HistoryName, LayerStackId, WorkspaceId};
use layerfs_persistence::SqliteHandles;
use layerfs_storage::{
    location::{InodeValueRow, LocatedObject, SignatureRow},
    port::{
        AcquiredPackRead, PackPersistence, PackReadPlan, PersistedPack, PersistedPackRead,
        PersistenceError, Publication, Published, PublishedPack, Reserve, Reserved,
    },
    ReservationBlocks, Storage, StoragePolicy,
};
use layerfs_store_service::filesystem::change::mutation::Mutation;
use layerfs_store_service::{
    store::{BindRequest, BoundWorkspace, CommitOptions, ReaderFactory, Store, StoreReader},
    Owner, OwnerConfig,
};
use layerfs_vfs::{Operation, Outcome, Position, Time};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

const REFUSAL: &str = "delta does not read back on its stored chain";

struct RefuseOnce {
    inner: Arc<dyn PackPersistence>,
    refused: AtomicBool,
}
impl PackPersistence for RefuseOnce {
    fn policy(&self) -> Result<StoragePolicy, PersistenceError> {
        self.inner.policy()
    }
    fn locate(
        &self,
        ids: &[ObjectId],
        out: &mut Vec<LocatedObject>,
    ) -> Result<(), PersistenceError> {
        self.inner.locate(ids, out)
    }
    fn read_packs(
        &self,
        ids: &[i64],
        out: &mut Vec<PersistedPack>,
    ) -> Result<(), PersistenceError> {
        self.inner.read_packs(ids, out)
    }
    fn read_pack_selection(
        &self,
        id: i64,
        plan: &mut dyn PackReadPlan,
    ) -> Result<PersistedPackRead, PersistenceError> {
        self.inner.read_pack_selection(id, plan)
    }
    fn read_scoped_pack(
        &self,
        id: i64,
        plan: &mut dyn PackReadPlan,
    ) -> Result<AcquiredPackRead, PersistenceError> {
        self.inner.read_scoped_pack(id, plan)
    }
    fn inode_values(
        &self,
        ordinals: &[u32],
        out: &mut Vec<InodeValueRow>,
    ) -> Result<(), PersistenceError> {
        self.inner.inode_values(ordinals, out)
    }
    fn signatures(&self, out: &mut Vec<SignatureRow>) -> Result<(), PersistenceError> {
        self.inner.signatures(out)
    }
    fn reserve(&self, request: Reserve) -> Result<Reserved, PersistenceError> {
        self.inner.reserve(request)
    }
    fn publication_pack_cost(
        &self,
        pack: &PublishedPack,
    ) -> Result<(usize, u64), PersistenceError> {
        self.inner.publication_pack_cost(pack)
    }
    fn publish(&self, batch: &Publication) -> Result<Published, PersistenceError> {
        if !self.refused.swap(true, Ordering::SeqCst) {
            return Err(PersistenceError::Refused {
                status: REFUSAL.to_owned(),
            });
        }
        self.inner.publish(batch)
    }
}

fn write(workspace: &BoundWorkspace, files: &[(&str, u64, &[u8])]) {
    let operation = workspace.operation().unwrap();
    let route = operation.workspace().route();
    let source = operation
        .overlay()
        .acquire_base_source(route, 9001)
        .unwrap();
    let view = operation.workspace().view_for_source(source).unwrap();
    let apply = |op: Operation| {
        let applied = operation
            .workspace()
            .mutate(
                operation.overlay(),
                operation.ports(),
                &view,
                op,
                Time {
                    seconds: 123,
                    nanoseconds: 0,
                },
            )
            .unwrap();
        let Outcome::Applied { publication, stat } = applied else {
            panic!("Workspace mutation: {applied:?}");
        };
        operation.overlay().reply_attempted(publication).unwrap();
        stat
    };
    for (name, at, bytes) in files {
        let name = PathName::new(name).unwrap();
        let serial = match view.lookup(operation.overlay(), view.root_serial(), &name) {
            Ok(found) => found.serial,
            Err(_) => {
                apply(Operation::Create {
                    parent: view.root_serial(),
                    name,
                    mode: 0o644,
                })
                .expect("created")
                .serial
            }
        };
        for (index, piece) in bytes.chunks(128 * 1024).enumerate() {
            apply(Operation::Write {
                serial,
                position: Position::At(at + (index * 128 * 1024) as u64),
                data: piece.to_vec().into(),
            });
        }
    }
    drop(view);
    operation
        .overlay()
        .release_base_source(route, source)
        .unwrap();
}

/// Whether `name` holds `bytes` in the Workspace.
fn holds(workspace: &BoundWorkspace, name: &str, bytes: &[u8]) -> bool {
    let m = Mutation::new(workspace).unwrap();
    let stat = m.resolve(&format!("/{name}")).unwrap();
    let mut read = Vec::new();
    while read.len() < bytes.len() {
        let piece = m.read(stat.serial, read.len() as u64, 128 << 10).unwrap();
        if piece.is_empty() {
            break;
        }
        read.extend_from_slice(&piece);
    }
    m.finish().unwrap();
    read == bytes
}

#[test]
fn a_refused_commit_made_again_keeps_every_change() {
    let seed = support::Fixture::new("refused-again", |source| {
        std::fs::write(source.join("base.txt"), b"base\n").unwrap();
        1
    });
    seed.fork("lane");
    let host = seed.close();
    let handles =
        SqliteHandles::open_writable(host.config.clone(), installed::BINDING, installed::CURSOR)
            .unwrap();
    let writer: Arc<dyn PackPersistence> = Arc::new(RefuseOnce {
        inner: handles.storage,
        refused: AtomicBool::new(false),
    });
    let read_config = host.config.clone();
    let make_reader = move || -> StoreReader {
        let ro = SqliteHandles::open_read_only(
            read_config.clone(),
            installed::BINDING,
            installed::CURSOR,
        )
        .unwrap();
        StoreReader::new(Storage::new(ro.storage).unwrap(), Arc::new(ro.history))
    };
    let control = make_reader();
    let factory: ReaderFactory = Arc::new(move |_| Ok(make_reader()));
    let owner_cfg = OwnerConfig::default();
    let store = Arc::new(
        Store::new(
            writer,
            Arc::new(handles.history),
            control,
            factory,
            64 * 1024,
            ReservationBlocks::default(),
            owner_cfg.namespaces,
        )
        .unwrap(),
    );
    store.set_merge_scratch(layerfs_persistence::MergeScratch::local(
        host.directory.clone(),
    ));
    let owner = Owner::start(
        &host.directory.join("overlay-refused.sqlite"),
        layerfs_overlay::ProfileConfig::default(),
        owner_cfg,
    )
    .unwrap();
    let bind = |id: u8| {
        let branch = BranchId::named(
            LayerStackId::from_authority([23; 16]),
            &HistoryName::new("lane").unwrap(),
        );
        let workspace = WorkspaceId::from_authority([id; 32]).unwrap();
        let request = BindRequest { workspace, branch };
        store.bind(owner.client(), request).unwrap().workspace
    };
    let options = CommitOptions {
        caller: None,
        force: false,
        message: Some("again".into()),
        expected: None,
        writeback: false,
    };
    let workspace = bind(91);
    let large: Vec<u8> = (0..9_000_000_u32)
        .map(|at| (at.wrapping_mul(2_654_435_761) >> 21) as u8)
        .collect();
    let files: [(&str, u64, &[u8]); 3] = [
        ("large.bin", 0, &large),
        ("new.txt", 0, b"new\n"),
        ("base.txt", 0, b"changed\n"),
    ];
    write(&workspace, &files);
    let failure = workspace.commit_captured(&options).unwrap_err();
    assert!(
        failure.published.is_none() && !failure.uncertain(),
        "{failure:?}"
    );
    assert!(format!("{failure:?}").contains(REFUSAL), "{failure:?}");
    for (name, _, bytes) in files {
        assert!(holds(&workspace, name, bytes), "after the refusal: {name}");
    }
    let again = workspace.commit_captured(&options).unwrap();
    assert!(matches!(
        again.history,
        Some(CommitOutcome::Committed { .. })
    ));
    workspace.close().unwrap();
    let reader = bind(92);
    for (name, _, bytes) in files {
        assert!(
            holds(&reader, name, bytes),
            "from another Workspace: {name}"
        );
    }
    reader.close().unwrap();
    drop((owner, store));
    host.cleanup();
}
