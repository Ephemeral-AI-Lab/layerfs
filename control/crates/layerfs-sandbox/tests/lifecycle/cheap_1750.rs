//! A regression lock for #1750: it needs no Store and no daemon, so it
//! runs wherever the crate does. It pins the idempotence of `end`, which
//! the destroy primitive reuses, and passes on unmodified main; it fails
//! only if `end` ever swallows a row or reports one twice. The kill-at-
//! each-step convergence tests come with the destroy primitive itself.

#![cfg(target_os = "linux")]

use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::lifecycle::mount_intents::{end, Bound, Branch};

/// Two bindings a removal path would hand to `mount_intents::discard`, each
/// with a known Workspace id and Branch id so `end` reaches the Store call
/// rather than stopping at "nothing records its Workspace id".
fn bindings() -> Vec<Bound> {
    vec![
        Bound {
            path: "/w/a".to_owned(),
            bound: Some((
                [1; 32],
                Branch::Id(layerfs_history::BranchId::from_authority([7; 16])),
            )),
        },
        Bound {
            path: "/w/b".to_owned(),
            bound: Some((
                [2; 32],
                Branch::Id(layerfs_history::BranchId::from_authority([8; 16])),
            )),
        },
    ]
}

/// The `left` sentences `end` answers when the Store it names cannot be
/// opened: one per binding, each naming its Workspace path.
fn sentences() -> Vec<String> {
    end(Err("no such Store"), &bindings())
        .into_iter()
        .filter_map(|value| match value {
            SdkValue::Text(text) => Some(text),
            _ => None,
        })
        .collect()
}

/// #1750's convergence argument rests on `end` reporting each binding it
/// could not end rather than swallowing it, and on a retry reporting the
/// same rows: a kill at the discard step must not silently lose a row, and
/// must not invent a second one. Against a Store that cannot be opened every
/// binding must come back as a `left` sentence naming its path, and calling
/// twice must report the same set.
#[test]
fn discarding_an_unreachable_store_reports_each_binding_twice() {
    let bindings = bindings();
    let first = sentences();
    let second = sentences();
    assert_eq!(
        first.len(),
        bindings.len(),
        "each unendable binding must be reported once, got {first:?}"
    );
    assert_eq!(
        first, second,
        "a retry must report the same rows, not fewer and not more"
    );
    for binding in &bindings {
        assert!(
            first
                .iter()
                .any(|sentence| sentence.contains(&binding.path)),
            "the sentences must name {}: {first:?}",
            binding.path
        );
    }
}
