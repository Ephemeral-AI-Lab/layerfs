//! The answer of one authenticated control call, retaining original delivery
//! failures.
use super::super::{Failure, Success};
use layerfs_protocol::{
    daemon::{Answer, Call, Reply},
    duplex::{ChannelError, Connection},
    provision::install::ControlError,
};
use std::fmt;
/// Original product operation, even when response encoding/delivery fails later.
#[derive(Debug)]
pub struct Served {
    pub call: Call,
    pub outcome: Result<Success, Failure>,
}
#[derive(Debug)]
pub enum ServeCause {
    Channel(ChannelError),
    Protocol(ControlError),
}
/// Failed kernel delivery is not rollback. A caller owns every retained receipt.
#[derive(Debug)]
pub struct ServeFailure {
    pub original: Option<Served>,
    pub received: Option<Vec<u8>>,
    pub cause: ServeCause,
    pub fence_error: Option<ChannelError>,
}
impl fmt::Display for ServeFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "kernel control: {:?}", self.cause)
    }
}
impl std::error::Error for ServeFailure {}

pub(crate) fn answer_call(
    connection: &mut Connection,
    call: Call,
    outcome: Result<Success, Failure>,
    telemetry: Option<layerfs_protocol::sdk::SdkValue>,
) -> Result<Served, Box<ServeFailure>> {
    let original = Served { call, outcome };
    let result = (|| {
        let reply = match &original.outcome {
            Ok(success) => success.reply.clone(),
            Err(Failure::Retained(custody)) => Reply::Retained(custody.clone()),
            Err(failure) => Reply::Refused(failure.wire()),
        };
        let id = original.call.id;
        let answer = match telemetry {
            None => Answer { id, reply }.encode(),
            // Telemetry that does not fit beside the reply gives way to a
            // short note, then to the plain reply; it never fails the answer.
            Some(telemetry) => [telemetry, crate::telemetry::oversized()]
                .into_iter()
                .find_map(|telemetry| {
                    Answer {
                        id,
                        reply: Reply::Observed {
                            reply: Box::new(reply.clone()),
                            telemetry,
                        },
                    }
                    .encode()
                    .ok()
                })
                .map_or_else(|| Answer { id, reply }.encode(), Ok),
        }
        .map_err(ServeCause::Protocol)?;
        connection.send.send(&answer).map_err(ServeCause::Channel)
    })();
    match result {
        Ok(()) => Ok(original),
        Err(cause) => Err(failed(connection, Some(original), None, cause)),
    }
}
fn failed(
    connection: &mut Connection,
    original: Option<Served>,
    received: Option<Vec<u8>>,
    cause: ServeCause,
) -> Box<ServeFailure> {
    let fence_error = if matches!(cause, ServeCause::Channel(_)) {
        None
    } else {
        connection.send.close().err()
    };
    Box::new(ServeFailure {
        original,
        received,
        cause,
        fence_error,
    })
}
