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
    let workspace = selected(service, args)?;
    let activity = service.operator_activity(text(args, "path")?);
    let under = args.get_text("under");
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
    let (word, phase, since) = match activity {
        Some((activity, phase, since)) => (
            SdkValue::text(format!("{activity:?}")),
            SdkValue::opt_text(Some(phase).filter(|phase| !phase.is_empty())),
            SdkValue::Int(since),
        ),
        None => (SdkValue::Null, SdkValue::Null, SdkValue::Null),
    };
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
