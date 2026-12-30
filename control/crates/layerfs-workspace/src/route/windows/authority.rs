//! Per-call native controller authority. Explicit controller input stays
//! on the private channel. Local CLI custody opens its own sealed records.
use layerfs_history::WorkspaceId;
use layerfs_home::names::{is_workspace_id, StoreName};
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_protocol::daemon::{DaemonPhase, HelloRequest, Reply, Request, WorkspaceToken};
use layerfs_protocol::duplex;
use layerfs_protocol::sdk::{hex, unhex, SdkRefusal, SdkValue};
use layerfs_sandbox::{
    internal::{installed_service, Control},
    WorkspaceApi,
};
use std::net::{Ipv4Addr, TcpStream};
use std::time::Duration;

fn invalid() -> SdkRefusal {
    refused(
        "InvalidInput",
        "expected one private Windows NFS controller envelope for this operation",
    )
}

fn bytes(value: &SdkValue, name: &str) -> Result<[u8; 32], SdkRefusal> {
    let text = value
        .get_text(name)
        .filter(|value| is_workspace_id(value))
        .ok_or_else(invalid)?;
    unhex(text)
        .and_then(|v| v.try_into().ok())
        .filter(|b| *b != [0; 32])
        .ok_or_else(invalid)
}

/// A live authority, with no Debug or printable credentials.
pub(super) struct Controller {
    port: u16,
    client: [u8; 32],
    server: [u8; 32],
    instance: [u8; 32],
    pub store: StoreName,
    pub id: WorkspaceId,
    namespace: Option<i64>,
    mount: Option<u64>,
}

impl Controller {
    /// A controller provides the Store alias and a fresh Workspace id even
    /// before Bind. A bound request pins the original positive namespace.
    pub fn read(source: &str) -> Result<Self, SdkRefusal> {
        let (who, _) = Self::parse(source, false)?;
        Ok(who)
    }

    /// Only Commit accepts the private, complete set of quiesced writers.
    pub fn for_commit(source: &str) -> Result<(Self, Option<Vec<String>>), SdkRefusal> {
        Self::parse(source, true)
    }

    fn parse(source: &str, commit: bool) -> Result<(Self, Option<Vec<String>>), SdkRefusal> {
        let parsed = layerfs_home::secret::wipe::Guard::new(
            layerfs_home::json::parse(source).map_err(|_| invalid())?,
            true,
        );
        Self::from_value(parsed.get(), commit)
    }

    pub(super) fn check_local(value: &SdkValue, ws: &str) -> Result<(), SdkRefusal> {
        let (who, _) = Self::from_value(value, false)?;
        who.binding(ws)?;
        who.mount()?;
        Ok(())
    }

    fn from_value(
        value: &SdkValue,
        commit: bool,
    ) -> Result<(Self, Option<Vec<String>>), SdkRefusal> {
        let SdkValue::Map(fields) = value else {
            return Err(invalid());
        };
        // The home parser already rejects duplicate names.
        for (name, _) in fields {
            if commit && name == "flush_files" {
                continue;
            }
            if !matches!(
                name.as_str(),
                "port"
                    | "client"
                    | "server"
                    | "instance"
                    | "store"
                    | "workspace"
                    | "namespace"
                    | "mount"
            ) {
                return Err(invalid());
            }
        }
        let namespace = match value.get("namespace") {
            None => None,
            Some(SdkValue::Int(id)) if *id > 0 => Some(*id),
            _ => return Err(invalid()),
        };
        let mount = match value.get("mount") {
            None => None,
            Some(SdkValue::Text(id)) if namespace.is_some() => Some(
                id.parse::<u64>()
                    .ok()
                    .filter(|v| *v != 0 && v.to_string() == *id)
                    .ok_or_else(invalid)?,
            ),
            _ => return Err(invalid()),
        };
        let files = match value.get("flush_files") {
            None => None,
            Some(SdkValue::List(names)) if mount.is_some() && !names.is_empty() => {
                let mut files = Vec::new();
                for name in names {
                    match name {
                        SdkValue::Text(path) if !path.is_empty() => files.push(path.clone()),
                        _ => return Err(invalid()),
                    }
                }
                Some(files)
            }
            _ => return Err(invalid()),
        };
        let who = Self {
            port: value
                .get_int("port")
                .and_then(|n| u16::try_from(n).ok())
                .filter(|n| *n != 0)
                .ok_or_else(invalid)?,
            client: bytes(value, "client")?,
            server: bytes(value, "server")?,
            instance: bytes(value, "instance")?,
            store: StoreName::parse(value.get_text("store").ok_or_else(invalid)?)
                .map_err(|_| invalid())?,
            id: WorkspaceId::from_authority(bytes(value, "workspace")?).map_err(|_| invalid())?,
            namespace,
            mount,
        };
        Ok((who, files))
    }

    pub fn handle(&self) -> String {
        format!("host:{}", hex(&self.id.to_bytes()))
    }

    pub fn unbound(&self, store: &str) -> Result<(), SdkRefusal> {
        if self.namespace.is_some() || self.store.as_str() != store {
            return Err(invalid());
        }
        Ok(())
    }

    pub fn binding(&self, handle: &str) -> Result<WorkspaceToken, SdkRefusal> {
        if self.handle() != handle {
            return Err(invalid());
        }
        Ok(WorkspaceToken {
            workspace: self.id,
            namespace: self.namespace.ok_or_else(invalid)?,
        })
    }

    pub fn mount(&self) -> Result<u64, SdkRefusal> {
        self.mount.ok_or_else(invalid)
    }

    /// One loopback connection per call. The caller must already know the
    /// process incarnation from its first authenticated startup observation.
    /// No dial or operation is replayed. A lost reply stays unsettled.
    pub fn run(&self, operation: impl FnOnce(&mut WorkspaceApi<'_>) -> Outcome) -> Outcome {
        let endpoint = (Ipv4Addr::LOCALHOST, self.port).into();
        let wait = Duration::from_secs(10);
        let unavailable = |_| {
            refused(
                "Unavailable",
                "the native Windows controller endpoint is unavailable",
            )
        };
        let stream = TcpStream::connect_timeout(&endpoint, wait).map_err(unavailable)?;
        stream.set_read_timeout(Some(wait)).map_err(unavailable)?;
        stream.set_write_timeout(Some(wait)).map_err(unavailable)?;
        let connection = duplex::initiate(stream, &self.client, self.server)
            .map_err(|_| refused("Unavailable", "the private Windows daemon handshake failed"))?;
        let mut control = Control::new(connection);
        let result = match control.call(Request::Hello(HelloRequest {
            expected_instance: Some(self.instance),
            wait_for_store: false,
        })) {
            Ok(Reply::Hello(status))
                if status.instance == self.instance
                    && status.phase == DaemonPhase::ControlReady =>
            {
                // Even a correctly authenticated, live instance can belong
                // to an older installation. Never take over its Workspaces.
                if let Err(reason) = installed_service(&status.build) {
                    Err(refused("Unavailable", reason))
                } else if control.clear_io_waits().is_err() {
                    Err(refused(
                        "Unavailable",
                        "cannot prepare the authenticated channel",
                    ))
                } else {
                    // Limit startup only. A Commit takes its own time.
                    operation(&mut WorkspaceApi::from_control(&mut control))
                }
            }
            _ => Err(refused(
                "Unavailable",
                "the selected Windows daemon did not confirm its instance and readiness",
            )),
        };
        if !control.is_failed() {
            let _ = control.call(Request::EndSession);
        }
        result
    }
}
