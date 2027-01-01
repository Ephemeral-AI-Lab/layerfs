//! `file.list`.
use crate::families::args::{invalid, optional_path, paging, snapshot_in, snapshot_target, Answer};
use crate::filesystem::cache::Cached;
use crate::{
    filesystem::{
        paged::{query, results},
        tree::{positional, visibility},
    },
    StoreService,
};
use layerfs_content::filesystem::name::path::PathName;
use layerfs_protocol::sdk::SdkValue;

/// `list(path?, { branch, commit?, pageSize?, pagePos?, afterName? })`: one window of a directory.
pub fn list(service: &StoreService, args: &SdkValue) -> Answer {
    let after = match args.get("afterName") {
        None | Some(SdkValue::Null) => None,
        Some(SdkValue::Text(name)) => {
            if args.get("page").is_some() || args.get("pagePos").is_some() {
                return Err(invalid("afterName cannot be combined with page or pagePos"));
            }
            Some(PathName::new(name).map_err(|_| invalid("invalid afterName"))?)
        }
        Some(_) => return Err(invalid("afterName must be a nonempty entry name")),
    };
    let (stack, reader, name) = snapshot_target(service, args)?;
    // The call's caches, from the root's open on (#818 R4).
    let cached = Cached::new(&reader)?;
    let (snap, saved) = snapshot_in(service, &stack, &cached, name)?;
    let path = optional_path(args)?;
    let seen = visibility::Visibility::load(&service.store, &stack, &snap, saved.removals)?;
    let entry = visibility::checked(&cached, &snap, &path, &seen)?;
    let removed = seen.hidden_children(&cached, &path, entry.as_ref())?;
    let answer = if args.get("page").is_some() {
        results::list(
            &service.store,
            &cached,
            &snap,
            &path,
            entry,
            &seen,
            query::result_page(args)?,
        )
        .map(|value| visibility::with_removed_count(value, removed))
    } else {
        // A zero count is exact for this snapshot's listing, the contract of
        // `hidden_children`: `checked` refused a hidden directory, so only a
        // child's own marker could hide an entry, and the count looked up
        // every such marker's name. Debug builds check each listed entry.
        let filter = (removed > 0).then_some(&seen);
        positional::list(
            &cached,
            &snap,
            &path,
            entry,
            filter,
            paging(args),
            after,
            cached.wide(),
        )
        .map(|value| match filter {
            Some(_) => visibility::with_removed_count(value, removed),
            None => {
                debug_assert!(
                    match value.get("items") {
                        Some(SdkValue::List(items)) => items.iter().all(|item| {
                            item.get_text("path")
                                .is_some_and(|path| seen.hidden(path).is_none())
                        }),
                        _ => true,
                    },
                    "file.list counted no hidden child of {path} but lists a hidden entry"
                );
                visibility::with_removed_count(value, removed)
            }
        })
    };
    results::pin(
        &service.store,
        &snap,
        &saved.record,
        &saved.recorded,
        answer,
    )
}
