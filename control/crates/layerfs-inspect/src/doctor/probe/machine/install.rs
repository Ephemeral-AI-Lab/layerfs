//! What a machine runs from the build this CLI sits in (one-root §3: each
//! CLI uses the daemon and bundle beside itself; no record chooses
//! another):
//!
//! - `machine.daemon`, on the host machine: the daemon it runs, the
//!   `layerfs-daemon` beside this CLI (`<cli dir>/layerfs-daemon`; on
//!   Linux its bundle's), or `bin/layerfs-daemon` of the build folder the
//!   internal `LAYERFS_BUILD` names, is there, can run, and is this build's (`options.build`). Its location
//!   not resolved is an error; missing or not executable is a warning
//!   (remote machines may still be usable); another build is a warning; a
//!   build it cannot compare (a commit unknown) is no finding. A `daemon`
//!   an older home's machine record still holds is not read.
//! - `machine.bundle`, on a worker machine: the Linux bundle of this
//!   CLI's build (beside it, in the folder `LAYERFS_BUILD` names, or the
//!   test hook `LAYERFS_BUNDLE`) is there
//!   and complete.
//!
//! Files are read only; nothing is placed. A build folder holds its daemon
//! and bundle; no call puts them there, so no remedy is emitted.
use crate::doctor::verdict::{Status, Verdict};
use crate::home::get::{Build, HostDaemon};
use layerfs_home::disk::read_record;
use layerfs_home::names::HOST_MACHINE;
use layerfs_machine::{bundle_dir, IMAGE_ARCHIVE};
use layerfs_protocol::sdk::SdkValue;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// The host machine's daemon check.
pub const DAEMON: &str = "machine.daemon";
/// A worker machine's bundle check.
pub const BUNDLE: &str = "machine.bundle";

/// Why no remedy places the host daemon.
const BESIDE: &str = "no call places it: the host machine runs the `layerfs-daemon` beside this `layerfs` (`<cli dir>/layerfs-daemon`), so run a build folder that holds this build's, or put it there";
/// Why no remedy places a bundle.
const INSTALL: &str = "no call places it: a worker machine runs the Linux bundle of the build this `layerfs` sits in (`bundle/linux-<arch>/` beside its `bin/`), so run a build folder that holds it, or seal one there (`python3 tools/linux_bundle.py seal --dest <build folder>`)";

/// Whether `path` is a file that can run.
pub fn executable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// `machine.daemon` of the host machine, for `build`.
pub fn host_daemon(build: Build<'_>) -> Option<Verdict> {
    let Some(daemon) = HostDaemon::of() else {
        let message = match layerfs_machine::host_daemon() {
            Err(refusal) => format!(
                "the host machine's daemon location could not be resolved: {}",
                refusal.message
            ),
            Ok(_) => "the host machine's daemon location could not be resolved".to_owned(),
        };
        let verdict = Verdict::found(Status::Error, DAEMON, message);
        return Some(verdict.no_fix(BESIDE));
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
    let (status, message) = if !daemon.present {
        let message = format!("the host machine's daemon {shown}, beside this CLI, is not there");
        (Status::Warning, message)
    } else if !executable(&daemon.path) {
        let message =
            format!("the host machine's daemon {shown}, beside this CLI, is not executable");
        (Status::Warning, message)
    } else if let Some(message) = daemon.mismatch(build) {
        (Status::Warning, message)
    } else {
        return None;
    };
    Some(
        Verdict::found(status, DAEMON, message)
            .evidence(evidence)
            .no_fix(BESIDE),
    )
}

/// `machine.bundle` of a worker machine: the Linux bundle of this CLI's
/// build ([`bundle_at`]). A `daemon` its record may still hold (an older
/// home's) is not read: the worker runs the bundle's.
pub fn bundle() -> Option<Verdict> {
    let dir = match bundle_dir() {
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
    bundle_at(&dir)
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
