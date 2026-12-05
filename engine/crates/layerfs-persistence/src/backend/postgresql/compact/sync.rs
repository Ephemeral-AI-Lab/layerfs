//! §8 step 10: synchronous-commit strength and the standby predicate.

use super::op::hex;
use crate::backend::postgresql::session::connection::Session;
use crate::backend::postgresql::session::transaction::Mode;
use crate::backend::postgresql::session::transaction::Transaction;
use layerfs_history::error::HistoryError;
use layerfs_history::error::HistoryResult;
use layerfs_history::error::OpConflict;
use layerfs_history::records::GcIntentKind;
use layerfs_history::records::GcScopeKind;
use std::sync::Arc;

/// The strength order of §8 step 10: off < local < remote_write < on <
/// remote_apply.
pub fn sync_rank(setting: &str) -> u8 {
    match setting {
        "local" => 1,
        "remote_write" => 2,
        "on" => 3,
        "remote_apply" => 4,
        _ => 0,
    }
}

/// The §8 step 10 setting name for a strength rank; an unknown rank is `off`.
pub fn sync_name(rank: u8) -> &'static str {
    match rank {
        1 => "local",
        2 => "remote_write",
        3 => "on",
        4 => "remote_apply",
        _ => "off",
    }
}

/// The swap's effective strength (§8 step 10): the server's setting or the
/// Store's frozen setting, whichever is stronger. There is no floor: two
/// `off` settings stay `off`, because neither is lowered and neither is
/// raised above the other.
pub fn effective_rank(server: &str, stored: &str) -> u8 {
    sync_rank(server).max(sync_rank(stored))
}

/// §8 step 10: the swap waits iff the effective level is at least
/// `remote_write` and `synchronous_standby_names` names a quorum. The setting
/// is parsed as PostgreSQL does: `FIRST n (names)`, `ANY n (names)`, a bare
/// legacy `names` list (which PostgreSQL reads as `FIRST 1 (names)`), and the
/// wildcard `*` that matches any standby. A matching standby must be streaming
/// with the `sync_state` that form assigns it, so one of an `ANY 2` pair is
/// still refused.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct StandbyRequirement {
    /// `FIRST` counts the named standbys in list order; `ANY` counts any
    /// `count` of them. A bare legacy list is `FIRST 1`.
    pub(crate) first: bool,
    pub(crate) count: usize,
    /// The configured standby names, in priority order.
    pub(crate) members: Vec<String>,
    /// Whether `*` occurs in the list, matching any standby.
    pub(crate) any_name: bool,
}

/// The pure parse of `synchronous_standby_names`; `None` when the setting is
/// empty (no standby required).
pub(crate) fn standby_requirement(names: &str) -> Option<StandbyRequirement> {
    let names = names.trim();
    if names.is_empty() {
        return None;
    }
    // `FIRST`/`ANY` is a keyword only as a whole token: the character after
    // it must be whitespace or `(`. A name such as `first_standby` or
    // `anybody` is one legacy standby name, not a keyword and a remainder.
    let boundary = |after: &str| match after.as_bytes().first() {
        Some(byte) => byte.is_ascii_whitespace() || *byte == b'(',
        None => true,
    };
    let lower = names.to_ascii_lowercase();
    let (first, rest) = if lower.starts_with("first") && boundary(&names["first".len()..]) {
        (true, names["first".len()..].trim())
    } else if lower.starts_with("any") && boundary(&names["any".len()..]) {
        (false, names["any".len()..].trim())
    } else {
        (true, names)
    };
    // `FIRST n (list)` / `ANY n (list)`, with PostgreSQL's token spacing: the
    // list's `(` may follow the count with no whitespace (`FIRST 2(s1,s2)`).
    // A form with no leading count is PostgreSQL's legacy `standby_name
    // [, ...]`, which is `FIRST 1`, not one synchronous standby per name.
    let rest = rest.trim();
    let (explicit_count, count, list) = match rest.find(|c: char| !c.is_ascii_digit()) {
        Some(at) if at > 0 && rest[at..].trim_start().starts_with('(') => {
            match rest[..at].parse::<usize>() {
                Ok(count) => (true, count, rest[at..].trim()),
                Err(_) => return None,
            }
        }
        _ if rest.starts_with('(') => (true, 1, rest),
        _ => (false, 1, rest),
    };
    let list = if explicit_count {
        list.strip_prefix('(')?.strip_suffix(')')?
    } else {
        list
    };
    let members = standby_members(list);
    let any_name = members.iter().any(|member| member == "*");
    let count = if explicit_count { count } else { 1 };
    Some(StandbyRequirement {
        first,
        count,
        members,
        any_name,
    })
}

/// Split on commas outside quotes. PostgreSQL uses two quotes to put one
/// literal quote inside a standby name.
fn standby_members(list: &str) -> Vec<String> {
    let mut quoted = false;
    list.split(|character| {
        if character == '"' {
            quoted = !quoted;
        }
        character == ',' && !quoted
    })
    .map(str::trim)
    .filter(|member| !member.is_empty())
    .map(|member| {
        member
            .strip_prefix('"')
            .and_then(|name| name.strip_suffix('"'))
            .unwrap_or(member)
            .replace("\"\"", "\"")
    })
    .collect()
}

/// One `pg_stat_replication` row, as the predicate reads it.
pub struct Replica {
    /// The standby's `application_name`.
    pub name: String,
    /// Whether the standby is streaming.
    pub streaming: bool,
    /// Its `sync_state` (`sync`, `quorum`, `async`, `potential`).
    pub sync_state: String,
}

/// True when the streaming named standby is one PostgreSQL would count as
/// synchronous for this form: `sync` for `FIRST`, `quorum` (or `sync`) for
/// `ANY`.
pub(crate) fn replica_counts(replica: &Replica, first: bool) -> bool {
    if !replica.streaming {
        return false;
    }
    if first {
        replica.sync_state == "sync"
    } else {
        matches!(replica.sync_state.as_str(), "sync" | "quorum")
    }
}

/// The §8 step 10 predicate, without a server: `rank` is the effective
/// `synchronous_commit` strength, `names` the setting and `replicas` the
/// rows `pg_stat_replication` reports.
pub fn standby_satisfied(rank: u8, names: &str, replicas: &[Replica]) -> bool {
    if rank < 2 {
        return true;
    }
    let Some(requirement) = standby_requirement(names) else {
        return true;
    };
    if requirement.count == 0 {
        return true;
    }
    let matched = replicas
        .iter()
        .filter(|replica| {
            replica_counts(replica, requirement.first)
                && (requirement.any_name
                    || requirement
                        .members
                        .iter()
                        .any(|member| replica.name.eq_ignore_ascii_case(member)))
        })
        .take(requirement.count)
        .count();
    matched == requirement.count
}

/// The effective `synchronous_commit` and whether the standby predicate
/// applies, read from the server and the Store's frozen setting. The read is
/// a read-only snapshot: a write transaction has already applied the Store
/// setting with `SET LOCAL`, so `current_setting` there would only echo it.
pub(crate) fn effective_sync_rank(session: &Arc<Session>) -> HistoryResult<u8> {
    session.run_as(Mode::Read, |tx| {
        let rows = tx.query("SELECT current_setting('synchronous_commit')", Vec::new())?;
        let server: String = rows[0].get(0)?;
        let stored = session.settings.synchronous_commit.setting();
        Ok(effective_rank(&server, stored))
    })
}

/// Check before the first write or exclusive claim. A synchronous COMMIT
/// could otherwise wait for the same standby this check is meant to detect.
pub(crate) fn standby_precheck(session: &Arc<Session>, op_id: &[u8; 16]) -> HistoryResult<()> {
    session.run_as(Mode::Read, |tx| {
        let rows = tx.query(
            "SELECT current_setting('synchronous_commit'), \
                    current_setting('synchronous_standby_names')",
            Vec::new(),
        )?;
        let server: String = rows[0].get(0)?;
        let names: String = rows[0].get(1)?;
        let rank = effective_rank(&server, session.settings.synchronous_commit.setting());
        standby_check(tx, rank, &names, op_id, "mark")
    })
}

pub(crate) fn standby_check(
    tx: &Transaction<'_>,
    rank: u8,
    names: &str,
    op_id: &[u8; 16],
    phase: &str,
) -> HistoryResult<()> {
    if rank < 2 || names.trim().is_empty() {
        return Ok(());
    }
    let rows = tx.query(
        "SELECT application_name::text, state::text, sync_state::text \
         FROM pg_stat_replication",
        Vec::new(),
    )?;
    let replicas = rows
        .iter()
        .map(|row| {
            let state: String = row.get(1)?;
            Ok(Replica {
                name: row.get(0)?,
                streaming: state == "streaming",
                sync_state: row.get(2)?,
            })
        })
        .collect::<HistoryResult<Vec<_>>>()?;
    if !standby_satisfied(rank, names, &replicas) {
        // The quorum is missing, not the Store: name the waiting operation
        // instead of a holderless `Busy`.
        return Err(HistoryError::BusyOp(Box::new(OpConflict::new(
            GcIntentKind::Compaction,
            GcScopeKind::Store,
            "store",
            Some(phase.to_owned()),
            hex(op_id),
            false,
        ))));
    }
    Ok(())
}
