//! The worker's answer to the caller's secret (#536 §9 `worker.hello`):
//! `{ ready: true, protocol, bundle }`, the protocol it speaks and the hash
//! of the sealed bundle it runs from. The caller compares both with its own
//! before it sends anything: a worker of another build is refused, and a
//! `machine start` with this CLI replaces it with one started from the
//! bundle beside this CLI, closing the machine's Sandboxes ([`other_build`]).
use layerfs_home::reply::outcome::refused;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;

/// The worker protocol this build speaks. The first worker answered its
/// secret with `{ ready: true }` alone, which names no protocol; protocol
/// 2 sent byte values as base64 in the JSON, and 3 sends them as frame
/// attachments ([`super::frame`]).
pub const PROTOCOL: i64 = 3;

/// What a worker says of itself when it answers its secret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hello {
    /// The protocol it speaks; `None` for a worker of the first hello.
    pub protocol: Option<i64>,
    /// The hash of the sealed bundle it runs from; `None` for a worker run
    /// from no sealed bundle (a test's or a development build's).
    pub bundle: Option<String>,
}

impl Hello {
    /// This process as a worker: [`PROTOCOL`] and the bundle beside its
    /// executable (`bundle.json` next to the guest's `layerfs`).
    pub fn own() -> Self {
        let exe = std::env::current_exe().ok();
        let dir = exe.as_deref().and_then(Path::parent);
        Self {
            protocol: Some(PROTOCOL),
            bundle: dir.and_then(|dir| sealed_hash(dir).ok().flatten()),
        }
    }

    /// The worker this build expects: [`PROTOCOL`] and the bundle it
    /// deploys (none when it has none). A machine recorded `outdated`
    /// keeps it, since the verdict holds only for the build that made it.
    pub fn this_build() -> Self {
        Self {
            protocol: Some(PROTOCOL),
            bundle: deployed(),
        }
    }

    /// A worker's answer frame, read as a hello.
    pub fn of(frame: &SdkValue) -> Self {
        Self {
            protocol: frame.get_int("protocol"),
            bundle: frame.get_text("bundle").map(str::to_owned),
        }
    }

    /// The answer frame: `{ ready: true, protocol, bundle }`.
    pub fn to_frame(&self) -> SdkValue {
        SdkValue::map([
            ("ready", SdkValue::Bool(true)),
            (
                "protocol",
                self.protocol.map_or(SdkValue::Null, SdkValue::Int),
            ),
            ("bundle", SdkValue::opt_text(self.bundle.clone())),
        ])
    }

    /// `{ protocol, bundle }`.
    pub fn to_sdk(&self) -> SdkValue {
        SdkValue::map([
            (
                "protocol",
                self.protocol.map_or(SdkValue::Null, SdkValue::Int),
            ),
            ("bundle", SdkValue::opt_text(self.bundle.clone())),
        ])
    }

    /// What this build expects of a worker, when it differs from this
    /// one: another protocol (or none), or a bundle other than the one this
    /// build deploys. A worker run from no sealed bundle is checked by its
    /// protocol alone.
    pub fn expected(&self) -> Option<Self> {
        let deployed = self.bundle.as_ref().and_then(|_| deployed());
        let same_protocol = self.protocol == Some(PROTOCOL);
        let same_bundle = self.bundle.is_none() || self.bundle == deployed;
        (!(same_protocol && same_bundle)).then_some(Self {
            protocol: Some(PROTOCOL),
            bundle: deployed,
        })
    }

    /// `protocol <p>, bundle <hash>` (`none` for either it lacks).
    pub fn describe(&self) -> String {
        let protocol = self.protocol.map_or("none".to_owned(), |p| p.to_string());
        let bundle = self.bundle.as_deref().unwrap_or("none");
        format!("protocol {protocol}, bundle {bundle}")
    }

    /// Why this worker is not one this build may send calls to, if it is
    /// not ([`Hello::expected`]): `Unavailable`, its `detail` naming both
    /// sides (`worker`, `expected`); nothing was sent.
    pub fn mismatch(&self, address: &str) -> Option<SdkRefusal> {
        let expected = self.expected()?;
        let mut refusal = refused(
            "Unavailable",
            format!(
                "the worker at {address} is of another build ({}; this build: {}); nothing was sent",
                self.describe(),
                expected.describe()
            ),
        );
        refusal.detail =
            SdkValue::map([("worker", self.to_sdk()), ("expected", expected.to_sdk())]);
        Some(refusal)
    }

    /// Why machine `machine`'s worker, just started from the bundle in
    /// `bundle`, is not one this build may send calls to, if it is not: the
    /// bundle was sealed from an older source than this build, so stopping
    /// and starting again would start the same worker. Its `detail` is
    /// [`Hello::mismatch`]'s, with the bundle's folder.
    pub fn stale_bundle(&self, machine: &str, bundle: &Path, address: &str) -> Option<SdkRefusal> {
        let expected = self.expected()?;
        let mut refusal = refused(
            "Unavailable",
            format!(
                "machine {machine} started, but its worker at {address} is of another build ({}; this build: {}) because the Linux bundle at {} was sealed before this build; rebuild it (`python3 tools/linux_bundle.py`), then {}",
                self.describe(),
                expected.describe(),
                bundle.display(),
                replace_with(machine)
            ),
        );
        refusal.detail = SdkValue::map([
            ("worker", self.to_sdk()),
            ("expected", expected.to_sdk()),
            ("bundle", SdkValue::text(bundle.display().to_string())),
        ]);
        Some(refusal)
    }
}

/// Whether `refusal` is a [`Hello::mismatch`].
pub fn is_mismatch(refusal: &SdkRefusal) -> bool {
    refusal.detail.get("expected").is_some() && refusal.detail.get("worker").is_some()
}

/// The call that replaces machine `machine`'s worker (#535 D11: by hand):
/// a start with this CLI, which starts its worker from the bundle beside
/// this CLI and closes the Sandboxes on the machine (one root, one build,
/// 2026-12-09).
pub fn replace_with(machine: &str) -> String {
    format!(
        "`layerfs machine start {}` with the CLI you mean to use replaces the worker and closes {machine}'s Sandboxes",
        layerfs_home::reply::outcome::shell_word(machine)
    )
}

/// The build a worker's hello names, as a refusal shows it: its bundle's
/// hash (its first 12 characters), or its protocol when it runs from no
/// sealed bundle.
fn build_word(worker: &SdkValue) -> String {
    match (worker.get_text("bundle"), worker.get_int("protocol")) {
        (Some(bundle), _) => bundle.chars().take(12).collect(),
        (None, Some(protocol)) => format!("protocol {protocol}"),
        (None, None) => "protocol none".to_owned(),
    }
}

/// What this CLI would start, as a refusal shows it beside the worker's
/// build: "this CLI build NEW" (the hash of the bundle it deploys, its
/// first 12 characters, read from beside it: [`Hello::expected`] leaves
/// the bundle out for a worker that names none), or that it has no sealed
/// bundle to start one from.
fn this_cli_word() -> String {
    match deployed() {
        Some(bundle) => format!(
            "this CLI build {}",
            bundle.chars().take(12).collect::<String>()
        ),
        None => "this CLI has no sealed Linux bundle".to_owned(),
    }
}

/// A call other than `machine start` that reached machine `machine`'s
/// worker of another build (a [`Hello::mismatch`]): `Unavailable`, "M runs
/// build OLD, this CLI build NEW; `layerfs machine start M` with the CLI
/// you mean to use replaces the worker and closes M's Sandboxes", both
/// builds named so a reader can tell which CLI that is (dsh-layerfs#92);
/// no `fix`, the mismatch's `detail` kept. Any other refusal is returned
/// as it is.
pub fn other_build(machine: &str, refusal: SdkRefusal) -> SdkRefusal {
    if !is_mismatch(&refusal) {
        return refusal;
    }
    let old = build_word(refusal.detail.get("worker").unwrap_or(&SdkValue::Null));
    let new = this_cli_word();
    let message = format!(
        "{machine} runs build {old}, {new}; {}",
        replace_with(machine)
    );
    // no runnable `fix` (review F5): a stray older CLI would otherwise be
    // handed a line that puts its build back and closes every Sandbox there
    SdkRefusal {
        code: "Unavailable".to_owned(),
        message,
        ..refusal
    }
}

/// The hash `bundle.json` in `dir` names, if there is one.
pub fn sealed_hash(dir: &Path) -> Result<Option<String>, SdkRefusal> {
    let manifest = layerfs_home::disk::read_record(&dir.join("bundle.json"))?;
    Ok(manifest.and_then(|m| m.get_text("hash").map(str::to_owned)))
}

/// The hash of the bundle this build deploys to a machine, if it is there:
/// the one beside this CLI (`setup::bundle`).
fn deployed() -> Option<String> {
    let (dir, _) = crate::setup::bundle::bundle_place().ok()?;
    sealed_hash(&dir).ok().flatten()
}
