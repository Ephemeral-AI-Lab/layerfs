//! Match the entire attempted Windows attachment, including the access
//! mode and the letter. Control quarantines a mismatched answer once.
use layerfs_protocol::daemon::{WindowsNfsControl, WindowsNfsReply, WindowsNfsStep};

pub(super) fn matches(offer: &WindowsNfsControl, result: &WindowsNfsReply) -> bool {
    if offer.token != result.token || result.mount == 0 {
        return false;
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
            | WindowsNfsStep::Detached { mount, .. },
            None,
        ) => result.mount == mount,
        _ => false,
    }
}
