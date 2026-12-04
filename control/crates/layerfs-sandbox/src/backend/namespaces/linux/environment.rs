//! A namespaces command's environment: what its image is configured with
//! (`Config.Env`, as `docker run` applies it), then what LayerFS sets, then
//! the command's own variables.
//!
//! A Sandbox's create records its image's `Env` once, in its own
//! `config/image.env` ([`FILE`]): each entry `K=V` followed by a NUL, root's
//! 0600, so a reopen gives its commands the same variables whatever later
//! happens to the image's records. The helper's exec stage reads that file
//! (`--image-env`) before it enters the Sandbox and sets the result on the
//! command alone: the image's variables never reach the helper's own
//! process, which runs as root on the machine (an image's `LD_PRELOAD` or
//! `LD_LIBRARY_PATH` would otherwise act there).
//!
//! [`compose`] decides the order; a later entry of a name replaces an
//! earlier one in place:
//!
//! 1. `PATH`, the container search path: a default only;
//! 2. the image's `Env`, in its order: an image's `PATH` replaces the
//!    default;
//! 3. the command's request: LayerFS's `HOME` (the Sandbox's scratch folder,
//!    since the command identity has no account in the image and could not
//!    write an image's `HOME`), then the caller's `env`, which win over both.
//!
//! The runtime layer's `bin`, when the Sandbox has one, then ends that
//! `PATH` once ([`super::runtime::search_path`]), so `/layerfs/tools/bin`
//! stays reachable whatever the image or the caller set.
use crate::RuntimeError;

/// The file a namespaces Sandbox's create writes its image's environment
/// to, in its `config/` folder.
pub const FILE: &str = "image.env";

/// The longest image environment file accepted: an image config blob is
/// read whole only up to this size too.
pub const MAX: usize = 1 << 20;

/// The bytes of an image environment file for `entries`, an image's
/// `Config.Env`: each entry with a name before its `=` followed by a NUL.
/// An entry with no `=`, or nothing before it, names no value and is left
/// out. Refused: an entry that holds a NUL, which no environment can carry,
/// or a file longer than [`MAX`].
pub fn encode(entries: &[String]) -> Result<Vec<u8>, RuntimeError> {
    let mut out = Vec::new();
    for entry in entries {
        if entry.contains('\0') {
            return Err(RuntimeError::Protocol(INVALID));
        }
        if !named(entry) {
            continue;
        }
        out.extend_from_slice(entry.as_bytes());
        out.push(0);
    }
    if out.len() > MAX {
        return Err(RuntimeError::Protocol(INVALID));
    }
    Ok(out)
}

/// The entries of an image environment file written by [`encode`]. Refused
/// unless it is UTF-8, at most [`MAX`] bytes, and every entry is a named
/// `K=V` ended by a NUL.
pub fn decode(bytes: &[u8]) -> Result<Vec<String>, RuntimeError> {
    if bytes.len() > MAX {
        return Err(RuntimeError::Protocol(INVALID));
    }
    let text = std::str::from_utf8(bytes).map_err(|_| RuntimeError::Protocol(INVALID))?;
    let Some(body) = text.strip_suffix('\0') else {
        return match text.is_empty() {
            true => Ok(Vec::new()),
            false => Err(RuntimeError::Protocol(INVALID)),
        };
    };
    body.split('\0')
        .map(|entry| match named(entry) {
            true => Ok(entry.to_owned()),
            false => Err(RuntimeError::Protocol(INVALID)),
        })
        .collect()
}

/// A command's environment: `PATH` set to `path`, then `image`'s entries,
/// then `own`'s (LayerFS's `HOME` and the caller's variables), each `K=V`;
/// one entry per name, at the place its name first appeared, with the value
/// of the last entry that names it. An entry of `own` that is not `K=V` is
/// left out, as the backend's own check refuses it before.
pub fn compose(path: &str, image: &[String], own: &[String]) -> Vec<(String, String)> {
    let mut out = vec![("PATH".to_owned(), path.to_owned())];
    for entry in image.iter().chain(own) {
        let Some((name, value)) = entry.split_once('=').filter(|(name, _)| !name.is_empty()) else {
            continue;
        };
        match out.iter_mut().find(|(known, _)| known == name) {
            Some(slot) => slot.1 = value.to_owned(),
            None => out.push((name.to_owned(), value.to_owned())),
        }
    }
    out
}

/// Whether `entry` is `K=V` with a name.
fn named(entry: &str) -> bool {
    entry
        .split_once('=')
        .is_some_and(|(name, _)| !name.is_empty())
}

/// An image environment entry that is not a named `K=V`, holds a NUL, or a
/// file that is not UTF-8 or too long.
const INVALID: &str = "image environment entry";
