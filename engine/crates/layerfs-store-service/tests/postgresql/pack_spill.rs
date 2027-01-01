//! #414: a PostgreSQL Store's producer (`Store::producer`) gives each Save
//! the merge scratch's pack spill. A Commit whose ring bases pass the
//! 16 MiB a Save keeps in memory reads none of the older ones back from the
//! Store when the Store has a spill folder, and reads them back when it has
//! none. Set `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it, when the
//! spill folder is not on a local disk (a process that set TMPDIR to a
//! FUSE folder), or when its disk has less free than the process spill
//! budget and floor (the Save then decides not to spill). Each is checked
//! here: a spill that should have attached and did not fails the test.
use layerfs_history::{
    BranchId, ForkRequest, ForkSource, HistoryCatalog, HistoryCatalogConfig, HistoryName,
    LayerStackId, WorkspaceId,
};
use layerfs_persistence::{PostgresCheck, PostgresHandles, PostgresSelection};
use layerfs_project::{init, InitRequest};
use layerfs_storage::{
    policy::{SPILL_FREE_FLOOR_BYTES, SPILL_PROCESS_BYTES},
    save::OwnPacksProfile,
    ReservationBlocks, Storage, StoragePolicy,
};
use layerfs_store_service::filesystem::change::mutation::Mutation;
use layerfs_store_service::store::open::open_store_observed;
use layerfs_store_service::store::{CommitOptions, NamedBindRequest};
use layerfs_store_service::{Owner, OwnerConfig, StoreService};
use layerfs_telemetry::timer::Timing;
use std::path::Path;
use std::time::{Duration, Instant};

const BINDING: &[u8] = b"postgresql-pack-spill";
const CURSOR: [u8; 32] = [44; 32];
/// Families of incompressible whole files: their first versions together
/// (about 117 MiB) pass both the packs a Save's reader keeps published and
/// the 16 MiB a Save keeps of its own, so a second version (written after
/// all of them) whose base has left both reads it back. Smaller trees are
/// served from those caches and never reach the spill.
const FAMILIES: usize = 1_000;
const FILE_BYTES: usize = 120 * 1024;

fn random(seed: u64, len: usize) -> Vec<u8> {
    let mut state =
        0x9e37_79b9_7f4a_7c15_u64 ^ seed.wrapping_add(1).wrapping_mul(0x2545_f491_4f6c_dd1d);
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

fn file(family: usize, version: u8) -> Vec<u8> {
    let mut raw = random(family as u64, FILE_BYTES);
    raw[family] ^= version;
    raw[FILE_BYTES - 50] ^= version;
    raw
}

/// One Commit of every family's two versions on a new Store in `schema`,
/// with a local pack cache folder or none; answers the Save's own-pack counts.
/// `None` when the spill folder asked for is refused.
fn committed(url: &str, schema: &str, dir: &Path, spill_folder: bool) -> Option<OwnPacksProfile> {
    let selection = PostgresSelection::new(url, schema);
    let catalog = HistoryCatalogConfig {
        binding_key: BINDING.to_vec(),
        cursor_key: CURSOR,
        incarnation: 1,
    };
    let handles =
        PostgresHandles::create(&selection, StoragePolicy::frozen_default(), &catalog).unwrap();
    let storage = Storage::new(handles.storage.clone()).unwrap();
    let source = dir.join("source");
    std::fs::create_dir_all(&source).unwrap();
    let initialized = Timing::disabled("init", |timing| {
        init(
            &storage,
            &handles.history,
            InitRequest {
                source: &source,
                acquisition: &handles.acquisition,
                stack: LayerStackId::from_authority([44; 16]),
                name: HistoryName::new("spill").unwrap(),
                scope_seed: [44; 32],
                deadline: Instant::now() + Duration::from_secs(60),
            },
            timing,
        )
    })
    .0
    .unwrap();
    handles
        .history
        .fork(&ForkRequest {
            stack: initialized.stack.id,
            branch: BranchId::from_authority([45; 16]),
            name: HistoryName::new("work").unwrap(),
            source: ForkSource::Layer(initialized.stack.head_layer),
        })
        .unwrap();
    drop((storage, handles));
    let opened = open_store_observed(
        selection.with_check(PostgresCheck::Light),
        BINDING,
        CURSOR,
        OwnerConfig::default().namespaces,
        64 * 1024 * 1024,
        ReservationBlocks::default(),
    )
    .unwrap();
    let overlay = dir.join("overlay");
    std::fs::create_dir_all(&overlay).unwrap();
    if spill_folder {
        opened
            .store
            .set_merge_scratch(layerfs_persistence::MergeScratch::local(overlay.clone()));
        opened.store.merge_spill_directory()?;
    }
    let owner = Owner::start(
        &overlay.join("overlay.sqlite"),
        layerfs_overlay::ProfileConfig::default(),
        OwnerConfig::default(),
    )
    .unwrap();
    let service = StoreService::new(opened, &owner);
    let workspace = service
        .store
        .bind_named(
            owner.client(),
            NamedBindRequest {
                workspace: WorkspaceId::from_authority([44; 32]).unwrap(),
                project: "spill".to_owned(),
                branch: "work".to_owned(),
            },
        )
        .unwrap()
        .workspace;
    let mut m = Mutation::new(&workspace).unwrap();
    for (folder, version) in [("a", 1), ("b", 2)] {
        m.mkdir(&format!("/{folder}"), None).unwrap();
        for family in 0..FAMILIES {
            m.write(
                &format!("/{folder}/{family:04}"),
                &file(family, version),
                None,
            )
            .unwrap();
        }
    }
    m.finish().unwrap();
    let success = workspace
        .commit_captured(&CommitOptions {
            caller: None,
            force: false,
            message: Some("spill".to_owned()),
            expected: None,
            writeback: false,
        })
        .unwrap_or_else(|failure| panic!("{failure}"));
    workspace.close().unwrap();
    owner
        .client()
        .retire_namespace(workspace.route().namespace())
        .unwrap();
    drop(service);
    owner.stop().unwrap();
    Some(success.save.expect("a Save ran").selection.index.own)
}

#[test]
fn a_postgresql_commit_reads_its_older_ring_bases_from_its_spill() {
    let Ok(url) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
        return;
    };
    let id = std::process::id();
    let dir = std::env::temp_dir().join(format!("lfs414-spill-{id}"));
    let schemas = [format!("lfs414_spill_{id}"), format!("lfs414_nospill_{id}")];
    let result = std::panic::catch_unwind(|| {
        let with = dir.join("with");
        let Some(spilled) = committed(&url, &schemas[0], &with, true) else {
            let local = layerfs_persistence::local_filesystem(&with.join("overlay"));
            assert!(local.is_err(), "a local spill folder was refused");
            eprintln!(
                "NOT_RUN: the spill folder under {} is not on a local disk",
                dir.display()
            );
            return;
        };
        if spilled.spill_off == 1 {
            let disk = nix::sys::statvfs::statvfs(&with).unwrap();
            let free = u128::from(disk.blocks_available()) * u128::from(disk.fragment_size());
            // The room with nothing held: the most a Save can need, so a
            // disk with that much free should have spilled.
            let room = SPILL_PROCESS_BYTES as u128 + u128::from(SPILL_FREE_FLOOR_BYTES);
            assert!(
                free < room,
                "decided not to spill with {free} free, room {room}"
            );
            eprintln!("NOT_RUN: {free} bytes free, under the {room} a Save needs to spill");
            return;
        }
        let plain = committed(&url, &schemas[1], &dir.join("without"), false).unwrap();
        // Without a spill folder: no spill, and older bases are read back.
        assert_eq!((plain.spilled, plain.spill_off), (0, 0), "{plain:#?}");
        assert!(plain.read_ages[1..].iter().sum::<u64>() > 0, "{plain:#?}");
        // With one: the Save spills, serves those packs, and reads none of
        // the older ones from the Store.
        assert!(
            spilled.spilled > 0 && spilled.spill_hits > 0,
            "{spilled:#?}"
        );
        assert_eq!((spilled.spill_off, spilled.spill_over), (0, 0));
        assert_eq!(spilled.read_ages[1..], [0; 5], "{spilled:#?}");
        assert!(
            spilled.own_reads.iter().sum::<u64>() < plain.own_reads.iter().sum::<u64>(),
            "{plain:#?} {spilled:#?}"
        );
    });
    if let Ok(mut client) = postgres::Client::connect(&url, postgres::NoTls) {
        for schema in &schemas {
            let _ = client.batch_execute(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"));
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}
