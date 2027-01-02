//! SQLite physical Project and Branch `flock` custody for GC intents.
//!
//! Store S custody belongs to `Session` (`Session::lifetime`) until physical
//! close, even when an admission entry is abandoned or released here. This
//! table holds only child scope guards by op id so a pre-registered removal
//! borrows its exact active entry while an unregistered one takes a temporary
//! guard for its marker transaction. Lock side files are zero-payload OS locks
//! only: legacy `gc_intent` rows and their admission verdicts are unchanged.
//! On child-lock contention (`Busy`), registration and removal fall through to
//! the unchanged legacy SQL admission path so the reported refusal kind and
//! holder details stay exactly what `gc_intent` decides (`MountsActive`,
//! `Busy`, `Unresolved`), and `BEGIN IMMEDIATE` serialization still applies.
//! A release refused `Busy` calls `mark_orphan_and_push`, which under `gc_locks`
//! marks a matching-token entry `orphaned` and queues `op_id` in `orphans`
//! atomically (`token == None` queues only when `gc_locks` has no entry for
//! `op_id`, preserving legacy SQL-only cleanup without racing a guarded
//! generation).
//! Same-`op_id` registration skips a live entry, else replaces an orphan with
//! a fresh token holding the old entry in `replaced`;
//! post-COMMIT `release_orphan` retires `orphaned` entries or clears `replaced`,
//! and rollback restores `replaced` only while still present.

use crate::backend::sqlite::lane::lifetime::{Lifetime, LifetimeError};
use crate::backend::Engine;
use crate::HistoryProvider;
use layerfs_history::{
    error::{HistoryError, HistoryResult},
    records::{GcIntent, GcScopeKind},
    BranchId, LayerStackId,
};
use std::{
    collections::{hash_map::Entry as MapEntry, HashMap},
    sync::{Arc, Mutex},
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ScopeDesc {
    project: Option<(Vec<u8>, bool)>,
    branch: Option<(Vec<u8>, bool)>,
}

impl ScopeDesc {
    pub(crate) fn of_intent(intent: &GcIntent) -> Self {
        let shared = intent.kind.shared();
        let pid = intent.project_id.as_deref().and_then(valid_stack);
        let (project, branch) = match intent.scope_kind {
            GcScopeKind::Store => (None, None),
            GcScopeKind::Project => (valid_stack(&intent.scope_id).map(|id| (id, shared)), None),
            GcScopeKind::Branch => (
                pid.map(|id| (id, true)),
                valid_branch(&intent.scope_id).map(|id| (id, shared)),
            ),
        };
        Self { project, branch }
    }

    pub(crate) fn branch_removal(branch: &[u8], project_id: Option<&[u8]>) -> Self {
        Self {
            project: project_id.and_then(valid_stack).map(|id| (id, true)),
            branch: Some((branch.to_vec(), false)),
        }
    }

    pub(crate) fn project_removal(stack: &[u8]) -> Self {
        Self {
            project: valid_stack(stack).map(|id| (id, false)),
            branch: None,
        }
    }
}

fn valid_stack(bytes: &[u8]) -> Option<Vec<u8>> {
    LayerStackId::from_slice(bytes).ok().map(|_| bytes.to_vec())
}

fn valid_branch(bytes: &[u8]) -> Option<Vec<u8>> {
    BranchId::from_slice(bytes).ok().map(|_| bytes.to_vec())
}

/// Child guard fields drop in declaration order (Branch then Project), before
/// the caller's `Session` and its Store custody drop. Store S belongs to
/// `Session` alone; table entries never hold a Store lock description.
pub(crate) struct ScopeGuards {
    _branch: Option<Lifetime>,
    _project: Option<Lifetime>,
}

struct Entry {
    token: u64,
    desc: ScopeDesc,
    guards: Arc<ScopeGuards>,
    orphaned: bool,
    replaced: Option<Box<Entry>>,
}

#[derive(Default)]
struct LockTable {
    next_token: u64,
    map: HashMap<[u8; 16], Entry>,
}

#[derive(Default)]
pub(crate) struct ActiveLocks(Mutex<LockTable>);

impl ActiveLocks {
    fn lock(&self) -> std::sync::MutexGuard<'_, LockTable> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn update<R>(&self, f: impl FnOnce(&mut LockTable) -> R) -> R {
        f(&mut self.lock())
    }
}

/// Keeps a newly inserted table entry only when explicitly kept after COMMIT.
/// `keep` clears `replaced` (old orphan guards drop outside mutex); on refusal or
/// unwind, drop restores `replaced` on matching `token` only if still present.
pub(crate) struct Registration {
    locks: Arc<ActiveLocks>,
    op_id: [u8; 16],
    token: u64,
    keep: bool,
}

impl Registration {
    pub(crate) fn keep(mut self) {
        self.keep = true;
        let discarded = self.locks.update(|t| match t.map.get_mut(&self.op_id) {
            Some(e) if e.token == self.token => e.replaced.take(),
            _ => None,
        });
        drop(discarded);
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        let discarded = self.locks.update(|t| match t.map.entry(self.op_id) {
            MapEntry::Occupied(occ) if occ.get().token == self.token => {
                let mut entry = occ.remove();
                if let Some(prev) = entry.replaced.take() {
                    t.map.insert(self.op_id, *prev);
                }
                Some(entry)
            }
            _ => None,
        });
        drop(discarded);
    }
}

fn acquire_guards(store: &Lifetime, desc: &ScopeDesc) -> Result<Arc<ScopeGuards>, LifetimeError> {
    let (pr, br) = (&desc.project, &desc.branch);
    let project = pr.as_ref().map(|x| store.project(&x.0, x.1)).transpose()?;
    let branch = br.as_ref().map(|x| store.branch(&x.0, x.1)).transpose()?;
    Ok(Arc::new(ScopeGuards {
        _branch: branch,
        _project: project,
    }))
}

pub(crate) fn register_guard(
    provider: &HistoryProvider,
    intent: &GcIntent,
) -> HistoryResult<Option<Registration>> {
    let Engine::Sqlite(base) = &provider.engine else {
        return Ok(None);
    };
    let desc = ScopeDesc::of_intent(intent);
    let session = provider.sqlite_write_session(base)?;
    let guards = match acquire_guards(&session.lifetime, &desc) {
        Ok(guards) => guards,
        Err(LifetimeError::Busy) => return Ok(None),
        Err(error) => return Err(HistoryError::from(error)),
    };
    let mut table = provider.gc_locks.lock();
    if table.map.get(&intent.op_id).is_some_and(|e| !e.orphaned) {
        return Ok(None);
    }
    table.next_token += 1;
    let token = table.next_token;
    let replaced = table.map.remove(&intent.op_id).map(Box::new);
    table.map.insert(
        intent.op_id,
        Entry {
            token,
            desc,
            guards,
            orphaned: false,
            replaced,
        },
    );
    drop(table);
    Ok(Some(Registration {
        locks: provider.gc_locks.clone(),
        op_id: intent.op_id,
        token,
        keep: false,
    }))
}

/// Borrows the entry for `op_id` when present and its `ScopeDesc` equals
/// `expected` (`Ok(None)` on scope mismatch, taking no temporary guard); only
/// when `op_id` is absent from `gc_locks` does it take a fresh temporary guard
/// (`Ok(None)` on `Busy`). `None` runs legacy SQL admission without a new guard.
pub(crate) fn removal_guard(
    provider: &HistoryProvider,
    expected: &ScopeDesc,
    op_id: &[u8; 16],
) -> HistoryResult<Option<Arc<ScopeGuards>>> {
    let Engine::Sqlite(base) = &provider.engine else {
        return Ok(None);
    };
    {
        let table = provider.gc_locks.lock();
        if let Some(entry) = table.map.get(op_id) {
            return Ok((entry.desc == *expected).then(|| entry.guards.clone()));
        }
    }
    let session = provider.sqlite_write_session(base)?;
    match acquire_guards(&session.lifetime, expected) {
        Ok(guards) => Ok(Some(guards)),
        Err(LifetimeError::Busy) => Ok(None),
        Err(error) => Err(HistoryError::from(error)),
    }
}

#[inline(never)]
pub(crate) fn release(provider: &HistoryProvider, op_id: &[u8; 16], token: Option<u64>) {
    let Some(token) = token else { return };
    drop(provider.gc_locks.update(|t| match t.map.get_mut(op_id) {
        Some(e) if e.token == token => t.map.remove(op_id),
        Some(e) => e.replaced.take_if(|e| e.token == token).map(|b| *b),
        None => None,
    }));
}

pub(crate) fn entry_token(provider: &HistoryProvider, op_id: &[u8; 16]) -> Option<u64> {
    provider.gc_locks.lock().map.get(op_id).map(|e| e.token)
}

/// Marks a matching-token entry `orphaned` and queues `op_id` in `orphans`
/// under `gc_locks` (strict lock order `gc_locks -> orphans`; never reversed).
/// A stale Busy release whose token was already retired/replaced queues nothing;
/// `token == None` queues only when `gc_locks` holds no entry for `op_id`
/// (legacy SQL-only fallback that never races a concurrent guarded generation).
pub(crate) fn mark_orphan_and_push(
    provider: &HistoryProvider,
    op_id: &[u8; 16],
    token: Option<u64>,
) {
    let mut table = provider.gc_locks.lock();
    if token.map_or(!table.map.contains_key(op_id), |t| {
        table.map.get_mut(op_id).is_some_and(|e| {
            e.token == t && {
                e.orphaned = true;
                true
            }
        })
    }) {
        provider.orphans().push(*op_id);
    }
}

/// After a committed write that cleaned SQL orphan rows, retires an entry still
/// marked `orphaned` or clears a live replacement's `replaced` old orphan, all
/// dropped outside the mutex (never removing a live replacement itself).
pub(crate) fn release_orphan(provider: &HistoryProvider, op_id: &[u8; 16]) {
    let discarded = provider.gc_locks.update(|t| match t.map.entry(*op_id) {
        MapEntry::Occupied(occ) if occ.get().orphaned => Some(occ.remove()),
        MapEntry::Occupied(mut occ) => occ.get_mut().replaced.take().map(|b| *b),
        MapEntry::Vacant(_) => None,
    });
    drop(discarded);
}
