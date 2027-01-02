//! FP-2, the flag half (R8b track T-G; also R2-STEP-2): the negotiated
//! profile of one real kernel mount compared, flag by flag and limit by
//! limit, with specification section 8.1
//! (`core/docs/issues/307/S8-SPECIFICATION-20261008.md`, archived at af2ad92bce).
//!
//! This is the default profile, a mount attached without writeback. A mount
//! that opts in to `FUSE_WRITEBACK_CACHE` requires OPEN and plain READDIR and is
//! checked by `tests/writeback/negotiation.rs`; the default profile still
//! forbids it below.
//!
//! What is compared, explicitly:
//!
//! - The Ready receipt's `selected` set is exactly `FUSE_ASYNC_READ |
//!   FUSE_BIG_WRITES`, plus `FUSE_MAX_PAGES` when the kernel offered it: the
//!   three flags section 8.1 names as defaults of the pinned library "that
//!   cannot be removed", and `FUSE_NO_OPEN_SUPPORT`, which section 8.1 forbade
//!   and a mount without writeback has needed since it opens no file itself.
//!   The two READDIRPLUS capabilities are selected together when offered.
//!   All remaining flags, including the nine forbidden ones, are checked one by
//!   one. The names and bit values below are those of
//!   `src/ll/flags/init_flags.rs` at the pinned Ephemeral-AI-Lab/fuser revision
//!   in layerfs-fuse/Cargo.toml; the daemon package has no direct dependency
//!   on that library, so they are written here.
//! - The receipt's limits are section 8.1's: `max_write` and `max_readahead`
//!   131072, `max_background` 1, congestion threshold 1.
//! - The kernel's own mount-table row of the mount (`/proc/self/mountinfo`)
//!   has exactly the options of section 8.1 and the receipt's mount id and
//!   device, and the connection's own `/sys/fs/fuse/connections/<minor>/`
//!   files read back the receipt's background limits.
//! - The page size is recorded in the test output, beside the kernel's own.
//!
//! Limit of the first comparison, by source: the receipt's `selected` is a
//! value the product computes (`layerfs-fuse` `mount/profile.rs`), not a
//! read-back of the INIT reply. The second test therefore asks the kernel:
//! three forbidden capabilities and READDIRPLUS have request signatures.
//! The connection's own opcode counts in its drain receipt check their
//! effect. The other forbidden flags have no single-request signature and
//! stay at receipt scope.
//!
//! The observed maximum READ and WRITE request sizes of the FP-2 row are the
//! third test (owner decision C-2, 2026-10-10): the request service's own
//! accounting reports the largest READ size and WRITE length the kernel
//! sent, and one megabyte written and read back in single calls must stay
//! at or below the negotiated 131072 in both directions. The observation is
//! the product's, at the callback; it is not an independent trace.
//!
//! Loops: section 8.1 said "Loops | 2" until 2026-10-10, when owner decision
//! C-9 corrected it to the product's one receive loop per mount
//! (`layerfs-fuse` `dispatch/types.rs`, `RECEIVE_SLOTS = 1`). The test asserts
//! that the receipt, the session observer and the process's own thread table agree
//! on one. It counts every receive-loop thread of the process, so it is a
//! binary of its own (#828): another test's mount would add to the count.
#![cfg(target_os = "linux")]
use mounted::fusectl;
#[allow(dead_code)]
#[path = "../support/installed_store.rs"]
mod installed;
#[allow(dead_code)]
#[path = "../support/rigs/namespace_model.rs"]
mod model;
#[allow(dead_code)]
#[path = "../support/mounted.rs"]
mod mounted;
#[allow(dead_code)]
#[path = "../support/mounted_commit.rs"]
mod rig;
use layerfs_daemon::store::BindRequest;
use layerfs_fuse::request::Opcode;
use layerfs_history::WorkspaceId;
use layerfs_protocol::daemon::Reply;
use mounted::{mount_entry, until};
use nix::{
    libc,
    unistd::{Gid, Uid},
};
use rig::{root, Rig};
use std::{
    collections::BTreeSet,
    fs::{self, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirEntryExt, MetadataExt, OpenOptionsExt},
    process::Command as Process,
};

/// Every init flag the pinned library names for Linux, with its bit.
const NAMED: [(&str, u32); 43] = [
    ("FUSE_ASYNC_READ", 0),
    ("FUSE_POSIX_LOCKS", 1),
    ("FUSE_FILE_OPS", 2),
    ("FUSE_ATOMIC_O_TRUNC", 3),
    ("FUSE_EXPORT_SUPPORT", 4),
    ("FUSE_BIG_WRITES", 5),
    ("FUSE_DONT_MASK", 6),
    ("FUSE_SPLICE_WRITE", 7),
    ("FUSE_SPLICE_MOVE", 8),
    ("FUSE_SPLICE_READ", 9),
    ("FUSE_FLOCK_LOCKS", 10),
    ("FUSE_HAS_IOCTL_DIR", 11),
    ("FUSE_AUTO_INVAL_DATA", 12),
    ("FUSE_DO_READDIRPLUS", 13),
    ("FUSE_READDIRPLUS_AUTO", 14),
    ("FUSE_ASYNC_DIO", 15),
    ("FUSE_WRITEBACK_CACHE", 16),
    ("FUSE_NO_OPEN_SUPPORT", 17),
    ("FUSE_PARALLEL_DIROPS", 18),
    ("FUSE_HANDLE_KILLPRIV", 19),
    ("FUSE_POSIX_ACL", 20),
    ("FUSE_ABORT_ERROR", 21),
    ("FUSE_MAX_PAGES", 22),
    ("FUSE_CACHE_SYMLINKS", 23),
    ("FUSE_NO_OPENDIR_SUPPORT", 24),
    ("FUSE_EXPLICIT_INVAL_DATA", 25),
    ("FUSE_MAP_ALIGNMENT", 26),
    ("FUSE_SUBMOUNTS", 27),
    ("FUSE_HANDLE_KILLPRIV_V2", 28),
    ("FUSE_SETXATTR_EXT", 29),
    ("FUSE_INIT_EXT", 30),
    ("FUSE_INIT_RESERVED", 31),
    ("FUSE_SECURITY_CTX", 32),
    ("FUSE_HAS_INODE_DAX", 33),
    ("FUSE_CREATE_SUPP_GROUP", 34),
    ("FUSE_HAS_EXPIRE_ONLY", 35),
    ("FUSE_DIRECT_IO_ALLOW_MMAP", 36),
    ("FUSE_PASSTHROUGH", 37),
    ("FUSE_NO_EXPORT_SUPPORT", 38),
    ("FUSE_HAS_RESEND", 39),
    ("FUSE_ALLOW_IDMAP", 40),
    ("FUSE_OVER_IO_URING", 41),
    ("FUSE_REQUEST_TIMEOUT", 42),
];
/// Section 8.1, "Request window" row and the note of its last flag row:
/// "ASYNC_READ, BIG_WRITES and MAX_PAGES are fuser defaults that cannot be
/// removed". The first two are required of the kernel; the third is selected
/// exactly when the kernel offers it. The third required one lets OPEN be
/// answered `ENOSYS`.
const REQUIRED: [&str; 3] = ["FUSE_ASYNC_READ", "FUSE_BIG_WRITES", "FUSE_NO_OPEN_SUPPORT"];
const WHEN_OFFERED: &str = "FUSE_MAX_PAGES";
const PLUS: [&str; 2] = ["FUSE_DO_READDIRPLUS", "FUSE_READDIRPLUS_AUTO"];
/// Section 8.1: "Writeback | `FUSE_WRITEBACK_CACHE` not requested" and "Not
/// requested, absence asserted | `AUTO_INVAL_DATA`, `ATOMIC_O_TRUNC`, open-less
/// flags, both `KILLPRIV` flags, PARALLEL_DIROPS, CACHE_SYMLINKS,
/// EXPLICIT_INVAL_DATA". Only the open-less flag for files is selected.
const FORBIDDEN: [&str; 9] = [
    "FUSE_WRITEBACK_CACHE",
    "FUSE_AUTO_INVAL_DATA",
    "FUSE_ATOMIC_O_TRUNC",
    "FUSE_NO_OPENDIR_SUPPORT",
    "FUSE_HANDLE_KILLPRIV",
    "FUSE_HANDLE_KILLPRIV_V2",
    "FUSE_PARALLEL_DIROPS",
    "FUSE_CACHE_SYMLINKS",
    "FUSE_EXPLICIT_INVAL_DATA",
];
/// Section 8.1, "Request window".
const WINDOW: u32 = 131_072;

fn bit(name: &str) -> u64 {
    let (_, shift) = NAMED
        .iter()
        .find(|(known, _)| *known == name)
        .unwrap_or_else(|| panic!("{name} is not a flag of the pinned library"));
    1 << shift
}
/// The names of the set bits; a bit the pinned library does not name is
/// shown by its position.
fn names(flags: u64) -> Vec<String> {
    (0..64)
        .filter(|shift| flags & (1 << shift) != 0)
        .map(|shift| {
            NAMED
                .iter()
                .find(|(_, known)| *known == shift)
                .map_or_else(|| format!("(1 << {shift})"), |(name, _)| (*name).to_owned())
        })
        .collect()
}
/// Never leaves a kernel mount behind: if the test unwinds, one lazy
/// umount(8) launched and reaped by the test detaches what is still there.
struct Mounted(String);
impl Drop for Mounted {
    fn drop(&mut self) {
        if mount_entry(&self.0).is_some() {
            let done = Process::new("umount").arg("-l").arg(&self.0).output();
            println!(
                "FP-2 GUARD lazy umount of {} by the test: {:?}",
                self.0,
                done.map(|output| output.status)
            );
        }
    }
}
/// The kernel's own row of one mount point, read with no daemon cooperation.
#[derive(Debug)]
struct Row {
    id: u64,
    device: (u32, u32),
    options: BTreeSet<String>,
    filesystem: String,
    source: String,
    super_options: BTreeSet<String>,
}
fn row(directory: &str) -> Row {
    let table = fs::read_to_string("/proc/self/mountinfo").unwrap();
    let found = table.lines().rev().find_map(|line| {
        let (before, after) = line.split_once(" - ")?;
        let fields: Vec<&str> = before.split(' ').collect();
        if fields.get(4) != Some(&directory) {
            return None;
        }
        let (major, minor) = fields.get(2)?.split_once(':')?;
        let set = |text: &str| text.split(',').map(str::to_owned).collect();
        let mut tail = after.split(' ');
        Some(Row {
            id: fields.first()?.parse().ok()?,
            device: (major.parse().ok()?, minor.parse().ok()?),
            options: set(fields.get(5)?),
            filesystem: tail.next()?.to_owned(),
            source: tail.next()?.to_owned(),
            super_options: set(tail.next()?),
        })
    });
    found.unwrap_or_else(|| panic!("no mount-table row for {directory}"))
}
fn set(options: &[String]) -> BTreeSet<String> {
    options.iter().cloned().collect()
}
/// Receive-loop threads of this process, by the name the pinned library
/// gives them (`fuser-<index>`), from the kernel's thread table.
fn loop_threads() -> usize {
    fs::read_dir("/proc/self/task")
        .unwrap()
        .filter(|task| {
            let name = fs::read_to_string(task.as_ref().unwrap().path().join("comm"));
            name.is_ok_and(|name| name.trim_end().starts_with("fuser-"))
        })
        .count()
}
/// Per-opcode frame counts out of a Debug-rendered drain receipt.
fn opcodes(receipt: &str) -> Vec<u64> {
    let key = "OpcodeWork { opcodes: [";
    let at = receipt.find(key).unwrap_or_else(|| panic!("{receipt}")) + key.len();
    let end = at + receipt[at..].find(']').unwrap();
    receipt[at..end]
        .split(", ")
        .map(|count| count.parse().unwrap())
        .collect()
}

/// FP-2, receipt half: selected flags, forbidden flags, limits, the mount
/// table, the connection's own control files and the page size.
#[test]
fn fp2_the_ready_receipt_is_exactly_the_section_8_1_profile_with_every_forbidden_flag_absent() {
    fusectl::mount();
    let rig = Rig::new("fp2-flags");
    // A Workspace that is bound and not attached, as one is inside a Mount.
    let request = BindRequest {
        branch: rig.harness.branch,
        workspace: WorkspaceId::from_authority([1; 32]).unwrap(),
    };
    let helper = (rig.store.bind(rig.harness.owner.client(), request))
        .unwrap()
        .workspace;
    assert_eq!(loop_threads(), 0, "no receive loop before the attach");
    let ready = rig.mount(2);
    let guard = Mounted(ready.directory.clone());
    let receipt = ready.receipt;
    let (offered, selected) = (receipt.offered, receipt.selected);
    println!(
        "FP-2 receipt: abi={}.{} offered={offered:#x} selected={selected:#x} max_write={} max_readahead={} max_background={} congestion_threshold={} page_size={} loops={} abort_bound={}",
        receipt.abi_major,
        receipt.abi_minor,
        receipt.max_write,
        receipt.max_readahead,
        receipt.max_background,
        receipt.congestion_threshold,
        receipt.page_size,
        receipt.loops,
        receipt.abort_bound
    );
    println!("FP-2 offered flags: {:?}", names(offered));
    println!("FP-2 selected flags: {:?}", names(selected));

    // Selected: the two required defaults, and MAX_PAGES exactly when offered.
    for name in REQUIRED {
        assert_ne!(offered & bit(name), 0, "{name} is offered by the kernel");
        assert_ne!(selected & bit(name), 0, "{name} is selected");
    }
    assert_eq!(
        selected & bit(WHEN_OFFERED),
        offered & bit(WHEN_OFFERED),
        "{WHEN_OFFERED} is selected exactly when the kernel offers it"
    );
    let required = REQUIRED.iter().fold(0, |flags, name| flags | bit(name));
    let pair = bit(PLUS[0]) | bit(PLUS[1]);
    let plus = if offered & pair == pair { pair } else { 0 };
    let expected = required | (offered & bit(WHEN_OFFERED)) | plus;
    assert_eq!(
        selected,
        expected,
        "selected is exactly {:?}, not {:?}",
        names(expected),
        names(selected)
    );
    assert_eq!(selected & !offered, 0, "nothing unoffered is selected");

    // Forbidden: each flag of section 8.1, by name.
    let mut offered_forbidden = Vec::new();
    for name in FORBIDDEN {
        assert_eq!(
            selected & bit(name),
            0,
            "{name} is forbidden by section 8.1 and is in the selected set"
        );
        if offered & bit(name) != 0 {
            offered_forbidden.push(name);
        }
    }
    println!(
        "FP-2 forbidden flags: {} asserted absent by name; offered by this kernel and not selected: {offered_forbidden:?}",
        FORBIDDEN.len()
    );
    // Every other flag the pinned library names, by name, and no unnamed bit.
    let mut known = 0;
    let mut absent = 0;
    for (name, shift) in NAMED {
        known |= 1u64 << shift;
        if REQUIRED.contains(&name) || name == WHEN_OFFERED || PLUS.contains(&name) {
            continue;
        }
        assert_eq!(
            selected & (1 << shift),
            0,
            "{name} is in the selected set and is not part of the profile"
        );
        absent += 1;
    }
    assert_eq!(
        selected & !known,
        0,
        "a selected bit the pinned library does not name: {:?}",
        names(selected & !known)
    );
    assert_eq!(absent, NAMED.len() - REQUIRED.len() - 1 - PLUS.len());
    println!(
        "FP-2 selected set: exactly {:?}; {absent} other named flags asserted absent; unnamed selected bits=0",
        names(selected)
    );

    // Limits of section 8.1.
    assert_eq!(receipt.abi_major, 7);
    assert_eq!(
        (receipt.max_write, receipt.max_readahead),
        (WINDOW, WINDOW),
        "request window"
    );
    assert_eq!(
        (receipt.max_background, receipt.congestion_threshold),
        (1, 1),
        "background"
    );

    // Page size: recorded, and the kernel's own.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    println!(
        "FP-2 page size: receipt={} sysconf(_SC_PAGESIZE)={page}",
        receipt.page_size
    );
    assert_eq!(i64::from(receipt.page_size), page);

    // The kernel's mount table: exactly the options of section 8.1, and the
    // receipt's own mount identity.
    let table = row(&ready.directory);
    println!("FP-2 mountinfo: {table:?}");
    assert_eq!(
        (table.filesystem.as_str(), table.source.as_str()),
        ("fuse", "layerfs")
    );
    assert_eq!(table.id, receipt.mount_id, "mount id");
    assert_eq!(
        table.device,
        (receipt.device_major, receipt.device_minor),
        "connection device"
    );
    assert_eq!(
        table.options,
        set(&["rw", "nosuid", "nodev", "noatime"].map(str::to_owned)),
        "per-mount options"
    );
    assert_eq!(
        table.super_options,
        set(&[
            "rw".to_owned(),
            format!("user_id={}", Uid::effective()),
            format!("group_id={}", Gid::effective()),
            "default_permissions".to_owned(),
            "allow_other".to_owned(),
            format!("max_read={}", receipt.max_readahead),
        ]),
        "connection options"
    );
    assert!(
        table.super_options.contains(&format!("max_read={WINDOW}")),
        "the kernel's own READ bound is section 8.1's window"
    );

    // The connection's own control files agree with the receipt.
    let connection = fusectl::own(&ready);
    assert!(connection.exists());
    let (background, congestion) = (
        connection.max_background(),
        connection.congestion_threshold(),
    );
    println!(
        "FP-2 fusectl: connection={} max_background={background} congestion_threshold={congestion} waiting={}",
        connection.minor,
        connection.waiting()
    );
    assert_eq!(background, u64::from(receipt.max_background));
    assert_eq!(congestion, u64::from(receipt.congestion_threshold));
    assert!(receipt.abort_bound, "the abort control was bound at Attach");

    // Loops: section 8.1's one, in the receipt, the session observer and the
    // kernel's thread table.
    let status = rig.harness.status(ready.token);
    let kernel = status.kernel.unwrap();
    assert!(kernel.mounted);
    let work = rig.harness.mount_work(ready.token);
    let threads = loop_threads();
    println!(
        "FP-2 loops: declared receive workers; receipt.loops={} status(loops_configured={} loops_entered={}) receive-loop threads in /proc/self/task={threads}",
        receipt.loops, work.loops_configured, work.loops_entered
    );
    assert_eq!(
        (work.loops_configured, work.loops_entered),
        (receipt.loops, receipt.loops),
        "{work:?}"
    );
    assert_eq!(threads, usize::from(receipt.loops), "thread count");
    assert_eq!(
        usize::from(receipt.loops),
        layerfs_fuse::RECEIVE_SLOTS,
        "the mount's declared receive workers"
    );
    // Reported, not judged. The pinned library hides FUSE_INIT_EXT from the
    // offered set it shows the filesystem (`KernelConfig::capabilities`) and
    // always adds it to its INIT reply when the kernel sent it
    // (`ll/request.rs`, `Init::reply`). An offered bit above 31 can only
    // have come from the extended field, so it shows the kernel sent it.
    println!(
        "FP-2 NOTE receipt.selected is computed by the product (mount/profile.rs), not read back from the INIT reply. FUSE_INIT_EXT: in receipt.offered={} in receipt.selected={} extended offered bits present={} (the kernel sent it and the library's reply carries it; neither receipt set lists it)",
        offered & bit("FUSE_INIT_EXT") != 0,
        selected & bit("FUSE_INIT_EXT") != 0,
        offered >> 32 != 0
    );

    rig.unmount(&ready);
    drop(guard);
    // Joined by the drain; its row leaves the thread table a moment later.
    until("the receive loop left the thread table", || {
        loop_threads() == 0
    });
    helper.close().unwrap();
    drop(helper);
    rig.finish();
}

/// FP-2, kernel half of the profile. The kernel changes what
/// it sends when one of them is in effect, so the connection's own opcode
/// counts are an observation that does not rest on the receipt:
///
/// - READDIRPLUS: a listing whose entries are then stat-ed is served by
///   an initial READDIRPLUS if the kernel supports AUTO, else plain READDIR.
/// - CACHE_SYMLINKS: two `readlink` calls of one symlink are two READLINK
///   frames; a cached target would have made one.
/// - ATOMIC_O_TRUNC: `open(O_TRUNC)` of a file with bytes sends one size-0
///   SETATTR.
/// - WRITEBACK_CACHE: five `write` calls of one byte each are five WRITE
///   frames, each before its call returned; a writeback cache would have
///   kept them for one later frame.
#[test]
fn fp2_the_kernel_sends_the_requests_of_the_selected_profile() {
    let rig = Rig::new("fp2-behaviour");
    let helper = rig.harness.mount(1).token;
    let ready = rig.mount(2);
    let guard = Mounted(ready.directory.clone());
    let mount = root(&ready);

    let mut listed = BTreeSet::new();
    for entry in fs::read_dir(mount.join("node_modules/pkg")).unwrap() {
        let entry = entry.unwrap();
        let metadata = fs::symlink_metadata(entry.path()).unwrap();
        assert_eq!(entry.ino(), metadata.ino(), "entry-only PLUS keeps d_ino");
        listed.insert((entry.file_name().into_string().unwrap(), metadata.ino()));
    }
    let listing: Vec<&str> = listed.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(listing, ["index.js", "lib", "package.json"]);

    let link = mount.join("dangling");
    let targets = [fs::read_link(&link).unwrap(), fs::read_link(&link).unwrap()];
    assert_eq!(targets[0].to_str(), Some("missing/target"));
    assert_eq!(targets[0], targets[1]);

    let path = mount.join("docs/guide.md");
    assert_eq!(fs::metadata(&path).unwrap().len(), 5_000);
    let mut file = OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&path)
        .unwrap();
    assert_eq!(file.metadata().unwrap().len(), 0, "truncated at open");
    for _ in 0..5 {
        assert_eq!(file.write(b"x").unwrap(), 1);
    }
    drop(file);
    assert_eq!(fs::read(&path).unwrap(), b"xxxxx");

    let work = rig.harness.mount_work(ready.token);
    assert_eq!(work.terminal, 0);
    let receipt = rig.unmount(&ready);
    let counts = opcodes(&receipt);
    let count = |opcode: Opcode| counts[opcode as usize];
    println!(
        "FP-2 kernel behaviour: readdir={} readdirplus={} readlink={} open={} setattr={} write={} flush={} selected={:?}",
        count(Opcode::Readdir),
        count(Opcode::Readdirplus),
        count(Opcode::Readlink),
        count(Opcode::Open),
        count(Opcode::Setattr),
        count(Opcode::Write),
        count(Opcode::Flush),
        names(ready.receipt.selected)
    );
    assert_eq!(count(Opcode::Open), 1, "one answer for all: {receipt}");
    if ready.receipt.selected & bit(PLUS[0]) != 0 {
        assert!(count(Opcode::Readdirplus) >= 1, "{receipt}");
    } else {
        assert!(count(Opcode::Readdir) >= 1, "{receipt}");
        assert_eq!(count(Opcode::Readdirplus), 0, "{receipt}");
    }
    assert_eq!(
        count(Opcode::Readlink),
        2,
        "CACHE_SYMLINKS is not in effect: {receipt}"
    );
    assert_eq!(
        count(Opcode::Setattr),
        1,
        "ATOMIC_O_TRUNC is not in effect: {receipt}"
    );
    assert_eq!(
        count(Opcode::Write),
        5,
        "WRITEBACK_CACHE is not in effect: {receipt}"
    );
    drop(guard);
    let closed = rig.harness.release(helper).unwrap();
    assert!(matches!(
        closed.reply,
        Reply::ForceUnmounted(ref done) if done.token == helper && done.commit == layerfs_protocol::daemon::CommitKnowledge::Absent
    ));
    drop(closed);
    rig.finish();
}

/// One field of the Debug-rendered request accounting in a drain receipt.
fn field(receipt: &str, name: &str) -> u64 {
    let key = format!("{name}: ");
    let at = receipt.find(&key).unwrap_or_else(|| panic!("{receipt}")) + key.len();
    let digits: String = receipt[at..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().unwrap()
}

/// FP-2, request maxima: one megabyte handed to the kernel in one write and
/// asked back in one direct read reaches the daemon in frames of at most the
/// negotiated 131072 bytes, by the request service's own accounting.
#[test]
fn fp2_the_largest_read_and_write_frames_stay_within_the_negotiated_131072() {
    const LIMIT: u64 = 131_072;
    const LENGTH: usize = 1 << 20;
    let rig = Rig::new("fp2-maxima");
    let helper = rig.harness.mount(1).token;
    let ready = rig.mount(2);
    let guard = Mounted(ready.directory.clone());
    let mount = root(&ready);
    assert_eq!(u64::from(ready.receipt.max_write), LIMIT);
    assert_eq!(u64::from(ready.receipt.max_readahead), LIMIT);

    let bytes: Vec<u8> = (0..LENGTH).map(|index| (index % 251) as u8).collect();
    let path = mount.join("fp2-maxima.bin");
    let mut file = fs::File::create(&path).unwrap();
    // One call with the whole megabyte; the kernel does the splitting.
    assert_eq!(file.write(&bytes).unwrap(), LENGTH);
    drop(file);
    // A direct read asks the daemon, not the page cache the write filled.
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECT)
        .open(&path)
        .unwrap();
    let mut back = vec![0_u8; LENGTH];
    assert_eq!(file.read(&mut back).unwrap(), LENGTH);
    drop(file);
    assert!(back == bytes, "the megabyte read back differs");

    let receipt = rig.unmount(&ready);
    let counts = opcodes(&receipt);
    let count = |opcode: Opcode| counts[opcode as usize];
    let (read, write) = (
        field(&receipt, "largest_read"),
        field(&receipt, "largest_write"),
    );
    println!(
        "FP-2 request maxima: largest_read={read} largest_write={write} limit={LIMIT} read_frames={} write_frames={} bytes={LENGTH}",
        count(Opcode::Read),
        count(Opcode::Write),
    );
    assert!(read > 0 && read <= LIMIT, "largest READ {read}: {receipt}");
    assert!(
        write > 0 && write <= LIMIT,
        "largest WRITE {write}: {receipt}"
    );
    // Frames of at most the limit need at least this many for a megabyte.
    assert!(count(Opcode::Read) >= LENGTH as u64 / LIMIT, "{receipt}");
    assert!(count(Opcode::Write) >= LENGTH as u64 / LIMIT, "{receipt}");
    drop(guard);
    let closed = rig.harness.release(helper).unwrap();
    assert!(matches!(
        closed.reply,
        Reply::ForceUnmounted(ref done) if done.token == helper && done.commit == layerfs_protocol::daemon::CommitKnowledge::Absent
    ));
    drop(closed);
    rig.finish();
}

/// The name-only form preserves d_ino and asks for a lookup at stat. File
/// reads then make the next small listing carry those lookups, once.
#[test]
fn auto_plus_distinguishes_walks_from_file_reads() {
    let rig = Rig::built("auto-plus", |root| {
        fs::create_dir_all(root.join("walk/child")).unwrap();
        fs::write(root.join("walk/file"), b"file").unwrap();
        fs::create_dir_all(root.join("dirty/child")).unwrap();
        for dir in ["first", "single", "other", "second", "third"] {
            fs::create_dir(root.join(dir)).unwrap();
            for i in 0..8 {
                fs::write(root.join(dir).join(i.to_string()), b"data").unwrap();
            }
        }
    });
    let ready = rig.mount(1);
    let guard = Mounted(ready.directory.clone());
    let mount = root(&ready);
    let lookups = || {
        rig.harness
            .service
            .observed_kernel(ready.token)
            .unwrap()
            .unwrap()
            .facts()
            .opcodes
            .count(Opcode::Lookup)
    };
    let inspect = |dir: &str| {
        let entries = fs::read_dir(mount.join(dir))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(entries.len(), 8);
        let before = lookups();
        for entry in entries {
            let stat = fs::metadata(entry.path()).unwrap();
            assert_eq!(entry.ino(), stat.ino());
            assert_eq!(stat.len(), 4);
        }
        lookups() - before
    };
    assert_eq!(inspect("first"), 8);
    for _ in 0..2 {
        assert_eq!(fs::read(mount.join("first/0")).unwrap(), b"data");
    }
    assert_eq!(inspect("single"), 8);

    // A different FUSE caller cannot inherit demand, even on the same mount.
    for i in 1..3 {
        assert_eq!(fs::read(mount.join(format!("first/{i}"))).unwrap(), b"data");
    }
    let other = mount.join("other");
    let listed = std::thread::spawn(move || fs::read_dir(other).unwrap().count());
    assert_eq!(listed.join().unwrap(), 8);
    let before = lookups();
    for i in 0..8 {
        assert_eq!(
            fs::metadata(mount.join(format!("other/{i}")))
                .unwrap()
                .len(),
            4
        );
    }
    assert_eq!(lookups() - before, 8);
    for i in 3..5 {
        assert_eq!(fs::read(mount.join(format!("first/{i}"))).unwrap(), b"data");
    }
    let enabled = ready.receipt.selected & bit(PLUS[0]) != 0;
    assert_eq!(inspect("second"), if enabled { 0 } else { 8 });
    assert_eq!(inspect("third"), 8);

    // A walk can reuse the directory inode it decoded for d_type.
    // Listing the regular file beside it must not acquire a lookup.
    let walk = mount.join("walk");
    assert_eq!(fs::read_dir(&walk).unwrap().count(), 2);
    let before = lookups();
    assert!(fs::metadata(walk.join("child")).unwrap().is_dir());
    assert_eq!(lookups() - before, u64::from(!enabled));
    let before = lookups();
    assert_eq!(fs::metadata(walk.join("file")).unwrap().len(), 4);
    assert_eq!(lookups() - before, 1);

    fs::create_dir(mount.join("local")).unwrap();
    let dirty = mount.join("dirty");
    assert_eq!(fs::read_dir(&dirty).unwrap().count(), 1);
    let before = lookups();
    assert!(fs::metadata(dirty.join("child")).unwrap().is_dir());
    assert_eq!(lookups() - before, 1);
    let changed = mount.join("second/0");
    fs::write(&changed, b"now longer").unwrap();
    assert_eq!(fs::metadata(&changed).unwrap().len(), 10);
    assert_eq!(fs::read(&changed).unwrap(), b"now longer");
    assert_eq!(rig.harness.mount_work(ready.token).terminal, 0);
    rig.unmount(&ready);
    drop(guard);
    rig.finish();
}
