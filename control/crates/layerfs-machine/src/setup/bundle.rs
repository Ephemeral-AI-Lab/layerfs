//! The sealed Linux bundle (O16): the guest `layerfs` worker, the daemon,
//! the Sandbox helper and the Sandbox image archive, which every VM and
//! `docker` on macOS needs. A CLI uses the build it sits in (one root,
//! builds beside their CLI): a build folder holds `bin/layerfs`, on macOS
//! `bin/layerfs-daemon` (the host machine's daemon, [`host_daemon`]), and
//! `bundle/linux-<arch>/` with its hash in `bundle.json`, so the bundle is
//! `<dir of this CLI, links resolved>/../bundle/linux-<arch>/`
//! ([`bundle_beside`]). A release puts it there; `tools/linux_bundle.py
//! seal --dest <build folder>` seals one there. No home, record or cache
//! chooses another build. One internal setting, `LAYERFS_BUILD=<folder>`,
//! names a build folder of the same layout for a process that is no
//! LayerFS CLI: an in-process embedder such as dsh's Node SDK, whose
//! executable is node, sets it to the folder its config names.
//! `LAYERFS_BUNDLE`, a test hook, names a bundle folder alone.
#[cfg(feature = "machine")]
use crate::platform::Bundle;
use layerfs_home::reply::outcome::refused;
use layerfs_protocol::sdk::SdkRefusal;
use std::path::{Path, PathBuf};

/// The Sandbox image archive (a docker-archive) a Linux bundle carries.
pub const IMAGE_ARCHIVE: &str = "sandbox-image.tar";

/// The daemon's file name in a build's `bin/` and in a bundle.
pub const DAEMON: &str = "layerfs-daemon";

/// The internal test hook that names a bundle folder instead of the one
/// beside the CLI.
pub const TEST_HOOK: &str = "LAYERFS_BUNDLE";

/// The internal setting that names the build folder (`bin/layerfs-daemon`,
/// `bundle/linux-<arch>/`) of a process that is no LayerFS CLI.
pub const BUILD: &str = "LAYERFS_BUILD";

/// Where [`host_daemon_place`] found the daemon: beside the running CLI
/// (on Linux, in its bundle).
pub const DAEMON_FROM_CLI: &str = "default";
/// Where [`host_daemon_place`] and [`bundle_place`] found the daemon or
/// the bundle: in the build folder `LAYERFS_BUILD` names.
pub const FROM_BUILD: &str = "env:LAYERFS_BUILD";

/// Where [`bundle_place`] found the bundle: beside the running CLI, in the
/// build folder it runs from.
pub const FROM_CLI: &str = "runtime";
/// Where [`bundle_place`] found the bundle: the test hook.
pub const FROM_TEST_HOOK: &str = "env:LAYERFS_BUNDLE";

/// The sealed Linux bundle's folder ([`bundle_place`]).
pub fn bundle_dir() -> Result<PathBuf, SdkRefusal> {
    bundle_place().map(|(dir, _)| dir)
}

/// The sealed Linux bundle's folder and where it was found: the folder
/// `LAYERFS_BUNDLE` names ([`FROM_TEST_HOOK`]), else `bundle/linux-<arch>/`
/// of the build folder `LAYERFS_BUILD` names ([`FROM_BUILD`]), else the
/// one beside this CLI ([`bundle_beside`], [`FROM_CLI`]), whether or not it
/// is there. Refused `Unavailable` when this process's executable is not
/// known. No home chooses it: a build's parts sit beside its CLI.
pub fn bundle_place() -> Result<(PathBuf, &'static str), SdkRefusal> {
    if let Some(dir) = hook(TEST_HOOK) {
        return Ok((dir, FROM_TEST_HOOK));
    }
    if let Some(build) = hook(BUILD) {
        return Ok((build.join("bundle").join(folder()), FROM_BUILD));
    }
    let cli = this_cli()?;
    let dir = bundle_beside(&cli).ok_or_else(|| unknown_cli(&cli))?;
    Ok((dir, FROM_CLI))
}

/// The path environment variable `name` names, when it is set and not empty.
fn hook(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
}

/// This process's executable: the CLI (or the program the library runs in).
fn this_cli() -> Result<PathBuf, SdkRefusal> {
    std::env::current_exe().map_err(|error| {
        refused(
            "Unavailable",
            format!(
                "this program's own path is not known ({error}), so neither is the build beside it"
            ),
        )
    })
}

/// The refusal for a CLI whose folder cannot be resolved.
fn unknown_cli(cli: &Path) -> SdkRefusal {
    refused(
        "Unavailable",
        format!(
            "the folder of {} could not be resolved, so neither could the build beside it",
            cli.display()
        ),
    )
}

/// The `bin/` folder of the CLI at `cli`, its links resolved.
fn bin_of(cli: &Path) -> Option<PathBuf> {
    let cli = std::fs::canonicalize(cli).ok()?;
    Some(cli.parent()?.to_path_buf())
}

/// The sealed Linux bundle of the build the CLI at `cli` belongs to:
/// `<its folder, links resolved>/../bundle/linux-<arch>/`, whether or not
/// it is there; `None` when that folder cannot be resolved.
pub fn bundle_beside(cli: &Path) -> Option<PathBuf> {
    let bin = bin_of(cli)?;
    let build = bin.parent()?;
    Some(build.join("bundle").join(folder()))
}

/// The host machine's daemon (macOS) of the build the CLI at `cli`
/// belongs to: `layerfs-daemon` in its folder, links resolved, whether or
/// not it is there; `None` when that folder cannot be resolved.
pub fn daemon_beside(cli: &Path) -> Option<PathBuf> {
    Some(bin_of(cli)?.join(DAEMON))
}

/// A Linux bundle's folder name on this host's architecture.
fn folder() -> String {
    format!("linux-{}", std::env::consts::ARCH)
}

/// The daemon the host machine runs ([`host_daemon_place`]).
pub fn host_daemon() -> Result<PathBuf, SdkRefusal> {
    host_daemon_place().map(|(path, _)| path)
}

/// The daemon the host machine runs and where it was found: on Linux the
/// one in the bundle ([`bundle_place`]), as a namespaces Sandbox takes its
/// helper from beside its daemon and its image from that bundle; on macOS
/// `bin/layerfs-daemon` of the build folder `LAYERFS_BUILD` names
/// ([`FROM_BUILD`]), else the `layerfs-daemon` beside this CLI
/// ([`daemon_beside`], [`DAEMON_FROM_CLI`]). No record chooses another.
/// Whether it is there is the caller's to read.
pub fn host_daemon_place() -> Result<(PathBuf, &'static str), SdkRefusal> {
    if cfg!(target_os = "linux") {
        let (dir, source) = bundle_place()?;
        let source = match source {
            FROM_BUILD => FROM_BUILD,
            _ => DAEMON_FROM_CLI,
        };
        return Ok((dir.join(DAEMON), source));
    }
    if let Some(build) = hook(BUILD) {
        return Ok((build.join("bin").join(DAEMON), FROM_BUILD));
    }
    let cli = this_cli()?;
    let path = daemon_beside(&cli).ok_or_else(|| unknown_cli(&cli))?;
    Ok((path, DAEMON_FROM_CLI))
}

/// The commit this build was compiled from, as the build tools name it
/// (`LAYERFS_BUILD_COMMIT`); `None` when they named none.
#[cfg(feature = "machine")]
fn build_commit() -> Option<&'static str> {
    option_env!("LAYERFS_BUILD_COMMIT")
        .filter(|commit| commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// How a build gets its bundle where `source` says it was looked for.
#[cfg(feature = "machine")]
fn how_placed(source: &str) -> &'static str {
    match source {
        FROM_TEST_HOOK => "`python3 tools/linux_bundle.py seal --dest <build folder>` seals one into its `bundle/linux-<arch>/`",
        FROM_BUILD => "the build folder `LAYERFS_BUILD` names holds it as `bundle/linux-<arch>/` (`python3 tools/linux_bundle.py seal --dest <that folder>` seals one there)",
        _ => "a build folder holds it as `bundle/linux-<arch>/` beside its `bin/` (a release does; `python3 tools/linux_bundle.py seal --dest <build folder>` seals one there)",
    }
}

/// The bundle of this build, or `Unsupported` naming where it is expected
/// and how a build puts it there. One sealed from another commit is
/// refused `Unavailable`: a worker started from it would run another
/// build than this CLI (one root, builds beside their CLI, §3.3).
#[cfg(feature = "machine")]
pub fn bundle() -> Result<Bundle, SdkRefusal> {
    let (dir, source) = bundle_place()?;
    let hash = crate::route::sealed_hash(&dir)?.ok_or_else(|| {
        let mut refusal = refused(
            "Unsupported",
            format!(
                "no sealed Linux bundle at {} (bundle.json with its hash); {}",
                dir.display(),
                how_placed(source)
            ),
        );
        refusal.detail = layerfs_protocol::sdk::SdkValue::map([(
            "missing",
            layerfs_protocol::sdk::SdkValue::List(vec![layerfs_protocol::sdk::SdkValue::text(
                format!("bundle:{}", dir.display()),
            )]),
        )]);
        refusal
    })?;
    let manifest = layerfs_home::disk::read_record(&dir.join("bundle.json"))?;
    if let Some(manifest) = manifest {
        if let Some(protocol) = manifest.get("protocol") {
            if protocol != &layerfs_protocol::sdk::SdkValue::Int(crate::route::PROTOCOL) {
                return Err(refused("Unavailable", format!(
                    "the Linux bundle at {} has an incompatible worker protocol; rebuild it with `python3 tools/linux_bundle.py` before starting a machine (expected protocol {})",
                    dir.display(), crate::route::PROTOCOL)));
            }
        }
        if let Some(platform) = manifest.get_text("platform") {
            if platform != format!("linux-{}", std::env::consts::ARCH) {
                return Err(refused(
                    "Unsupported",
                    format!(
                        "the Linux bundle is for {platform}, not linux-{}",
                        std::env::consts::ARCH
                    ),
                ));
            }
        }
        // a bundle sealed from another commit speaks this protocol but not
        // this build's calls: a worker started from it answers them wrongly
        let sealed = manifest.get("source").and_then(|s| s.get_text("head"));
        if let (Some(ours), Some(theirs)) = (build_commit(), sealed) {
            if ours != theirs {
                let said = format!(
                    "the Linux bundle at {} is build {}, this CLI is build {}: a worker started from it would run another build than this CLI",
                    dir.display(),
                    theirs.get(..10).unwrap_or(theirs),
                    &ours[..10]
                );
                return Err(refused(
                    "Unavailable",
                    format!(
                        "{said}; put this build's bundle there ({}), or use the `layerfs` of the build it was sealed from",
                        how_placed(source)
                    ),
                ));
            }
        }
    }
    Ok(Bundle { dir, hash })
}

/// The user's cache root, shared by all homes: prepared machine images
/// and the docker image import locks live there (no bundle does).
pub fn cache_root() -> Result<PathBuf, SdkRefusal> {
    match std::env::var_os("XDG_CACHE_HOME").filter(|d| !d.is_empty()) {
        Some(dir) => Ok(PathBuf::from(dir)),
        None => std::env::var_os("HOME")
            .map(|home| PathBuf::from(home).join(".cache"))
            .ok_or_else(|| {
                refused(
                    "InvalidInput",
                    "HOME is unset, so the user cache is unknown",
                )
            }),
    }
}

/// A locally prepared, provider-specific OS image for this Sandbox content.
/// Preparation is explicit; an absent mapping keeps the provider's stock image.
/// An invalid or incompatible mapping is refused rather than silently bypassed.
#[cfg(feature = "machine")]
pub fn prepared_os_image(
    kind: crate::platform::Platform,
    bundle: &Bundle,
) -> Result<Option<String>, SdkRefusal> {
    use crate::platform::Platform;
    use layerfs_home::disk::read_record;
    use layerfs_protocol::sdk::SdkValue;
    if !matches!(kind, Platform::Lima | Platform::AppleContainer) {
        return Ok(None);
    }
    let manifest = read_record(&bundle.dir.join("bundle.json"))?;
    let Some(content) = manifest.as_ref().and_then(|m| m.get_text("image")) else {
        return Ok(None);
    };
    let Some(hex) = content
        .strip_prefix("sha256:")
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
    else {
        return Err(refused("InvalidInput", "the bundle image ID is not sha256"));
    };
    let platform = format!("linux-{}", std::env::consts::ARCH);
    let path = cache_root()?
        .join("layerfs/machine-images")
        .join(kind.name())
        .join(&platform)
        .join(hex)
        .join("current.json");
    let Some(prepared) = read_record(&path)? else {
        return Ok(None);
    };
    if prepared.get_int("version") != Some(1)
        || prepared.get_int("protocol") != Some(crate::route::PROTOCOL)
        || prepared.get_text("platform") != Some(platform.as_str())
        || prepared.get_text("image") != Some(content)
        || prepared.get_text("provider") != Some(kind.name())
        || prepared.get("sanitized") != Some(&SdkValue::Bool(true))
    {
        return Err(refused("Unavailable", format!("the prepared machine image mapping {} is incompatible or unsanitized; rebuild it with tools/machine_image.py", path.display())));
    }
    let image = prepared
        .get_text("os_image")
        .ok_or_else(|| refused("InvalidInput", "the prepared image mapping has no os_image"))?;
    if kind == Platform::Lima
        && (!std::path::Path::new(image).is_absolute() || !std::path::Path::new(image).is_file())
    {
        return Err(refused("Unsupported", format!("the prepared Lima image {image} is missing; rebuild it with tools/machine_image.py")));
    }
    Ok(Some(image.to_owned()))
}
