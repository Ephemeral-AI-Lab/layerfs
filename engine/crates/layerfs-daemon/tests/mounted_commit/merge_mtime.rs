#[path = "../../../layerfs-store-service/tests/support/sdk.rs"]
#[allow(dead_code)]
mod sdk;

use super::{installed, mounted::Harness, rig::root};
use layerfs_history::{BranchId, HistoryName, LayerStackId};
use layerfs_protocol::sdk::SdkValue;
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

fn prove_cargo_rebuild(label: &str, divergent: bool) {
    let fixture = sdk::Fixture::new(label, |source| {
        fs::write(
            source.join("Cargo.toml"),
            "[package]\nname = \"merge-mtime\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(
            source.join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"merge-mtime\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::create_dir(source.join("src")).unwrap();
        fs::write(source.join("src/main.rs"), OLD).unwrap();
        4
    });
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
