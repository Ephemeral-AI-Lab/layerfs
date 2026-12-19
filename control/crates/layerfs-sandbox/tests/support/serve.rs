//! One control call served by a `Service` directly, as a daemon's connection
//! worker serves it: decode, execute once, answer. Only the daemon's public
//! API is used, so the product keeps no route for a test alone.
use layerfs_content::filesystem::FilesystemRootId;
use layerfs_daemon::workspace::{Failure, ServeCause, ServeFailure, Served, Service, Success};
use layerfs_history::BranchSnapshot;
use layerfs_overlay::Capture;
use layerfs_protocol::{
    daemon::{Answer, Call, Reply, Request},
    duplex::Connection,
};
use layerfs_storage::Save;
use layerfs_store_service::store::CommitError;

/// Receives one call and executes it once with a caller-owned Content
/// producer for Commit; no hidden serving or reconnect loop.
pub fn serve_one(
    service: &Service,
    connection: &mut Connection,
    construct: impl FnOnce(&Save<'_>, Capture, &BranchSnapshot) -> Result<FilesystemRootId, CommitError>,
) -> Result<Served, Box<ServeFailure>> {
    let call = receive_call(connection)?;
    let outcome = service.execute(&call.request, construct);
    answered(service, connection, call, outcome)
}

/// Receives one ordinary control without inventing a Commit producer.
pub fn serve_one_control(
    service: &Service,
    connection: &mut Connection,
) -> Result<Served, Box<ServeFailure>> {
    let call = receive_call(connection)?;
    let outcome = service.execute_control(&call.request);
    answered(service, connection, call, outcome)
}

/// Sends the reply, then hands a Commit's Workspace the reclamation its
/// answer released.
fn answered(
    service: &Service,
    connection: &mut Connection,
    call: Call,
    outcome: Result<Success, Failure>,
) -> Result<Served, Box<ServeFailure>> {
    let committed = match &call.request {
        Request::Commit(control) => Some(control.token),
        _ => None,
    };
    let served = answer(connection, call, outcome);
    if let Some(token) = committed {
        service.reclaim_after_commit(token);
    }
    served
}

fn receive_call(connection: &mut Connection) -> Result<Call, Box<ServeFailure>> {
    let mut received = None;
    let result = (|| {
        let bytes = connection.receive.receive().map_err(ServeCause::Channel)?;
        Call::decode(bytes).map_err(|cause| {
            received = Some(bytes.to_vec());
            ServeCause::Protocol(cause)
        })
    })();
    result.map_err(|cause| failed(connection, None, received, cause))
}

/// The reply of `outcome`, without observation telemetry.
fn answer(
    connection: &mut Connection,
    call: Call,
    outcome: Result<Success, Failure>,
) -> Result<Served, Box<ServeFailure>> {
    let original = Served { call, outcome };
    let result = (|| {
        let reply = match &original.outcome {
            Ok(success) => success.reply.clone(),
            Err(Failure::Retained(custody)) => Reply::Retained(custody.clone()),
            Err(failure) => Reply::Refused(failure.wire()),
        };
        let answer = Answer {
            id: original.call.id,
            reply,
        }
        .encode()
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
