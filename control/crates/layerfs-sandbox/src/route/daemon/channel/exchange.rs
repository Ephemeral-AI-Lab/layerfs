//! One attempted authenticated control exchange, retaining the original unknown.
use layerfs_protocol::{
    daemon::{Answer, BindTarget, Call, ControlCode, Reply, Request},
    duplex::{ChannelError, CloseHandle, Connection},
    provision::install::ControlError,
};
use std::fmt;
/// One sequential control connection. Concurrent callers may use separate channels.
pub struct Control {
    connection: Connection,
    next: u64,
    failed: bool,
    unknown: bool,
}
/// Exact point at which the original control exchange stopped.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ControlPhase {
    /// No send has entered.
    Encode,
    /// Original send was attempted.
    Send,
    /// Original reply was awaited once.
    Receive,
    /// Received correlation/result validation.
    Validate,
    /// Session end was acknowledged; its original local socket fence was attempted.
    Fence,
}
/// Original transport/protocol failure; a failed attempted request can have effects.
#[derive(Debug)]
pub enum ControlCause {
    /// Original authenticated channel failure.
    Channel(ChannelError),
    /// Original bounded record/correlation refusal.
    Protocol(ControlError),
}
/// Exact request and reply custody; neither a reconnect nor a reread settles it.
#[derive(Debug)]
pub struct ControlFailure {
    /// Original request/correlation.
    pub call: Call,
    /// Original stopping point.
    pub phase: ControlPhase,
    /// True once sending was attempted, even if no acknowledgement arrived.
    pub attempted: bool,
    /// Original received reply, retained when it failed correlation validation.
    pub received: Option<Answer>,
    /// Original failure.
    pub cause: ControlCause,
    /// Separately retained failed socket fence.
    pub fence_error: Option<ChannelError>,
}
impl Control {
    /// Takes a completed authenticated channel, including one used for installation.
    pub fn new(connection: Connection) -> Self {
        Self {
            connection,
            next: 1,
            failed: false,
            unknown: false,
        }
    }
    /// True once this connection cannot carry another call: an exchange
    /// failed on it, its session ended, or an application fence
    /// ([`Control::close_handle`]) shut its channel down. The pool closes it
    /// instead of lending it again, and a later call is refused before
    /// sending, so a quarantined connection is never reported as an attempt.
    pub fn is_failed(&self) -> bool {
        self.failed || self.connection.is_quarantined()
    }
    /// True when its last answer was a refusal whose outcome is unknown: the
    /// daemon ends the connection after one, so the pool does not lend it again.
    pub(super) fn answered_unknown(&self) -> bool {
        self.unknown
    }
    /// Sends one request record once and awaits the original reply once; no
    /// record follows the request, and the daemon reads none. Typed remote
    /// refusals are replies; failed delivery retains an unknown, never
    /// replays the command.
    pub fn call(&mut self, request: Request) -> Result<Reply, Box<ControlFailure>> {
        let call = Call {
            id: self.next,
            request,
        };
        let mut phase = ControlPhase::Encode;
        let mut attempted = false;
        let mut received = None;
        let result = (|| {
            if self.is_failed() {
                // a fence or an ended session may have quarantined the channel
                // after this owner's last call: nothing is sent on it
                self.failed = true;
                return Err(ControlCause::Channel(ChannelError::Quarantined));
            }
            let record = call.encode().map_err(ControlCause::Protocol)?;
            let next = self
                .next
                .checked_add(1)
                .ok_or(ControlCause::Protocol(ControlError(
                    "control correlation exhausted",
                )))?;
            self.next = next;
            phase = ControlPhase::Send;
            attempted = true;
            self.connection
                .send
                .send(&record)
                .map_err(ControlCause::Channel)?;
            phase = ControlPhase::Receive;
            let answer = Answer::decode(
                self.connection
                    .receive
                    .receive()
                    .map_err(ControlCause::Channel)?,
            )
            .map_err(ControlCause::Protocol)?;
            phase = ControlPhase::Validate;
            received = Some(answer);
            let answer = received.as_ref().expect("original answer");
            if answer.id != call.id || !matches_reply(&call.request, &answer.reply) {
                return Err(ControlCause::Protocol(ControlError(
                    "original control correlation or result",
                )));
            }
            let reply = match &answer.reply {
                Reply::Observed { reply, .. } => reply.as_ref(),
                reply => reply,
            };
            self.unknown =
                matches!(reply, Reply::Refused(cause) if cause.code == ControlCode::Unknown);
            if matches!(answer.reply, Reply::SessionEnded) {
                self.failed = true;
                phase = ControlPhase::Fence;
                // Quarantine the underlying owner as well: transferring it into
                // another Control cannot reset an ended duplex session.
                self.connection
                    .send
                    .close()
                    .map_err(ControlCause::Channel)?;
            }
            Ok(received.take().expect("checked original answer").reply)
        })();
        match result {
            Ok(reply) => Ok(reply),
            Err(cause) => {
                let fence_error = if attempted {
                    self.failed = true;
                    if matches!(cause, ControlCause::Channel(_)) {
                        None
                    } else {
                        self.connection.send.close().err()
                    }
                } else {
                    None
                };
                Err(Box::new(ControlFailure {
                    call,
                    phase,
                    attempted,
                    received,
                    cause,
                    fence_error,
                }))
            }
        }
    }
    /// Installs one sealed Store file through this same control owner without resetting
    /// correlation. Failed attempted installation retains its original failure and makes this
    /// owner terminal.
    pub fn install_file(
        &mut self,
        store: &layerfs_persistence::SealedStore,
        manifest: &layerfs_protocol::provision::manifest::StoreManifest,
    ) -> Result<layerfs_project::store::Installed, Box<layerfs_project::store::InstallFailure>>
    {
        if self.is_failed() {
            return Err(Box::new(layerfs_project::store::InstallFailure {
                source: store.path.clone(),
                manifest: manifest.clone(),
                phase: layerfs_protocol::provision::install::InstallPhase::Request,
                request_attempted: false,
                accepted: false,
                acknowledged: None,
                work: layerfs_project::store::InstallWork::default(),
                error: layerfs_project::store::InstallError::Channel(ChannelError::Quarantined),
                fence_error: None,
            }));
        }
        layerfs_project::store::install_file(store, manifest, &mut self.connection).inspect_err(
            |failure| {
                if failure.request_attempted {
                    self.failed = true;
                }
            },
        )
    }
    pub fn clear_io_waits(&self) -> Result<(), ChannelError> {
        self.connection.clear_io_waits()
    }
    /// A clone of this channel's socket for an application-owned fence
    /// (`daemon::fence`): it carries no send or replay capability, and
    /// shutting it down quarantines the channel.
    pub fn close_handle(&self) -> Result<CloseHandle, ChannelError> {
        self.connection.close_handle()
    }
    /// Transfers the original channel owner; no reconnect or failure reset occurs.
    pub fn into_connection(self) -> Connection {
        self.connection
    }
}
/// A control request the daemon may refuse with its SDK refusal: an Attach
/// that asks for writeback, an explicit target or `allow_other` (one it
/// cannot serve is `Unsupported`), and a Drain it could not finish.
pub(crate) fn refusable(request: &Request) -> bool {
    match request {
        Request::Mount {
            target, options, ..
        } => {
            matches!(target, BindTarget::Named { .. })
                || options.writeback
                || options.target.is_some()
                || options.allow_other
        }
        Request::Drain(_) => true,
        _ => false,
    }
}
fn matches_reply(request: &Request, reply: &Reply) -> bool {
    // only a traced request is answered with telemetry, around the reply it
    // would have had; without it when the two do not fit one record
    let reply = match (request, reply) {
        (Request::Observed { traced: true, .. }, Reply::Observed { reply, .. }) => reply.as_ref(),
        (_, reply) => reply,
    };
    let Ok(request) = request.without_observation() else {
        return false;
    };
    match (request, reply) {
        (_, Reply::Refused(_)) => true,
        (Request::EndSession, Reply::SessionEnded) => true,
        (Request::Sdk(_), Reply::Sdk(_) | Reply::SdkRefused(_)) => true,
        (Request::Hello(request), Reply::Hello(status)) => request
            .expected_instance
            .is_none_or(|expected| expected == status.instance),
        (
            Request::Mount {
                workspace, target, ..
            },
            Reply::Mounted {
                token,
                binding,
                ready,
            },
        ) => {
            token.workspace == *workspace
                && ready.as_deref().is_none_or(|ready| ready.token == *token)
                && match target {
                    BindTarget::Id(branch) => binding.branch.id == *branch,
                    BindTarget::Named { branch, .. } => binding.branch.name.as_str() == branch,
                }
        }
        (Request::Commit(_, _), Reply::Committed { .. } | Reply::Conflict(_)) => true,
        (Request::Status(token), Reply::Status(status)) => *token == status.token,
        (request, Reply::SdkRefused(_)) if refusable(request) => true,
        (Request::Drain(token), Reply::Drained(drained)) => token == drained,
        (Request::RevokeForUnmount(token), Reply::Revoked(revoked, _)) => token == revoked,
        (
            Request::ResumeRelease(token) | Request::DetachRevoked(token, _),
            Reply::UnmountPending(closed, _),
        ) => token == closed,
        (
            Request::ResumeRelease(token) | Request::DetachRevoked(token, _),
            Reply::ForceUnmounted(closed),
        ) => *token == closed.token,
        // A logical Close of an entry with no kernel connection is the same
        // terminal success (#538).
        (Request::DetachRevoked(token, _), Reply::Unmounted(closed, _)) => *token == *closed,
        _ => false,
    }
}

/// In plain words, never `Debug` text: where the exchange stopped, its
/// cause, whether the request was sent (then its outcome is not known) and
/// a failed connection fence.
impl fmt::Display for ControlFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let at = match self.phase {
            ControlPhase::Encode => "before anything was sent",
            ControlPhase::Send => "while the request was sent",
            ControlPhase::Receive => "while its answer was awaited",
            ControlPhase::Validate => "because its answer did not match the request",
            ControlPhase::Fence => "while the connection was closed",
        };
        write!(f, "the connection to the Sandbox's daemon failed {at}: ")?;
        match &self.cause {
            ControlCause::Channel(error) => write!(f, "{error}")?,
            ControlCause::Protocol(error) => write!(f, "{error}")?,
        }
        if self.attempted {
            write!(f, "; {}", crate::OUTCOME_UNKNOWN)?;
        }
        if let Some(error) = &self.fence_error {
            write!(f, "; closing the connection also failed: {error}")?;
        }
        Ok(())
    }
}
impl std::error::Error for ControlFailure {}
