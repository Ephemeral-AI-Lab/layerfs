//! Linux mount profile, first-party mount controls and negotiation facts.
//!
//! Covers direct mount, plain/lazy detach, `fusermount3`, `/proc/self/mountinfo`
//! verification, and `fusectl` abort controls.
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

impl MountEntry {
    /// A bind can share the device and source but has its own kernel id.
    /// Options may change without replacing the mount.
    pub fn same_mount(&self, current: &Self) -> bool {
        self.id == current.id
            && self.device == current.device
            && self.filesystem == current.filesystem
            && self.source == current.source
    }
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

/// The open directory retained underneath a session's own mount.
#[derive(Debug)]
pub struct MountDirectory(File);

impl MountDirectory {
    /// Keep the directory object alive across attach and detach.
    pub fn open(path: &Path) -> io::Result<Self> {
        File::open(path).map(Self)
    }

    /// After detach, refuse a path that no longer names the held inode.
    pub fn remove(&self, path: &Path) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let original = self.0.metadata()?;
        let current = std::fs::symlink_metadata(path)?;
        if (original.dev(), original.ino()) != (current.dev(), current.ino()) {
            return Err(io::Error::from_raw_os_error(Errno::ESTALE as i32));
        }
        std::fs::remove_dir(path)
    }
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
/// Exactly one lazy detach attempt for forced teardown: `umount2(MNT_DETACH)`
/// for direct mounts and bounded `fusermount3 -uz` for user mounts. Single
/// attempt; never retried.
pub(crate) fn detach_lazy(mounting: Mounting, target: &Path) -> Result<(), Errno> {
    match mounting {
        Mounting::Direct => umount2(target, MntFlags::MNT_DETACH),
        Mounting::User => crate::fusermount::unmount_lazy(target),
    }
}
/// A same-device bind is a mount point too. Only a completed table
/// read can establish that the canonical target has no mount.
pub fn is_mount_point(path: &Path) -> io::Result<bool> {
    mounted_at(path).map(|entry| entry.is_some())
}
/// Only a successful scan can establish that no mount is present. In
/// particular ENOENT opening procfs does not establish a detached mount.
pub fn mounted_at(target: &Path) -> io::Result<Option<MountEntry>> {
    scan_table(Path::new(MOUNT_TABLE), target, None).map(|(entry, _)| entry)
}

/// Read the unique mount at this path. Stacked rows are ambiguous.
/// This issues no request to the filesystem being described.
pub(crate) fn mount_entry(target: &Path) -> io::Result<MountEntry> {
    entries(target, None).map(|(entry, _)| entry)
}

/// Bind the control from the same table read that identified our mount.
/// An unavailable control must not lose the mount needed to unwind Attach.
pub(crate) fn entries(
    target: &Path,
    control: Option<&Path>,
) -> io::Result<(MountEntry, ControlRow)> {
    let (found, root) = scan_table(Path::new(MOUNT_TABLE), target, control)?;
    let entry =
        found.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "kernel mount table entry"))?;
    Ok((entry, root))
}

type ControlRow = io::Result<Option<MountEntry>>;

/// Read a Linux mountinfo table once for a target and its optional
/// control mount. A missing table is an error, a missing target is None,
/// and a control error leaves the target available to unwind attach.
pub fn scan_table(
    table: &Path,
    target: &Path,
    control: Option<&Path>,
) -> io::Result<(Option<MountEntry>, ControlRow)> {
    let mut found = None;
    let mut root = Ok(None);
    let mut table = BufReader::new(File::open(table)?);
    let mut line = Vec::new();
    loop {
        line.clear();
        if table.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        let row = line.strip_suffix(b"\n").unwrap_or(&line);
        let raw = row
            .split(|byte| *byte == b' ')
            .nth(4)
            .ok_or_else(invalid_row)?;
        let decoded;
        let path = if raw.contains(&b'\\') {
            decoded = unescape(raw);
            decoded.as_slice()
        } else {
            raw
        };
        let path = Path::new(OsStr::from_bytes(path));
        if path == target {
            if found.replace(parse(row).ok_or_else(invalid_row)?).is_some() {
                return Err(io::Error::other("multiple mounts at the same path"));
            }
        } else if Some(path) == control {
            root = match root {
                Ok(None) => parse(row).map(Some).ok_or_else(invalid_row),
                _ => Err(io::Error::other("multiple mounts at the same path")),
            };
        }
    }
    Ok((found, root))
}

/// Keep the kernel mount ID allocated through handshake, without asking
/// the FUSE server for attributes. If fdinfo is restricted or only one
/// descriptor is free, use the full mount-table identity instead.
pub(crate) enum Identity {
    Pinned(File, u64),
    Recorded(MountEntry),
}

impl Identity {
    pub(crate) fn capture(path: &Path, private: bool) -> io::Result<Self> {
        // Only a freshly created, daemon-owned direct mount can skip
        // checking for a stack before handing the device to the runner.
        if private {
            if let Ok((file, id)) = pin(path) {
                return Ok(Self::Pinned(file, id));
            }
        }
        let entry = mount_entry(path)?;
        if !ours(&entry) {
            return Err(io::Error::other(
                "unexpected filesystem or source at mount point",
            ));
        }
        Ok(Self::Recorded(entry))
    }

    pub(crate) fn matches(self, current: &MountEntry) -> bool {
        ours(current)
            && match self {
                Self::Pinned(_file, id) => current.id == id,
                Self::Recorded(row) => row.same_mount(current),
            }
    }
}

fn pin(path: &Path) -> io::Result<(File, u64)> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(path)?;
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))?;
    let id = info
        .lines()
        .find_map(|line| line.strip_prefix("mnt_id:")?.trim().parse().ok())
        .ok_or_else(|| io::Error::other("missing mount ID"))?;
    Ok((file, id))
}
/// A daemon mount requires the connection's own control. A standalone
/// session can still detach with no abort control.
/// The control tree lists every connection of the kernel, so only this
/// product's own row names one: an anonymous device (major 0, whose minor is
/// the connection number) of type `fuse` with this product's source. Any
/// other row binds nothing and opens nothing.
pub(crate) fn abort_control(
    entry: &MountEntry,
    control: &Path,
    root: io::Result<Option<MountEntry>>,
) -> io::Result<Option<File>> {
    if !ours(entry) || root?.is_none_or(|row| row.filesystem != CONTROL_TYPE) {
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
fn invalid_row() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid kernel mount table row")
}

fn parse(line: &[u8]) -> Option<MountEntry> {
    let text = |field: &[u8]| String::from_utf8(field.to_vec()).ok();
    let mut fields = line.split(|byte| *byte == b' ');
    let id = fields.next()?;
    fields.next()?;
    let device = fields.next()?;
    fields.nth(1)?;
    let id = std::str::from_utf8(id).ok()?.parse().ok()?;
    let (major, minor) = std::str::from_utf8(device).ok()?.split_once(':')?;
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
pub(crate) fn negotiate(config: &mut KernelConfig, writeback: bool) -> io::Result<Negotiation> {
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
    let refused = |_| io::Error::new(io::ErrorKind::Unsupported, "kernel profile limit refused");
    let window = layerfs_overlay::READ_WINDOW as u32;
    config.set_max_write(window).map_err(refused)?;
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
        max_write: window,
        max_readahead: window,
        max_background: background,
        congestion_threshold: background,
        page_size,
    })
}
