//! Causes of a failure on the ordinary worker request, before public error mapping.
use super::frame::FrameFailure;
use layerfs_protocol::sdk::SdkRefusal;
use std::io::ErrorKind;

/// Where a worker request failed. A refusal frame is distinct from losing the answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadCause {
    /// A connect, hello or answer wait expired.
    Timeout,
    /// The connection ended without a usable answer.
    Lost,
    /// A refusal, including a preflight check or a refusal sent by the worker.
    Refused,
}

impl ReadCause {
    pub(super) fn io(error: &std::io::Error) -> Self {
        match error.kind() {
            ErrorKind::TimedOut | ErrorKind::WouldBlock => Self::Timeout,
            _ => Self::Lost,
        }
    }

    pub(super) fn frame(error: &FrameFailure) -> Self {
        match error {
            FrameFailure::Io(error) => Self::io(error),
            FrameFailure::Invalid(_) => Self::Lost,
        }
    }

    pub(super) fn failure(self, refusal: SdkRefusal) -> ReadFailure {
        ReadFailure {
            cause: self,
            refusal,
        }
    }
}

/// A worker failure retaining the transport cause alongside the original refusal.
#[derive(Debug)]
pub struct ReadFailure {
    /// Observed at the socket or the response frame.
    pub cause: ReadCause,
    /// The refusal ordinary callers receive.
    pub refusal: SdkRefusal,
}

impl ReadFailure {
    /// Failed to plan a route or find its recorded worker.
    pub fn route(refusal: SdkRefusal) -> Self {
        let cause = match refusal.code.as_str() {
            "Unavailable" | "Unknown" => ReadCause::Lost,
            _ => ReadCause::Refused,
        };
        cause.failure(refusal)
    }

    /// The public Workspace listing reason.
    pub fn reason(&self) -> &'static str {
        match self.cause {
            ReadCause::Timeout => "timeout",
            ReadCause::Lost => "lost",
            ReadCause::Refused if self.refusal.code == "Busy" => "busy",
            ReadCause::Refused => "refused",
        }
    }
}
