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
    // The count covers the filtered query before pagination.
    let removed = seen.hidden_matches_wide(&memo, &snap, &path, &globs, cached.wide(), |path| {
        filters.excluded(path)
    })?;
    if numbered {
        return results::pin(
            &service.store,
            &snap,
            &saved.record,
            &saved.recorded,
            results::glob(
                &service.store,
                memo,
                &snap,
                pattern,
                &path,
                entry,
                &seen,
                query::result_page(args)?,
                cached.wide(),
            )
            .map(|value| visibility::with_removed_count(value, removed)),
        );
    }
    let (limit, pos) = paging(args)?;
    let after_path = args.get_text("afterPath");
    results::pin(
        &service.store,
        &snap,
        &saved.record,
        &saved.recorded,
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
            after_path,
            // Wide windows where a demand costs a round trip (#818 R6).
            cached.wide(),
        )
        .map(|value| visibility::with_removed_count(value, removed)),
    )
}
