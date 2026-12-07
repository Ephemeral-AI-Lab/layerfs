//! A dead Sandbox `op`'s settle decides from nothing but the `op`
//! (`lifecycle/remove.rs` `Sandbox`): a change another call writes beside
//! the `op` between the settle's first read and its write (a mount's daemon
//! entry or Workspace count, say) does not refuse it `Conflict`, and the
//! settle keeps that change (layerfs-project#373 N16). The Workspace mount
//! settles a dead `sandbox.remove` or `sandbox.create` this way
//! (`settle_dead_any`) without the home lock, beside other mounts that
//! write the record.
use layerfs_home::lock::flock;
use layerfs_home::record::intent::Op;
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::family::settle_dead_any;
use layerfs_sandbox::record::{lock, SandboxRecord};
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The most the test waits for the settle to reach the home lock.
const WAIT: Duration = Duration::from_secs(30);

fn home(tag: &str) -> PathBuf {
    let home = std::env::temp_dir().join(format!("layerfs-settle-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    home
}

/// Waits, at most [`WAIT`], until another open file holds `home`'s lock:
/// the settle has read and decided and now waits for the Sandbox's lock.
fn home_lock_held(home: &Path) {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(home.join("layerfs.lock"))
        .unwrap();
    let until = Instant::now() + WAIT;
    loop {
        if !flock::try_lock(&file, true).unwrap() {
            return;
        }
        flock::unlock(&file);
        assert!(
            Instant::now() < until,
            "the settle never took the home lock"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn a_change_beside_a_dead_op_is_kept_and_does_not_refuse_its_settle() {
    let home = home("beside");
    let op = Op::begin("sandbox.remove", "stop", SdkValue::Null)
        .unwrap()
        .unowned();
    let fields = SdkValue::map([
        ("layout", SdkValue::Int(4)),
        ("machine", SdkValue::text("native")),
    ]);
    let record = SandboxRecord::from_record("sb", fields).with_op(&op);
    record.write(&home).unwrap();
    // the Sandbox's lock, held as another call's write would hold it
    let held = lock(&home, "sb").unwrap();
    let settler = {
        let home = home.clone();
        std::thread::spawn(move || settle_dead_any(&home, "sb"))
    };
    home_lock_held(&home);
    // meanwhile another call writes beside the `op`
    let changed = SandboxRecord::read(&home, "sb")
        .unwrap()
        .unwrap()
        .with_workspaces(Some(7));
    changed.write(&home).unwrap();
    drop(held);
    let settled = settler.join().unwrap();
    let _ = std::fs::remove_dir_all(&home);
    let settled = settled
        .expect("the settle is not refused")
        .expect("a record");
    assert_eq!(settled.op(), None, "the dead op stays");
    let last = settled.last_op().cloned().unwrap_or_default();
    assert_eq!(last.get_text("outcome"), Some("stopped"), "{last:?}");
    assert_eq!(last.get_text("name"), Some("sandbox.remove"), "{last:?}");
    assert_eq!(
        settled.workspaces(),
        Some(7),
        "the other call's change is lost"
    );
}

#[test]
fn an_op_that_changed_meanwhile_still_refuses_its_settle() {
    let home = home("op-changed");
    let op = Op::begin("sandbox.remove", "stop", SdkValue::Null)
        .unwrap()
        .unowned();
    let fields = SdkValue::map([
        ("layout", SdkValue::Int(4)),
        ("machine", SdkValue::text("native")),
    ]);
    SandboxRecord::from_record("sb", fields)
        .with_op(&op)
        .write(&home)
        .unwrap();
    let held = lock(&home, "sb").unwrap();
    let settler = {
        let home = home.clone();
        std::thread::spawn(move || settle_dead_any(&home, "sb"))
    };
    home_lock_held(&home);
    // the same `op` moved on meanwhile: what the settle decided on changed
    let moved = op.clone().at("delete");
    let changed = SandboxRecord::read(&home, "sb")
        .unwrap()
        .unwrap()
        .with_op(&moved);
    changed.write(&home).unwrap();
    drop(held);
    let settled = settler.join().unwrap();
    let _ = std::fs::remove_dir_all(&home);
    let refusal = settled.expect_err("a changed op is refused");
    assert_eq!(refusal.code, "Conflict", "{refusal:?}");
}
