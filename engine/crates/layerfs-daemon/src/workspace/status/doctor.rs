//! Bounded, nonblocking registry observations, without Store or overlay reads.
use super::{
    super::{registry::Entry, Service},
    list::activity,
};
use layerfs_protocol::daemon::{Activity, Reply, StoreSession};
use layerfs_protocol::sdk::{SdkCall, SdkRefusal, SdkValue};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

const PAGE: usize = 32;
fn refused(code: &str, message: &str) -> Reply {
    Reply::SdkRefused(SdkRefusal {
        code: code.into(),
        message: message.into(),
        detail: SdkValue::Null,
    })
}
impl Service {
    /// One diagnostic page of registry facts; no history, Store or overlay call.
    pub(crate) fn diagnostic_workspaces(&self, call: &SdkCall) -> Reply {
        let offset = match call.args.get_int("offset").unwrap_or(0) {
            value if value >= 0 => match usize::try_from(value) {
                Ok(value) => value,
                Err(_) => return refused("InvalidInput", "diagnostic offset"),
            },
            _ => return refused("InvalidInput", "diagnostic offset"),
        };
        let entries = match self.entries.try_lock() {
            Ok(entries) => entries,
            Err(std::sync::TryLockError::WouldBlock) => {
                return refused("Busy", "control registry admission busy")
            }
            Err(_) => return refused("Failed", "control registry poisoned"),
        };
        let mut hash = DefaultHasher::new();
        for (id, entry) in entries.iter() {
            id.to_bytes().hash(&mut hash);
            match entry {
                Entry::Binding => 0u64.hash(&mut hash),
                Entry::Bound(binding) => binding.epoch.hash(&mut hash),
            }
        }
        let generation = format!("{:016x}", hash.finish());
        if call
            .args
            .get_text("generation")
            .is_some_and(|expected| expected != generation)
        {
            return refused(
                "Changed",
                "workspace registry changed during diagnostic pagination",
            );
        }
        let row_of = |id: &layerfs_history::WorkspaceId, entry: &Entry| {
            let (state, mounted, broken, namespace) = match entry {
                Entry::Binding => ("binding", false, None, None),
                Entry::Bound(binding) => (
                    activity(binding.activity()),
                    binding.mount_status().mounted,
                    binding.broken(),
                    Some(binding.workspace.route().namespace()),
                ),
            };
            SdkValue::map([
                (
                    "workspace",
                    SdkValue::text(layerfs_store_service::lookup::hex(&id.to_bytes())),
                ),
                ("activity", SdkValue::text(state)),
                ("mounted", SdkValue::Bool(mounted)),
                ("broken", SdkValue::opt_text(broken)),
                ("namespace", namespace.map_or(SdkValue::Null, SdkValue::Int)),
            ])
        };
        if let Some(target_hex) = call.args.get_text("workspace") {
            let Some(bytes) = layerfs_protocol::sdk::unhex(target_hex) else {
                return refused("InvalidInput", "diagnostic workspace id");
            };
            let Ok(target_id) = layerfs_history::WorkspaceId::from_slice(&bytes) else {
                return refused("InvalidInput", "diagnostic workspace id");
            };
            let rows = entries
                .get(&target_id)
                .map(|entry| vec![row_of(&target_id, entry)])
                .unwrap_or_default();
            return Reply::Sdk(SdkValue::map([
                ("generation", SdkValue::text(generation)),
                ("total", SdkValue::Int(entries.len() as i64)),
                ("next_offset", SdkValue::Null),
                ("workspaces", SdkValue::List(rows)),
            ]));
        }
        if offset > entries.len() {
            return refused("InvalidInput", "diagnostic offset beyond registry");
        }
        let rows = entries
            .iter()
            .skip(offset)
            .take(PAGE)
            .map(|(id, entry)| row_of(id, entry))
            .collect::<Vec<_>>();
        let next = offset + rows.len();
        Reply::Sdk(SdkValue::map([
            ("generation", SdkValue::text(generation)),
            ("total", SdkValue::Int(entries.len() as i64)),
            (
                "next_offset",
                if next < entries.len() {
                    SdkValue::Int(next as i64)
                } else {
                    SdkValue::Null
                },
            ),
            ("workspaces", SdkValue::List(rows)),
        ]))
    }
    /// The ready Store's reader and custody state reported by Hello.
    pub fn store_session(&self) -> StoreSession {
        let reads = self.store.read_work();
        if reads.poisoned || reads.quarantined > 0 {
            return StoreSession::Quarantined;
        }
        match self.store_custody_uncertain() {
            Some(false) => StoreSession::Open,
            Some(true) | None => StoreSession::Uncertain,
        }
    }

    /// Whether a bound Workspace keeps custody of an outcome it could not
    /// settle. An unfinished attach and a broken Workspace are local.
    fn store_custody_uncertain(&self) -> Option<bool> {
        let entries = self.entries.lock().ok()?;
        Some(entries.values().any(|entry| match entry {
            Entry::Bound(binding) => {
                binding.activity() == Activity::Uncertain
                    && !binding.attaching()
                    && binding.broken().is_none()
            }
            Entry::Binding => false,
        }))
    }
}
