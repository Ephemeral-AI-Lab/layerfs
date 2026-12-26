//! One WinFsp write spans two real engine mutations. Limit only the fresh
//! overlay, leaving room for the first window and too little for the next.
#![cfg(windows)]
#![forbid(unsafe_code)]

use layerfs_daemon::{Mounted, Owner, OwnerConfig};
use layerfs_history::{BranchId, HistoryCatalogConfig, HistoryName, LayerStackId, WorkspaceId};
use layerfs_overlay::{
    KernelCookieOffer, KernelMount, Overlay, ProfileConfig, Publication, WRITE_WINDOW,
};
use layerfs_persistence::{PersistenceConfig, SqlitePersistenceProfile, StoreSelection};
use layerfs_project::{
    store::{AddRequest, CreateRequest, ProjectApi},
    InitCounters,
};
use layerfs_storage::{ReservationBlocks, StoragePolicy};
use layerfs_store_service::store::{open::open_store_observed, NamedBindRequest};
use layerfs_telemetry::timer::Timing;
use layerfs_vfs::{
    ports::{
        mount::{Fence, MountServices, RequestServices, ServiceError, ServiceFuture, ServiceReply},
        wait::wait,
    },
    BaseView, JobOutcome, KernelDirectoryWindow, KernelInput, KernelMutationOutcome,
    KernelReadOperation, KernelReadOutcome, KernelVisitRequest, KernelWindow, VisitFacts,
    WriteData,
};
use layerfs_win32::private;
use layerfs_windows::{Drive, Result};
use std::{
    fs,
    io::Write,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const BINDING: [u8; 32] = [26; 32];
const CURSOR: [u8; 32] = [27; 32];

fn initialize(dir: &Path) -> Result<StoreSelection> {
    let source = dir.join("source");
    fs::create_dir(&source)?;
    fs::write(source.join("data"), b"seed")?;
    let store_dir = dir.join("store");
    private::create(&store_dir)?;
    let store = StoreSelection::Sqlite(
        PersistenceConfig::sqlite(store_dir.join("store.sqlite"))
            .with_sqlite_profile(SqlitePersistenceProfile::Normal),
    );
    ProjectApi::new()
        .create_store(CreateRequest {
            store: store.clone(),
            policy: StoragePolicy::frozen_default(),
            catalog: HistoryCatalogConfig {
                binding_key: BINDING.to_vec(),
                cursor_key: CURSOR,
                incarnation: 1,
            },
        })
        .map_err(|e| format!("create: {e:?}"))?;
    let stack = LayerStackId::from_authority([19; 16]);
    let branch_name = HistoryName::new("work")?;
    let input = AddRequest {
        source,
        store: store.clone(),
        binding: BINDING.to_vec(),
        cursor_key: CURSOR,
        stack,
        stack_name: HistoryName::new("capacity")?,
        branch: BranchId::named(stack, &branch_name),
        branch_name,
        scope_seed: [33; 32],
        commands: Default::default(),
        deadline: Instant::now() + Duration::from_secs(15),
    };
    Timing::disabled("capacity.init", |timing| {
        ProjectApi::new().add_project(input, timing, Arc::new(InitCounters::new()))
    })
    .0
    .map_err(|e| e.to_string())?;
    Ok(store)
}

#[test]
fn writes_report_the_published_prefix() -> Result<()> {
    // Each case owns a fresh drive. Run sequentially to avoid competing for
    // the same free letter when libtest uses multiple test threads.
    exercise(true, true, None)?;
    exercise(false, true, None)?;
    exercise(true, false, None)?;
    exercise(true, false, Some(1))?;
    exercise(true, false, Some(2))?;
    exercise(false, false, Some(2))
}

fn exercise(append: bool, limited: bool, lose: Option<usize>) -> Result<()> {
    let letter = ('D'..='Z')
        .rev()
        .find(|c| matches!(Path::new(&format!("{c}:\\")).try_exists(), Ok(false)))
        .ok_or("a free drive letter is required")?;
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let dir = std::env::temp_dir().join(format!("layerfs-capacity-{}-{nonce}", std::process::id()));
    private::create(&dir)?;
    let store = initialize(&dir)?;
    let probe = dir.join("schema.sqlite");
    let db = Overlay::create(&probe, ProfileConfig::default())?;
    let pages = u32::try_from(db.pages()?.0)?;
    db.close_database()?;
    fs::remove_file(probe)?;
    let config = OwnerConfig::default();
    let opened = open_store_observed(
        store,
        &BINDING,
        CURSOR,
        config.namespaces,
        64 * 1024 * 1024,
        ReservationBlocks::default(),
    )
    .map_err(|e| format!("open: {e:?}"))?;
    opened.prepare_mounts()?;
    let overlay = dir.join("overlay.sqlite");
    let owner = Owner::start(
        &overlay,
        ProfileConfig {
            pager_kib: 4,
            max_pages: limited.then_some(pages + u32::try_from(WRITE_WINDOW / 4096)? + 24),
        },
        config,
    )?;
    let workspace = Arc::new(
        opened
            .store
            .bind_named(
                owner.client(),
                NamedBindRequest {
                    project: "capacity".into(),
                    branch: "work".into(),
                    workspace: WorkspaceId::from_authority([39; 32])?,
                },
            )
            .map_err(|e| format!("bind: {e:?}"))?
            .workspace,
    );
    let operation = workspace.operation()?;
    let root = operation.workspace().base()?.root().root_inode().serial();
    operation.workspace().prepare_serials(operation.ports())?;
    drop(operation);
    let route = workspace.route();
    let mount = owner.client().kernel_mount(route, root)?;
    let held = Arc::new(Mutex::new(Held::default()));
    let inner = Mounted(workspace.clone());
    let services: Arc<dyn MountServices> = match lose {
        None => Arc::new(inner),
        Some(at) => Arc::new(Loss {
            inner,
            at,
            held: held.clone(),
        }),
    };
    let drive = Drive::start(letter, services, mount, root)?;

    let path = format!("{letter}:\\data");
    let mut data = vec![0; WRITE_WINDOW * 2];
    getrandom::fill(&mut data).unwrap();
    // One call. write_all would hide a short response by sending the suffix.
    let write = if append {
        fs::OpenOptions::new()
            .append(true)
            .open(&path)?
            .write(&data)
    } else {
        use std::io::{Seek, SeekFrom};
        let mut handle = fs::OpenOptions::new().write(true).open(&path)?;
        handle.seek(SeekFrom::Start(2))?;
        handle.write(&data)
    };
    let mut lost_result = None;
    if let Some(at) = lose {
        let fenced = drive.check().unwrap_err();
        let blocked = fs::read(&path).unwrap_err();
        let stopped = drive.stop().unwrap_err();
        let (applied, (service, reply)) = {
            let mut held = held.lock().unwrap();
            (
                held.applied,
                held.reply.take().expect("missing publication"),
            )
        };
        // Only the test observer saw the original ticket. Release it once
        // after the Windows reply, without submitting any more writes.
        let Ok(JobOutcome::Applied { publication, .. }) = &reply.get().result else {
            panic!("not an applied mutation")
        };
        let ticket = *publication;
        drop(reply);
        wait(service.reply_attempted(ticket)).map_err(|e| e.to_string())?;
        assert_eq!(applied, at);
        assert_eq!(fenced, "filesystem fenced");
        assert_eq!(stopped, "filesystem fenced during teardown");
        assert_eq!(blocked.raw_os_error(), Some(1117), "fenced read");
        lost_result = Some((at, write));
    } else {
        let visible = fs::read(&path)?;
        let mut expected = if append {
            b"seed".to_vec()
        } else {
            b"se".to_vec()
        };
        let accepted = if limited { WRITE_WINDOW } else { data.len() };
        expected.extend_from_slice(&data[..accepted]);
        assert_eq!(visible.len(), expected.len(), "write returned {write:?}");
        assert!(visible == expected, "published bytes differ");
        assert_eq!(write?, accepted);
        if limited {
            let rejected = fs::OpenOptions::new()
                .append(true)
                .open(&path)?
                .write(&vec![23; WRITE_WINDOW])
                .unwrap_err();
            assert_eq!(rejected.raw_os_error(), Some(112), "ERROR_DISK_FULL");
            assert!(
                fs::read(&path)? == expected,
                "first-window failure changed content"
            );
        }
        drive.stop()?;
    }
    owner.client().kernel_revoke(route, mount)?;
    workspace.close()?;
    drop(workspace);
    owner.client().retire_namespace(route.namespace())?;
    drop(opened);
    owner.stop()?;
    fs::remove_dir_all(dir)?;
    if let Some((at, write)) = lost_result {
        assert_eq!(
            write
                .expect_err("unknown publication must fail")
                .raw_os_error(),
            Some(1117),
            "lost answer for window {at}"
        );
    }
    Ok(())
}

// The test service keeps the real receipt after the deciding owner visit.
// The adapter sees an uncertain outcome, even though publication succeeded.
#[derive(Default)]
struct Held {
    applied: usize,
    reply: Option<(
        Arc<dyn RequestServices>,
        ServiceReply<Arc<KernelMutationOutcome>>,
    )>,
}

struct Loss<T> {
    inner: T,
    at: usize,
    held: Arc<Mutex<Held>>,
}
type WatchingRequest = Loss<Arc<dyn RequestServices>>;

impl MountServices for Loss<Mounted> {
    fn windows_flags(&self, serial: u64) -> std::result::Result<u32, ServiceError> {
        self.inner.windows_flags(serial)
    }
    fn windows_acl(&self, serial: u64) -> std::result::Result<Option<Vec<u8>>, ServiceError> {
        self.inner.windows_acl(serial)
    }
    fn request(
        &self,
        fence: &Fence,
    ) -> std::result::Result<Arc<dyn RequestServices>, ServiceError> {
        Ok(Arc::new(Loss {
            inner: self.inner.request(fence)?,
            at: self.at,
            held: self.held.clone(),
        }))
    }
}

macro_rules! forward {
    ($($name:ident($($arg:ident: $ty:ty),*) -> $out:ty;)*) => {$(
        fn $name(&self, $($arg:$ty),*) -> ServiceFuture<'_, $out> {
            self.inner.$name($($arg),*)
        }
    )*};
}
impl RequestServices for WatchingRequest {
    forward! {
        directory_visit(mount:KernelMount,serial:u64,handle:u64,read:layerfs_overlay::KernelDirectoryRead) -> ServiceReply<Arc<KernelDirectoryWindow>>;
        directory_attributes(scope:layerfs_overlay::KernelDirectoryAttributeScope,candidates:Vec<layerfs_overlay::KernelDirectoryAttributeCandidate>) -> ServiceReply<Vec<layerfs_overlay::KernelDirectoryAttribute>>;
        publish_cookies(offer:KernelCookieOffer,names:Vec<layerfs_vfs::NameBytes>) -> ServiceReply<()>;
        close_directory(mount:KernelMount,serial:u64,handle:u64) -> ServiceReply<()>;
        read_visit(mount:KernelMount,serial:u64,handle:Option<u64>,offset:u64,length:u32) -> ServiceReply<Arc<KernelWindow>>;
        close_file(mount:KernelMount,serial:u64,handle:u64) -> ServiceReply<()>;
        observe_visit(mount:KernelMount,request:u64,serial:u64,handle:Option<u64>,operation:KernelReadOperation,facts:Arc<VisitFacts>) -> ServiceReply<Arc<KernelReadOutcome>>;
        base() -> BaseView;
        recognize(serial:u64,offset:u64,data:WriteData) -> WriteData;
        forget(mount:KernelMount,serial:u64,count:u64,lookup_owner:Option<u64>) -> ServiceReply<()>;
        reply_attempted(publication:Publication) -> ServiceReply<()>;
    }
    fn provider_failure(&self) -> std::result::Result<Option<ServiceError>, ServiceError> {
        self.inner.provider_failure()
    }
    fn failed_base_read(&self, step: ServiceError) -> ServiceError {
        self.inner.failed_base_read(step)
    }
    fn reserve_serial(
        &self,
    ) -> std::result::Result<std::result::Result<u64, layerfs_vfs::requests::Declined>, ServiceError>
    {
        self.inner.reserve_serial()
    }
    fn mutate_visit(
        &self,
        request: KernelVisitRequest,
    ) -> ServiceFuture<'_, ServiceReply<Arc<KernelMutationOutcome>>> {
        Box::pin(async move {
            let is_write = matches!(&request.input, KernelInput::Write { .. });
            let reply = self.inner.mutate_visit(request).await?;
            if is_write && matches!(&reply.get().result, Ok(JobOutcome::Applied { .. })) {
                let mut held = self.held.lock().unwrap();
                held.applied += 1;
                if held.applied == self.at {
                    held.reply = Some((self.inner.clone(), reply));
                    return Err(ServiceError::from("test: applied write receipt withheld"));
                }
            }
            Ok(reply)
        })
    }
}
