//! A later invocation cannot reconstruct the original Child. The foreground
//! service holds its session guard open through process teardown. Only a
//! sole-access pin on that exact NTFS file can qualify a sealed offer.
use super::{installed_with_custody, invalid, private, MountCustody, Result};
use layerfs_history::{GcIntent, GcIntentKind};
use layerfs_home::{
    names::ProjectRef,
    secret::{
        windows::{ControllerRecords, ReleaseClaim},
        wipe,
    },
};
use layerfs_os::windows_store::{identity, FileId, Record};
use layerfs_protocol::sdk::{hex, unhex, SdkValue};
use layerfs_store_service::history::gc_admission::windows_mount_owner;
use std::path::Path;

fn file(id: FileId) -> SdkValue {
    SdkValue::text(format!("{:08x}:{:016x}", id.volume, id.index))
}

impl MountCustody {
    // Keep this private to the sealed binding. None of these fields go on
    // the control wire or become caller-supplied release authority.
    fn evidence(&self, guard: FileId, row: &GcIntent, pid: u32) -> Result<SdkValue> {
        Ok(SdkValue::map([
            ("guard", file(guard)),
            (
                "database",
                file(identity(&self.local.file).map_err(private)?),
            ),
            ("project", SdkValue::text(&self.project)),
            ("stack", SdkValue::text(hex(&self.stack))),
            (
                "branch",
                SdkValue::text(row.branch.as_deref().ok_or_else(invalid)?),
            ),
            ("scope", SdkValue::text(hex(&row.scope_id))),
            (
                "workspace",
                SdkValue::text(hex(&row.workspace.ok_or_else(invalid)?)),
            ),
            ("operation", SdkValue::text(hex(&row.op_id))),
            ("pid", SdkValue::Int(i64::from(pid))),
            (
                "owner",
                SdkValue::text(row.owner_runtime.as_deref().ok_or_else(invalid)?),
            ),
        ]))
    }

    /// Capture the exact GC operation while the launcher still denies
    /// replacement of its empty guard. Only this Branch's existing Mount
    /// entries can nominate other CLI records for a later independent check.
    pub fn cli_registration<'a>(
        &'a self,
        place: &ControllerRecords,
        branch: &'a str,
        workspace: [u8; 32],
        pid: u32,
        instance: &[u8; 32],
    ) -> Result<CliRegistration<'a>> {
        let guard = identity(&place.runtime().with_extension("guard")).map_err(private)?;
        let mut rows = self.registered(&self.catalog(false)?, branch)?;
        let owner = windows_mount_owner(pid, instance);
        let row = self.matching(&rows, branch, workspace, &owner)?;
        let evidence = self.evidence(guard, row, pid)?;
        rows.retain(|row| row.workspace.is_some() && row.workspace != Some(workspace));
        Ok(CliRegistration {
            custody: self,
            branch,
            evidence,
            peers: rows,
        })
    }
}

fn key(value: &str) -> Result<[u8; 32]> {
    unhex(value)
        .and_then(|bytes| bytes.try_into().ok())
        .filter(|k| *k != [0; 32])
        .ok_or_else(invalid)
}

/// An authenticated offer and its single, branch-scoped catalog read.
/// No new authority is inferred from another Workspace in the same scope.
pub struct CliRegistration<'a> {
    custody: &'a MountCustody,
    branch: &'a str,
    evidence: SdkValue,
    peers: Vec<GcIntent>,
}

impl CliRegistration<'_> {
    /// Only for the protected binding record. Never include this in the CLI result.
    pub fn evidence(&self) -> SdkValue {
        self.evidence.clone()
    }

    /// Consider distinct local owners once. A failed maintenance operation
    /// cannot turn this different, successful mount into a failed request.
    pub fn settle_peers(
        mut self,
        home: &Path,
        project: &str,
        mut released: impl FnMut(&str, ReleasedCliMount),
    ) {
        // Group the existing rows in place. Avoid a second branch scan
        // for every lost peer and refuse ambiguous Workspace identities.
        self.peers.sort_unstable_by_key(|row| row.workspace);
        for group in self.peers.chunk_by(|a, b| a.workspace == b.workspace) {
            let [row] = group else { continue };
            if row.uncertain || row.kind != GcIntentKind::Mount {
                continue;
            }
            let Some(key) = row.workspace else { continue };
            let Ok(Some(candidate)) = Candidate::open(home, &hex(&key)) else {
                continue;
            };
            if candidate.project.to_string() != project || candidate.branch != self.branch {
                continue;
            }
            // Keep all evidence on failure. An exclusive release claim
            // prevents another automatic write after an uncertain reply.
            if let Ok(receipt) = candidate.settle(self.custody, group) {
                released(&hex(&key), receipt);
            }
        }
    }
}

// The credential, physical file and operation must all describe the
// same owner. Keep both directory and guard pinned past the transaction.
struct Candidate {
    place: ControllerRecords,
    _guard: Record,
    physical: FileId,
    project: ProjectRef,
    branch: String,
    owner: String,
    workspace: [u8; 32],
    pid: u32,
    binding: wipe::Guard,
}

impl Candidate {
    fn open(home: &Path, id: &str) -> Result<Option<Self>> {
        let place = ControllerRecords::open(home, id)?;
        // Check this before reading even the credential of a live peer.
        let (_guard, physical) =
            match Record::exclusive_guard(&place.runtime().with_extension("guard")) {
                Ok(pin) => pin,
                Err(e) if e.raw_os_error() == Some(32) => return Ok(None),
                Err(e) => return Err(private(e)),
            };
        let (client, binding) = place.open_binding()?;
        let client = wipe::Guard::new(client, true);
        let client = client.get();
        let Some(proof) = binding.get().get("registration") else {
            return Ok(None);
        };
        let field = |name: &str| proof.get_text(name).ok_or_else(invalid);
        let store = client.get_text("store").ok_or_else(invalid)?;
        let project = ProjectRef::parse(&format!("{store}/{}", field("project")?))?;
        let branch = field("branch")?.to_owned();
        let pid = proof
            .get_int("pid")
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n != 0)
            .ok_or_else(invalid)?;
        let instance = key(client.get_text("instance").ok_or_else(invalid)?)?;
        let owner = windows_mount_owner(pid, &instance);
        if client.get_text("workspace") != Some(id)
            || field("workspace")? != id
            || field("owner")? != owner
            || proof.get("guard") != Some(&file(physical))
        {
            return Err(invalid());
        }
        Ok(Some(Self {
            place,
            _guard,
            physical,
            project,
            branch,
            owner,
            workspace: key(id)?,
            pid,
            binding,
        }))
    }

    fn settle(self, mounts: &MountCustody, rows: &[GcIntent]) -> Result<ReleasedCliMount> {
        let row = mounts.matching(rows, &self.branch, self.workspace, &self.owner)?;
        if self.binding.get().get("registration")
            != Some(&mounts.evidence(self.physical, row, self.pid)?)
        {
            return Err(invalid());
        }
        let claim = self.place.claim_release(&hex(&row.op_id))?;
        MountCustody::release(&mounts.catalog(true)?, row.clone())?;
        // Drop the exact guard only after the transaction. Any separate
        // observer must recheck it before binding the old socket.
        Ok(ReleasedCliMount {
            claim,
            binding: self.binding,
        })
    }
}

/// Proof of a successful conditional write. This receipt is never
/// constructed from a persisted release claim or from an absent row.
pub struct ReleasedCliMount {
    claim: ReleaseClaim,
    binding: wipe::Guard,
}

impl ReleasedCliMount {
    /// The original owner still holds the service process handle.
    pub fn offer(&self) -> &SdkValue {
        self.binding.get()
    }

    /// One handoff for a lost owner. Legacy and non-standalone offers
    /// cannot authorize a later observer.
    pub fn into_drain_grant(self) -> Option<Vec<u8>> {
        self.claim.seal_drain(self.binding.get()).ok()
    }
}

/// Check a standalone binding after its endpoint became unavailable.
/// Return a receipt only for an exact release.
/// Never infer a successful unmount, a clean exit or a client disconnect.
pub fn release_cli_loss(
    home: &Path,
    id: &str,
    child: Option<u32>,
) -> Result<Option<ReleasedCliMount>> {
    let Some(candidate) = Candidate::open(home, id)? else {
        return Ok(None);
    };
    if child.is_some_and(|pid| pid != candidate.pid) {
        return Err(invalid());
    }
    let (_, mounts) = installed_with_custody(home, &candidate.project)?;
    let rows = mounts.registered(&mounts.catalog(false)?, &candidate.branch)?;
    if !rows
        .iter()
        .any(|row| row.workspace == Some(candidate.workspace))
    {
        // A terminal unmount already removed the registration.
        return Ok(None);
    }
    candidate.settle(&mounts, &rows).map(Some)
}

/// The original process pair disappeared. An authenticated handoff from
/// a successful peer settlement can name only the exact retired offer.
/// This path makes no Store call, releases no row and restores no client.
pub fn consume_cli_drain(
    home: &Path,
    id: &str,
    grant: Vec<u8>,
) -> Result<(wipe::Guard, layerfs_protocol::daemon::WorkspaceToken)> {
    let candidate = Candidate::open(home, id)?.ok_or_else(invalid)?;
    let token = layerfs_protocol::daemon::WorkspaceToken {
        workspace: layerfs_history::WorkspaceId::from_authority(candidate.workspace)
            .map_err(|_| invalid())?,
        namespace: candidate
            .binding
            .get()
            .get_int("namespace")
            .filter(|n| *n > 0)
            .ok_or_else(invalid)?,
    };
    candidate
        .place
        .claim_drain(candidate.binding.get(), grant)?;
    Ok((candidate.binding, token))
}
