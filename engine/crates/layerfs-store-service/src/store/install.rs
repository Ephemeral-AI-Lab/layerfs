//! Store destination path validation and private directory preparation.
//!
//! Shared by Store creation (`store.create`) and backup restore
//! (`backup::fetch`): checks the destination path and prepares its owner-only
//! (`0700`) parent directory under the kernel guard. One attempt: a guard
//! refusal before any Store file exists reclaims only the empty directory that
//! call's own `mkdir` made.
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

/// The daemon's user inside its Sandbox (the runtime's `User` is `0:0`). A
/// daemon opens only a Store file and directory it owns, so an installer
/// must run as this user too.
#[cfg(not(target_os = "macos"))]
const DAEMON_UID: u32 = 0;

/// The destination and its exclusive temporary name.
pub fn paths(destination: &Path) -> io::Result<(PathBuf, PathBuf)> {
    if !destination.is_absolute()
        || destination
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "absolute normalized Store destination required",
        ));
    }
    let name = destination
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Store file name"))?;
    let parent = destination
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Store parent"))?
        .canonicalize()?;
    let mut temporary = name.to_os_string();
    temporary.push(".installing");
    Ok((parent.join(name), parent.join(temporary)))
}

/// Refuses a destination that exists.
pub fn absent(destination: &Path) -> io::Result<()> {
    match fs::symlink_metadata(destination) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "Store destination exists",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Whether this call's own `mkdir` made the Store's directory: the only
/// ownership that lets a caller reclaim that directory when nothing was
/// published. A directory another caller, or the user, made is never this
/// call's to remove.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Made {
    /// This call's `mkdir` created it.
    ThisCall,
    /// It was already there; it is not this call's to remove.
    AlreadyThere,
}

/// Makes the Store's directory owner-only (`0700`) when it is absent and says
/// whether this call's own `mkdir` made it. One ownership rule for the Store's
/// directory, shared by backup restore and `store.create` (`make_empty`): a
/// `mkdir` that fails — `AlreadyExists`, when another caller made the
/// directory first, included — claims nothing.
pub fn make_private_directory(directory: &Path) -> io::Result<Made> {
    use std::os::unix::fs::DirBuilderExt;
    if directory.exists() {
        return Ok(Made::AlreadyThere);
    }
    fs::DirBuilder::new().mode(0o700).create(directory)?;
    Ok(Made::ThisCall)
}

/// Makes the Store's directory owner-only (`0700`, created as such when it is
/// absent), then checks the kernel guard for the Store file. A directory is
/// this call's own only when this call's `mkdir` returned success: an
/// installer-user or `mkdir` failure (`AlreadyExists`, when another caller
/// made the directory first, included) removes nothing, and a guard refusal —
/// which happens before any Store file exists — removes only that own
/// directory, non-recursively, so it cannot take another caller's Store.
pub fn prepare(destination: &Path) -> Result<(), String> {
    installer_user()?;
    let directory = destination
        .parent()
        .ok_or("the Store destination has no directory")?;
    let made =
        make_private_directory(directory).map_err(|error| error.to_string())? == Made::ThisCall;
    match crate::store::kernel_guard::check(destination) {
        Ok(_) => Ok(()),
        Err(reason) => {
            if made {
                // no Store file exists yet: this call's own directory, and
                // only while it still holds nothing
                let _ = fs::remove_dir(directory);
            }
            Err(reason.0)
        }
    }
}

/// macOS has only the native route, whose daemon runs as the user who
/// installs its Store (there is no root daemon to match); the daemon's own
/// check that it owns the Store file still holds.
#[cfg(target_os = "macos")]
fn installer_user() -> Result<(), String> {
    Ok(())
}
/// Refuses an installer that is not the daemons' user.
#[cfg(not(target_os = "macos"))]
fn installer_user() -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    // the owner of /proc/self is this process's effective user
    let uid = fs::metadata("/proc/self")
        .map_err(|error| format!("this process's user is unknown: {error}"))?
        .uid();
    if uid != DAEMON_UID {
        return Err(format!(
            "the Store install runs as user {uid}; it must run as user {DAEMON_UID}, the \
             daemons' user, which opens only a Store it owns"
        ));
    }
    Ok(())
}
