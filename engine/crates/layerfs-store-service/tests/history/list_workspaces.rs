//! The answer behind `sandbox.list_workspaces`: one daemon's Workspaces on one
//! project, each with its Branch's name and whether its head moved, however
//! many Branches the project has, and `since` its version answers `unchanged`
//! until what it shows moves. Normal profile.
use crate::support;

use layerfs_history::{BranchSnapshot, HistoryName, LayerStackId};
use layerfs_protocol::sdk::SdkValue;
use layerfs_store_service::{
    families::{
        self,
        operator::{self, WorkspaceView},
    },
    lookup::hex,
};
use std::fs;
use support::{write, Fixture};

fn names(value: &SdkValue, list: &str, field: &str) -> Vec<String> {
    match value.get(list) {
        Some(SdkValue::List(items)) => items
            .iter()
            .filter_map(|item| item.get_text(field).map(str::to_owned))
            .collect(),
        other => panic!("{list}: {other:?}"),
    }
}

/// The item `view` is listed as, on a Branch now called `branch`.
fn item(view: &WorkspaceView, branch: &str, head_moved: bool) -> SdkValue {
    let binding = &view.binding;
    let (inodes, entries) = view.dirty.unwrap();
    let mut fields = vec![
        ("workspace", SdkValue::text(view.workspace.as_str())),
        ("namespace", SdkValue::Int(view.namespace)),
        ("branch", SdkValue::text(branch)),
        ("base", SdkValue::Null),
        (
            "baseLayer",
            SdkValue::text(hex(binding.branch.base_layer.as_slice())),
        ),
        (
            "root",
            SdkValue::text(hex(binding.effective_root.as_bytes())),
        ),
        ("activity", SdkValue::text("idle")),
        ("mounted", SdkValue::Bool(true)),
        ("directory", SdkValue::opt_text(view.directory.clone())),
        ("headMovedSinceMount", SdkValue::Bool(head_moved)),
        (
            "dirty",
            SdkValue::map([
                ("inodes", SdkValue::Int(inodes as i64)),
                ("entries", SdkValue::Int(entries as i64)),
            ]),
        ),
        ("pendingMerge", SdkValue::Bool(view.pending_merge)),
        ("revision", SdkValue::Int(view.revision.unwrap())),
    ];
    if let Some(cause) = &view.broken {
        fields.push(("broken", SdkValue::Bool(true)));
        fields.push(("brokenCause", SdkValue::text(cause.as_str())));
    }
    SdkValue::Map(
        fields
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect(),
    )
}

/// Read as the daemon reads it (layerfs-project#181): the project's stack
/// first, then `workspaces_for_stack`. Every field of each Workspace, on main
/// and on a Branch beyond the first Branch page whose head moved since,
/// nothing of the project's history, and a Workspace bound to another project
/// left out; listed for that other stack, it alone.
#[test]
fn a_stack_s_workspaces_are_listed_with_their_branch_and_its_head() {
    let fixture = Fixture::new("operator-workspaces-only", |source| {
        fs::write(source.join("seed.txt"), b"seed\n").unwrap();
        1
    });
    for n in 1..=70 {
        fixture.fork(&format!("b{n:02}"));
    }
    let history = fixture.service.store.history();
    let installed = HistoryName::new("installed").unwrap();
    let stack = history
        .layer_stack_named(&installed)
        .unwrap()
        .expect("installed stack")
        .id;
    let binding = |name: &str| {
        let branch = history
            .branch_named(stack, &HistoryName::new(name).unwrap())
            .unwrap()
            .unwrap_or_else(|| panic!("{name} exists"));
        history
            .branch_snapshot(branch.id)
            .unwrap()
            .unwrap_or_else(|| panic!("{name} snapshot"))
    };
    let view = |n: i64, binding: BranchSnapshot| WorkspaceView {
        workspace: format!("workspace-{n}"),
        namespace: n,
        binding,
        activity: "idle",
        mounted: true,
        broken: (n == 1).then(|| "stopped".to_owned()),
        directory: Some(format!("/workspaces/{n}")),
        dirty: Some((n as u64, 2)),
        pending_merge: n % 2 == 1,
        revision: Some(n),
    };
    // two Workspaces on one Branch, one beyond the first Branch page with
    // its head moved since, one on main, and one whose binding belongs to
    // another project
    let mut views = vec![
        view(1, binding("b01")),
        view(2, binding("b01")),
        view(3, binding("b70")),
    ];
    fixture.apply("b70", vec![write("/after-mount.txt", "moved\n")]);
    views.push(view(4, binding("main")));
    let other = LayerStackId::from_authority([0xee; 16]);
    let mut foreign = binding("b01");
    foreign.branch.stack = other;
    views.push(view(5, foreign));
    let store = &fixture.service.store;
    let args = SdkValue::Map(vec![("project".to_owned(), SdkValue::text("installed"))]);
    let read = families::args::stack(store, &args).unwrap().id;
    assert_eq!(read, stack);
    let alone = operator::workspaces_for_stack(store, &args, read, &views).unwrap();
    assert_eq!(alone.get_text("kind"), Some("ok"));
    assert_eq!(
        alone.get("workspaces"),
        Some(&SdkValue::List(vec![
            item(&views[0], "b01", false),
            item(&views[1], "b01", false),
            item(&views[2], "b70", true),
            item(&views[3], "main", false),
        ]))
    );
    assert_eq!(
        names(&alone, "workspaces", "workspace"),
        ["workspace-1", "workspace-2", "workspace-3", "workspace-4"]
    );
    assert_eq!(names(&alone, "workspaces", "branch")[2], "b70");
    let Some(SdkValue::List(listed)) = alone.get("workspaces") else {
        panic!("{alone:?}")
    };
    assert_eq!(listed[0].get("broken"), Some(&SdkValue::Bool(true)));
    assert_eq!(listed[0].get_text("brokenCause"), Some("stopped"));
    assert_eq!(listed[1].get("broken"), None);
    let SdkValue::Map(fields) = &alone else {
        panic!("{alone:?}")
    };
    let keys: Vec<&str> = fields.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(keys, ["kind", "version", "workspaces"]);
    // `since` its own version answers `unchanged`
    let version = alone.get_text("version").unwrap().to_owned();
    let since = SdkValue::Map(vec![
        ("project".to_owned(), SdkValue::text("installed")),
        ("since".to_owned(), SdkValue::Text(version)),
    ]);
    let same = operator::workspaces_for_stack(store, &since, read, &views).unwrap();
    assert_eq!(same.get_text("kind"), Some("unchanged"));
    // listed for the other stack: that project's Workspace alone
    let outsider = operator::workspaces_for_stack(store, &args, other, &views).unwrap();
    assert_eq!(names(&outsider, "workspaces", "workspace"), ["workspace-5"]);
    assert_ne!(outsider.get_text("version"), alone.get_text("version"));
    // no Workspace of the project: an empty list, still no history
    let none = operator::workspaces_for_stack(store, &args, read, &[]).unwrap();
    assert_eq!(none.get("workspaces"), Some(&SdkValue::List(Vec::new())));
    fixture.cleanup();
}
