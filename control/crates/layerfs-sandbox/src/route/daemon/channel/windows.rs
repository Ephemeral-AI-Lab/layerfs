//! Match the entire attempted Windows attachment, including the access
//! mode and the letter. Control quarantines a mismatched answer once.
use layerfs_protocol::daemon::{WindowsNfsControl, WindowsNfsReply, WindowsNfsStep};

pub(super) fn matches(offer: &WindowsNfsControl, result: &WindowsNfsReply) -> bool {
    if offer.token != result.token || result.mount == 0 {
        return false;
    }
    if result.cleaned {
        return matches!(offer.step, WindowsNfsStep::UnmountUnc(mount)
            if mount == result.mount && result.endpoint.is_none() && result.unmount_replies.is_none());
    }
    if result.unmount_replies.is_some() {
        return matches!(offer.step,WindowsNfsStep::ObserveUnc(mount)if mount==result.mount && result.endpoint.is_none());
    }
    match (offer.step, result.endpoint.as_ref()) {
        (WindowsNfsStep::ReadOnly, Some(endpoint)) => {
            !endpoint.unc && endpoint.letter.is_none() && endpoint.read_only
        }
        (WindowsNfsStep::ReadWrite, Some(endpoint)) => {
            !endpoint.unc && endpoint.letter.is_none() && !endpoint.read_only
        }
        (WindowsNfsStep::Discover { letter, read_only }, Some(endpoint)) => {
            !endpoint.unc && endpoint.letter == Some(letter) && endpoint.read_only == read_only
        }
        (WindowsNfsStep::ForRename(mount), Some(endpoint)) => {
            result.mount == mount
                && endpoint.unc
                && endpoint.letter.is_none()
                && !endpoint.read_only
                && result.unc_root().is_ok()
        }
        (WindowsNfsStep::Unc { read_only }, Some(endpoint)) => {
            endpoint.unc
                && endpoint.letter.is_none()
                && endpoint.read_only == read_only
                && result.unc_root().is_ok()
        }
        (
            WindowsNfsStep::Finish(mount)
            | WindowsNfsStep::ClosedUnc(mount)
            | WindowsNfsStep::UnmountUnc(mount)
            | WindowsNfsStep::Detached { mount, .. },
            None,
        ) => result.mount == mount,
        _ => false,
    }
}

/// Verify the running foreground service before admitting a Workspace call.
/// A stamp alone cannot distinguish two different files made at the same
/// revision. A matching file alone says nothing about the controller's
/// own build. An unmarked installation cannot establish a release pair.
pub fn installed_service(
    build: &layerfs_protocol::daemon::DaemonBuild,
) -> Result<(), &'static str> {
    use layerfs_protocol::daemon::DaemonBuild;
    let Some((commit, dirty)) = DaemonBuild::commit_of(&build.stamp) else {
        return Err("Windows service build stamp unavailable");
    };
    if option_env!("LAYERFS_BUILD_COMMIT") != Some(commit)
        || option_env!("LAYERFS_BUILD_DIRTY") != Some(if dirty { "true" } else { "false" })
    {
        return Err("Windows service build stamp differs from this controller");
    }
    let digest =
        companion_digest().map_err(|_| "Windows service build companion missing or unreadable")?;
    if digest != build.sha256 {
        return Err("Windows service build companion differs from the running service");
    }
    Ok(())
}

// Hash the current package's companion, never a path from the envelope,
// the process search path or the peer. One open, bounded memory. A cached
// result keyed by path, length or mtime could accept a replaced package.
fn companion_digest() -> std::io::Result<[u8; 32]> {
    use sha2::{Digest, Sha256};
    use std::io::{self, Read};
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

    const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const REPARSE_POINT: u32 = 0x400;
    let path = std::env::current_exe()?.with_file_name("layerfs-service.exe");
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1) // FILE_SHARE_READ
        .custom_flags(OPEN_REPARSE_POINT)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.file_attributes() & REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid Windows service companion",
        ));
    }
    let mut digest = Sha256::new();
    let mut buffer = [0; 32 * 1024];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            return Ok(digest.finalize().into());
        }
        digest.update(&buffer[..n]);
    }
}

/// Observe only the service child the controller already owns. A timeout
/// or an unreadable status leaves the child and its files in caller custody.
pub fn wait_service(
    child: &mut std::process::Child,
    budget: std::time::Duration,
) -> Option<std::process::ExitStatus> {
    layerfs_os::process::wait(
        std::time::Instant::now() + budget,
        std::time::Duration::from_millis(25),
        || child.try_wait(),
    )
    .ok()
    .flatten()
}
