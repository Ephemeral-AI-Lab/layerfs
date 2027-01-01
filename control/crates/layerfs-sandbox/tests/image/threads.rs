//! Docker reader thread refusal (layerfs-project#213).
use crate::fixture::Tar;
use crate::standin::Standin;
use crate::thread_limit;
use layerfs_home::reply::events::Events;
use layerfs_sandbox::image::cache::architecture;
use layerfs_sandbox::image::copy::load::{load, Target};
use std::fs;

const ID_1: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
fn copy_cached_image(copy: &thread_limit::Copy) {
    let base = copy.arg();
    let standin = Standin::new(&base.join("standin"));
    let home = base.join("home");
    fs::create_dir_all(&home).unwrap();
    layerfs_home::disk::open(&home).unwrap();
    standin.image(ID_1, &["demo/pg:17"], ("linux", architecture()), 4000);
    standin.export(
        &Tar::new()
            .file("etc/os-release", 0o644, b"ID=debian\n")
            .finish(),
    );
    let mut sink = |_| {};
    let loaded = load(
        &standin.docker(),
        &mut Events::new(&mut sink),
        &mut Target::local(&home, layerfs_home::names::HOST_MACHINE),
        None,
        "demo/pg:17",
    )
    .unwrap();
    assert!(!loaded.reused);

    // Record whether Docker is invoked while reader threads are denied.
    let marker = base.join("invoked");
    let program = standin.dir.join("docker");
    let wrapped = format!(
        "#!/bin/sh\necho invoked >> \"{}\"\n{}",
        marker.display(),
        fs::read_to_string(&program).unwrap()
    );
    fs::write(&program, wrapped).unwrap();

    copy.ready();
    let refusal = load(
        &standin.docker(),
        &mut Events::new(&mut sink),
        &mut Target::local(&home, layerfs_home::names::HOST_MACHINE),
        None,
        "demo/pg:17",
    )
    .unwrap_err();
    copy.limited(format!(
        "code={} what={} invoked={}",
        refusal.code,
        refusal.detail.get_text("what").unwrap_or("none"),
        marker.exists()
    ));

    let reused = load(
        &standin.docker(),
        &mut Events::new(&mut sink),
        &mut Target::local(&home, layerfs_home::names::HOST_MACHINE),
        None,
        "demo/pg:17",
    )
    .unwrap();
    copy.restored(format!(
        "reused={} invoked={}",
        reused.reused,
        marker.exists()
    ));
}

#[test]
fn thread_limit_refused_docker_reader_rejects_without_cache_fallback_or_invoking_docker() {
    if let Some(copy) = thread_limit::copy("docker-read") {
        return copy_cached_image(&copy);
    }
    let base = std::env::temp_dir().join(format!("layerfs-docker-read-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();
    let Some(mut parent) = thread_limit::Parent::start(
        "docker-read",
        "threads::thread_limit_refused_docker_reader_rejects_without_cache_fallback_or_invoking_docker",
        &base,
    ) else {
        eprintln!("NOT_RUN thread_limit: only Linux, through prlimit, denies a copy its threads");
        let _ = fs::remove_dir_all(&base);
        return;
    };
    parent.deny();
    assert_eq!(
        parent.limited(),
        "code=Unavailable what=docker invoked=false"
    );
    assert_eq!(parent.restored(), "reused=true invoked=true");
    parent.finish();
    let _ = fs::remove_dir_all(&base);
}
