//! layerfs-project #471: a `branch.remove` and a `project.delete` that read
//! the label their caller registered cost the same call without the reads.
//! Every read of the Branch or the project — at admission and again before
//! the marker — is the held statement, so on a session that sent each
//! statement once nothing is left to prepare and the held call has the plain
//! call's counters. On a session that sent none of the marker's statements
//! but read the same Branch or project plainly before — a registration's
//! scope check, an Init — the held call sends as many statements and prepares
//! one more text: that plain read is not the marker's. Each line printed
//! `COUNT` is one call's counter delta.
//!
//! Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.

use super::commit_round_trips::{counted, own_catalog, Delta, Schema, CURSOR};
use crate::support::{branch_id, name, root, stack};
use layerfs_history::records::{
    ForkRequest, ForkSource, GcIntent, GcIntentKind, GcScopeKind, StackInitialization,
};
use layerfs_history::HistoryCatalog;
use layerfs_persistence::{PostgresHandles, PostgresSelection};
use layerfs_storage::StoragePolicy;

#[derive(Clone, Copy)]
enum Removal {
    Branch,
    Project,
}

impl Removal {
    fn said(self) -> &'static str {
        match self {
            Self::Branch => "branch.remove",
            Self::Project => "project.delete",
        }
    }
}

/// One removal of each kind on its own session, with (`held`) and without
/// the held reads: two projects to remove from, each label registered before
/// the first call. Answers the session's project, which lives to the end of
/// the comparison, and the counters of the first call and of the second.
fn session(url: &str, kind: Removal, held: bool) -> (Schema, [Delta; 2]) {
    let n = u8::from(matches!(kind, Removal::Project)) + 1;
    let binding = format!("lfs471_{n}_{}_{}", std::process::id(), u8::from(held));
    let schema = Schema {
        url: url.to_owned(),
        name: binding.clone(),
    };
    let selection = PostgresSelection::new(url, &schema.name);
    drop(
        PostgresHandles::create(
            &selection,
            StoragePolicy::frozen_default(),
            &own_catalog(&binding),
        )
        .unwrap(),
    );
    let handles = PostgresHandles::open_writable(&selection, binding.as_bytes(), CURSOR).unwrap();
    let history = &handles.history;
    let mut targets = Vec::new();
    for tag in [n, n + 0x10] {
        let (stack, branch) = (stack(tag), branch_id(tag));
        let record = history
            .initialize_layerstack(&StackInitialization {
                logical: 0,
                stack,
                name: name(&format!("project-{tag}")),
                scope: root(200),
                profile: root(201),
                genesis_root: root(1),
            })
            .unwrap();
        history
            .fork(&ForkRequest {
                stack,
                branch,
                name: name("gone"),
                source: ForkSource::Layer(record.head_layer),
            })
            .unwrap();
        let (scope, id): (GcScopeKind, &[u8]) = match kind {
            Removal::Branch => (GcScopeKind::Branch, branch.as_slice()),
            Removal::Project => (GcScopeKind::Project, stack.as_slice()),
        };
        let intent = GcIntent::shared([tag; 16], GcIntentKind::Removal, scope, id)
            .in_project(stack.as_slice())
            .named(Some(&format!("project-{tag}")), Some("gone"));
        history.gc_register(&intent).unwrap();
        targets.push((stack, branch, intent));
    }
    let mut deltas = [Delta::default(); 2];
    for (place, (stack, branch, intent)) in targets.into_iter().enumerate() {
        let phase = format!(
            "{} {}{}",
            ["cold", "warm"][place],
            kind.said(),
            if held { ", held" } else { "" }
        );
        let (gone, delta) = counted(
            "postgresql",
            &phase,
            &|| handles.diagnostics().unwrap(),
            || match kind {
                Removal::Branch if held => history.gc_remove_branch_held(branch, 1_000, &intent),
                Removal::Branch => history.gc_remove_branch(branch, 1_000, &intent),
                Removal::Project if held => history
                    .gc_delete_stack_held(stack, 1_000, &intent)
                    .map(drop),
                Removal::Project => history.gc_delete_stack(stack, 1_000, &intent).map(drop),
            },
        );
        gone.unwrap();
        deltas[place] = delta;
    }
    (schema, deltas)
}

#[test]
fn a_removal_that_reads_its_label_costs_the_removal_that_reads_none() {
    let Ok(url) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
        return;
    };
    for kind in [Removal::Branch, Removal::Project] {
        let (_plain, plain) = session(&url, kind, false);
        let (_held, held) = session(&url, kind, true);
        let [plain_cold, plain_warm] = plain;
        let [held_cold, held_warm] = held;
        let said = kind.said();
        assert_eq!(
            held_warm, plain_warm,
            "{said}: with every statement sent once, the held call is the plain call"
        );
        assert_eq!(held_warm.prepares, 0, "{said}: nothing is left to prepare");
        assert_eq!(
            held_cold.statements, plain_cold.statements,
            "{said}: the held read replaces the plain one, statement for statement"
        );
        assert_eq!(
            held_cold.round_trips - held_cold.prepares,
            plain_cold.round_trips - plain_cold.prepares,
            "{said}: a prepared statement adds a round trip only"
        );
        // The session read each target plainly before (the registration's
        // scope check, the Init); the marker's held read of it is its second
        // text for the same row.
        assert_eq!(
            held_cold.prepares,
            plain_cold.prepares + 1,
            "{said}: one more text on a session that read the target plainly"
        );
    }
}
