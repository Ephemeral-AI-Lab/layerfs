//! Typed facade failures over the single existing control exchange owner.
use crate::internal::{Control, ControlFailure};
use layerfs_protocol::daemon::{ControlRefusal, Reply, Request};
use layerfs_protocol::sdk::SdkValue;
use std::fmt;

/// Original facade operation and its exact exchange or daemon refusal custody.
#[derive(Debug)]
pub struct OperationFailure {
    /// Exact selected operation; never replayed by the facade.
    pub request: Request,
    /// Original deciding cause and any retained publication knowledge.
    pub cause: OperationCause,
}
/// Distinct original failure boundaries of one facade operation.
// Clippy cannot size the recursive `Reply` (a traced answer boxes its inner
// reply), so it compares `Remote` with `Retained` alone; measured, `Reply`
// is the largest variant and the spread is within the lint's bound.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum OperationCause {
    /// Original transport/protocol phase, attempted flag, reply and fence.
    Exchange(Box<ControlFailure>),
    /// Original correlated daemon refusal; the channel may remain usable.
    Remote(ControlRefusal),
    /// A terminal operation stopped after effects; the daemon keeps its custody.
    Retained(Box<layerfs_protocol::daemon::TeardownCustody>),
    /// Original correlated reply that cannot supply the selected typed result.
    Unexpected(Reply),
}
pub fn exchange(control: &mut Control, request: Request) -> Result<Reply, Box<OperationFailure>> {
    let reply = control.call(request.clone());
    settled(request, reply)
}
/// [`exchange`] of `request` as a traced observation under the nonzero
/// `scope`: its own reply, and the daemon's telemetry of it when that fitted
/// beside the reply. A failure names `request` itself, as untraced.
pub fn exchange_traced(
    control: &mut Control,
    request: Request,
    scope: [u8; 32],
) -> Result<(Reply, Option<SdkValue>), Box<OperationFailure>> {
    let reply = control.call(Request::Observed {
        scope,
        request: Box::new(request.clone()),
        traced: true,
    });
    let (reply, telemetry) = match reply {
        Ok(Reply::Observed { reply, telemetry }) => (Ok(*reply), Some(telemetry)),
        reply => (reply, None),
    };
    settled(request, reply).map(|reply| (reply, telemetry))
}
/// The reply `request` was answered with, unless it refuses or retains it.
fn settled(
    request: Request,
    reply: Result<Reply, Box<ControlFailure>>,
) -> Result<Reply, Box<OperationFailure>> {
    let reply = reply.map_err(|cause| {
        Box::new(OperationFailure {
            request: request.clone(),
            cause: OperationCause::Exchange(cause),
        })
    })?;
    match reply {
        Reply::Refused(cause) => Err(Box::new(OperationFailure {
            request,
            cause: OperationCause::Remote(cause),
        })),
        Reply::Retained(custody) => Err(Box::new(OperationFailure {
            request,
            cause: OperationCause::Retained(custody),
        })),
        other => Ok(other),
    }
}
impl OperationFailure {
    pub fn unexpected(request: Request, reply: Reply) -> Box<Self> {
        Box::new(Self {
            request,
            cause: OperationCause::Unexpected(reply),
        })
    }
    /// The request was sent and no answer settles what it did, so its
    /// outcome is not known: an exchange that stopped after sending began,
    /// or an answer this call does not expect. A daemon refusal or a
    /// retained teardown is a known answer.
    pub fn attempted(&self) -> bool {
        match &self.cause {
            OperationCause::Exchange(exchange) => exchange.attempted,
            OperationCause::Unexpected(_) => true,
            OperationCause::Remote(_) | OperationCause::Retained(_) => false,
        }
    }
}
/// In plain words, never `Debug` text.
impl fmt::Display for OperationFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.cause {
            OperationCause::Exchange(exchange) => write!(f, "{exchange}"),
            OperationCause::Remote(refused) => f.write_str(&refused.detail),
            OperationCause::Retained(custody) => write!(
                f,
                "the Sandbox's daemon stopped the teardown at its {} step and keeps it",
                crate::route::daemon::refusal::stage_text(custody.stage)
            ),
            OperationCause::Unexpected(_) => write!(
                f,
                "the Sandbox's daemon answered something this call does not expect; {}",
                crate::OUTCOME_UNKNOWN
            ),
        }
    }
}
impl std::error::Error for OperationFailure {}
