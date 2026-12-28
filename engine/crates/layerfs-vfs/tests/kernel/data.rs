//! READ and READLINK as one owner visit that records nothing, over a real
//! canonical namespace and Overlay. The visit copies the window's local
//! bytes and names the base root of the rest; the reply is then finished
//! over the base only when an inherited byte or an unknown fact needs it.
//! Every answer is compared with the ordinary source-holding read.
use crate::common;
use crate::harness;
use common::name;
use harness::{create, resize, write, Bench, T1};
use layerfs_content::object::encode_bytes_object;
use layerfs_content::{filesystem::SymlinkTarget, FileView};
use layerfs_content::{AuthenticatedObjects, FinalizedObject, ObjectRole};
use layerfs_overlay::{
    Inode, InodeKind, KernelDecision, KernelMount, OverlayError, StatementKind, StoredCounts,
    WorkspaceState, READ_WINDOW,
};
use layerfs_telemetry::timer::Timing;
use layerfs_vfs::{
    CanonicalCache, CanonicalClient, KernelWindow, Operation, Refusal, WorkspaceError,
};
use std::sync::Arc;

const SMALL: &[u8] = b"original\0\xff";
const TARGET: &[u8] = b"../.git/index";

/// A memory-only client over a cache that holds nothing.
fn empty() -> Arc<CanonicalClient> {
    Arc::new(CanonicalClient::resident(Arc::new(CanonicalCache::new(
        4 * 1024 * 1024,
    ))))
}
/// The memory-only client of the cache the Workspace's own client fills.
fn resident(b: &Bench) -> Arc<CanonicalClient> {
    Arc::new(CanonicalClient::resident(b.cache.clone()))
}
/// Everything a visit could leave behind: the Workspace row, the ownership
/// rows and the transactions begun so far.
fn snapshot(b: &Bench) -> (WorkspaceState, StoredCounts, u64) {
    (
        b.overlay.state().unwrap(),
        b.overlay.resources().unwrap().counts,
        b.overlay.diagnostics().statements[StatementKind::Begin as usize].executions,
    )
}
/// One kernel lookup count on `serial`, as a LOOKUP reply leaves it.
fn hold(b: &Bench, mount: KernelMount, serial: u64, kind: InodeKind) {
    let inode = Inode {
        serial,
        kind,
        mode: if kind == InodeKind::Symlink {
            0o777
        } else {
            0o644
        },
        mtime_seconds: 0,
        mtime_nanoseconds: 0,
        nlink: 1,
        size: 0,
        inherited_cutoff: 0,
        born: 0,
        entries: 0,
        subdirs: 0,
    };
    b.overlay
        .observe_kernel_visit(mount, 1, None, Some(b"file"), |_, _| {
            Ok(KernelDecision::Finished {
                inode: Some(inode),
                value: (),
            })
        })
        .result
        .unwrap();
}
/// One visit as one owner job: it asks the provider nothing and leaves
/// nothing behind.
fn visit(
    b: &Bench,
    client: Arc<CanonicalClient>,
    mount: KernelMount,
    serial: u64,
    offset: u64,
    length: u32,
) -> KernelWindow {
    let visit = b
        .workspace
        .kernel_data_visit(client, mount, serial, None, offset, length)
        .unwrap();
    assert_eq!(visit.mount(), mount);
    let (demand, before) = (b.demand(), snapshot(b));
    let window = visit.perform(&b.overlay).unwrap();
    assert_eq!(b.demand(), demand, "an owner visit asked the provider");
    assert_eq!(snapshot(b), before, "an owner visit wrote");
    window
}
/// The reply as the request driver computes it: the base is taken only when
/// the window says it inherits, and a window that does not asks the provider
/// nothing. Returns the reply and whether the base was taken.
fn reply(
    b: &Bench,
    window: KernelWindow,
    serial: u64,
    offset: u64,
    length: u32,
    link: bool,
) -> (Result<Vec<u8>, Refusal>, bool) {
    let inherits = window.inherits(offset, link);
    let whole = window.whole(link).map(<[u8]>::to_vec);
    assert!(whole.is_none() || !inherits);
    let base = b.workspace.base().unwrap();
    let demand = b.demand();
    let answer = window
        .finish(inherits.then_some(&base), serial, offset, length, link)
        .unwrap();
    if !inherits {
        assert_eq!(b.demand(), demand, "a decided window asked the provider");
    }
    if let Some(whole) = whole {
        assert_eq!(answer.as_ref(), Ok(&whole));
    }
    (answer, inherits)
}

#[test]
fn every_window_is_the_ordinary_read_and_takes_the_base_only_for_what_it_inherits() {
    let b = Bench::new("kernel-data-windows");
    let mount = b.overlay.create_kernel_mount_named(1, false).unwrap();
    let base = b.workspace.base().unwrap();
    let root = base.identity().0.to_bytes();
    for (serial, kind) in [
        (2, InodeKind::File),
        (3, InodeKind::Symlink),
        (4, InodeKind::Directory),
        (8, InodeKind::File),
    ] {
        hold(&b, mount, serial, kind);
    }
    let large = b.fixture.bytes.clone();
    let end = large.len() as u64;

    // Nothing resident and no local row: the visit names the base root and
    // knows nothing else, so the one base read answers everything.
    let window = visit(&b, empty(), mount, 8, 100, 50);
    assert_eq!((window.root, window.local.is_none()), (root, true));
    assert_eq!((window.base, window.length), (None, None));
    assert!(window.whole(false).is_none());
    // A window that inherits cannot be finished without its base.
    assert!(window.clone().finish(None, 8, 100, 50, false).is_err());
    assert_eq!(
        reply(&b, window, 8, 100, 50, false),
        (Ok(large[100..150].to_vec()), true)
    );
    let window = visit(&b, empty(), mount, 8, end, 50);
    assert_eq!(reply(&b, window, 8, end, 50, false), (Ok(Vec::new()), true));
    // Kind refusals are found by the same base read.
    for (serial, link, refusal) in [
        (3, false, Refusal::Invalid),
        (4, false, Refusal::IsDirectory),
        (4, true, Refusal::Invalid),
        (8, true, Refusal::Invalid),
    ] {
        let window = visit(&b, empty(), mount, serial, 0, 4096);
        assert_eq!(
            reply(&b, window, serial, 0, 4096, link),
            (Err(refusal), true),
            "{serial} {link}"
        );
    }
    let window = visit(&b, empty(), mount, 3, 0, 4096);
    assert_eq!(
        reply(&b, window, 3, 0, 4096, true),
        (Ok(TARGET.to_vec()), true)
    );
    // An inode the kernel holds that neither the base nor a local row has:
    // an install dropped its serial, so the kernel's handle is stale. The
    // same one base read finds it, and the request alone fails with Stale.
    hold(&b, mount, 99, InodeKind::File);
    let window = visit(&b, empty(), mount, 99, 0, 4096);
    assert!(window.inherits(0, false));
    assert!(matches!(
        window.finish(Some(&base), 99, 0, 4096, false),
        Err(WorkspaceError::Overlay(OverlayError::Stale))
    ));

    // Once the daemon has seen the files, memory answers the inode and the
    // length inside the job: a window at or beyond the end, and a refusal
    // by kind, take no base at all.
    for serial in [2, 8] {
        base.stat(serial).unwrap();
    }
    let window = visit(&b, resident(&b), mount, 8, 0, 4096);
    assert_eq!((window.root, window.length), (root, Some(end)));
    assert!(window.base.is_some() && window.local.is_none());
    assert_eq!(
        reply(&b, window, 8, 0, 4096, false),
        (Ok(large[..4096].to_vec()), true)
    );
    for offset in [end, end + 1, end + 500_000] {
        let window = visit(&b, resident(&b), mount, 8, offset, 4096);
        assert_eq!(
            reply(&b, window, 8, offset, 4096, false),
            (Ok(Vec::new()), false),
            "{offset}"
        );
    }
    let tail = end - 10;
    let window = visit(&b, resident(&b), mount, 8, tail, 4096);
    assert_eq!(
        reply(&b, window, 8, tail, 4096, false),
        (Ok(large[large.len() - 10..].to_vec()), true)
    );
    let window = visit(&b, resident(&b), mount, 2, 0, 4096);
    assert_eq!(
        reply(&b, window, 2, 0, 4096, false),
        (Ok(SMALL.to_vec()), true)
    );
    // Now serial 2's whole-file payload (<= 64 KiB) is cached: a subsequent
    // visit replies directly from memory, as a slice of the cached body,
    // without taking the base (A4), while chunked serial 8 still leaves the
    // visit undecided.
    let window = visit(&b, resident(&b), mount, 2, 0, 4096);
    assert_eq!(window.whole(false), Some(SMALL));
    assert_eq!(
        reply(&b, window, 2, 0, 4096, false),
        (Ok(SMALL.to_vec()), false)
    );
    let slice_window = visit(&b, resident(&b), mount, 2, 2, 4);
    assert_eq!(slice_window.whole(false), Some(&SMALL[2..6]));
    assert_eq!(
        reply(&b, slice_window, 2, 2, 4, false),
        (Ok(SMALL[2..6].to_vec()), false)
    );
    let chunked_window = visit(&b, resident(&b), mount, 8, 0, 4096);
    assert!(chunked_window.whole(false).is_none());
    assert!(chunked_window.inherits(0, false));
    for (serial, link, refusal) in [
        (3, false, Refusal::Invalid),
        (4, false, Refusal::IsDirectory),
        (4, true, Refusal::Invalid),
        (8, true, Refusal::Invalid),
    ] {
        let window = visit(&b, resident(&b), mount, serial, 0, 4096);
        assert_eq!(
            reply(&b, window, serial, 0, 4096, link),
            (Err(refusal), false),
            "{serial} {link}"
        );
    }
    let window = visit(&b, resident(&b), mount, 3, 0, 4096);
    assert_eq!(
        reply(&b, window, 3, 0, 4096, true),
        (Ok(TARGET.to_vec()), true)
    );

    // Local rows: a file created here, a base file partly overwritten, a
    // base file cut short and a local symlink.
    let created = b.applied(create(1, "new"), T1).unwrap().serial;
    b.applied(write(created, 0, b"entirely local bytes"), T1);
    b.applied(write(8, 5000, b"LOCAL-BYTES"), T1);
    b.applied(resize(2, 4), T1);
    let link = b
        .applied(
            Operation::Symlink {
                parent: 1,
                name: name("link"),
                target: SymlinkTarget::new(b"new".to_vec()).unwrap(),
            },
            T1,
        )
        .unwrap()
        .serial;
    hold(&b, mount, created, InodeKind::File);
    hold(&b, mount, link, InodeKind::Symlink);
    let window = READ_WINDOW as u32;
    // The small file's body is resident, so what a cut leaves of it needs
    // no base once memory is asked; the large one is in chunks.
    for (client, held) in [(empty(), false), (resident(&b), true)] {
        for (serial, offset, length, inherits) in [
            // Decided by the visit: the local file, the cut file and windows
            // at or beyond a local row's size.
            (created, 0, window, false),
            (created, 9, 5, false),
            (created, 20, 5, false),
            (2, 0, window, !held),
            (2, 4, 1, false),
            (8, end, 5, false),
            // The overwritten span alone is local; around it is inherited.
            (8, 5000, 11, false),
            (8, 4990, 30, true),
            (8, 0, window, true),
            (8, end - 100, window, true),
        ] {
            let found = visit(&b, client.clone(), mount, serial, offset, length);
            assert_eq!(found.root, root);
            assert!(found.local.is_some() && found.base.is_none());
            let (answer, took) = reply(&b, found, serial, offset, length, false);
            assert_eq!(
                answer,
                Ok(b.read_at(serial, offset, length)),
                "{serial} {offset}"
            );
            assert_eq!(took, inherits, "{serial} {offset} {length}");
        }
        let found = visit(&b, client.clone(), mount, link, 0, 4096);
        assert_eq!(
            reply(&b, found, link, 0, 4096, true),
            (Ok(b"new".to_vec()), false)
        );
        // By kind, from the local row.
        for (serial, as_link, refusal) in [
            (link, false, Refusal::Invalid),
            (created, true, Refusal::Invalid),
            (1, false, Refusal::IsDirectory),
        ] {
            let found = visit(&b, client.clone(), mount, serial, 0, 4096);
            assert_eq!(
                reply(&b, found, serial, 0, 4096, as_link),
                (Err(refusal), false),
                "{serial} {as_link}"
            );
        }
    }
    let mut expect = large.clone();
    expect[5000..5011].copy_from_slice(b"LOCAL-BYTES");
    assert_eq!(b.content(8), expect);
    assert_eq!(b.content(2), SMALL[..4]);
}

/// A changed small file takes what its rows leave of a window from its
/// resident body: the visit decides the reply without the base, and every
/// window is the file's bytes.
#[test]
fn a_changed_file_is_finished_from_its_resident_body() {
    let mut expect: Vec<u8> = (0..30_000_u32).map(|i| (i * 31 % 253) as u8).collect();
    let fixture = common::fixture_with(expect.clone());
    let b = Bench::over("kernel-data-changed", fixture, 4 * 1024 * 1024);
    let mount = b.overlay.create_kernel_mount_named(1, false).unwrap();
    hold(&b, mount, 8, InodeKind::File);
    let window = READ_WINDOW as u32;
    b.applied(write(8, 5_003, b"changed"), T1);
    expect[5_003..5_010].copy_from_slice(b"changed");
    // Memory holds nothing yet: the base is taken, and its read leaves the
    // body in the cache.
    let found = visit(&b, resident(&b), mount, 8, 0, window);
    assert_eq!(
        reply(&b, found, 8, 0, window, false),
        (Ok(expect.clone()), true)
    );
    let check = |expect: &[u8]| {
        for (offset, length) in [
            (0, window),
            (1, 7),
            (4_090, 20),
            (4_999, 3_000),
            (8_000, 5_000),
            (11_999, 70),
            (29_900, 5_000),
            (35_000, 10_000),
            (39_999, 100),
        ] {
            let found = visit(&b, resident(&b), mount, 8, offset, length);
            let end = expect.len().min(offset as usize + length as usize);
            let bytes = expect[end.min(offset as usize)..end].to_vec();
            assert_eq!(
                reply(&b, found, 8, offset, length, false),
                (Ok(bytes), false),
                "{offset} {length}"
            );
        }
    };
    check(&expect);
    for (offset, length) in [
        (0_usize, 1_usize),
        (4_095, 3),
        (8_192, 4_096),
        (12_001, 60),
        (29_990, 40),
        (40_000, 5),
    ] {
        let data: Vec<u8> = (0..length).map(|i| (i * 7 + offset) as u8).collect();
        b.applied(write(8, offset as u64, &data), T1);
        expect.resize(expect.len().max(offset + length), 0);
        expect[offset..offset + length].copy_from_slice(&data);
        check(&expect);
    }
    // A cut and a regrown end: the base bytes above the cut stay gone.
    for size in [10_001, 20_000] {
        b.applied(resize(8, size as u64), T1);
        expect.resize(size, 0);
        check(&expect);
    }
    assert_eq!(b.content(8), expect);
}

/// The one body a planned read answers carries the bytes `emit` writes: for
/// a whole-file base a slice of the cached body, for a chunked one the
/// assembled range (#393).
#[test]
fn a_planned_read_answers_one_body_with_the_emitted_bytes() {
    let b = Bench::new("kernel-data-reply-body");
    let base = b.workspace.base().unwrap();
    let end = b.fixture.bytes.len() as u64;
    let whole = SMALL.len() as u64;
    for (serial, ranges) in [
        (2, [0..whole, 2..6, whole - 2..whole, 4..4]),
        (
            8,
            [0..4096, 30_000..70_000, end - 10..end, end + 5..end + 50],
        ),
    ] {
        for range in ranges {
            let length = (range.end - range.start) as u32;
            let plan = base.plan_read(serial, range.start, length).unwrap();
            let mut emitted = Vec::new();
            plan.emit(&mut emitted).unwrap();
            assert_eq!(
                plan.shared().unwrap().as_slice(),
                emitted,
                "{serial} {range:?}"
            );
        }
    }
    let root = base.inode(2).unwrap().value.content_root;
    let body = resident(&b).read_canonical_shared(root).unwrap();
    let slice = base.plan_read(2, 2, 4).unwrap().shared().unwrap();
    assert!(Arc::ptr_eq(slice.body(), &body));

    let memory = resident(&b);
    let root = base.inode(8).unwrap().value.content_root;
    let view = Timing::disabled("chunk-view", |scope| {
        FileView::open(memory.as_ref(), root, scope.child("view"))
    })
    .0
    .unwrap();
    let mut cursor = view.extents().unwrap();
    let extent = Timing::disabled("chunk-extent", |scope| cursor.next(memory.as_ref(), scope))
        .0
        .unwrap()
        .unwrap();
    assert_eq!(extent.chunk_offset, 0);
    let body = memory.read_canonical_shared(extent.chunk).unwrap();
    let slice = base
        .plan_read(8, extent.offset, extent.length)
        .unwrap()
        .shared()
        .unwrap();
    assert!(Arc::ptr_eq(slice.body(), &body));
}

/// A reply a resident whole file answered keeps the cache's own body (#393):
/// two reads lend one body, the body outlives its eviction while the reply
/// holds it, and the reply's drop is what releases it.
#[test]
fn a_resident_window_keeps_the_cached_body_until_it_drops() {
    let b = Bench::new("kernel-data-shared-body");
    let mount = b.overlay.create_kernel_mount_named(1, false).unwrap();
    hold(&b, mount, 2, InodeKind::File);
    let base = b.workspace.base().unwrap();
    base.stat(2).unwrap();
    let memory = resident(&b);
    let root = base.inode(2).unwrap().value.content_root;

    let mut read = Vec::new();
    base.plan_read(2, 0, 4096).unwrap().emit(&mut read).unwrap();
    assert_eq!(read, SMALL);
    let body = memory.read_canonical_shared(root).unwrap();
    assert!(Arc::ptr_eq(
        &body,
        &memory.read_canonical_shared(root).unwrap()
    ));
    let (len, weak) = (body.len(), Arc::downgrade(&body));
    drop(body);

    let window = visit(&b, memory.clone(), mount, 2, 2, 4);
    assert_eq!(window.whole(false), Some(&SMALL[2..6]));
    // More than the whole allowance of other objects: everything cached
    // goes, the file's body, the most recently used, among the last.
    for round in 0..9_u16 {
        let mut staged = b.cache.constructed().unwrap();
        for tag in 0..31_u16 {
            let mut value = vec![0; 16 * 1024];
            value[..2].copy_from_slice(&(round * 31 + tag).to_be_bytes());
            let bytes = encode_bytes_object(&value).unwrap();
            staged.offer(&FinalizedObject::new(ObjectRole::InodeLeaf, bytes).unwrap());
        }
        b.cache.admit_constructed(staged).unwrap();
    }
    assert!(
        memory.read_canonical_shared(root).is_err(),
        "the cache gave the body up"
    );
    assert_eq!(weak.upgrade().map(|body| body.len()), Some(len));
    drop(window);
    assert!(weak.upgrade().is_none(), "the reply's drop released it");
    let window = visit(&b, empty(), mount, 2, 0, 4096);
    assert_eq!(
        reply(&b, window, 2, 0, 4096, false),
        (Ok(SMALL.to_vec()), true)
    );
}

#[test]
fn a_visit_is_fenced_by_the_kernel_reference() {
    let b = Bench::new("kernel-data-fence");
    let mount = b.overlay.create_kernel_mount_named(1, false).unwrap();
    // The root is held by the mount itself; nothing else is yet.
    let window = visit(&b, empty(), mount, 1, 0, 4096);
    assert!(window.local.is_none() && window.base.is_none());
    let job = b
        .workspace
        .kernel_data_visit(empty(), mount, 8, None, 0, 4096)
        .unwrap();
    assert!(matches!(
        job.perform(&b.overlay),
        Err(layerfs_overlay::OverlayError::Stale)
    ));
    // After revocation every visit of the mount is stale.
    hold(&b, mount, 8, InodeKind::File);
    visit(&b, empty(), mount, 8, 0, 4096);
    b.overlay.revoke_kernel_mount(mount).unwrap();
    let job = b
        .workspace
        .kernel_data_visit(empty(), mount, 8, None, 0, 4096)
        .unwrap();
    assert!(matches!(
        job.perform(&b.overlay),
        Err(layerfs_overlay::OverlayError::Stale)
    ));
}
