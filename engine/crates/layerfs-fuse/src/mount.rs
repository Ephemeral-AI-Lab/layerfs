//! Linux mount profile, first-party mount controls and negotiation facts.
//!
//! First-party device, direct mount, one plain detach and one abort write;
//! or, for an ordinary user (host mode), one `fusermount3` mount and one
//! plain `fusermount3 -u` ([`Mounting::User`]). Never a lazy path. Also the
//! one control-filesystem mount a daemon makes when its container has none.
use fuser::{InitFlags, KernelConfig, Version};
use nix::{
    errno::Errno,
    mount::{mount, umount2, MntFlags, MsFlags},
    unistd::{sysconf, write, SysconfVar},
};
use std::{
    ffi::OsStr,
    fs::{DirBuilder, File, OpenOptions},
    io::{self, BufRead, BufReader},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{ffi::OsStrExt, fs::DirBuilderExt},
    },
    path::{Path, PathBuf},
    time::Duration,
};

const DEVICE: &str = "/dev/fuse";
const MOUNT_TABLE: &str = "/proc/self/mountinfo";
/// The kernel's shared FUSE control tree, where a host mounts it.
pub const CONTROL: &str = "/sys/fs/fuse/connections";
const CONTROL_TYPE: &str = "fusectl";
/// The type and source this product mounts with, and the only mount-table row
/// whose connection it will ever bind an abort control for.
const FILESYSTEM: &str = "fuse";
const SOURCE: &str = "layerfs";

/// The original result of the one abort write. Only `Written` says the
/// kernel accepted the byte; it is not loop-exit or detach evidence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AbortWrite {
    Written,
    /// The call returned without error and without the one byte.
    Short(usize),
    Failed(Errno),
}

/// The kernel's own record of this mount; nothing here is inferred from the
/// requested options or from an image/deployment identity.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MountEntry {
    pub id: u64,
    /// Anonymous device major/minor; the minor names the control connection.
    pub device: (u32, u32),
    pub options: String,
    pub filesystem: String,
    pub source: String,
    pub super_options: String,
}

/// Who makes and removes a connection's kernel mount.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum Mounting {
    /// The daemon (root in a Sandbox) opens `/dev/fuse` and calls mount(2)
    /// with `allow_other`; commands run as another identity. Detach is
    /// `umount2`.
    #[default]
    Direct,
    /// The daemon is an ordinary user and its commands share its identity:
    /// setuid `fusermount3` mounts without `allow_other` (unless the mount
    /// asks for it, #1207) and hands the device back; detach is
    /// `fusermount3 -u`.
    User,
}

/// One create attempt; an existing directory is never adopted as a mount home.
pub(crate) fn create_directory(target: &Path) -> io::Result<()> {
    DirBuilder::new().mode(0o755).create(target)
}
pub(crate) fn open_device() -> io::Result<OwnedFd> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(DEVICE)
        .map(OwnedFd::from)
}
/// The daemon is the mount owner; ordinary commands enter through allow_other
/// under kernel permission checks, so they cannot abort this connection.
pub(crate) fn attach(device: &OwnedFd, target: &Path, uid: u32, gid: u32) -> Result<(), Errno> {
    let data = format!(
        "fd={},rootmode=40000,user_id={uid},group_id={gid},allow_other,default_permissions,max_read={}",
        device.as_raw_fd(),
        layerfs_overlay::READ_WINDOW
    );
    mount(
        Some(SOURCE),
        target,
        Some(FILESYSTEM),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOATIME,
        Some(data.as_str()),
    )
}
/// The helper's mount for [`Mounting::User`]: the same profile as
/// [`attach`] without `allow_other`, so only the daemon's own identity (the
/// commands') reaches it; the helper adds `nosuid`, `nodev`, `user_id` and
/// `group_id`. The source stays `layerfs` and the type `fuse`, so the abort
/// control binds as for a direct mount. With `allow_other` (opt-in, #1207)
/// other identities enter too, under the same kernel permission checks:
/// WSL's `\\wsl.localhost` server among them, which runs as root. The
/// helper refuses it unless `/etc/fuse.conf` holds `user_allow_other`.
pub(crate) fn attach_user(
    target: &Path,
    allow_other: bool,
) -> Result<OwnedFd, crate::fusermount::Refused> {
    let shared = if allow_other { "allow_other," } else { "" };
    let options = format!(
        "nosuid,nodev,noatime,{shared}default_permissions,fsname={SOURCE},max_read={}",
        layerfs_overlay::READ_WINDOW
    );
    crate::fusermount::mount(target, &options)
}
/// Exactly one plain attempt. EBUSY is the kernel's reversible answer; no
/// MNT_DETACH, MNT_FORCE or second call follows any outcome.
pub(crate) fn detach(mounting: Mounting, target: &Path) -> Result<(), Errno> {
    match mounting {
        Mounting::Direct => umount2(target, MntFlags::empty()),
        Mounting::User => crate::fusermount::unmount(target),
    }
}
/// Reads the topmost entry mounted at exactly this path. It issues no request
/// to the filesystem being described.
pub(crate) fn mount_entry(target: &Path) -> io::Result<MountEntry> {
    let mut found = None;
    for line in BufReader::new(File::open(MOUNT_TABLE)?).split(b'\n') {
        let line = line?;
        if let Some(entry) = parse(&line, target) {
            found = Some(entry);
        }
    }
    found.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "kernel mount table entry"))
}
/// Bound to this exact connection at attach. Absence is reported, and forced
/// teardown later refuses before effects rather than reopening a guessed path.
/// The control tree lists every connection of the kernel, so only this
/// product's own row names one: an anonymous device (major 0, whose minor is
/// the connection number) of type `fuse` with this product's source. Any
/// other row binds nothing and opens nothing.
pub(crate) fn abort_control(entry: &MountEntry, control: &Path) -> io::Result<Option<File>> {
    if !ours(entry) {
        return Ok(None);
    }
    let path = control.join(entry.device.1.to_string()).join("abort");
    match OpenOptions::new().write(true).open(path) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}
/// A row of this product's own mount: an anonymous device of type `fuse`
/// with this product's source.
pub(crate) fn ours(entry: &MountEntry) -> bool {
    entry.device.0 == 0 && entry.filesystem == FILESYSTEM && entry.source == SOURCE
}
/// The control tree this process binds its own abort controls from. The
/// shared tree is used when the control filesystem is mounted there.
/// Otherwise, as in a container, which mounts none, one mount of it is made
/// at `private`, a new directory inside one only this process can reach:
/// the tree lists every connection of the kernel, other containers'
/// included. A `private` that already holds it is used as it is; an
/// existing directory without it is never adopted. A refused mount (a user
/// namespace refuses it, though not FUSE mounts) removes the directory this
/// call made and returns the mount's own error.
pub fn control_root(private: &Path) -> io::Result<PathBuf> {
    for root in [Path::new(CONTROL), private] {
        if mount_entry(root).is_ok_and(|entry| entry.filesystem == CONTROL_TYPE) {
            return Ok(root.to_owned());
        }
    }
    DirBuilder::new().mode(0o700).create(private)?;
    let flags = MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC;
    let source = Some(CONTROL_TYPE);
    if let Err(errno) = mount(source, private, source, flags, None::<&str>) {
        let _ = std::fs::remove_dir(private);
        return Err(errno.into());
    }
    Ok(private.to_owned())
}
/// Exactly one `write(2)` of one byte on the bound control: no second call
/// after a short count, an interruption or any other error.
pub(crate) fn abort(control: &File) -> AbortWrite {
    match write(control, b"1") {
        Ok(1) => AbortWrite::Written,
        Ok(count) => AbortWrite::Short(count),
        Err(errno) => AbortWrite::Failed(errno),
    }
}
fn parse(line: &[u8], target: &Path) -> Option<MountEntry> {
    let text = |field: &[u8]| String::from_utf8(field.to_vec()).ok();
    let mut fields = line.split(|byte| *byte == b' ');
    let id = text(fields.next()?)?.parse().ok()?;
    fields.next()?;
    let device = text(fields.next()?)?;
    let (major, minor) = device.split_once(':')?;
    fields.next()?;
    if Path::new(OsStr::from_bytes(&unescape(fields.next()?))) != target {
        return None;
    }
    let options = text(fields.next()?)?;
    // Optional propagation fields end at the single dash separator.
    fields.find(|field| *field == b"-")?;
    Some(MountEntry {
        id,
        device: (major.parse().ok()?, minor.parse().ok()?),
        options,
        filesystem: text(fields.next()?)?,
        source: text(&unescape(fields.next()?))?,
        super_options: text(fields.next()?)?,
    })
}
/// The table writes space, tab, newline and backslash as three octal digits.
fn unescape(field: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(field.len());
    let mut index = 0;
    while index < field.len() {
        let digits = field.get(index + 1..index + 4);
        match digits {
            Some(digits)
                if field[index] == b'\\' && digits.iter().all(|d| (b'0'..=b'7').contains(d)) =>
            {
                let value = digits
                    .iter()
                    .fold(0u32, |sum, digit| sum * 8 + u32::from(digit - b'0'));
                out.push(value as u8);
                index += 4;
            }
            _ => {
                out.push(field[index]);
                index += 1;
            }
        }
    }
    out
}

/// Exact selected S8 profile over the pinned library's immutable defaults.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Negotiation {
    pub abi: Version,
    pub offered: InitFlags,
    /// Derived from pinned fuser0.18.0 default_init_flags; offered flags are
    /// never reported as selected. The adapter adds one optional capability,
    /// `FUSE_WRITEBACK_CACHE`, and only for a mount that asks for it.
    pub selected: InitFlags,
    pub max_write: u32,
    pub max_readahead: u32,
    pub max_background: u16,
    pub congestion_threshold: u16,
    pub page_size: u32,
    /// `FUSE_PASSTHROUGH` was selected: opens may name a backing file.
    pub passthrough: bool,
}
impl Negotiation {
    /// Plain protocol version for receipts that carry no adapter type.
    pub const fn abi_version(&self) -> (u32, u32) {
        (self.abi.0, self.abi.1)
    }
    pub const fn offered_bits(&self) -> u64 {
        self.offered.bits()
    }
    pub const fn selected_bits(&self) -> u64 {
        self.selected.bits()
    }
}
/// Background requests (and the congestion threshold) a writeback mount
/// lets the kernel queue. Write-out WRITEs are background requests; the
/// default profile keeps 1/1. 4 was chosen over 1 by one exploratory
/// sample per value: 2 writers and 2 cold readers finished in 398 ms instead
/// of 642 ms, with every writeback test area passing at 4.
pub const WRITEBACK_BACKGROUND: u16 = 4;
/// The handshake failure of a writeback mount whose kernel does not offer
/// `FUSE_WRITEBACK_CACHE`; see [`writeback_absent`].
pub const WRITEBACK_ABSENT: &str = "kernel writeback cache not offered";
/// True for the handshake failure [`WRITEBACK_ABSENT`] names.
pub fn writeback_absent(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::Unsupported && error.to_string() == WRITEBACK_ABSENT
}
/// Read passthrough (`FUSE_PASSTHROUGH`, bit 37) is asked for only by a
/// mount that wants it, never with the writeback cache (Linux 6.12 enables
/// neither of the pair then), and only when the kernel offers it. Its
/// `max_stack_depth` is 1: backing files must be on a filesystem that is not
/// stacked (the Sandbox disk is ext4). Not offered is no failure: the mount
/// serves every open as before.
pub(crate) fn negotiate(
    config: &mut KernelConfig,
    writeback: bool,
    passthrough: bool,
) -> io::Result<Negotiation> {
    let offered = config.capabilities();
    let defaults = InitFlags::FUSE_ASYNC_READ | InitFlags::FUSE_BIG_WRITES;
    if !offered.contains(defaults) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "required kernel capability absent",
        ));
    }
    let mut selected = defaults | (offered & InitFlags::FUSE_MAX_PAGES);
    let background = if writeback {
        config
            .add_capabilities(InitFlags::FUSE_WRITEBACK_CACHE)
            .map_err(|_| io::Error::new(io::ErrorKind::Unsupported, WRITEBACK_ABSENT))?;
        selected |= InitFlags::FUSE_WRITEBACK_CACHE;
        WRITEBACK_BACKGROUND
    } else {
        1
    };
    // The stack depth is set first: the flag is never asked for without it.
    // A depth the kernel ignores without the flag is reset when the flag is
    // not offered. With passthrough the FUSE superblock's `s_stack_depth`
    // is 1, so overlayfs stacked twice on the mount fails (the kernel's
    // stack limit is 2). The copies directory must be on a filesystem that
    // is not stacked itself: else `FUSE_DEV_IOC_BACKING_OPEN` fails ELOOP,
    // the mount's `refused` is set, and that mount asks for no further
    // backing (its opens are served as before).
    let passthrough = passthrough
        && !writeback
        && config.set_max_stack_depth(1).is_ok()
        && match config.add_capabilities(InitFlags::FUSE_PASSTHROUGH) {
            Ok(()) => true,
            Err(_) => {
                let _ = config.set_max_stack_depth(0);
                false
            }
        };
    if passthrough {
        selected |= InitFlags::FUSE_PASSTHROUGH;
    }
    let refused = |_| io::Error::new(io::ErrorKind::Unsupported, "kernel profile limit refused");
    // A WRITE carries up to one engine write window (256 KiB), so a 256 KiB
    // `write(2)` at a page-aligned offset is one request and one job, not
    // two. The library derives `max_pages` from the larger of the two
    // limits (64 pages of 4 KiB). Read-ahead stays one read window.
    let (write, window) = (
        layerfs_overlay::WRITE_WINDOW as u32,
        layerfs_overlay::READ_WINDOW as u32,
    );
    config.set_max_write(write).map_err(refused)?;
    config.set_max_readahead(window).map_err(refused)?;
    config
        .set_max_background(background)
        .map_err(|_| refused(0))?;
    config
        .set_congestion_threshold(background)
        .map_err(|_| refused(0))?;
    config
        .set_time_granularity(Duration::from_nanos(1))
        .map_err(|_| refused(0))?;
    let page_size = sysconf(SysconfVar::PAGE_SIZE)
        .map_err(io::Error::from)?
        .and_then(|size| u32::try_from(size).ok())
        .filter(|size| *size != 0)
        .ok_or_else(|| io::Error::other("kernel page size unavailable"))?;
    Ok(Negotiation {
        abi: config.kernel_abi(),
        offered,
        selected,
        max_write: write,
        max_readahead: window,
        max_background: background,
        congestion_threshold: background,
        page_size,
        passthrough,
    })
}
