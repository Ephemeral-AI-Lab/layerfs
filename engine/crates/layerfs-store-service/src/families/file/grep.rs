//! `file.grep`.
use crate::families::args::{
    invalid, optional_path, paging, snapshot_in, snapshot_target, text, Answer,
};
use crate::filesystem::cache::Cached;
use crate::{
    filesystem::{
        paged::{query, results},
        text::{grep::Options, search},
        tree::{positional, visibility},
    },
    StoreService,
};
use layerfs_content::compare::memo::Memo;
use layerfs_protocol::sdk::SdkValue;

/// `grep(pattern, { branch, commit?, path?, pageSize?, pagePos? })`: literal matches per line in text files.
pub fn grep(service: &StoreService, args: &SdkValue) -> Answer {
    let (stack, reader, name) = snapshot_target(service, args)?;
    // The call's caches, from the root's open on (#818 R4).
    let cached = Cached::new(&reader)?;
    let (snap, saved) = snapshot_in(service, &stack, &cached, name)?;
    let pattern = text(args, "pattern")?;
    if pattern.is_empty() {
        return Err(invalid("pattern is empty"));
    }
    let options = Options::of(args, pattern)?;
    let path =
        if options.paths.is_empty() || args.get_text("path").is_some_and(|path| !path.is_empty()) {
            Some(optional_path(args)?)
        } else {
            None
        };
    let seen = visibility::Visibility::load(&service.store, &stack, &snap, saved.removals)?;
    // One path walk for the call (#818 R3), through its caches and memo.
    let memo = Memo::new(&cached);
    let first = path
        .as_deref()
        .map(|path| visibility::checked(&memo, &snap, path, &seen))
        .transpose()?;
    let filters = search::Filters::of(args)?;
    if args.get("page").is_some() {
        if filters.any() || options.extended {
            return Err(crate::families::args::invalid(
                "page cannot be combined with include, exclude or ignoreCase",
            ));
        }
        return results::pin(
            &service.store,
            &snap,
            &saved.record,
            &saved.recorded,
            results::grep(
                &service.store,
                &reader,
                &snap,
                pattern,
                path.as_deref().unwrap_or("/"),
                &seen,
                query::result_page(args)?,
            ),
        );
    }
    let mut roots = std::collections::BTreeMap::new();
    if let Some((path, entry)) = path.as_ref().zip(first) {
        roots.insert(
            path.clone(),
            crate::filesystem::root::found(&snap, path, entry)?,
        );
    }
    for path in &options.paths {
        if roots.contains_key(path) {
            continue;
        }
        let entry = visibility::checked(&memo, &snap, path, &seen)?;
        roots.insert(
            path.clone(),
            crate::filesystem::root::found(&snap, path, entry)?,
        );
    }
    let (limit, pos) = paging(args)?;
    let resume = match args.get_text("afterPath") {
        Some(after_path) => {
            let skip = match args.get("afterSkip") {
                None | Some(SdkValue::Null) => 0,
                Some(SdkValue::Int(n)) if *n >= 0 => *n as u64,
                Some(_) => return Err(invalid("afterSkip must be a non-negative integer")),
            };
            let skipped = match args.get("afterSkipped") {
                None | Some(SdkValue::Null) => 0,
                Some(SdkValue::Int(n)) if *n >= 0 => *n,
                Some(_) => return Err(invalid("afterSkipped must be a non-negative integer")),
            };
            let offset = match args.get("afterOffset") {
                None | Some(SdkValue::Null) => None,
                Some(SdkValue::Int(n)) if *n >= 0 => Some(*n as u64),
                Some(_) => return Err(invalid("afterOffset must be a non-negative integer")),
            };
            let line = match args.get("afterLine") {
                None | Some(SdkValue::Null) => None,
                Some(SdkValue::Int(n)) if *n >= 1 => Some(*n as u64),
                Some(_) => return Err(invalid("afterLine must be a positive integer")),
            };
            let following = match args.get("afterFollowing") {
                None | Some(SdkValue::Null) => 0,
                Some(SdkValue::Int(n))
                    if (0..=crate::filesystem::text::grep::MAX_CONTEXT as i64).contains(n) =>
                {
                    *n as usize
                }
                Some(_) => {
                    return Err(invalid(format!(
                        "afterFollowing must be 0 to {}",
                        crate::filesystem::text::grep::MAX_CONTEXT
                    )))
                }
            };
            let done = match args.get("afterDone") {
                None | Some(SdkValue::Null) => false,
                Some(SdkValue::Bool(done)) => *done,
                Some(_) => return Err(invalid("afterDone must be a boolean")),
            };
            if offset.is_some() != line.is_some() {
                return Err(invalid("afterOffset and afterLine must be given together"));
            }
            if following > 0 && offset.is_none() {
                return Err(invalid("afterFollowing requires afterOffset and afterLine"));
            }
            if done && (offset.is_some() || following > 0) {
                return Err(invalid(
                    "afterDone cannot be combined with in-file offset resume",
                ));
            }
            Some(positional::GrepResume {
                root: args.get_text("afterRoot"),
                path: after_path,
                skip,
                skipped,
                offset,
                line,
                following,
                done,
            })
        }
        None => None,
    };
    results::pin(
        &service.store,
        &snap,
        &saved.record,
        &saved.recorded,
        positional::grep(
            &cached,
            memo,
            &snap,
            pattern,
            path.as_deref(),
            roots,
            &seen,
            &filters,
            &options,
            limit,
            pos,
            resume,
        ),
    )
}
