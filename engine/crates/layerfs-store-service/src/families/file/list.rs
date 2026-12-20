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
use layerfs_content::filesystem::{name::path::PathName, tree::pages::decoded::DecodedPages};
use layerfs_content::{AuthenticatedObjects, ContentResult, ObjectId};
use layerfs_protocol::sdk::SdkValue;

/// Keep decoded listing pages so marker windows can reuse their upper pages.
struct ListingPages<'a> {
    source: &'a dyn AuthenticatedObjects,
    decoded: DecodedPages,
}

impl AuthenticatedObjects for ListingPages<'_> {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        self.source.read_canonical_batch(ids)
    }

    fn decoded_pages(&self) -> Option<&DecodedPages> {
        Some(&self.decoded)
    }
}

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
    let mut seen = visibility::Visibility::load(&service.store, &stack, &snap, saved.removals)?;
    seen.index();
    let pages = ListingPages {
        source: &cached,
        decoded: DecodedPages::new(512 * 1024),
    };
    let entry = visibility::checked(&pages, &snap, &path, &seen)?;
    let removed = seen.hidden_children(&pages, &path, entry.as_ref())?;
    let answer = if args.get("page").is_some() {
        results::list(
            &service.store,
            &reader,
            &snap,
            &path,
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
        positional::list(&pages, &snap, &path, entry, filter, paging(args), after).map(|value| {
            match filter {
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
