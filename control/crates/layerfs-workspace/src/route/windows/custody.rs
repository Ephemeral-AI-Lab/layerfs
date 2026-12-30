//! CLI-only controller custody. The process owner starts with a new
//! directory and records authority before asking the service for a bind.
//! Only the corresponding successful offer can supply the second receipt.
use super::{authority::Controller, WindowsNfsSession};
use layerfs_home::secret::{windows::ControllerRecords, wipe};
use layerfs_home::{
    disk, json,
    record::token::random,
    reply::outcome::{refused, with_next, Outcome},
};
use layerfs_protocol::sdk::{hex, SdkRefusal, SdkValue};
use layerfs_store::backend::sqlite::release_cli_loss;
use std::{fs, path::Path};

fn invalid() -> SdkRefusal {
    refused(
        "InvalidInput",
        "expected the native host Workspace id returned by mount",
    )
}

fn unavailable() -> SdkRefusal {
    refused(
        "Unavailable",
        "cannot verify the private Windows controller record for this user and Home",
    )
}

fn start(home: &Path, project: &str, branch: &str, writable: bool) -> Outcome {
    if branch == "main" {
        return Err(refused("InvalidInput", "mount an existing task Branch"));
    }
    // The Workspace id selects one loopback address. A collision is
    // a refusal, never a request to try a second address.
    let bytes = random()?;
    let id = hex(&bytes);
    let root = home.parent().ok_or_else(unavailable)?;
    let (session, place) = WindowsNfsSession::start_with(root, project, Some(&id), |installed| {
        if installed != home {
            return Err(unavailable());
        }
        let place = ControllerRecords::create(home, &id)?;
        Ok((place.runtime(), place))
    })?;
    let client = wipe::Guard::new(session.authority(bytes), true);
    place.save_client(client.get())?;
    let held = |why| with_next(why, "workspace", SdkValue::text(format!("host:{id}")));
    let result = with_input(client.take(), |input| {
        super::mount(input, project, branch, writable)
    })
    .map_err(held)?;
    let uncertain = |_| {
        held(refused(
            "Unresolved",
            "the Windows offer lacks a verified private receipt. Retain the runtime",
        ))
    };
    let registration = session
        .registration(&place, branch, bytes)
        .map_err(uncertain)?;
    let binding = SdkValue::map([
        ("registration", registration.evidence()),
        ("late_umnt", SdkValue::Bool(super::owner::standalone())),
        ("path", result.get("path").cloned().ok_or_else(unavailable)?),
        (
            "nfs_port",
            result.get("port").cloned().ok_or_else(unavailable)?,
        ),
        (
            "namespace",
            result.get("namespace").cloned().ok_or_else(unavailable)?,
        ),
        (
            "mount",
            result.get("mount").cloned().ok_or_else(unavailable)?,
        ),
    ]);
    let binding = wipe::Guard::new(binding, true);
    place.save_binding(binding.get()).map_err(uncertain)?;
    // Exercise the installed redirector once. A server offer alone cannot
    // establish client access. Keep both receipts if access is uncertain.
    let path = result.get_text("path").ok_or_else(unavailable)?;
    if !fs::metadata(path).is_ok_and(|entry| entry.is_dir()) {
        return Err(held(refused(
            "Unresolved",
            "Windows could not verify the offered UNC directory. Retain the Workspace and inspect its status",
        )));
    }
    registration.settle_peers(home, project, |peer, released| {
        super::owner::drain_peer(root, peer, released);
    });
    // Releasing the startup guard permits idle exit only after the last
    // binding is gone. It does not disconnect the Windows NFS client.
    drop(session);
    Ok(result)
}

fn with_input(value: SdkValue, operation: impl FnOnce(&str) -> Outcome) -> Outcome {
    let input = json::print(&value);
    wipe::value(value);
    let result = operation(&input);
    wipe::text(input);
    result
}

fn run(
    home: &Path,
    ws: &str,
    external: Option<&str>,
    writers: Option<&str>,
    operation: impl FnOnce(&str) -> Outcome,
) -> Outcome {
    if let Some(input) = external {
        if writers.is_some() {
            return Err(refused("InvalidInput", "use one private input for Commit"));
        }
        return operation(input);
    }
    let id = ws.strip_prefix("host:").ok_or_else(invalid)?;
    let place = ControllerRecords::open(home, id)?;
    let source = wipe::Guard::new(place.load()?, true);
    Controller::check_local(source.get(), ws).map_err(|_| unavailable())?;
    let value = match writers {
        Some(names) => {
            let paths = json::parse(names).map_err(|_| {
                refused(
                    "InvalidInput",
                    "provide a JSON array of quiesced writer paths",
                )
            })?;
            disk::with_field(source.take(), "flush_files", paths)
        }
        None => source.take(),
    };
    with_input(value, operation)
}

/// One call on this installation. Explicit private input is authoritative,
/// even when invalid. Only absence selects local Windows credential custody.
pub struct WindowsCalls<'a> {
    home: &'a Path,
    external: Option<&'a str>,
}

impl<'a> WindowsCalls<'a> {
    /// Select the controller before touching a local receipt or a service.
    pub fn new(home: &'a Path, external: Option<&'a SdkValue>) -> Self {
        Self {
            home,
            external: external.map(|value| match value {
                SdkValue::Text(text) => text.as_str(),
                _ => "",
            }),
        }
    }

    /// Offer an export with a caller-owned controller, or start a private service.
    pub fn mount(&self, project: &str, branch: &str, writable: bool) -> Outcome {
        match self.external {
            Some(source) => super::mount(source, project, branch, writable),
            None => start(self.home, project, branch, writable),
        }
    }

    /// Observe one binding in the selected service.
    pub fn status(&self, ws: &str, observe: bool) -> Outcome {
        run(self.home, ws, self.external, None, |source| {
            super::status(source, ws, observe)
        })
    }

    /// Rename within the existing, verified UNC export.
    pub fn rename(&self, ws: &str, path: &str, name: &str) -> Outcome {
        run(self.home, ws, self.external, None, |source| {
            super::rename(source, ws, path, name)
        })
    }

    /// Publish once. Local writers arrive as a private JSON list, never on argv.
    pub fn commit(
        &self,
        events: &mut layerfs_home::reply::events::Events<'_>,
        ws: &str,
        message: Option<&str>,
        caller: Option<&str>,
        attempt: Option<&str>,
        writers: Option<&str>,
    ) -> Outcome {
        run(self.home, ws, self.external, writers, |source| {
            super::commit_attempt(events, source, ws, message, caller, attempt)
        })
    }

    /// Confirm caller closure or end a previously drained binding.
    pub fn unmount(&self, ws: &str, confirm: bool) -> Outcome {
        run(self.home, ws, self.external, None, |source| {
            let mut why = match super::unmount(source, ws, confirm) {
                Err(error) if self.external.is_none() && error.code == "Unavailable" => error,
                other => return other,
            };
            let Some(id) = ws.strip_prefix("host:") else {
                return Err(why);
            };
            let note = match release_cli_loss(self.home, id, None) {
                Ok(Some(receipt)) => {
                    if let Some(root) = self.home.parent() {
                        super::owner::drain_peer(root, id, receipt);
                    }
                    ". Released only the lost registration. Unmount remains unconfirmed"
                }
                Ok(None) => "",
                Err(_) => ". Registration release unconfirmed. Retain the runtime",
            };
            why.message.push_str(note);
            Err(why)
        })
    }
}
