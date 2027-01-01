//! Shared saved-file facts and independent byte, metadata and identity changes.
use super::cache::Cached;
use super::{compare::diff, root};
use crate::lookup as args;
use layerfs_content::compare::tree::same_metadata;
use layerfs_content::filesystem::tree::attribute::{read_portable, AttributeReadWork};
use layerfs_content::filesystem::tree::entries::EntryFacts;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};

/// Metadata for a present file; a missing side remains a literal null.
///
/// Every fact reads through the call's caches (#818 H3).
pub fn facts(reader: &Cached<'_>, entry: Option<EntryFacts>) -> Result<SdkValue, SdkRefusal> {
    let Some(entry) = entry else {
        return Ok(SdkValue::Null);
    };
    let metadata = read_portable(
        reader,
        entry.value.metadata_root,
        entry.value.kind,
        &mut AttributeReadWork::default(),
    )
    .map_err(args::content)?;
    Ok(SdkValue::map([
        ("type", SdkValue::text(root::kind_name(entry.value.kind))),
        ("inode", SdkValue::Int(entry.serial as i64)),
        ("size", SdkValue::Int(root::size_in(reader, &entry)? as i64)),
        ("mode", SdkValue::Int(i64::from(metadata.mode))),
    ]))
}

/// Absent sides are explained by Added/Removed; pairwise flags stay false.
pub fn changes(
    reader: &Cached<'_>,
    left: Option<EntryFacts>,
    right: Option<EntryFacts>,
) -> Result<(bool, bool, bool), SdkRefusal> {
    let (Some(left), Some(right)) = (left, right) else {
        return Ok((false, false, false));
    };
    let metadata = !same_metadata(
        reader,
        left.value.kind,
        left.value.metadata_root,
        right.value.metadata_root,
        &mut AttributeReadWork::default(),
    )
    .map_err(args::content)?;
    Ok((
        !diff::same_content(reader, &left, &right)?,
        metadata,
        left.serial != right.serial,
    ))
}

/// Potential logical payload admitted by a new comparison/history query.
/// Equal roots and unequal lengths settle byte equality without payload replay.
pub const CONTENT_QUERY_BYTES: u64 = 64 * 1024 * 1024;

/// Reserve payload work before an exact different-root byte comparison. Capacity
/// is unknown/refused work, never a false content change as a root-only fallback.
pub fn changes_bounded(
    reader: &Cached<'_>,
    left: Option<EntryFacts>,
    right: Option<EntryFacts>,
    remaining: &mut u64,
) -> Result<(bool, bool, bool), SdkRefusal> {
    if let (Some(left), Some(right)) = (left, right) {
        if left.value.kind == layerfs_content::object::inode_leaf::InodeKind::RegularFile
            && right.value.kind == left.value.kind
            && left.value.content_root != right.value.content_root
        {
            let a = root::size_in(reader, &left)?;
            let b = root::size_in(reader, &right)?;
            if a == b {
                let required = a.saturating_add(b);
                if required > *remaining {
                    return Err(super::paged::query::capacity(
                        "content comparison payload budget reached; narrow the saved comparison",
                    ));
                }
                *remaining -= required;
            }
        }
    }
    changes(reader, left, right)
}

pub fn flags(content: bool, metadata: bool, identity: bool, attribution: Option<bool>) -> SdkValue {
    SdkValue::map([
        ("content", SdkValue::Bool(content)),
        ("metadata", SdkValue::Bool(metadata)),
        ("identity", SdkValue::Bool(identity)),
        (
            "attribution",
            attribution.map_or(SdkValue::Null, SdkValue::Bool),
        ),
    ])
}

pub fn coverage(status: &str, comparison: Option<&str>, reasons: &[&str]) -> SdkValue {
    SdkValue::map([
        ("status", SdkValue::text(status)),
        (
            "comparison",
            comparison.map_or(SdkValue::Null, SdkValue::text),
        ),
        (
            "reasons",
            SdkValue::List(reasons.iter().copied().map(SdkValue::text).collect()),
        ),
    ])
}

/// Conservative maximum of binary wire and JSON value sizes, including escaping.
pub fn value_bytes(value: &SdkValue) -> usize {
    match value {
        SdkValue::Null => 4,
        SdkValue::Bool(_) => 5,
        SdkValue::Int(n) => 9usize.max(int_digits(*n)),
        SdkValue::Text(s) => text_bytes(s),
        SdkValue::Bytes(b) => 5 + b.len(),
        SdkValue::List(items) => 5 + items.iter().map(|v| value_bytes(v) + 1).sum::<usize>(),
        SdkValue::Map(fields) => {
            5 + fields
                .iter()
                .map(|(key, v)| (2 + key.len()).max(string_bytes(key) + 2) + value_bytes(v))
                .sum::<usize>()
        }
    }
}

/// Exact byte width of `n.to_string()` without heap allocation.
fn int_digits(n: i64) -> usize {
    n.unsigned_abs().checked_ilog10().unwrap_or(0) as usize + 1 + usize::from(n < 0)
}

/// Exact [`value_bytes`] charge for a directory listing entry with type `"symlink"`,
/// without allocating a temporary `SdkValue::map`.
pub(super) fn entry_bytes(name: &str, path: &str, inode: i64) -> usize {
    50 + text_bytes(name) + text_bytes(path) + 9usize.max(int_digits(inode))
}

/// The same charge as a text value, also for a cursor the page may never send.
pub(super) fn text_bytes(text: &str) -> usize {
    (5 + text.len()).max(string_bytes(text))
}

fn string_bytes(text: &str) -> usize {
    2 + text
        .chars()
        .map(|c| match c {
            '\"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            c if c < ' ' => 6,
            c => c.len_utf8(),
        })
        .sum::<usize>()
}
