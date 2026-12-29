#[path = "../../../layerfs-store-service/tests/support/sdk.rs"]
#[allow(dead_code)]
mod sdk;

use super::{installed, mounted::Harness, rig::root};
use layerfs_history::{AddLayerOutcome, AddLayerRequest, BranchId, HistoryName, LayerStackId};
use layerfs_protocol::{daemon::Reply, sdk::SdkValue};
use std::{fs, path::Path, process::Command, time::SystemTime};

const OLD: &str = "fn main() { println!(\"old\"); }\n";
const NEW: &str = "fn main() { println!(\"new\"); }\n";

fn build_and_run(source: &Path, target: &Path) -> String {
    let build = Command::new(env!("CARGO"))
        .args([
            "build",
            "--locked",
            "--offline",
            "--quiet",
            "-j",
            "4",
            "--target-dir",
        ])
        .arg(target)
        .current_dir(source)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );

    let output = Command::new(target.join("debug/merge-mtime"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn cargo_rebuilds_after_branch_merge_without_clean() {
    prove_cargo_rebuild("merge-mtime-cargo", true);
}

#[test]
fn cargo_rebuilds_after_content_advance_without_clean() {
    prove_cargo_rebuild("advance-mtime-cargo", false);
}

#[test]
fn cargo_rebuilds_after_delayed_workspace_commit_publication() {
    prove_publication("publish-mtime-cargo", true);
}

#[test]
fn exact_commit_root_publication_leaves_warm_cargo_stale() {
    prove_publication("publish-exact-root-cargo", false);
}

/// #1409: another agent commits the source, this mount builds what it still
/// shows, then its own Commit merges the moved head.
#[test]
fn cargo_rebuilds_after_a_workspace_commit_merged_a_moved_head() {
    prove_workspace_commit("commit-mtime-cargo", true);
}

/// The same for a mount with no edit of its own, which only takes the head.
#[test]
fn cargo_rebuilds_after_a_clean_workspace_took_a_moved_head() {
    prove_workspace_commit("sync-mtime-cargo", false);
}

fn prove_workspace_commit(label: &str, edited: bool) {
    let fixture = sdk::Fixture::new(label, cargo_project);
    fixture.fork("a");
    let branch = BranchId::named(
        LayerStackId::from_authority([23; 16]),
        &HistoryName::new("a").unwrap(),
    );
    let kernel = fixture.host.directory.join("kernel");
    fs::create_dir(&kernel).unwrap();
    let harness = Harness::new(fixture.service.store.clone(), &kernel, branch);
    let ready = harness.mount(1);
    fixture.apply("a", vec![sdk::write("/src/main.rs", NEW)]);
    std::thread::sleep(std::time::Duration::from_millis(10));

    let target = fixture.host.directory.join("target");
    let source = root(&ready).join("src/main.rs");
    let manifest = root(&ready).join("Cargo.toml");
    let before = build_and_run(root(&ready), &target);
    let built = mtime(&target.join("debug/merge-mtime"));
    let unchanged = mtime(&manifest);
    if edited {
        fs::write(root(&ready).join("note"), "an edit of its own\n").unwrap();
    }
    harness.try_commit(ready.token).unwrap();

    let merged = fs::read_to_string(&source).unwrap();
    let (live, unchanged_after) = (mtime(&source), mtime(&manifest));
    let after = build_and_run(root(&ready), &target);
    let committed = fixture.call(
        "file.stat",
        vec![
            ("branch", SdkValue::text("a")),
            ("path", SdkValue::text("/src/main.rs")),
        ],
    );
    harness.unmount(&ready);
    harness.stop();
    fixture.cleanup();

    assert_eq!(before, "old\n");
    assert_eq!(merged, NEW);
    assert_eq!(
        after, "new\n",
        "Cargo reused stale output (build={built:?}, merged source={live:?})"
    );
    assert!(live > built);
    assert_eq!(committed.get_int("modifiedMs"), Some(millis(live)));
    assert_eq!(unchanged_after, unchanged);
}

fn prove_publication(label: &str, stamp: bool) {
    let fixture = sdk::Fixture::new(label, cargo_project);
    fixture.fork("git-import");
    let imported = fixture.workspace_commit(
        "git-import",
        &[
            sdk::Change::SaveOver("/src/main.rs", NEW.as_bytes()),
            sdk::Change::SaveOver("/Cargo.toml", MANIFEST.as_bytes()),
            sdk::Change::Mtime("/Cargo.toml", 456),
        ],
        77,
        || {},
    );
    let Some(layerfs_history::CommitOutcome::Committed { record, .. }) = imported.history else {
        panic!("git import: {:?}", imported.history);
    };
    let incoming = record.id.to_string();
    let before_layer = fixture.call("branch.fork", vec![("name", SdkValue::text("main-before"))]);

    let kernel = fixture.host.directory.join("kernel");
    fs::create_dir(&kernel).unwrap();
    let branch = |name| {
        BranchId::named(
            LayerStackId::from_authority([23; 16]),
            &HistoryName::new(name).unwrap(),
        )
    };
    let mut harness = Harness::new(
        fixture.service.store.clone(),
        &kernel,
        branch("main-before"),
    );
    let target = fixture.host.directory.join("target");
    let source_root = kernel.join("source");
    fs::create_dir(&source_root).unwrap();
    let mount = |harness: &Harness, tag| {
        let token = harness.bind(tag);
        match harness.try_attach_at(token, &source_root).unwrap().reply {
            Reply::Ready(ready) => *ready,
            reply => panic!("{reply:?}"),
        }
    };
    let ready = mount(&harness, 1);
    let before = build_and_run(&source_root, &target);
    let unchanged = mtime(&root(&ready).join("Cargo.toml"));
    let old_source = mtime(&root(&ready).join("src/main.rs"));
    let built = mtime(&target.join("debug/merge-mtime"));
    harness.try_unmount(ready.token).unwrap();
    assert!(super::mounted::mount_entry(source_root.to_str().unwrap()).is_none());

    if stamp {
        let published = fixture.call(
            "branch.publish",
            vec![
                ("branch", SdkValue::text("git-import")),
                ("at", SdkValue::text(&incoming)),
            ],
        );
        assert_eq!(published.get_text("kind"), Some("Added"));
        let layer = published.get("publishedLayer").unwrap();
        assert_eq!(layer.get_text("sourceCommit"), Some(incoming.as_str()));
        let source_root = layerfs_protocol::sdk::hex(record.root.as_bytes());
        assert_ne!(layer.get_text("root"), Some(source_root.as_str()));
    } else {
        // The former branch.publish path sent the Commit root straight to
        // add_layer. Keep that control on the same live FUSE and Cargo path.
        let outcome = fixture
            .service
            .store
            .history()
            .add_layer(&AddLayerRequest {
                stack: record.stack,
                branch: branch("git-import"),
                commit: record.id,
                expected_stack_head: record.base_layer,
                expected_branch_base: record.base_layer,
            })
            .unwrap();
        assert!(matches!(outcome, AddLayerOutcome::Added { .. }));
    }
    fixture.fork("main-after");
    harness.branch = branch("main-after");
    let ready = mount(&harness, 2);
    assert_eq!(root(&ready), source_root);
    let source = root(&ready).join("src/main.rs");
    let contents = fs::read_to_string(&source).unwrap();
    let published_time = mtime(&source);
    let unchanged_after = mtime(&root(&ready).join("Cargo.toml"));
    let after = build_and_run(root(&ready), &target);
    harness.try_unmount(ready.token).unwrap();
    assert!(super::mounted::mount_entry(source_root.to_str().unwrap()).is_none());
    harness.stop();

    let stat = |branch, at: &str, path| {
        fixture
            .call(
                "file.stat",
                vec![
                    ("branch", SdkValue::text(branch)),
                    ("commit", SdkValue::text(at)),
                    ("path", SdkValue::text(path)),
                ],
            )
            .get_int("modifiedMs")
            .unwrap()
    };
    assert_eq!(
        stat(
            "main",
            before_layer.get_text("commit").unwrap(),
            "/src/main.rs"
        ),
        millis(old_source)
    );
    assert_eq!(stat("git-import", &incoming, "/src/main.rs"), 123_000);
    assert_eq!(stat("git-import", &incoming, "/Cargo.toml"), 456_000);
    fixture.cleanup();

    assert_eq!(before, "old\n");
    assert_eq!(contents, NEW);
    if stamp {
        assert_eq!(
            after, "new\n",
            "Cargo reused stale output (build={built:?}, published source={published_time:?})"
        );
        assert!(published_time > built);
        assert_eq!(unchanged_after, unchanged);
    } else {
        assert_eq!(
            after, "old\n",
            "an exact-root publication reproduces the stale build"
        );
        assert_eq!(millis(published_time), 123_000);
        assert!(published_time < built);
    }
}

const MANIFEST: &str =
    "[package]\nname = \"merge-mtime\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";

fn cargo_project(source: &Path) -> usize {
    fs::write(source.join("Cargo.toml"), MANIFEST).unwrap();
    fs::write(
        source.join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"merge-mtime\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::create_dir(source.join("src")).unwrap();
    fs::write(source.join("src/main.rs"), OLD).unwrap();
    4
}

fn mtime(path: &Path) -> SystemTime {
    fs::metadata(path).unwrap().modified().unwrap()
}

fn millis(time: SystemTime) -> i64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn prove_cargo_rebuild(label: &str, divergent: bool) {
    let fixture = sdk::Fixture::new(label, cargo_project);
    fixture.fork("a");
    fixture.fork("b");
    fixture.apply("b", vec![sdk::write("/src/main.rs", NEW)]);
    if divergent {
        fixture.apply("a", vec![sdk::write("/note", "a diverged\n")]);
    }
    let incoming = fixture.call(
        "file.stat",
        vec![
            ("branch", SdkValue::text("b")),
            ("path", SdkValue::text("/src/main.rs")),
        ],
    );
    let incoming_ms = incoming.get_int("modifiedMs").unwrap();
    let branch = BranchId::named(
        LayerStackId::from_authority([23; 16]),
        &HistoryName::new("a").unwrap(),
    );
    let kernel = fixture.host.directory.join("kernel");
    fs::create_dir(&kernel).unwrap();
    let harness = Harness::new(fixture.service.store.clone(), &kernel, branch);
    let ready = harness.mount(1);
    let target = fixture.host.directory.join("target");
    let before = build_and_run(root(&ready), &target);
    let unchanged = fs::metadata(root(&ready).join("Cargo.toml"))
        .unwrap()
        .modified()
        .unwrap();
    let build_ms = fs::metadata(target.join("debug/merge-mtime"))
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    if divergent {
        harness.unmount(&ready);
    }

    fixture.call(
        "branch.merge",
        vec![
            ("branch", SdkValue::text("a")),
            ("with", SdkValue::text("b")),
        ],
    );
    let ready = if divergent {
        harness.mount(2)
    } else {
        harness.try_commit(ready.token).unwrap();
        ready
    };
    let source = root(&ready).join("src/main.rs");
    let merged_ms = fs::metadata(&source)
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let merged_source = fs::read_to_string(&source).unwrap();
    let unchanged_after = fs::metadata(root(&ready).join("Cargo.toml"))
        .unwrap()
        .modified()
        .unwrap();
    let after = build_and_run(root(&ready), &target);
    harness.unmount(&ready);
    harness.stop();
    fixture.cleanup();

    assert_eq!(before, "old\n");
    assert_eq!(merged_source, NEW);
    assert_eq!(unchanged_after, unchanged);
    assert!(incoming_ms < build_ms);
    assert_eq!(
        after, "new\n",
        "Cargo reused stale output (B={incoming_ms}, build={build_ms}, merged source={merged_ms})"
    );
}
