//! Docker reader and measurement thread refusals (layerfs-project#213).
use crate::fixture::{Scratch, Tar};
use crate::standin::Standin;
use crate::thread_limit;
use layerfs_home::reply::events::Events;
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::image::cache::architecture;
use layerfs_sandbox::image::copy::docker::candidates;
use layerfs_sandbox::image::copy::load::{load, Target};
use std::fs;
use std::path::Path;

const ID_1: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const ID_2: &str = "sha256:2222222222222222222222222222222222222222222222222222222222222222";
const ID_3: &str = "sha256:3333333333333333333333333333333333333333333333333333333333333333";
const ID_4: &str = "sha256:4444444444444444444444444444444444444444444444444444444444444444";
const ID_5: &str = "sha256:5555555555555555555555555555555555555555555555555555555555555555";
const ID_6: &str = "sha256:6666666666666666666666666666666666666666666666666666666666666666";
const ID_7: &str = "sha256:7777777777777777777777777777777777777777777777777777777777777777";
const ID_8: &str = "sha256:8888888888888888888888888888888888888888888888888888888888888888";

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

fn measure_copy(copy: &thread_limit::Copy) {
    let base = copy.arg();
    let standin = Standin::new(&base.join("standin"));
    for (id, ref_name, unpacked) in [
        (ID_1, "demo/a:1", 10_000u64),
        (ID_2, "demo/b:1", 20_000u64),
        (ID_3, "demo/c:1", 30_000u64),
        (ID_4, "demo/d:1", 40_000u64),
        (ID_5, "demo/e:1", 50_000u64),
        (ID_6, "demo/f:1", 60_000u64),
        (ID_7, "demo/g:1", 70_000u64),
        (ID_8, "demo/h:1", 80_000u64),
    ] {
        standin.image(id, &[ref_name], ("linux", architecture()), 100);
        standin.layers(id, &[unpacked]);
    }
    let calls = base.join("calls.log");
    let program = standin.dir.join("docker");
    let wrapped = format!(
        "#!/bin/sh\necho \"$1 $2\" >> \"{}\"\n{}",
        calls.display(),
        fs::read_to_string(&program).unwrap()
    );
    fs::write(&program, wrapped).unwrap();

    copy.ready();
    let (docker, rows) = candidates(&standin.docker(), architecture(), None, &[]);
    let log = fs::read_to_string(&calls).unwrap_or_default();
    copy.limited(format!(
        "ls={} inspect={} available={} reason={} rows={}",
        log.lines().any(|line| line == "image ls"),
        log.lines().any(|line| line == "image inspect"),
        docker.get("available") == Some(&SdkValue::Bool(true)),
        docker.get_text("reason").unwrap_or("none"),
        rows.len()
    ));
    let (docker, rows) = candidates(&standin.docker(), architecture(), None, &[]);
    copy.restored(format!(
        "available={} rows={}",
        docker.get("available") == Some(&SdkValue::Bool(true)),
        rows.len()
    ));
}

#[test]
fn thread_limit_refused_docker_measure_fails_listing_instead_of_returning_compressed_sizes() {
    if let Some(copy) = thread_limit::copy("docker-measure") {
        return measure_copy(&copy);
    }
    let scratch = Scratch::new("docker-measure");
    let Some(mut parent) = thread_limit::Parent::start(
        "docker-measure",
        "threads::thread_limit_refused_docker_measure_fails_listing_instead_of_returning_compressed_sizes",
        Path::new(&scratch.base),
    ) else {
        eprintln!("NOT_RUN thread_limit: only Linux, through prlimit, denies a copy its threads");
        return;
    };
    // `image ls` and `image inspect` take two readers each; `measure` then
    // wants 8 workers with two readers each and gets 6, so the refusal comes
    // inside it, at a worker or at a reader.
    parent.admit_only(4 + 6);
    assert_eq!(
        parent.limited(),
        "ls=true inspect=true available=false reason=error rows=0"
    );
    assert_eq!(parent.restored(), "available=true rows=8");
    parent.finish();
}
