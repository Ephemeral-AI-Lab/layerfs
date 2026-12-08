//! `backend.daemon.workspace.list_changed`: what a Commit would capture now.
use super::list_changes::selected;
use crate::workspace::status::changed::{Page, Position, ROWS};
use crate::workspace::Service;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store_service::{
    families::args::text,
    lookup::{self as args, Answer},
};

/// `backend.daemon.workspace.list_changed { path, under?, after?, limit? }`:
/// what a Commit would capture now, from one bounded read of the overlay
/// (`Service::changed`): `{ entries: [{ path, change, type }], partial,
/// next, activity, activityPhase, activitySinceMs }`, `type` `dir` or
/// `file`. Given `after` (an earlier answer's `next`) or `limit` (1 to
/// [`MAX_ROWS`] rows), it reads one page from there; `next` is where the
/// page after it starts, null when every row was read.
/// The activity is observed just before the read: its word (as the Status
/// record's `activity` prints), the phase its operation is in (null when
/// none runs) and when it began. It rides here, not in the Status record,
/// so that record keeps the bytes other builds read.
/// The most rows one page reads.
pub(crate) const MAX_ROWS: i64 = 1000;

/// The page `args` ask for: none without `after` or `limit`.
fn page(args: &SdkValue) -> Result<Option<Page>, String> {
    let after = args.get_text("after");
    let limit = args.get_int("limit");
    if after.is_none() && limit.is_none() {
        return Ok(None);
    }
    let from = match after {
        Some(text) => Some(Position::parse(text).ok_or("`after` names no position")?),
        None => None,
    };
    let rows = match limit {
        Some(limit) if (1..=MAX_ROWS).contains(&limit) => limit as usize,
        Some(_) => return Err(format!("`limit` is 1 to {MAX_ROWS}")),
        None => ROWS,
    };
    Ok(Some(Page { from, rows }))
}

pub(crate) fn changed(service: &Service, args: &SdkValue) -> Answer {
    let page = page(args).map_err(args::failed)?;
    let path = text(args, "path")?;
    let activity = service.operator_activity(path);
    let under = args.get_text("under");
    #[cfg(target_os = "macos")]
    if let Some((apfs, _)) = service
        .apfs_export_by_directory(path)
        .map_err(|e| args::failed(format!("{e:?}")))?
    {
        return apfs_changed(&apfs, under, page.as_ref(), activity);
    }
    let workspace = selected(service, args)?;
    let found = service
        .changed(&workspace, under, page.as_ref())
        .map_err(|e| args::failed(format!("{e:?}")))?;
    let entries = (found.entries.into_iter())
        .map(|(path, change, folder)| {
            SdkValue::map([
                ("path", SdkValue::Text(path)),
                ("change", SdkValue::text(change)),
                ("type", SdkValue::text(if folder { "dir" } else { "file" })),
            ])
        })
        .collect();
    let (word, phase, since) = format_activity(activity);
    Ok(SdkValue::map([
        ("entries", SdkValue::List(entries)),
        ("partial", SdkValue::Bool(found.partial)),
        (
            "next",
            SdkValue::opt_text(found.next.map(|next| next.text())),
        ),
        ("activity", word),
        ("activityPhase", phase),
        ("activitySinceMs", since),
    ]))
}

fn format_activity(
    activity: Option<(layerfs_protocol::daemon::Activity, &'static str, i64)>,
) -> (SdkValue, SdkValue, SdkValue) {
    match activity {
        Some((activity, phase, since)) => (
            SdkValue::text(format!("{activity:?}")),
            SdkValue::opt_text(Some(phase).filter(|phase| !phase.is_empty())),
            SdkValue::Int(since),
        ),
        None => (SdkValue::Null, SdkValue::Null, SdkValue::Null),
    }
}

#[cfg(target_os = "macos")]
fn apfs_changed(
    apfs: &crate::workspace::apfs::ApfsExport,
    under: Option<&str>,
    page: Option<&Page>,
    activity: Option<(layerfs_protocol::daemon::Activity, &'static str, i64)>,
) -> Answer {
    let diff = apfs.diff_summary().map_err(args::failed)?;
    let prefix = under.map(|u| {
        let trimmed = u.trim_matches('/');
        if trimmed.is_empty() {
            "/".to_owned()
        } else {
            format!("/{trimmed}")
        }
    });
    let filtered: Vec<_> = diff
        .paths
        .into_iter()
        .filter(|c| match &prefix {
            None => true,
            Some(p) if p == "/" => true,
            Some(p) => {
                c.path == *p
                    || (c.path.len() > p.len()
                        && c.path.starts_with(p.as_str())
                        && c.path.as_bytes()[p.len()] == b'/')
            }
        })
        .collect();
    let start = match page.and_then(|p| p.from.as_ref()) {
        Some(Position::Inode(idx)) => (*idx as usize).min(filtered.len()),
        _ => 0,
    };
    let limit = page.map_or(ROWS, |p| p.rows);
    let end = start.saturating_add(limit).min(filtered.len());
    let has_more = end < filtered.len();
    let partial = has_more && page.is_none();
    let next = has_more.then(|| Position::Inode(end as u64).text());
    let entries = filtered[start..end]
        .iter()
        .map(|c| {
            SdkValue::map([
                ("path", SdkValue::Text(c.path.clone())),
                ("change", SdkValue::text(c.lower_kind())),
                (
                    "type",
                    SdkValue::text(if c.is_dir { "dir" } else { "file" }),
                ),
            ])
        })
        .collect();
    let (word, phase, since) = format_activity(activity);
    Ok(SdkValue::map([
        ("entries", SdkValue::List(entries)),
        ("partial", SdkValue::Bool(partial)),
        ("next", SdkValue::opt_text(next)),
        ("activity", word),
        ("activityPhase", phase),
        ("activitySinceMs", since),
    ]))
}
