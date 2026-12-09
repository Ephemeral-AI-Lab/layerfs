//! Additive Hello fields within the existing Call/Answer control format.
use crate::{
    provision::install::ControlError,
    wire::{Reader, Writer},
};
pub(crate) fn put_request(out: &mut Writer, request: &HelloRequest) -> Result<(), ControlError> {
    if request.expected_instance == Some([0; 32]) {
        return Err(ControlError("daemon incarnation"));
    }
    out.byte(u8::from(request.expected_instance.is_some()))?;
    if let Some(instance) = request.expected_instance {
        out.put(&instance)?;
    }
    out.byte(u8::from(request.wait_for_store))
}
pub(crate) fn request(input: &mut Reader<'_>) -> Result<HelloRequest, ControlError> {
    let expected_instance = if boolean(input.byte()?)? {
        Some(input.array()?)
    } else {
        None
    };
    if expected_instance == Some([0; 32]) {
        return Err(ControlError("daemon incarnation"));
    }
    Ok(HelloRequest {
        expected_instance,
        wait_for_store: boolean(input.byte()?)?,
    })
}
pub(crate) fn put_status(out: &mut Writer, status: &DaemonStatus) -> Result<(), ControlError> {
    check(status)?;
    out.put(&status.instance)?;
    out.byte(status.phase as u8)?;
    out.blob(status.overlay_sqlite.as_deref().unwrap_or("").as_bytes())?;
    out.blob(status.store_sqlite.as_deref().unwrap_or("").as_bytes())?;
    // D11's trailing byte: an older decoder ends before it (see `status`).
    out.byte(status.store_session as u8)?;
    // The build it names (one-root §3.4), after D11's byte: a decoder of
    // an earlier build refuses the answer as trailing bytes (it reads as
    // an unreadable answer of another build), and this decoder reads an
    // answer that ends before it as naming none.
    match &status.build {
        Some(build) => out.blob(build.to_text().as_bytes()),
        None => Ok(()),
    }
}
pub(crate) fn status(input: &mut Reader<'_>) -> Result<DaemonStatus, ControlError> {
    let instance = input.array()?;
    let phase = match input.byte()? {
        1 => DaemonPhase::InstallPending,
        2 => DaemonPhase::Installing,
        3 => DaemonPhase::Retained,
        4 => DaemonPhase::ControlReady,
        _ => return Err(ControlError("daemon phase")),
    };
    let overlay = input.text(64)?;
    let store = input.text(64)?;
    // An older daemon's answer ends here: its Store session is not said.
    let store_session = if input.at_end() {
        StoreSession::Unknown
    } else {
        match input.byte()? {
            0 => StoreSession::Unknown,
            1 => StoreSession::NotOpen,
            2 => StoreSession::Open,
            3 => StoreSession::Quarantined,
            4 => StoreSession::Uncertain,
            5 => StoreSession::Stale,
            _ => return Err(ControlError("daemon store session")),
        }
    };
    // An answer of a build before the field ends here: it names no build.
    let build = if input.at_end() {
        None
    } else {
        Some(DaemonBuild::parse(&input.text(DaemonBuild::MAX)?)?)
    };
    let value = DaemonStatus {
        instance,
        phase,
        overlay_sqlite: (!overlay.is_empty()).then_some(overlay),
        store_sqlite: (!store.is_empty()).then_some(store),
        store_session,
        build,
    };
    check(&value)?;
    Ok(value)
}
fn check(status: &DaemonStatus) -> Result<(), ControlError> {
    if status.instance == [0; 32]
        || [
            status.overlay_sqlite.as_deref(),
            status.store_sqlite.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(|v| v.is_empty() || v.len() > 64 || !v.bytes().all(|b| b.is_ascii_graphic()))
    {
        return Err(ControlError("daemon observation facts"));
    }
    if let Some(build) = &status.build {
        let text = build.to_text();
        if text.len() > DaemonBuild::MAX || DaemonBuild::parse(&text).as_ref() != Ok(build) {
            return Err(ControlError("daemon build"));
        }
    }
    if status.phase == DaemonPhase::ControlReady
        && (status.overlay_sqlite.is_none() || status.store_sqlite.is_none())
    {
        return Err(ControlError("daemon readiness facts"));
    }
    Ok(())
}
fn boolean(value: u8) -> Result<bool, ControlError> {
    match value {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(ControlError("daemon boolean")),
    }
}

// Authenticated daemon startup observation, separate from kernel Workspace Ready.
/// Maintained application phase; observing it never settles an earlier unknown.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum DaemonPhase {
    /// Overlay/listener exist; no installed Store or control Service is claimed.
    InstallPending = 1,
    /// One original installation conversation is admitted.
    Installing = 2,
    /// Original startup failure/custody is retained, without a fallback open.
    Retained = 3,
    /// Actual direct Store and Overlay-backed control Service are published.
    ControlReady = 4,
}
/// One correlated startup observation or explicitly requested startup wait.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HelloRequest {
    /// Previously observed incarnation, or None for first authenticated discovery.
    pub expected_instance: Option<[u8; 32]>,
    /// Wait for the one startup outcome event; no attempted operation is replayed.
    pub wait_for_store: bool,
}
/// Actual daemon lifecycle and provider facts, with no credentials or FUSE claim.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DaemonStatus {
    /// Fresh process incarnation; unrelated to history/PID/time allocation.
    pub instance: [u8; 32],
    /// Maintained startup/service phase.
    pub phase: DaemonPhase,
    /// Actual initialized Overlay version when established.
    pub overlay_sqlite: Option<String>,
    /// Actual validated global Store version when established.
    pub store_sqlite: Option<String>,
    /// Whether the daemon can read its Store (layerfs-project#227 D11);
    /// `Unknown` from a daemon that does not send it.
    pub store_session: StoreSession,
    /// The build it runs (one-root §3.4); `None` from a daemon of a build
    /// before the field, which is never taken for any build.
    pub build: Option<DaemonBuild>,
}
/// The build a daemon names in its Hello (one-root §3.4): the build
/// identity stamped into its executable ([`DaemonBuild::MARKER`]) and that
/// executable file's identity as the daemon found it when it started. On
/// the wire it is one text, `<stamp>` or `<stamp> <device>:<inode>:<size>:<modified>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DaemonBuild {
    /// `<40 hex>:clean`, `<40 hex>:dirty`, or `unknown` for a build made
    /// without `LAYERFS_BUILD_COMMIT`.
    pub stamp: String,
    /// Its executable file when it started, if it could look at it.
    pub file: Option<FileIdentity>,
}
/// One file as the filesystem names it: device, inode, size and
/// modification time (nanoseconds since the epoch). Two equal ones are the
/// same file, unchanged.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileIdentity {
    /// The device it is on.
    pub device: u64,
    /// Its inode on that device.
    pub inode: u64,
    /// Its size in bytes.
    pub size: u64,
    /// Its modification time, nanoseconds since the epoch.
    pub modified: i128,
}
impl FileIdentity {
    /// The file at `path` (links followed).
    #[cfg(unix)]
    pub fn of(path: &std::path::Path) -> std::io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::metadata(path)?;
        Ok(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.size(),
            modified: i128::from(metadata.mtime()) * 1_000_000_000
                + i128::from(metadata.mtime_nsec()),
        })
    }
}
impl DaemonBuild {
    /// The longest text it is on the wire.
    pub const MAX: usize = 160;
    /// What precedes the stamp in a daemon executable
    /// (`layerfs-daemon.rs`'s `BUILD_IDENTITY`).
    pub const MARKER: &'static [u8] = b"layerfs-build-identity:";
    /// Its wire text.
    pub fn to_text(&self) -> String {
        match &self.file {
            Some(f) => format!(
                "{} {}:{}:{}:{}",
                self.stamp, f.device, f.inode, f.size, f.modified
            ),
            None => self.stamp.clone(),
        }
    }
    /// The build `text` names; one of another shape is refused.
    pub fn parse(text: &str) -> Result<Self, ControlError> {
        let bad = || ControlError("daemon build");
        let (stamp, file) = match text.split_once(' ') {
            Some((stamp, file)) => (stamp, Some(file)),
            None => (text, None),
        };
        if stamp != "unknown" && Self::commit_of(stamp).is_none() {
            return Err(bad());
        }
        let file = match file {
            None => None,
            Some(file) => {
                let parts: Vec<&str> = file.split(':').collect();
                let [device, inode, size, modified] = parts.as_slice() else {
                    return Err(bad());
                };
                Some(FileIdentity {
                    device: device.parse().map_err(|_| bad())?,
                    inode: inode.parse().map_err(|_| bad())?,
                    size: size.parse().map_err(|_| bad())?,
                    modified: modified.parse().map_err(|_| bad())?,
                })
            }
        };
        Ok(Self {
            stamp: stamp.to_owned(),
            file,
        })
    }
    /// The commit of stamp `stamp` and whether its tree was dirty; `None`
    /// for `unknown` or any other text.
    pub fn commit_of(stamp: &str) -> Option<(&str, bool)> {
        let (commit, state) = stamp.split_at_checked(40)?;
        if !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        match state {
            ":clean" => Some((commit, false)),
            ":dirty" => Some((commit, true)),
            _ => None,
        }
    }
    /// The stamp an executable's bytes carry after [`Self::MARKER`]
    /// (`<40 hex>:clean` or `:dirty`); `None` without the marker or for
    /// `unknown`.
    pub fn stamp_in(bytes: &[u8]) -> Option<String> {
        let at = bytes
            .windows(Self::MARKER.len())
            .position(|w| w == Self::MARKER)?
            + Self::MARKER.len();
        let stamp = std::str::from_utf8(bytes.get(at..at + 46)?).ok()?;
        Self::commit_of(stamp).map(|_| stamp.to_owned())
    }
    /// Whether this answered build is the one in executable `path`: the
    /// same file, unchanged since the daemon started ([`FileIdentity`]), or
    /// both stamped with the same commit from a clean tree (a release or
    /// build copied elsewhere). A build stamped `unknown` or dirty is the
    /// file's only when it is the same file.
    #[cfg(unix)]
    pub fn is_of(&self, path: &std::path::Path) -> bool {
        if self.file.is_some() && self.file == FileIdentity::of(path).ok() {
            return true;
        }
        match Self::commit_of(&self.stamp) {
            Some((_, false)) => std::fs::read(path)
                .ok()
                .and_then(|bytes| Self::stamp_in(&bytes))
                .is_some_and(|stamp| stamp == self.stamp),
            _ => false,
        }
    }
}
/// The daemon's Store session as its Hello answers it (layerfs-project#227
/// D11): the `daemon.store_session` check is an error for `Quarantined`,
/// `Uncertain` and `Stale`. Additive: an older daemon's answer, which ends
/// before this field, reads as `Unknown`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum StoreSession {
    /// The daemon did not say (an older build).
    Unknown = 0,
    /// No Store session yet: installation is pending or running.
    NotOpen = 1,
    /// The session is open and usable.
    Open = 2,
    /// The session was quarantined after an outcome it could not settle
    /// (Ephemeral-AI-Lab/layerfs#747).
    Quarantined = 3,
    /// A Store write's outcome is unknown and custody is retained.
    Uncertain = 4,
    /// The Store's history no longer matches the session (`StaleStore`).
    Stale = 5,
}
