//! Exact private attempt facts and the replayable records of the edit plan.
use super::{
    owner::Facts,
    state::{decode, key, Shared, CONTEXT, EDITS, RECORD_EDITS},
};
use crate::OverlayOperationRecords;
use layerfs_content::{ContentError, ContentResult, Edit};

/// Offset of the byte that says the sealed edits are a script: edits that
/// may change length anywhere, each at its own offset in the final file.
const SCRIPTED: usize = 3;
/// `sealed` is none for the open context and otherwise says whether the file
/// holds pieces, which selects the form its edits are checked against.
pub(super) fn encode(facts: Facts, count: usize, sealed: Option<bool>) -> ContentResult<Vec<u8>> {
    let mut value = Vec::with_capacity(256);
    value.extend_from_slice(&[
        2,
        u8::from(sealed.is_some()),
        u8::from(facts.file_root.is_some()),
        u8::from(sealed == Some(true)),
    ]);
    for number in [
        facts.reader.capture().engine(),
        facts.reader.owner_id(),
        facts.reader.installed_floor(),
        facts.reader.capture().generation.number() as u64,
        facts.reader.capture().revision as u64,
        facts.records_scope.file_scope,
        facts.serial,
        facts.base_size,
        facts.final_size,
        u64::try_from(count).map_err(|_| ContentError::LengthOverflow)?,
    ] {
        value.extend_from_slice(&number.to_be_bytes());
    }
    value.extend_from_slice(&facts.reader.root());
    value.extend_from_slice(facts.scope.object().as_bytes());
    value.extend_from_slice(facts.profile.as_bytes());
    value.extend_from_slice(layerfs_content::file::mapping::profile_id().as_bytes());
    value.extend_from_slice(&facts.file_root.map_or([0; 32], |root| root.to_bytes()));
    Ok(value)
}
pub(super) fn verify<P: OverlayOperationRecords + ?Sized>(
    shared: &Shared<'_, P>,
    expected: &[u8],
) -> ContentResult<()> {
    let mut owner = shared.borrow_mut();
    let actual = owner.get(key(CONTEXT, 0))?;
    if actual.as_deref() != Some(expected) {
        return Err(owner.content(ContentError::InvalidRecord("captured file context")));
    }
    Ok(())
}
/// One edit of the sealed plan. A job reads as many of the plan's records as
/// one envelope holds: a source that goes through the plan in order asks for
/// a job per thousands of edits, not per edit.
pub(super) fn edit<P: OverlayOperationRecords + ?Sized>(
    shared: &Shared<'_, P>,
    expected: &[u8],
    facts: Facts,
    count: usize,
    index: usize,
) -> ContentResult<Edit> {
    // A held edit was validated against the sealed context when it was
    // read; only a read of the records needs that check again.
    if let Some(edit) = shared.borrow().held(index) {
        return Ok(edit);
    }
    verify(shared, expected)?;
    let mut owner = shared.borrow_mut();
    if index >= count {
        return Err(owner.content(ContentError::InvalidEdit {
            what: "captured file edit index",
        }));
    }
    // From the first edit of the record that holds this one.
    let first = index - index % RECORD_EDITS;
    let after = first.checked_sub(1).map(number).transpose()?;
    let rows = owner.entries_after(EDITS, after.map(|number| key(EDITS, number)))?;
    let mut edits = Vec::with_capacity(rows.len() * RECORD_EDITS);
    for (row, raw) in rows {
        let at = first + edits.len();
        if at >= count {
            break;
        }
        let read = match row == key(EDITS, number(at)?).key {
            true => decode(&raw),
            false => Err(ContentError::InvalidRecord("missing captured edit")),
        };
        let read = read.and_then(|read| {
            if read.len() != RECORD_EDITS.min(count - at) {
                return Err(ContentError::InvalidRecord("missing captured edit"));
            }
            let read = read.into_iter().zip(at..);
            read.map(|(edit, at)| valid(edit, expected, facts, at + 1 == count, at == 0))
                .collect::<ContentResult<Vec<_>>>()
        });
        match read {
            Ok(read) => edits.extend(read),
            Err(original) => return Err(owner.content(original)),
        }
    }
    let Some(edit) = edits.get(index - first).copied() else {
        return Err(owner.content(ContentError::InvalidRecord("missing captured edit")));
    };
    owner.hold(first, edits);
    Ok(edit)
}

fn number(index: usize) -> ContentResult<u64> {
    u64::try_from(index).map_err(|_| ContentError::LengthOverflow)
}

/// Checks one edit's form; `last` and `first` say where it stands in the plan.
fn valid(
    edit: Edit,
    expected: &[u8],
    facts: Facts,
    last: bool,
    first: bool,
) -> ContentResult<Edit> {
    let trailing = last && facts.base_size != facts.final_size;
    let valid = if expected.get(SCRIPTED) == Some(&1) {
        // A script edit removes base bytes and supplies final bytes at its
        // own final offset; the first one starts where the base still does.
        edit.start() <= edit.end()
            && (edit.start() < edit.end() || edit.replacement_len() != 0)
            && edit
                .start()
                .checked_add(edit.replacement_len())
                .is_some_and(|end| end <= facts.final_size)
            && (!first || edit.end() <= facts.base_size)
    } else if trailing && facts.final_size < facts.base_size {
        edit == Edit::delete(facts.final_size, facts.base_size)
    } else if trailing {
        edit == Edit::insert(facts.base_size, facts.final_size - facts.base_size)
    } else {
        edit.start() < edit.end()
            && edit.end() <= facts.base_size.min(facts.final_size)
            && edit.replacement_len() == edit.end() - edit.start()
    };
    if !valid {
        return Err(ContentError::InvalidRecord("captured normalized edit"));
    }
    Ok(edit)
}
