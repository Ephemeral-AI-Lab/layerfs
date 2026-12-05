//! `file.read`.
use crate::families::args::{invalid, line, path, snapshot_in, snapshot_target, Answer};
use crate::filesystem::cache::Cached;
use crate::{
    filesystem::{
        paged::results,
        root::Kind,
        tree::{positional, visibility},
    },
    StoreService,
};
use layerfs_content::compare::memo::Memo;
use layerfs_protocol::sdk::SdkValue;

/// `read(path, { branch, commit?, startLine?, endLine?, startOffset?, binary? })`: one window of a
/// file at a Branch, Commit or Layer; with `binary`, a file that is not text answers its size.
pub fn read(service: &StoreService, args: &SdkValue) -> Answer {
    let (stack, reader, name) = snapshot_target(service, args)?;
    // The call's caches, from the root's open on (#818 R4).
    let cached = Cached::new(&reader)?;
    let (snap, saved) = snapshot_in(service, &stack, &cached, name)?;
    let path = path(args, "path")?;
    let start_offset = match args.get("startOffset") {
        None | Some(SdkValue::Null) => None,
        Some(SdkValue::Int(n)) if *n >= 0 => Some(*n as u64),
        Some(_) => return Err(invalid("startOffset must be a non-negative integer")),
    };
    if start_offset.is_some()
        && args.get_text("commit").is_none()
        && !matches!(snap.kind, Kind::Commit | Kind::Layer)
    {
        return Err(invalid("startOffset requires a pinned commit"));
    }
    let seen = visibility::Visibility::load(&service.store, &stack, &snap, saved.removals)?;
    // One path walk for the call (#818 R3), through its caches and memo.
    let memo = Memo::new(&cached);
    let entry = visibility::checked(&memo, &snap, &path, &seen)?;
    let answer = positional::read(
        &cached,
        &snap,
        &path,
        entry,
        line(args, "startLine", 1),
        line(args, "endLine", 9_007_199_254_740_991),
        start_offset,
        crate::families::args::flag(args, "binary", false)?,
    );
    results::pin(
        &service.store,
        &snap,
        &saved.record,
        &saved.recorded,
        answer,
    )
}
