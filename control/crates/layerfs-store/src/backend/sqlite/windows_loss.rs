//! Verify and conditionally settle one native Windows mount registration.
use super::{invalid, selection, Local, Record, Result};
use layerfs_history::{
    GcIntent, GcIntentKind, GcScopeKind, HistoryCatalog, HistoryName, NamedSnapshot,
};
use layerfs_home::names::{is_workspace_id, HOST_ENVIRONMENT};
use layerfs_home::reply::outcome::refused;
use layerfs_persistence::{SqliteHandles, StoreSelection};
use layerfs_protocol::sdk::{hex, unhex, SdkRefusal};
use layerfs_store_service::history::gc_admission::windows_mount_owner;
use std::process::Child;

/// The launcher's private local Store and project pins. Dropping these
/// releases no GC registration and changes no file.
pub struct MountCustody {
    pub(super) local: Local,
    pub(super) project: String,
    pub(super) stack: [u8; 17],
    pub(super) _record: Record,
}

fn unavailable() -> SdkRefusal {
    refused(
        "Unavailable",
        "cannot check the original Windows mount registration",
    )
}

fn absent() -> SdkRefusal {
    refused(
        "Unresolved",
        "no unique matching live registration for this service and Workspace",
    )
}

impl MountCustody {
    /// The controller must own the original child, authenticated instance
    /// and private mount answer. A PID, timeout or lost RPC is insufficient.
    /// One call for one Workspace. No recovery of unpublished changes.
    pub fn release_after_exit(
        &self,
        child: &mut Child,
        instance: &[u8; 32],
        branch: &str,
        workspace: &str,
    ) -> Result<()> {
        match child.try_wait() {
            Ok(Some(status)) if !status.success() => {}
            Ok(Some(_)) => {
                return Err(refused(
                    "InvalidInput",
                    "the Windows service exited normally",
                ))
            }
            Ok(None) => return Err(refused("Busy", "the Windows service is still running")),
            Err(_) => return Err(refused("Unresolved", "Windows service exit is unknown")),
        }
        let workspace = workspace
            .split_once(':')
            .filter(|(host, id)| *host == HOST_ENVIRONMENT && is_workspace_id(id))
            .map(|(_, id)| id)
            .ok_or_else(|| refused("InvalidInput", "use the original host Workspace handle"))?;
        let key: [u8; 32] = unhex(workspace)
            .and_then(|v| v.try_into().ok())
            .ok_or_else(invalid)?;
        let handles = self.catalog(true)?;
        let rows = self.registered(&handles, branch)?;
        let owner = windows_mount_owner(child.id(), instance);
        let row = self.matching(&rows, branch, key, &owner)?;
        Self::release(&handles, row.clone())
    }

    pub(super) fn catalog(&self, write: bool) -> Result<SqliteHandles> {
        let StoreSelection::Sqlite(config) = selection(&self.local.file) else {
            return Err(invalid());
        };
        if write {
            SqliteHandles::open_writable(config, &self.local.binding, self.local.cursor)
        } else {
            SqliteHandles::open_read_only(config, &self.local.binding, self.local.cursor)
        }
        .map_err(|_| unavailable())
    }

    pub(super) fn registered(
        &self,
        handles: &SqliteHandles,
        branch: &str,
    ) -> Result<Vec<GcIntent>> {
        let project = HistoryName::new(&self.project).map_err(|_| invalid())?;
        let name = HistoryName::new(branch).map_err(|_| invalid())?;
        let catalog = &handles.history;
        let NamedSnapshot::Found(snapshot) = catalog
            .branch_snapshot_named(&project, &name)
            .map_err(|_| unavailable())?
        else {
            return Err(invalid());
        };
        if snapshot.branch.stack.to_bytes() != self.stack {
            return Err(invalid());
        }
        let scope = snapshot.branch.id.as_slice();
        let rows = catalog
            .gc_intents(GcScopeKind::Branch, scope)
            .map_err(|_| unavailable())?;
        if rows
            .iter()
            .any(|r| r.scope_kind != GcScopeKind::Branch || r.scope_id != scope)
        {
            return Err(absent());
        }
        Ok(rows)
    }

    pub(super) fn matching<'a>(
        &self,
        rows: &'a [GcIntent],
        branch: &str,
        key: [u8; 32],
        owner: &str,
    ) -> Result<&'a GcIntent> {
        let boot = format!("boot:unknown:ws:{}", hex(&key));
        let mut rows = rows.iter().filter(|r| r.workspace == Some(key));
        let row = rows.next().ok_or_else(absent)?;
        if rows.next().is_some()
            || row.kind != GcIntentKind::Mount
            || row.project.as_deref() != Some(&self.project)
            || row.branch.as_deref() != Some(branch)
            || row.uncertain
            || row.phase.is_some()
            || row.machine.is_some()
            || row.sandbox.is_some()
            || row.machine_incarnation.is_some()
            || row.sandbox_generation.is_some()
            || row.owner_runtime.as_deref() != Some(owner)
            || row.owner_boot.as_deref() != Some(&boot)
        {
            return Err(absent());
        }
        Ok(row)
    }

    pub(super) fn release(handles: &SqliteHandles, row: GcIntent) -> Result<()> {
        match handles.release_lost_windows_mount(row) {
            Ok(true) => Ok(()),
            Ok(false) => Err(absent()),
            Err(_) => Err(refused(
                "Unresolved",
                "Windows registration release unconfirmed, retain custody",
            )),
        }
    }
}
