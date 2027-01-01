//! One shared TCP/Noise/Hello pipeline, retaining progress through every failure.
use super::startup::{hello, SandboxCause, SandboxPhase};
use crate::internal::Control;
use layerfs_protocol::{
    daemon::{DaemonPhase, DaemonStatus, HelloRequest},
    duplex::{initiate_observed, ChannelWork},
    ControlError,
};
use std::{
    net::{SocketAddr, TcpStream},
    time::Duration,
};

pub struct Startup {
    pub phase: SandboxPhase,
    pub control: Option<Control>,
    pub handshake: ChannelWork,
    pub observed: Option<DaemonStatus>,
}
impl Startup {
    pub fn new() -> Self {
        Self {
            phase: SandboxPhase::Validate,
            control: None,
            handshake: ChannelWork::default(),
            observed: None,
        }
    }
    pub fn connect(
        &mut self,
        endpoint: SocketAddr,
        wait: Duration,
        secret: &[u8; 32],
        peer: [u8; 32],
    ) -> Result<DaemonStatus, SandboxCause> {
        self.phase = SandboxPhase::Connect;
        let stream = TcpStream::connect_timeout(&endpoint, wait).map_err(SandboxCause::Io)?;
        stream
            .set_read_timeout(Some(wait))
            .map_err(SandboxCause::Io)?;
        stream
            .set_write_timeout(Some(wait))
            .map_err(SandboxCause::Io)?;
        self.phase = SandboxPhase::Authenticate;
        let start = initiate_observed(stream, secret, peer);
        self.handshake = start.work;
        self.control = Some(Control::new(start.result.map_err(SandboxCause::Channel)?));
        self.phase = SandboxPhase::Policy;
        self.control
            .as_ref()
            .expect("authenticated")
            .clear_io_waits()
            .map_err(SandboxCause::Channel)?;
        self.phase = SandboxPhase::Hello;
        let status = hello(
            self.control.as_mut().expect("authenticated"),
            HelloRequest {
                expected_instance: None,
            },
        )
        .map_err(SandboxCause::Control)?;
        self.observed = Some(status.clone());
        if status.phase != DaemonPhase::ControlReady {
            return Err(SandboxCause::Setup(ControlError("original startup phase")));
        }
        Ok(status)
    }
}
