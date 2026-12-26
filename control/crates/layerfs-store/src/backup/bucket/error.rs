//! Unknown outcomes are never replayed.
use std::fmt;

/// Why a remote operation did not complete.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RemoteError {
    /// Bad input or configuration; nothing was sent.
    Invalid(String),
    /// The provider could not be reached; no request byte was sent.
    Unavailable(String),
    /// A cancelled operation did not send this request.
    Cancelled,
    /// The provider answered with a failure status and error code.
    Refused { status: u16, code: String },
    /// The named file is absent from the remote.
    Missing,
    /// The file is larger than this provider or layout allows.
    TooLarge { bytes: u64, max: u64 },
    /// Downloaded bytes do not match their recorded size or sha256.
    Integrity(String),
    /// A local file operation failed.
    Local(String),
    /// A request was sent and its outcome is unknown. It is never resent.
    Uncertain(String),
    /// The build or provider lacks a required capability.
    Unsupported(String),
    /// Stopped at the caller's request.
    Stopped,
}

impl fmt::Display for RemoteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(why) => write!(f, "invalid remote request: {why}"),
            Self::Unavailable(why) => write!(f, "remote unavailable (nothing sent): {why}"),
            Self::Cancelled => f.write_str("remote request cancelled before send"),
            Self::Refused { status, code } => write!(f, "remote refused: HTTP {status} {code}"),
            Self::Missing => f.write_str("remote file missing"),
            Self::TooLarge { bytes, max } => {
                write!(f, "file of {bytes} bytes exceeds the remote's {max}")
            }
            Self::Integrity(why) => write!(f, "remote file integrity: {why}"),
            Self::Local(why) => write!(f, "local file: {why}"),
            Self::Uncertain(why) => write!(f, "remote outcome unknown (not resent): {why}"),
            Self::Unsupported(why) => write!(f, "unsupported: {why}"),
            Self::Stopped => f.write_str("stopped"),
        }
    }
}

impl std::error::Error for RemoteError {}

/// A local file error, with what was being done.
pub(crate) fn local(doing: &str, error: std::io::Error) -> RemoteError {
    RemoteError::Local(format!("{doing}: {error}"))
}
