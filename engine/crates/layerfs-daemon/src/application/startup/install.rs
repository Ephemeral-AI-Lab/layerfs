//! Exact one-time installation admission and original Store-to-Service transfer.
use super::super::{Application, ApplicationError, ConnectionFailure};
use crate::install::outcome::StoreSettings;
use layerfs_protocol::daemon::DaemonPhase;
use layerfs_protocol::{
    duplex::Connection,
    provision::{
        install::{InstallPhase, InstallRefusal, InstallReply, RefusalKind},
        manifest::StoreManifest,
    },
};
use layerfs_storage::ReservationBlocks;

impl Application {
    pub(crate) fn install(
        &self,
        connection: &mut Connection,
        manifest: StoreManifest,
        slot: usize,
        fence: Option<layerfs_protocol::duplex::fence::Fence>,
    ) -> Result<bool, ConnectionFailure> {
        let admitted = {
            let mut state = self.state.lock();
            match state.startup.phase {
                DaemonPhase::InstallPending => {
                    state.startup.phase = DaemonPhase::Installing;
                    true
                }
                _ => false,
            }
        };
        if !admitted {
            let refusal = InstallReply::Refused(InstallRefusal {
                phase: InstallPhase::Request,
                kind: RefusalKind::Exists,
                claim_acknowledged: false,
                written: 0,
                published: false,
                os_code: None,
                detail: "one original installer already admitted; no resume/replay".into(),
            });
            let bytes = refusal.encode().map_err(|cause| ConnectionFailure {
                slot,
                received: None,
                original: None,
                cause: ApplicationError::Protocol(cause),
                fence_error: None,
                diagnostic_error: None,
            })?;
            connection
                .send
                .send(&bytes)
                .map_err(|cause| ConnectionFailure {
                    slot,
                    received: None,
                    original: None,
                    cause: ApplicationError::Channel(cause),
                    fence_error: None,
                    diagnostic_error: None,
                })?;
            connection.send.close().map_err(|cause| ConnectionFailure {
                slot,
                received: None,
                original: None,
                cause: ApplicationError::Channel(cause),
                fence_error: None,
                diagnostic_error: None,
            })?;
            return Ok(false);
        }
        // Only an admitted Store transfer may outlive the reserved handshake.
        drop(fence);
        let l = self.setup.limits;
        let settings = StoreSettings {
            workspace_capacity: l.namespaces as usize,
            cache_bytes: usize::try_from(l.cache_bytes).map_err(|_| self.refused(slot))?,
            reservations: ReservationBlocks::default(),
        };
        let result = crate::install::receive_install_manifest(
            connection,
            std::path::Path::new(match &self.setup.store {
                layerfs_protocol::DaemonStore::Sqlite { locator, .. } => locator.as_str(),
                layerfs_protocol::DaemonStore::Postgres { .. } => "",
            }),
            settings,
            manifest,
        );
        let mut state = self.state.lock();
        match result {
            Ok(installed) => {
                state.startup.service = Some(super::serving::service(
                    installed.opened.store.clone(),
                    &self.owner,
                    self.kernel.as_ref(),
                    self.export.as_ref(),
                    l.serial_low_water,
                    &self.setup.overlay,
                    &self.quiet,
                ));
                state.startup.installed = Some(installed);
                state.startup.phase = DaemonPhase::ControlReady;
                self.changed.notify_all();
                Ok(true)
            }
            Err(failure) => {
                // Only the original final-ack boundary establishes completed
                // Branch/root validation. Open/published alone is insufficient.
                let ready = failure.phase == InstallPhase::Reply
                    && failure.published
                    && failure
                        .manifest
                        .as_ref()
                        .is_some_and(|m| m.daemon_sqlite.is_some())
                    && failure.opened.is_some();
                if ready {
                    let opened = failure.opened.as_ref().expect("validated original Store");
                    state.startup.service = Some(super::serving::service(
                        opened.store.clone(),
                        &self.owner,
                        self.kernel.as_ref(),
                        self.export.as_ref(),
                        l.serial_low_water,
                        &self.setup.overlay,
                        &self.quiet,
                    ));
                    state.startup.phase = DaemonPhase::ControlReady;
                } else {
                    state.startup.phase = DaemonPhase::Retained;
                }
                state.startup.install_failure = Some(failure);
                self.changed.notify_all();
                // The original installer already owns its reply/fence result.
                // Keep it in startup custody, and stop this conversation once.
                Ok(false)
            }
        }
    }
    /// An install refused before any effect: a `cache_bytes` wider than `usize`.
    fn refused(&self, slot: usize) -> ConnectionFailure {
        ConnectionFailure {
            slot,
            received: None,
            original: None,
            cause: ApplicationError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "cache bytes",
            )),
            fence_error: None,
            diagnostic_error: None,
        }
    }
}
