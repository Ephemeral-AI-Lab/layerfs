//! Resident whole-file boundary tests for `KernelDataVisit` (#549 PR 2):
//! `DEFAULT_SMALL_FILE_THRESHOLD_BYTES` is 131,072 (128 KiB), so files up to
//! 65,536 B (65,559 B canonical with 23 B envelope overhead) hit the resident
//! `CanonicalCache` fast path, oversized whole-file objects (65,537..=131,071 B)
//! and chunked files (>= 131,072 B) fall through, local overlay writes and
//! truncates stay coherent, and malformed whole-file framing is never tagged
//! as metadata.
use crate::common::{file, metadata, name, Store};
use layerfs_content::filesystem::{
    build_filesystem, scope_for_seed, DirectoryUpdate, FilesystemInput, FilesystemObjects,
    FilesystemResources, InodeUpdate,
};
use layerfs_content::object::encode_bytes_object;
use layerfs_content::object::inode_leaf::{InodeKind, InodeMetadata, InodeValue};
use layerfs_content::policy::{DEFAULT_SMALL_FILE_THRESHOLD_BYTES, WHOLE_FILE_CANONICAL_OVERHEAD};
use layerfs_content::{AuthenticatedObjects, ObjectId};
use layerfs_overlay::{
    Inode, InodeKind as OverlayKind, KernelDecision, KernelMount, Overlay, ProfileConfig,
};
use layerfs_vfs::{
    CanonicalCache, CanonicalClient, InodeSerials, Operation, Outcome, Position, Time, Workspace,
    WorkspaceResult,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

const UNDER_64K: usize = 64 * 1024 - 1;
const EXACT_64K: usize = 64 * 1024;
const OVER_64K: usize = EXACT_64K + 1;
const CHUNKED_128K: usize = DEFAULT_SMALL_FILE_THRESHOLD_BYTES as usize;
const T1: Time = Time {
    seconds: 1_700_000_100,
    nanoseconds: 0,
};

struct TempSqlite(PathBuf);
impl Drop for TempSqlite {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

struct Alloc(AtomicU64);
impl InodeSerials for Alloc {
    fn reserve(&self, count: u64) -> WorkspaceResult<(u64, u64)> {
        Ok((self.0.fetch_add(count, Ordering::Relaxed), count))
    }
}

fn hold(overlay: &Overlay, mount: KernelMount, serial: u64) {
    let inode = Inode {
        serial,
        kind: OverlayKind::File,
        mode: 0o644,
        mtime_seconds: 0,
        mtime_nanoseconds: 0,
        nlink: 1,
        size: 0,
        inherited_cutoff: 0,
        born: 0,
        entries: 0,
    };
    overlay
        .observe_kernel_visit(mount, 1, None, Some(b"f"), |_, _| {
            Ok(KernelDecision::Finished {
                inode: Some(inode),
                value: (),
            })
        })
        .result
        .unwrap();
}

#[test]
fn resident_whole_file_boundaries_eof_splice_truncate_and_framing() {
    let store = Store::default();
    let scope = scope_for_seed([9; 32]);
    let under_bytes: Vec<u8> = (0..UNDER_64K).map(|i| (i * 13 % 251) as u8).collect();
    let exact_bytes: Vec<u8> = (0..EXACT_64K).map(|i| (i * 31 % 251) as u8).collect();
    let over_bytes: Vec<u8> = (0..OVER_64K).map(|i| (i * 17 % 251) as u8).collect();
    let chunked_bytes: Vec<u8> = (0..CHUNKED_128K).map(|i| (i * 23 % 251) as u8).collect();
    let under_id = file(&store, &under_bytes);
    let exact_id = file(&store, &exact_bytes);
    let over_id = file(&store, &over_bytes);
    let chunked_id = file(&store, &chunked_bytes);
    {
        let objects = store.objects.lock().unwrap();
        assert_eq!(
            objects[&under_id].len(),
            UNDER_64K + WHOLE_FILE_CANONICAL_OVERHEAD
        );
        assert_eq!(
            objects[&exact_id].len(),
            EXACT_64K + WHOLE_FILE_CANONICAL_OVERHEAD
        );
        // 65,537 B is still a whole-file object (below the 128 KiB chunking threshold).
        assert_eq!(
            objects[&over_id].len(),
            OVER_64K + WHOLE_FILE_CANONICAL_OVERHEAD
        );
    }
    let dir_meta = metadata(&store, InodeKind::Directory);
    let file_meta = metadata(&store, InodeKind::RegularFile);
    let inodes = vec![
        InodeUpdate {
            serial: 1,
            value: InodeValue {
                kind: InodeKind::Directory,
                content_root: ObjectId::for_bytes(b"resident-64kib-root"),
                metadata_root: InodeMetadata::Root(dir_meta),
                namespace_ref_count: 0,
            },
        },
        InodeUpdate {
            serial: 2,
            value: InodeValue {
                kind: InodeKind::RegularFile,
                content_root: exact_id,
                metadata_root: InodeMetadata::Root(file_meta),
                namespace_ref_count: 0,
            },
        },
        InodeUpdate {
            serial: 3,
            value: InodeValue {
                kind: InodeKind::RegularFile,
                content_root: over_id,
                metadata_root: InodeMetadata::Root(file_meta),
                namespace_ref_count: 0,
            },
        },
        InodeUpdate {
            serial: 4,
            value: InodeValue {
                kind: InodeKind::RegularFile,
                content_root: under_id,
                metadata_root: InodeMetadata::Root(file_meta),
                namespace_ref_count: 0,
            },
        },
        InodeUpdate {
            serial: 5,
            value: InodeValue {
                kind: InodeKind::RegularFile,
                content_root: chunked_id,
                metadata_root: InodeMetadata::Root(file_meta),
                namespace_ref_count: 0,
            },
        },
    ];
    let directories = vec![DirectoryUpdate {
        parent: 1,
        changes: vec![
            (name("chunked128k"), Some(5)),
            (name("exact64k"), Some(2)),
            (name("over64k"), Some(3)),
            (name("under64k"), Some(4)),
        ],
    }];
    let mut sink = store.clone();
    let mut objects = FilesystemObjects::new(&store, &mut sink);
    let root = build_filesystem(
        &mut objects,
        &FilesystemInput {
            base: None,
            scope,
            root_serial: 1,
            directories: &directories,
            inodes: &inodes,
            new_inodes: &[1, 2, 3, 4, 5],
            resources: FilesystemResources::default(),
        },
        None,
    )
    .unwrap()
    .root;

    let path = TempSqlite(std::env::temp_dir().join(format!(
        "layerfs-resident-64k-{}.sqlite",
        std::process::id()
    )));
    let _ = std::fs::remove_file(&path.0);
    let overlay = Overlay::create(&path.0, ProfileConfig::default()).unwrap();
    let cache = Arc::new(CanonicalCache::new(4 * 1024 * 1024));
    let client = Arc::new(CanonicalClient::with_cache(
        Arc::new(store.clone()),
        Some(Arc::new(store.clone())),
        cache.clone(),
    ));
    let resident = Arc::new(CanonicalClient::resident(cache.clone()));
    let workspace = Workspace::open(&overlay, client.clone(), root, scope, [7; 32]).unwrap();
    let mount = overlay.create_kernel_mount_named(1, false).unwrap();
    for serial in [2, 3, 4, 5] {
        hold(&overlay, mount, serial);
    }
    let base = workspace.base().unwrap();

    // Prime cache via ordinary stat + read across all four boundary files.
    for (serial, len) in [
        (2, EXACT_64K),
        (3, OVER_64K),
        (4, UNDER_64K),
        (5, CHUNKED_128K),
    ] {
        let _ = base.stat(serial).unwrap();
        let _ = base
            .plan_read(serial, 0, len as u32)
            .unwrap()
            .shared()
            .unwrap();
    }

    // 65,535 B (65,558 B canonical) and 65,536 B (65,559 B canonical) both hit resident path.
    let demand_before = store.demand.load(Ordering::Relaxed);
    let hits_before = cache.diagnostics().unwrap().cache_hits;
    let w_under = workspace
        .kernel_data_visit(resident.clone(), mount, 4, None, 0, UNDER_64K as u32)
        .unwrap()
        .perform(&overlay)
        .unwrap();
    assert_eq!(w_under.whole(false), Some(under_bytes.as_slice()));
    assert!(!w_under.inherits(0, false));

    let w_exact = workspace
        .kernel_data_visit(resident.clone(), mount, 2, None, 0, EXACT_64K as u32)
        .unwrap()
        .perform(&overlay)
        .unwrap();
    assert_eq!(w_exact.whole(false), Some(exact_bytes.as_slice()));
    assert!(!w_exact.inherits(0, false));
    assert_eq!(
        w_exact
            .finish(None, 2, 0, EXACT_64K as u32, false)
            .unwrap()
            .unwrap(),
        exact_bytes
    );
    assert_eq!(store.demand.load(Ordering::Relaxed), demand_before);
    assert_eq!(cache.diagnostics().unwrap().cache_hits, hits_before + 2);

    // Sub-slice inside cached 64 KiB payload stays resident.
    let w_sub = workspace
        .kernel_data_visit(resident.clone(), mount, 2, None, 1234, 4096)
        .unwrap()
        .perform(&overlay)
        .unwrap();
    assert_eq!(w_sub.whole(false), Some(&exact_bytes[1234..1234 + 4096]));
    assert!(!w_sub.inherits(1234, false));

    // EOF clamping, zero-length read, and offset+length overflow stay resident with 0 demands.
    let w_straddle = workspace
        .kernel_data_visit(resident.clone(), mount, 2, None, 65_500, 4096)
        .unwrap()
        .perform(&overlay)
        .unwrap();
    assert_eq!(w_straddle.whole(false), Some(&exact_bytes[65_500..]));
    for (off, len) in [
        (EXACT_64K as u64, 4096u32),
        (EXACT_64K as u64 + 100, 16),
        (0, 0),
        (u64::MAX - 100, 16),
    ] {
        let hits = cache.diagnostics().unwrap().cache_hits;
        let w = workspace
            .kernel_data_visit(resident.clone(), mount, 2, None, off, len)
            .unwrap()
            .perform(&overlay)
            .unwrap();
        assert!(!w.inherits(off, false), "off={off} len={len}");
        if off >= EXACT_64K as u64 {
            assert!(w.whole(false).is_none(), "off={off} len={len}");
            assert_eq!(cache.diagnostics().unwrap().cache_hits, hits);
        } else {
            assert_eq!(w.whole(false), Some(&[][..]), "off={off} len={len}");
        }
        assert_eq!(
            w.finish(None, 2, off, len, false).unwrap().unwrap(),
            Vec::<u8>::new(),
            "off={off} len={len}"
        );
    }
    let hits = cache.diagnostics().unwrap().cache_hits;
    assert!(matches!(
        workspace
            .kernel_data_visit(resident.clone(), mount, 2, None, u64::MAX, u32::MAX)
            .unwrap()
            .perform(&overlay),
        Err(layerfs_overlay::OverlayError::Invalid("read window"))
    ));
    assert_eq!(cache.diagnostics().unwrap().cache_hits, hits);
    assert_eq!(store.demand.load(Ordering::Relaxed), demand_before);

    // Both oversized whole-file (65,537 B = 65,560 B canonical) and real chunked file (128 KiB)
    // fall through to ordinary base reads with exact bytes.
    for (serial, expected) in [(3, &over_bytes), (5, &chunked_bytes)] {
        let w = workspace
            .kernel_data_visit(
                resident.clone(),
                mount,
                serial,
                None,
                0,
                expected.len() as u32,
            )
            .unwrap()
            .perform(&overlay)
            .unwrap();
        assert!(w.whole(false).is_none(), "serial={serial}");
        assert!(w.inherits(0, false), "serial={serial}");
        assert_eq!(
            w.finish(Some(&base), serial, 0, expected.len() as u32, false)
                .unwrap()
                .unwrap(),
            *expected
        );
    }

    // Local partial overwrite at 100..116: read 90..130 exercises resident_whole_file +
    // inherited_window splicing across base + overlay with 0 Store demands.
    let patch = b"UPDATED-OVER-64K";
    let alloc = Alloc(AtomicU64::new(100));
    let source = overlay.acquire_base_source(1).unwrap();
    let view = workspace.view_for_source(source).unwrap();
    let outcome = workspace
        .mutate(
            &overlay,
            &alloc,
            &view,
            Operation::Write {
                serial: 2,
                position: Position::At(100),
                data: patch.as_slice().into(),
            },
            T1,
        )
        .unwrap();
    overlay.release_base_source(source).unwrap();
    if let Outcome::Applied { publication, .. } = outcome {
        overlay.reply_attempted(publication).unwrap();
    } else {
        panic!("expected Applied, got {outcome:?}");
    }
    let spliced_demand = store.demand.load(Ordering::Relaxed);
    let w_splice = workspace
        .kernel_data_visit(resident.clone(), mount, 2, None, 90, 40)
        .unwrap()
        .perform(&overlay)
        .unwrap();
    assert!(!w_splice.inherits(90, false));
    let mut expected_splice = Vec::with_capacity(40);
    expected_splice.extend_from_slice(&exact_bytes[90..100]);
    expected_splice.extend_from_slice(patch);
    expected_splice.extend_from_slice(&exact_bytes[116..130]);
    assert_eq!(
        w_splice.finish(None, 2, 90, 40, false).unwrap().unwrap(),
        expected_splice
    );
    assert_eq!(store.demand.load(Ordering::Relaxed), spliced_demand);

    // Truncate via SetAttributes shrinks visible EOF immediately.
    let source = overlay.acquire_base_source(1).unwrap();
    let view = workspace.view_for_source(source).unwrap();
    let trunc = workspace
        .mutate(
            &overlay,
            &alloc,
            &view,
            Operation::SetAttributes {
                serial: 2,
                mode: None,
                mtime: None,
                size: Some(120),
            },
            T1,
        )
        .unwrap();
    overlay.release_base_source(source).unwrap();
    if let Outcome::Applied { publication, .. } = trunc {
        overlay.reply_attempted(publication).unwrap();
    } else {
        panic!("expected Applied, got {trunc:?}");
    }
    let w_trunc = workspace
        .kernel_data_visit(resident, mount, 2, None, 116, 16)
        .unwrap()
        .perform(&overlay)
        .unwrap();
    assert_eq!(
        w_trunc.finish(None, 2, 116, 16, false).unwrap().unwrap(),
        &exact_bytes[116..120]
    );

    // Malformed WHOLE_MAGIC framing (bad version) must never be classified as metadata.
    let mut bad_val = b"LFS5SML\0".to_vec();
    bad_val.extend_from_slice(&[0xff; 16]);
    let bad_bytes = encode_bytes_object(&bad_val).unwrap();
    let bad_id = ObjectId::for_bytes(&bad_bytes);
    store.objects.lock().unwrap().insert(bad_id, bad_bytes);
    let meta_before = cache.diagnostics().unwrap().metadata_batches;
    let _ = client.read_canonical_shared(bad_id).unwrap();
    assert_eq!(cache.diagnostics().unwrap().metadata_batches, meta_before);
}
