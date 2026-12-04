//! What a machine runs from this install (from `home/install.rs` and the
//! recorded-daemon check of `home/records.rs`; they were the home's
//! `home.host_daemon`, `home.bundle` and `home.artifacts`):
//!
//! - `machine.daemon`, on the host machine: the daemon it runs (its
//!   recorded one, else the host's default) is there, can run, and is
//!   this build's (`options.build`). Missing or not executable is an error
//!   for a recorded daemon and a warning for the default (remote machines
//!   may still be usable); another build is a warning; a build it cannot
//!   compare (a commit unknown) is no finding.
//! - `machine.bundle`, on a worker machine: the Linux bundle this version
//!   deploys is there and complete, and a daemon file its record names is
//!   there and can run.
//!
//! Files are read only; nothing is installed. No call installs a bundle or
//! a daemon yet that a test proves (D6), so no remedy is emitted.
use crate::doctor::verdict::{Status, Verdict};
use crate::home::get::{Build, HostDaemon};
use layerfs_home::disk::read_record;
use layerfs_home::names::HOST_MACHINE;
use layerfs_machine::record::machine::MachineRecord;
use layerfs_machine::{bundle_dir, IMAGE_ARCHIVE};
use layerfs_protocol::sdk::SdkValue;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// The host machine's daemon check.
pub const DAEMON: &str = "machine.daemon";
/// A worker machine's bundle check.
pub const BUNDLE: &str = "machine.bundle";

/// Why no call records another daemon.
const RECORD_ANOTHER: &str = "no proven remedy (D6): `machine update <machine> --daemon <path>` records another daemon, and no proof test covers it yet";
/// Why no call installs a bundle.
const INSTALL: &str = "no remedy: no LayerFS call installs a bundle; it ships with the install";

/// Whether `path` is a file that can run.
pub fn executable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// `machine.daemon` of the host machine in `home`, for `build`.
pub fn host_daemon(home: &Path, build: Build<'_>) -> Option<Verdict> {
    let Some(daemon) = HostDaemon::of(home) else {
        let message = "the host machine's daemon location could not be resolved";
        let verdict = Verdict::found(Status::Error, DAEMON, message);
        return Some(verdict.no_fix("no remedy: the user's cache folder is not known"));
    };
    let shown = daemon.path.display().to_string();
    let matched = daemon.matches(build);
    let (commit, dirty) = match &daemon.stamp {
        Some((commit, dirty)) => (SdkValue::text(commit), SdkValue::Bool(*dirty)),
        None => (SdkValue::Null, SdkValue::Null),
    };
    let evidence = SdkValue::map([
        ("machine", SdkValue::text(HOST_MACHINE)),
        ("path", SdkValue::text(&shown)),
        ("source", SdkValue::text(daemon.source)),
        ("present", SdkValue::Bool(daemon.present)),
        ("commit", commit),
        ("dirty", dirty),
        ("matches", matched.clone()),
    ]);
    let recorded = daemon.source == "recorded";
    let (status, message) = if !daemon.present {
        let message = format!(
            "the host machine's {} daemon {shown} is not there",
            daemon.source
        );
        (severe(recorded), message)
    } else if !executable(&daemon.path) {
        let message = format!(
            "the host machine's {} daemon {shown} is not executable",
            daemon.source
        );
        (severe(recorded), message)
    } else if let Some(message) = daemon.mismatch(build) {
        (Status::Warning, message)
    } else {
        return None;
    };
    Some(
        Verdict::found(status, DAEMON, message)
            .evidence(evidence)
            .no_fix(RECORD_ANOTHER),
    )
}

/// A recorded daemon that cannot run is an error; the default one a
/// warning.
fn severe(recorded: bool) -> Status {
    match recorded {
        true => Status::Error,
        false => Status::Warning,
    }
}

/// `machine.bundle` of the worker machine `record` describes: the Linux
/// bundle ([`bundle_at`]), then the daemon file its record names.
pub fn bundle(record: &MachineRecord) -> Option<Verdict> {
    let dir = match bundle_dir("linux") {
        Ok(dir) => dir,
        Err(refusal) => {
            let message = format!(
                "the Linux bundle's folder could not be found: {}",
                refusal.message
            );
            let evidence = SdkValue::map([("code", SdkValue::text(&refusal.code))]);
            let verdict = Verdict::found(Status::Error, BUNDLE, message).evidence(evidence);
            return Some(verdict.no_fix(INSTALL));
        }
    };
    if let Some(verdict) = bundle_at(&dir) {
        return Some(verdict);
    }
    let path = record.daemon()?;
    let file = Path::new(path);
    if executable(file) {
        return None;
    }
    let present = file.is_file();
    let message = match present {
        true => format!(
            "machine {}'s recorded daemon {path} is not executable",
            record.name()
        ),
        false => format!(
            "machine {}'s recorded daemon {path} is not there",
            record.name()
        ),
    };
    let evidence = SdkValue::map([
        ("machine", SdkValue::text(record.name())),
        ("path", SdkValue::text(path)),
        ("present", SdkValue::Bool(present)),
    ]);
    let verdict = Verdict::found(Status::Error, BUNDLE, message).evidence(evidence);
    Some(verdict.no_fix(RECORD_ANOTHER))
}

/// The Linux bundle at `dir`: its `bundle.json` names this version, this
/// architecture and a sha256, and its programs and image are there.
pub fn bundle_at(dir: &Path) -> Option<Verdict> {
    let manifest = read_record(&dir.join("bundle.json"));
    let platform = format!("linux-{}", std::env::consts::ARCH);
    let word = match &manifest {
        Ok(None) => "missing",
        Err(_) => "unreadable",
        Ok(Some(_)) => "invalid",
    };
    let manifest = manifest.ok().flatten();
    let found = (manifest.as_ref()).and_then(|m| m.get_text("version").map(str::to_owned));
    let valid = manifest.is_some_and(|m| {
        m.get_text("version") == Some(env!("CARGO_PKG_VERSION"))
            && m.get_text("platform") == Some(platform.as_str())
            && m.get_text("hash")
                .is_some_and(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit()))
    });
    let shown = dir.display().to_string();
    if !valid {
        let message = format!("the Linux bundle at {shown} is {word} or of another build");
        let evidence = SdkValue::map([
            ("path", SdkValue::text(&shown)),
            ("platform", SdkValue::text(&platform)),
            (
                "expected_version",
                SdkValue::text(env!("CARGO_PKG_VERSION")),
            ),
            ("found_version", SdkValue::opt_text(found)),
            ("manifest", SdkValue::text(word)),
        ]);
        let verdict = Verdict::found(Status::Error, BUNDLE, message).evidence(evidence);
        return Some(verdict.no_fix(INSTALL));
    }
    let programs = ["layerfs", "layerfs-daemon", "layerfs-sandbox-helper"];
    let lacking: Vec<SdkValue> = (programs.iter().copied())
        .filter(|name| !executable(&dir.join(name)))
        .chain((!dir.join(IMAGE_ARCHIVE).is_file()).then_some(IMAGE_ARCHIVE))
        .map(SdkValue::text)
        .collect();
    if lacking.is_empty() {
        return None;
    }
    let message = format!("the Linux bundle at {shown} lacks a program or its image");
    let evidence = SdkValue::map([
        ("path", SdkValue::text(&shown)),
        ("missing", SdkValue::List(lacking)),
    ]);
    let verdict = Verdict::found(Status::Error, BUNDLE, message).evidence(evidence);
    Some(verdict.no_fix(INSTALL))
}
