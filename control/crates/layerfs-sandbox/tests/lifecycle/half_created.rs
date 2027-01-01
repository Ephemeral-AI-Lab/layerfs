//! A Sandbox whose create never recorded its id, though it may have started
//! a daemon: its caller ended between the start and the record, or the
//! start's outcome was unknown. `sandbox.remove` closes such a Sandbox as it
//! closes a started one, or refuses and keeps its record; it never drops
//! the record and leaves the daemon running.
//!
//! - On a machine with a worker, the worker keeps its own record: the
//!   remove asks the worker to close it, and a worker that is not reached
//!   refuses the remove, naming `layerfs machine start`.
//!
//! Nothing runs a daemon.
#![cfg(any(target_os = "linux", target_os = "macos"))]
use layerfs_home::disk::{self, paths, read_record, write_record};
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::family::{remove, RemoveRequest, Removed};
use std::path::{Path, PathBuf};

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

/// A new home.
fn new_home(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lfs-half-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    disk::private_dir(&dir).unwrap();
    disk::ensure(&dir).unwrap();
    dir
}

/// `sandbox.remove(name, { force })`.
fn removed(
    home: &Path,
    name: &str,
    force: bool,
) -> Result<Removed, layerfs_protocol::sdk::SdkRefusal> {
    let mut sink = |_| {};
    let mut events = layerfs_home::reply::events::Events::new(&mut sink);
    let request = RemoveRequest {
        name: name.to_owned(),
        force,
    };
    remove(home, &mut events, &request, local, local_held)
}

#[test]
fn an_unstarted_sandbox_on_a_machine_is_closed_by_its_worker_or_kept() {
    let home = new_home("worker");
    write_record(
        &paths::machine_record(&home, "dev"),
        &SdkValue::map([
            ("name", t("dev")),
            ("platform", t("lima")),
            ("vm_name", t("layerfs-00000000-dev")),
            ("state", t("running")),
        ]),
    )
    .unwrap();
    write_record(
        &paths::store_record(&home, "shop"),
        &SdkValue::map([
            ("name", t("shop")),
            ("kind", t("sqlite")),
            ("machine", t("dev")),
        ]),
    )
    .unwrap();
    write_record(
        &paths::project_record(&home, "shop", "api"),
        &SdkValue::map([("name", t("api"))]),
    )
    .unwrap();
    // its create sent the start to the worker, which keeps its own record
    // and daemon, and the caller ended before the answer
    write_record(
        &paths::sandbox_record(&home, "s1"),
        &SdkValue::map([
            ("name", t("s1")),
            ("layout", SdkValue::Int(5)),
            ("machine", t("dev")),
        ]),
    )
    .unwrap();
    // the worker is not reached (nothing records it): the remove is refused
    // and the record stays, so a later remove can still reach what the
    // worker keeps. Why it failed is told at once, whoever holds the record
    let held = layerfs_sandbox::record::lock_in(&paths::sandbox_dir(&home, "s1"), "s1").unwrap();
    let asked = std::time::Instant::now();
    let refusal = match removed(&home, "s1", false) {
        Err(refusal) => refusal,
        Ok(_) => panic!("an unstarted Sandbox was removed without its worker"),
    };
    assert!(asked.elapsed() < std::time::Duration::from_secs(30));
    drop(held);
    assert_eq!(refusal.code, "Unavailable", "{refusal:?}");
    assert_eq!(
        refusal.detail.get_text("fix"),
        Some("layerfs machine start dev"),
        "{refusal:?}"
    );
    assert!(paths::sandbox_record(&home, "s1").is_file());

    // A local claim with no environment or destroy marker proves there is
    // no runtime: its records go and the home keeps its tombstone.
    let generation = "p1:aa11.sandbox:0000000000000010:aa";
    write_record(
        &paths::sandbox_record(&home, "s2"),
        &SdkValue::map([
            ("name", t("s2")),
            ("layout", SdkValue::Int(5)),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("generation", t(generation)),
        ]),
    )
    .unwrap();
    assert!(matches!(
        removed(&home, "s2", false),
        Ok(Removed::AlreadyGone { .. })
    ));
    assert!(!paths::sandbox_dir(&home, "s2").exists());
    let tombstone = read_record(&paths::sandbox_tombstone(
        &home,
        layerfs_home::names::HOST_MACHINE,
        "s2",
    ))
    .unwrap()
    .expect("the removal's tombstone");
    assert_eq!(tombstone.get_text("generation"), Some(generation));
    std::fs::remove_dir_all(home).unwrap();
}

/// A close here has no mounted Workspace to drain.
struct NoDrain;

impl layerfs_sandbox::lifecycle::serve::WorkspaceDrain for NoDrain {
    fn drain(
        &self,
        _: &layerfs_sandbox::route::machine::Host,
        _: &str,
        _: &layerfs_store::data::project::record::discovery::Guard,
    ) {
    }
}

/// The in-process runner `remove` takes (the workspace crate's dispatch in
/// the product): the Sandbox's own dispatch, with no Workspace to drain.
fn local(
    host: layerfs_sandbox::route::machine::Host,
    call: layerfs_sandbox::route::machine::Call,
) -> layerfs_home::reply::outcome::Outcome {
    layerfs_sandbox::route::machine::dispatch::call(host, call, &NoDrain)
}

fn local_held(
    host: layerfs_sandbox::route::machine::Host,
    call: layerfs_sandbox::route::machine::Call,
    turn: &layerfs_store::data::project::record::discovery::Guard,
) -> layerfs_home::reply::outcome::Outcome {
    let layerfs_sandbox::route::machine::Call::Close { force, held } = call else {
        return local(host, call);
    };
    let directory = layerfs_sandbox::record::discovery::sandbox_dir(&host)?;
    layerfs_sandbox::lifecycle::serve::close_held(
        &host,
        force,
        held.as_deref().unwrap_or_default(),
        &NoDrain,
        &directory,
        turn,
    )
}
