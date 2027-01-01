//! `backend.daemon.workspace.list_changed`: what a Commit would capture now.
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
/// so that record keeps the bytes other builds read. A broken Workspace
/// answers an empty, `partial` list: its changes are lost.
pub(crate) fn changed(service: &Service, args: &SdkValue) -> Answer {
    let mut page = page(args).map_err(args::failed)?;
    let workspace = service
        .operator_workspace(text(args, "path")?)
        .map_err(|e| args::failed(format!("{e:?}")))?;
    let activity = service.operator_activity(&workspace);
    let under = args.get_text("under");
    let (word, phase, since) = match activity {
        Some((activity, phase, since)) => (
            SdkValue::text(format!("{activity:?}")),
            SdkValue::opt_text(Some(phase).filter(|phase| !phase.is_empty())),
            SdkValue::Int(since),
        ),
        None => (SdkValue::Null, SdkValue::Null, SdkValue::Null),
    };
    // A broken Workspace's changes are lost and its overlay reads nothing:
    // an empty, partial list, beside the Status record that says broken.
    if workspace.broken().is_some() {
        let found = Changed {
            entries: Vec::new(),
            partial: true,
            next: None,
            held: false,
        };
        return Ok(answer(found, [&word, &phase, &since]));
    }
    let asked = page.as_ref().map(|read| read.rows);
    let mut empty = 0;
    // whether a Commit held changes at any page this call read
    let mut held = false;
    loop {
        let mut found = service
            .changed(&workspace, under, page.as_ref())
            .map_err(|e| args::failed(format!("{e:?}")))?;
        held |= found.held;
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
        found.partial |= held;
        let mut answer = answer(found, [&word, &phase, &since]);
        // A folded writeback merge can leave the local and bound roots equal.
        if matches!(workspace.has_pending_merge(), Ok(true)) {
            if let SdkValue::Map(fields) = &mut answer {
                fields.push(("pendingMerge".to_owned(), SdkValue::Bool(true)));
            }
        }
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
