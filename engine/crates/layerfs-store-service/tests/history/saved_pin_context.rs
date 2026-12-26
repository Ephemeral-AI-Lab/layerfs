//! A Branch-qualified pin (layerfs-project#407), as `file.history` and
//! `project export --at` resolve it through `saved::resolve_context`: a
//! Commit the Branch inherited where it was forked is in its history under
//! any number of the Branch's own Commits; a Commit only a merge's second
//! parent joins is not, nor is one of a Branch that does not hold it; and
//! the first-parent walk stops at its work bound.
use crate::{catalog, support};
use layerfs_content::ObjectId;
use layerfs_history::NodeId;
use layerfs_protocol::sdk::{node_text, SdkValue};
use layerfs_store_service::{history::saved, lookup};
use std::fs;
use support::{write, Fixture};

fn text(value: &str) -> SdkValue {
    SdkValue::text(value)
}

/// `/timeline` with three Commits on `origin` (its head is the pin), `child`
/// forked there with `depth` Commits of its own, and `uncle` forked from main.
/// The Commits of `origin` are oldest first.
fn project(label: &str, depth: usize) -> (Fixture, [NodeId; 3], [ObjectId; 2]) {
    let fixture = Fixture::new(label, |source| {
        fs::write(source.join("timeline"), "base\n").unwrap();
        1
    });
    fixture.fork("roots");
    let mut roots = Vec::new();
    for content in ["a\n", "b\n"] {
        fixture.apply("roots", vec![write("/timeline", content)]);
        roots.push(catalog::root_of(&fixture, catalog::head(&fixture, "roots")));
    }
    fixture.fork("origin");
    let mut inherited = Vec::new();
    for content in ["first\n", "second\n", "third\n"] {
        fixture.apply("origin", vec![write("/timeline", content)]);
        inherited.push(catalog::head(&fixture, "origin"));
    }
    for (name, from) in [("child", "origin"), ("uncle", "main")] {
        fixture.call(
            "branch.fork",
            vec![("name", text(name)), ("from", text(from))],
        );
    }
    let (inherited, roots) = (
        <[NodeId; 3]>::try_from(inherited).unwrap(),
        <[ObjectId; 2]>::try_from(roots).unwrap(),
    );
    extend(&fixture, depth, roots);
    (fixture, inherited, roots)
}

/// `count` more Commits on `child`, oldest first.
fn extend(fixture: &Fixture, count: usize, roots: [ObjectId; 2]) -> Vec<NodeId> {
    let mut current = catalog::root_of(fixture, catalog::head(fixture, "child"));
    (0..count)
        .map(|_| {
            current = if current == roots[0] {
                roots[1]
            } else {
                roots[0]
            };
            NodeId::Commit(catalog::commit(fixture, "child", current))
        })
        .collect()
}

fn resolve(
    fixture: &Fixture,
    branch: &str,
    node: NodeId,
) -> Result<NodeId, layerfs_protocol::sdk::SdkRefusal> {
    let stack = lookup::project(&fixture.service.store, "installed").unwrap();
    saved::resolve_context(
        &fixture.service.store,
        &stack,
        branch,
        Some(&node_text(node)),
    )
}

/// A Commit recorded on another Branch is in the history of the Branch forked
/// at it, however many Commits that Branch made since; `file.history` reads
/// at it.
#[test]
fn an_inherited_commit_is_in_the_history_of_the_branch_forked_at_it() {
    let (fixture, inherited, _) = project("saved-pin-inherited", 100);
    let pinned = inherited[2];
    for branch in ["origin", "child"] {
        assert_eq!(
            resolve(&fixture, branch, pinned).unwrap(),
            pinned,
            "{branch}"
        );
    }
    let at = node_text(pinned);
    let history = fixture.call(
        "file.history",
        vec![
            ("branch", text("child")),
            ("commit", text(&at)),
            ("path", text("/timeline")),
        ],
    );
    assert_eq!(
        history.get("at").and_then(|at| at.get_text("id")),
        Some(at.as_str())
    );
    fixture.cleanup();
}

/// Changing only the Branch name does not make a Commit reachable: a Branch
/// that does not hold it refuses the pin, and so does a Branch whose merge
/// joined it as a second parent, which is a named link, not history.
#[test]
fn a_commit_outside_the_first_parent_history_is_refused() {
    let (fixture, inherited, _) = project("saved-pin-outside", 0);
    let pinned = inherited[2];
    let refused = |branch: &str, node: NodeId| {
        let refusal = resolve(&fixture, branch, node).unwrap_err();
        assert_eq!(refusal.code, "NoSuchCommit", "{branch}: {refusal:?}");
        assert_eq!(
            refusal.message,
            "saved version is not in this branch history"
        );
    };
    for branch in ["uncle", "main"] {
        refused(branch, pinned);
    }
    for branch in ["left", "right"] {
        fixture.call(
            "branch.fork",
            vec![("name", text(branch)), ("from", text("main"))],
        );
        fixture.apply(branch, vec![write(&format!("/{branch}.txt"), branch)]);
    }
    let (first, joined) = (
        catalog::head(&fixture, "left"),
        catalog::head(&fixture, "right"),
    );
    fixture.call(
        "branch.merge",
        vec![
            ("branch", text("left")),
            ("with", text("right")),
            ("name", text("merged")),
            ("message", text("s407")),
        ],
    );
    refused("merged", pinned);
    refused("merged", joined);
    // the first parent is history
    assert_eq!(resolve(&fixture, "merged", first).unwrap(), first);
    fixture.cleanup();
}

/// The bound is `LOOKUP_WORK` first-parent nodes, the head first, and no
/// more: the last inherited Commit inside it resolves, the ones below it are
/// refused `Capacity`, and the bound moves with the head.
#[test]
fn the_walk_stops_at_its_work_bound() {
    let (fixture, inherited, roots) = project("saved-pin-bound", saved::LOOKUP_WORK - 1);
    let [first, second, pinned] = inherited;
    // LOOKUP_WORK - 1 steps below the head
    assert_eq!(resolve(&fixture, "child", pinned).unwrap(), pinned);
    let beyond = |node: NodeId| {
        let refusal = resolve(&fixture, "child", node).unwrap_err();
        assert_eq!(refusal.code, "Capacity", "{refusal:?}");
        assert_eq!(
            refusal.message,
            "saved history lookup work bound reached; narrow the starting branch context"
        );
    };
    // LOOKUP_WORK steps below it, then one more
    beyond(second);
    beyond(first);
    // the head moved on: the Commit that was the last inside is the first out
    extend(&fixture, 1, roots);
    beyond(pinned);
    fixture.cleanup();
}

/// An inherited Commit costs the same statements whatever the Branch made
/// since: the catalog's lineage answers from the head's line and the Commit's.
#[test]
fn an_inherited_commit_costs_the_same_statements_at_any_depth() {
    let (fixture, inherited, roots) = project("saved-pin-cost", 0);
    let pinned = inherited[2];
    let mut made = 0;
    let mut costs = Vec::new();
    for depth in [1, 10, 100, 1_000] {
        extend(&fixture, depth - made, roots);
        made = depth;
        let before = fixture.work();
        assert_eq!(resolve(&fixture, "child", pinned).unwrap(), pinned);
        costs.push(fixture.since(before).statements);
    }
    // 20 leaves room for a fixed read; the walk's cost follows the depth
    assert!(
        costs.iter().all(|cost| *cost == costs[0] && *cost <= 20),
        "{costs:?}"
    );
    fixture.cleanup();
}
