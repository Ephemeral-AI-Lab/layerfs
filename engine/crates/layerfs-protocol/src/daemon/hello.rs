//! Additive Hello fields within the existing Call/Answer control format.
use crate::{
    provision::install::ControlError,
    wire::{Reader, Writer},
};
/// The answer in this build's protocol to a first control record of another
/// version. The previous client recognizes an unreadable answer as another
/// build. It treats a refusal in its own format as temporary and EOF as busy.
pub fn version_refusal(bytes: &[u8]) -> Option<Vec<u8>> {
    use crate::daemon::{Answer, ControlCode, ControlRefusal, Reply};
    let rest = bytes.strip_prefix(b"LFSC")?;
    if bytes.starts_with(crate::daemon::request::MAGIC) {
        return None;
    }
    let id = u64::from_be_bytes(rest.get(1..9)?.try_into().ok()?);
    let refusal = ControlRefusal {
        code: ControlCode::Failed,
        phase: "hello:version".into(),
        moved: None,
        published: None,
        detail: "this daemon runs another LayerFS build, whose control protocol differs".into(),
    };
    Answer {
        id,
        reply: Reply::Refused(refusal),
    }
    .encode()
    .ok()
}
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
    out.byte(status.store_session as u8)?;
    // The build it runs (one-root §3.4), after D11's byte: a decoder of an
    // earlier build refuses the answer as trailing bytes, and an answer
    // without it, or with a build of another shape, is refused here: both
    // read as an unreadable answer, a daemon of another build.
    out.blob(status.build.to_text().as_bytes())
}
pub(crate) fn status(input: &mut Reader<'_>) -> Result<DaemonStatus, ControlError> {
    let instance = input.array()?;
    let phase = match input.byte()? {
        1 => DaemonPhase::InstallPending,
        2 => DaemonPhase::Installing,
        3 => DaemonPhase::Retained,
        4 => DaemonPhase::ControlReady,
        5 => DaemonPhase::Recovery,
        _ => return Err(ControlError("daemon phase")),
    };
    let overlay = input.text(64)?;
    let store = input.text(64)?;
    let store_session = match input.byte()? {
        0 => StoreSession::Unknown,
        1 => StoreSession::NotOpen,
        2 => StoreSession::Open,
        3 => StoreSession::Quarantined,
        4 => StoreSession::Uncertain,
        5 => StoreSession::Stale,
        _ => return Err(ControlError("daemon store session")),
    };
    let build = DaemonBuild::parse(&input.text(DaemonBuild::MAX)?)?;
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
    let text = status.build.to_text();
    if text.len() > DaemonBuild::MAX || DaemonBuild::parse(&text).as_ref() != Ok(&status.build) {
        return Err(ControlError("daemon build"));
    }
    if matches!(
        status.phase,
        DaemonPhase::ControlReady | DaemonPhase::Recovery
    ) && (status.overlay_sqlite.is_none() || status.store_sqlite.is_none())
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
    /// `ControlReady`, answered on the reserved slot because every ordinary
    /// one is taken: this connection serves one request of the recovery set
    /// and is then closed. Said here so that a caller knows it before it
    /// sends a request.
    Recovery = 5,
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
    /// Whether the daemon can read its Store (layerfs-project#227 D11).
    pub store_session: StoreSession,
    /// The build it runs (one-root §3.4).
    pub build: DaemonBuild,
}
/// The build a daemon runs, as its Hello names it (one-root §3.4): the
/// sha256 of its own executable, read once when it started, which is its
/// identity (a byte-identical copy anywhere is the same build, one changed
/// byte another), and the stamp built into it, which only words it for a
/// person. On the wire it is one text, `<stamp> <sha256 in 64 lowercase hex>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DaemonBuild {
    /// `<40 hex>:clean`, `<40 hex>:dirty`, or `unknown` for a build made
    /// without `LAYERFS_BUILD_COMMIT`.
    pub stamp: String,
    /// The sha256 of its executable's bytes.
    pub sha256: [u8; 32],
}
impl DaemonBuild {
    /// The longest text it is on the wire.
    pub const MAX: usize = 160;
    /// Its wire text.
    pub fn to_text(&self) -> String {
        format!("{} {}", self.stamp, self.sha256_hex())
    }
    /// Its sha256 as 64 lowercase hex digits.
    pub fn sha256_hex(&self) -> String {
        crate::sdk::hex(&self.sha256)
    }
    /// The build `text` names; one of another shape is refused.
    pub fn parse(text: &str) -> Result<Self, ControlError> {
        let bad = || ControlError("daemon build");
        let (stamp, hex) = text.split_once(' ').ok_or_else(bad)?;
        if stamp != "unknown" && Self::commit_of(stamp).is_none() {
            return Err(bad());
        }
        let digit = |b: u8| match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            _ => None,
        };
        let hex = hex.as_bytes();
        if hex.len() != 64 {
            return Err(bad());
        }
        let mut sha256 = [0; 32];
        for (byte, pair) in sha256.iter_mut().zip(hex.chunks_exact(2)) {
            *byte = (digit(pair[0]).ok_or_else(bad)? << 4) | digit(pair[1]).ok_or_else(bad)?;
        }
        Ok(Self {
            stamp: stamp.to_owned(),
            sha256,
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
}
/// The daemon's Store session as its Hello answers it (layerfs-project#227
/// D11): the `daemon.store_session` check is an error for `Quarantined`,
/// `Uncertain` and `Stale`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum StoreSession {
    /// The daemon did not say.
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
