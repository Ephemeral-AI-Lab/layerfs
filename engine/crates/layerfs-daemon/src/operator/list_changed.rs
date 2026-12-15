//! `backend.daemon.workspace.list_changed`: what a Commit would capture now.
use super::list_changes::selected;
use crate::workspace::status::changed::{Changed, Page, Position, ROWS};
use crate::workspace::Service;
use layerfs_protocol::daemon::{Answer as ControlAnswer, Reply};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store_service::{
    families::args::text,
    lookup::{self as args, Answer},
};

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

/// Pages one call reads on past pages that hold nothing under `under`
/// before it answers an empty page with its `next` (#1146).
const EMPTY_PAGES: usize = 16;

/// `backend.daemon.workspace.list_changed { path, under?, after?, limit? }`:
/// what a Commit would capture now, from one bounded read of the overlay
/// (`Service::changed`): `{ entries: [{ path, change, type }], partial,
/// next, activity, activityPhase, activitySinceMs }`, `type` `dir` or
/// `file`. Given `after` (an earlier answer's `next`) or `limit` (1 to
/// [`MAX_ROWS`] rows), it reads one page from there; `next` is where the
/// page after it starts, null when every row was read. Under `under`, a
/// page that holds nothing reads on, up to [`EMPTY_PAGES`] pages (#1146).
/// The answer always fits one control record (#1145): a page too big is
/// read again from the same position with half the rows (one row that
/// still does not fit is refused `TooLarge`, never skipped), and the
/// bounded read keeps the first entries that fit and says `partial`.
/// The activity is observed just before the read: its word (as the Status
/// record's `activity` prints), the phase its operation is in (null when
/// none runs) and when it began. It rides here, not in the Status record,
/// so that record keeps the bytes other builds read.
pub(crate) fn changed(service: &Service, args: &SdkValue) -> Answer {
    let mut page = page(args).map_err(args::failed)?;
    let path = text(args, "path")?;
    let activity = service.operator_activity(path);
    let under = args.get_text("under");
    let (word, phase, since) = format_activity(activity);
    #[cfg(target_os = "macos")]
    if let Some((apfs, _)) = service
        .apfs_export_by_directory(path)
        .map_err(|e| args::failed(format!("{e:?}")))?
    {
        return apfs_changed(&apfs, under, page, [&word, &phase, &since]);
    }
    let workspace = selected(service, args)?;
    let asked = page.as_ref().map(|read| read.rows);
    let mut empty = 0;
    loop {
        let found = service
            .changed(&workspace, under, page.as_ref())
            .map_err(|e| args::failed(format!("{e:?}")))?;
        // a page that holds nothing under `under` reads on from its `next`,
        // so the caller does not page through empty answers (#1146)
        if let (Some(read), Some(_), Some(next)) = (page.as_mut(), under, &found.next) {
            if found.entries.is_empty() && !found.partial && empty + 1 < EMPTY_PAGES {
                read.from = Some(next.clone());
                // a halving was for the page it read, not for the next
                read.rows = asked.unwrap_or(read.rows);
                empty += 1;
                continue;
            }
        }
        let mut answer = answer(found, [&word, &phase, &since]);
        if fits(&answer) {
            return Ok(answer);
        }
        // an answer one control record cannot hold (#1145): a page is read
        // again from the same position with half the rows, so `next` still
        // resumes exactly; the bounded read keeps the entries that fit
        match page.as_mut() {
            Some(read) if read.rows > 1 => read.rows /= 2,
            // one row's entries pass the record: trimming them would let
            // `next` step past a change, so the page is refused instead
            Some(_) => {
                return Err(SdkRefusal {
                    code: "TooLarge".into(),
                    message: "one overlay row's changes do not fit one control record; \
                              list a narrower --path"
                        .into(),
                    detail: SdkValue::Null,
                })
            }
            None => {
                trim(&mut answer);
                return Ok(answer);
            }
        }
    }
}

/// The answer of one read `found`, with the activity's word, phase and start.
fn answer(found: Changed, [word, phase, since]: [&SdkValue; 3]) -> SdkValue {
    let entries = (found.entries.into_iter())
        .map(|(path, change, folder)| {
            SdkValue::map([
                ("path", SdkValue::Text(path)),
                ("change", SdkValue::text(change)),
                ("type", SdkValue::text(if folder { "dir" } else { "file" })),
            ])
        })
        .collect();
    SdkValue::map([
        ("entries", SdkValue::List(entries)),
        ("partial", SdkValue::Bool(found.partial)),
        (
            "next",
            SdkValue::opt_text(found.next.map(|next| next.text())),
        ),
        ("activity", word.clone()),
        ("activityPhase", phase.clone()),
        ("activitySinceMs", since.clone()),
    ])
}

/// Whether `answer` fits one control record as the reply it is sent in.
fn fits(answer: &SdkValue) -> bool {
    let reply = Reply::Sdk(answer.clone());
    ControlAnswer { id: 1, reply }.encode().is_ok()
}

/// `answer`, a bounded read's (no page), with as many of its first entries
/// as fit one control record, and `partial`, which says entries were left
/// out.
fn trim(answer: &mut SdkValue) {
    let SdkValue::Map(fields) = answer else {
        return;
    };
    let field = |fields: &mut Vec<(String, SdkValue)>, name: &str| {
        fields.iter().position(|(key, _)| key == name)
    };
    let (Some(at), Some(flag)) = (field(fields, "entries"), field(fields, "partial")) else {
        return;
    };
    let SdkValue::List(all) = std::mem::take(&mut fields[at].1) else {
        return;
    };
    fields[flag].1 = SdkValue::Bool(true);
    // the most entries that fit: whole entries, found by halving
    let (mut low, mut high) = (0, all.len());
    while low < high {
        let mid = (low + high).div_ceil(2);
        fields[at].1 = SdkValue::List(all[..mid].to_vec());
        if fits(&SdkValue::Map(fields.clone())) {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    fields[at].1 = SdkValue::List(all[..low].to_vec());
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
    mut page: Option<Page>,
    [word, phase, since]: [&SdkValue; 3],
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
    let start = match page.as_ref().and_then(|p| p.from.as_ref()) {
        Some(Position::Inode(idx)) => (*idx as usize).min(filtered.len()),
        _ => 0,
    };
    loop {
        let limit = page.as_ref().map_or(ROWS, |p| p.rows);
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
        let mut answer = SdkValue::map([
            ("entries", SdkValue::List(entries)),
            ("partial", SdkValue::Bool(partial)),
            ("next", SdkValue::opt_text(next)),
            ("activity", word.clone()),
            ("activityPhase", phase.clone()),
            ("activitySinceMs", since.clone()),
        ]);
        if fits(&answer) {
            return Ok(answer);
        }
        match page.as_mut() {
            Some(read) if read.rows > 1 => read.rows /= 2,
            Some(_) => {
                return Err(SdkRefusal {
                    code: "TooLarge".into(),
                    message: "one overlay row's changes do not fit one control record; \
                              list a narrower --path"
                        .into(),
                    detail: SdkValue::Null,
                })
            }
            None => {
                trim(&mut answer);
                return Ok(answer);
            }
        }
    }
}
