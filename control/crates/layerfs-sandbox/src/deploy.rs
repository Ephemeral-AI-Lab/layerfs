//! Where a Sandbox's daemon, image and Store come from (#533 step 12, #535
//! phase 4): the settings the host Sandbox code reads as `deploy`. The
//! caller reads what the machine's record chooses ([`choose`]: the backend,
//! the image, the machine's own image archive, the platform the docker
//! machine implies) and sends that to the side that runs the call, which
//! resolves everything that depends on where it runs, once ([`resolve`]):
//! its daemon and where its image archive is.
//! This process resolves from the home's records and the build its CLI
//! sits in (the host daemon and the sealed bundle beside it, O16); a
//! machine's worker from its own bundle folder (a guest never reads the
//! home, H §7.7).
use crate::route::machine::Deploy;
use layerfs_home::reply::outcome::{failed, refused};
use layerfs_machine::record::machine::MachineRecord;
use layerfs_machine::{bundle_dir, IMAGE_ARCHIVE};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::{Path, PathBuf};

type Result<T> = std::result::Result<T, SdkRefusal>;

/// Where a guest holds a machine's own Sandbox image archive, copied in at
/// start (`layerfs_machine::platform::IMAGE`).
const GUEST_IMAGES: &str = "/layerfs/image";

/// The side that runs a Sandbox call.
pub enum Side<'a> {
    /// This process, with the home at the path and its records.
    Home(&'a Path),
    /// A machine's worker, with its root at the path and its bundle beside
    /// its own executable.
    Worker(&'a Path),
}

/// What machine `machine`'s record chooses for a Sandbox, read by the
/// caller: `backend` `local` (a daemon process: native, or namespaces in a
/// Linux kernel, the docker machine's worker container's included, D-8),
/// the image digest (the call's `image`, else the record's) and the
/// machine's own image archive (`image_archive`, or an `image` that names a
/// file). On `docker` the record's image is its worker container's Docker
/// image, which names no image of the bundle's archive, so only the call's
/// is taken; the bundle's archive is the only one, and the choice names
/// the `docker` platform its Sandboxes keep showing.
pub fn choose(home: &Path, machine: &str, image: Option<&str>) -> Result<Choice> {
    // the caller resolved a Docker reference to its Id already (R1); an
    // image that is no digest here is never dropped for the default (R0)
    if image.is_some_and(|value| !is_digest(value)) {
        return Err(refused(
            "InvalidInput",
            "Sandbox image must be a sha256 digest or Docker image Id here",
        ));
    }
    let record = MachineRecord::read(home, machine)?
        .unwrap_or_else(|| MachineRecord::from_record(machine, SdkValue::Null));
    let docker = machine == "docker";
    let named = if docker {
        image
    } else {
        image.or(record.image())
    };
    let archive = record
        .text("image_archive")
        .or(record.image().filter(|i| i.starts_with('/')));
    Ok(Choice {
        image: named.filter(|i| is_digest(i)).map(str::to_owned),
        platform: docker.then(|| "docker".to_owned()),
        archive: archive.filter(|_| !docker).map(str::to_owned),
    })
}

/// What a machine's record chooses for its Sandboxes ([`choose`]), sent to
/// the side that runs the call (`deploy` in the `sandbox.host` frame).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Choice {
    /// The image digest: the call's, else the record's (not on `docker`).
    pub image: Option<String>,
    /// `docker` on the docker machine (D-8).
    pub platform: Option<String>,
    /// The machine's own image archive (not on `docker`).
    pub archive: Option<String>,
}

/// The deploy settings for `choice` ([`choose`]) on `side`: a daemon
/// process (`native` on macOS, namespaces on Linux), and for namespaces
/// its image archive and digest. The backend, local root and name prefix
/// are the caller's to set.
pub fn resolve(side: &Side<'_>, choice: &Choice) -> Result<Deploy> {
    let mut settings = Deploy {
        daemon: Some(daemon(side)?),
        ..Deploy::default()
    };
    // a namespaces Sandbox (Linux): its image archive and digest
    if cfg!(target_os = "linux") {
        let archive = archive(side, choice.archive.as_deref())?;
        settings.image_archive = Some(archive.display().to_string());
        settings.image = choice.image.clone().filter(|i| is_digest(i));
    }
    // the platform the machine implies for its Sandboxes (`docker`, D-8)
    settings.platform = choice.platform.clone();
    Ok(settings)
}

/// Why machine `machine`'s daemon `path`, found as `source` says
/// ([`layerfs_machine::host_daemon_place`]), cannot run (it is not a file):
/// the host machine runs the daemon of the build this CLI sits in, and no
/// record chooses another, so that build has to hold one there.
pub fn missing_daemon(machine: &str, path: &Path, source: &str) -> String {
    if source == layerfs_machine::setup::bundle::FROM_BUILD {
        return format!(
            "no LayerFS daemon at {}, in the build folder LAYERFS_BUILD names, which machine \
             {machine} runs: put that build's `layerfs-daemon` there",
            path.display()
        );
    }
    format!(
        "no LayerFS daemon at {}, which machine {machine} runs: the host daemon is the one of \
         the build this `layerfs` sits in; put that build's `layerfs-daemon` there (a release \
         folder holds it beside `bin/layerfs`)",
        path.display()
    )
}

/// The daemon a Sandbox runs, on `side`: in a worker, the one beside its
/// own executable (the bundle's); here, the one of the build this CLI sits
/// in ([`layerfs_machine::host_daemon_place`]: on macOS `layerfs-daemon`
/// beside the CLI, on Linux its bundle's). A `daemon` an older home's machine
/// record still holds is ignored. A daemon that is not there is refused
/// `Unavailable` before any launch, naming where it was looked for
/// ([`missing_daemon`]).
fn daemon(side: &Side<'_>) -> Result<String> {
    if let Side::Worker(_) = side {
        return Ok(beside_self("layerfs-daemon")?.display().to_string());
    }
    let machine = layerfs_machine::in_process()
        .ok_or_else(|| layerfs_machine::none_in_process("a Sandbox in this process"))?;
    let (path, source) = layerfs_machine::host_daemon_place()?;
    if path.is_file() {
        return Ok(path.display().to_string());
    }
    Err(refused(
        "Unavailable",
        missing_daemon(machine, &path, source),
    ))
}

/// The namespaces image archive on `side`: the machine's own archive
/// (`chosen`; in a guest, its copy under [`GUEST_IMAGES`]), else the
/// bundle's.
pub fn archive(side: &Side<'_>, chosen: Option<&str>) -> Result<PathBuf> {
    Ok(match (side, chosen) {
        (Side::Home(_), Some(path)) => PathBuf::from(path),
        (Side::Home(_), None) => bundle_dir()?.join(IMAGE_ARCHIVE),
        (Side::Worker(_), Some(path)) => match Path::new(path).file_name() {
            Some(file) => Path::new(GUEST_IMAGES).join(file),
            None => beside_self(IMAGE_ARCHIVE)?,
        },
        (Side::Worker(_), None) => beside_self(IMAGE_ARCHIVE)?,
    })
}

/// File `name` beside this process's executable: a worker's bundle.
fn beside_self(name: &str) -> Result<PathBuf> {
    Ok(std::env::current_exe()
        .map_err(failed)?
        .with_file_name(name))
}

/// Whether `image` is an image digest, `sha256:<64 hex>`.
fn is_digest(image: &str) -> bool {
    image.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}
