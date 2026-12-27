//! `file.glob`.
use crate::families::args::{optional_path, paging, snapshot_in, snapshot_target, text, Answer};
use crate::filesystem::cache::Cached;
use crate::{
    filesystem::{
        paged::{query, results},
        text::search,
        tree::{positional, visibility},
    },
    StoreService,
};
use layerfs_content::compare::memo::Memo;
use layerfs_protocol::sdk::SdkValue;

/// `glob(pattern, { patterns?, branch, commit?, path?, pageSize?, pagePos? })`:
/// the paths any of the `/.lww`-syntax globs `pattern` and `patterns`
/// matches, each `{ path, type, inode }`.
pub fn glob(service: &StoreService, args: &SdkValue) -> Answer {
    let omit = match args.get("omitHiddenCount") {
        None => false,
        Some(SdkValue::Bool(value)) => *value,
        Some(_) => {
            return Err(crate::families::args::invalid(
                "omitHiddenCount must be a boolean",
            ))
        }
    };
    let (stack, reader, name) = snapshot_target(service, args)?;
    // The call's caches, from the root's open on (#818 R4).
    let cached = Cached::new(&reader)?;
    let (snap, saved) = snapshot_in(service, &stack, &cached, name)?;
    let pattern = text(args, "pattern")?;
    let globs = search::Globs::of(args)?;
    let path = optional_path(args)?;
    let seen = visibility::Visibility::load(&service.store, &stack, &snap, saved.removals)?;
    // One path walk for the call (#818 R3), through its caches and memo.
    let memo = Memo::new(&cached);
    let entry = visibility::checked(&memo, &snap, &path, &seen)?;
    let filters = search::Filters::of(args)?;
    let numbered = args.get("page").is_some();
    if numbered && (filters.any() || globs.several()) {
        return Err(crate::families::args::invalid(
            "page cannot be combined with patterns, include, exclude or ignoreCase",
        ));
    }
    // Project the count independently of visibility. Direct Store callers
    // get the exact, page-independent total unless they explicitly opt out.
    let removed = if omit {
        None
    } else {
        Some(seen.hidden_matches(&memo, &snap, &path, &globs, |path| filters.excluded(path))?)
    };
    let page = if numbered {
        results::glob(
            &service.store,
            &reader,
            &snap,
            pattern,
            &path,
            &seen,
            query::result_page(args)?,
        )?
    } else {
        let (limit, pos) = paging(args)?;
        positional::glob(
            memo,
            &snap,
            &globs,
            &path,
            entry,
            &seen,
            &filters,
            limit,
            pos,
            args.get_text("afterPath"),
            // Wide windows where a demand costs a round trip (#818 R6).
            cached.wide(),
        )?
    };
    let page = match removed {
        Some(count) => visibility::with_removed_count(page, count),
        None => page,
    };
    results::pin(
        &service.store,
        &snap,
        &saved.record,
        &saved.recorded,
        Ok(page),
    )
}
