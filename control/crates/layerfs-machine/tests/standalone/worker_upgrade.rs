//! `machine start` over a worker of another build (2026-12-09): it is
//! refused `Busy` while a Workspace is mounted in one of the machine's
//! Sandboxes, read before anything and again just before the old worker
//! stops, nothing stopped; a carry that fails stops nothing either. With
//! none mounted it replaces the worker with this build's and starts the
//! Sandboxes it carried again on it: one that runs, or will not start
//! again, leaves the machine's carry list; one that may later stays.
#![cfg(all(feature = "machine", target_os = "macos"))]
use layerfs_home::disk;
use layerfs_home::names::MachineName;
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::refused as refusal_of;
use layerfs_home::reply::outcome::Outcome;
use layerfs_home::reply::state::Reason;
use layerfs_machine::route::{read_frame_within, write_frame, MAX_HELLO};
use layerfs_machine::{ensure_built_ins, record::machine::MachineRecord, running, Related};
use layerfs_machine::{GuestScript, MachineUsers, Phases, Revived};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::cell::RefCell;
use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

fn none(_: &Path, _: &str) -> Result<Vec<String>, SdkRefusal> {
    Ok(Vec::new())
}

fn one(_: &Path, _: &str) -> Result<Vec<String>, SdkRefusal> {
    Ok(vec!["s1".to_owned()])
}

fn free(_: &Path, _: &str) -> Result<(), SdkRefusal> {
    Ok(())
}

const RELATED: Related = Related {
    stores_on: none,
    sandboxes_on: one,
    hosted_on: none,
    can_remove: free,
    can_stop: free,
    can_change: free,
};

/// The Sandbox side as a test sees it: `mounted` is what the worker's
/// records say at each read in turn (the last one again after), `carried`
/// what a carry answers (`None`: it fails), `revived` how each start again
/// ends, and every step is noted.
struct Users {
    mounted: RefCell<Vec<Vec<String>>>,
    carried: Option<Vec<String>>,
    revived: fn(&str) -> Revived,
    steps: RefCell<Vec<String>>,
}

fn users(
    mounted: Vec<Vec<&str>>,
    carried: Option<Vec<&str>>,
    revived: fn(&str) -> Revived,
) -> Users {
    let owned = |names: Vec<&str>| names.into_iter().map(str::to_owned).collect::<Vec<_>>();
    Users {
        mounted: RefCell::new(mounted.into_iter().map(owned).collect()),
        carried: carried.map(owned),
        revived,
        steps: RefCell::default(),
    }
}

fn runs_again(_: &str) -> Revived {
    Revived::Running(Vec::new())
}

impl MachineUsers for Users {
    fn related(&self) -> Related {
        RELATED
    }
    fn reconcile(&self, _: &Path, _: &str, _: &str) -> Result<(), SdkRefusal> {
        Ok(())
    }
    fn forget(&self, _: &Path, _: &str) -> Result<(), SdkRefusal> {
        Ok(())
    }
    fn host_holders(&self, _: &Path, _: &str) -> Result<Vec<String>, SdkRefusal> {
        Ok(Vec::new())
    }
    fn force_stop(&self, _: &Path, _: &str, _: Phases<'_, '_>) -> Outcome {
        panic!("an upgrade forces nothing")
    }
    fn mounted(&self, _: &Path, _: &str, _: GuestScript<'_>) -> Result<Vec<String>, SdkRefusal> {
        self.steps.borrow_mut().push("mounted".to_owned());
        let mut reads = self.mounted.borrow_mut();
        Ok(match reads.len() {
            0 => Vec::new(),
            1 => reads[0].clone(),
            _ => reads.remove(0),
        })
    }
    fn carry(&self, _: &Path, _: &str, _: GuestScript<'_>) -> Result<Vec<String>, SdkRefusal> {
        self.steps.borrow_mut().push("carry".to_owned());
        (self.carried.clone()).ok_or_else(|| refusal_of("Failed", "a folder could not be"))
    }
    fn release(
        &self,
        _: &Path,
        _: &str,
        names: &[String],
        _: GuestScript<'_>,
    ) -> Result<(), SdkRefusal> {
        self.steps
            .borrow_mut()
            .push(format!("release {}", names.join(",")));
        Ok(())
    }
    fn revive(
        &self,
        home: &Path,
        machine: &str,
        carried: &[String],
        _: GuestScript<'_>,
        _: &mut Events<'_>,
    ) -> Vec<(String, Revived)> {
        let record = MachineRecord::of(home, machine).unwrap();
        assert!(
            record.current_reason().is_none(),
            "revived on a ready worker"
        );
        self.steps
            .borrow_mut()
            .push(format!("revive {}", carried.join(",")));
        let revived = self.revived;
        carried
            .iter()
            .map(|name| (name.clone(), revived(name)))
            .collect()
    }
}

/// The docker calls after `before` (the calls file's text then) that
/// change a container: stop, remove or run one, or make its volume (the
/// fake's stop is its `inspect` finding it gone).
fn stops(root: &Path, before: &str) -> usize {
    let calls = fs::read_to_string(root.join("calls")).unwrap();
    let after = calls.strip_prefix(before).unwrap();
    after
        .lines()
        .filter(|call| ["stop", "rm", "kill", "run", "volume"].contains(call))
        .count()
}

/// Item `at` of list `left`, a text.
fn said(left: &[SdkValue], at: usize) -> &str {
    match &left[at] {
        SdkValue::Text(text) => text,
        other => panic!("{other:?}"),
    }
}

fn start(home: &Path, users: &Users) -> Outcome {
    let name = MachineName::parse("docker").unwrap();
    let mut sink = |_| {};
    layerfs_machine::with_users::start(home, &mut Events::new(&mut sink), &name, users)
}

#[test]
fn a_start_replaces_a_worker_of_another_build_and_keeps_its_sandboxes() {
    let root = std::env::temp_dir().join(format!("lfs-worker-upgrade-{}", std::process::id()));
    fs::create_dir_all(root.join("bin")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let stopped = Arc::new(AtomicBool::new(false));
    let stop = Arc::clone(&stopped);
    let runs = root.join("runs");
    let down = root.join("down");
    let server = std::thread::spawn(move || {
        let until = Instant::now() + Duration::from_secs(60);
        while !stop.load(Ordering::Relaxed) && Instant::now() < until {
            let (mut stream, _) = match listener.accept() {
                Ok(stream) => stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(e) => panic!("accept: {e}"),
            };
            stream.set_nonblocking(false).unwrap();
            let wait = Some(Duration::from_secs(1));
            stream.set_read_timeout(wait).unwrap();
            stream.set_write_timeout(wait).unwrap();
            // a container the fake reports gone (asked after a run) has a
            // worker that answers nothing, until the next run
            if down.exists()
                || read_frame_within(&mut stream, MAX_HELLO)
                    .ok()
                    .flatten()
                    .is_none()
            {
                continue;
            }
            // the first worker container is of another build (protocol 2),
            // the one a later start runs is this build's
            let started = fs::read_to_string(&runs)
                .unwrap_or_default()
                .lines()
                .count();
            let protocol = if started >= 2 { 3 } else { 2 };
            let hello = SdkValue::map([
                ("ready", SdkValue::Bool(true)),
                ("protocol", SdkValue::Int(protocol)),
                ("bundle", SdkValue::text("abcd")),
            ]);
            let _ = write_frame(&mut stream, &hello);
            if protocol == 2 {
                assert!(
                    read_frame_within(&mut stream, MAX_HELLO).unwrap().is_none(),
                    "no request reaches a worker of another build"
                );
            }
        }
    });
    let script = format!(
        r#"#!/bin/sh
echo "$3" >> '{root}/calls'
case "$3" in
  inspect) [ -f '{root}/runs' ] && : > '{root}/down'
    echo 'No such object' >&2; exit 1 ;;
  run) echo run >> '{root}/runs'; rm -f '{root}/down'; echo fake-owned-container ;;
  port) echo '127.0.0.1:{port}' ;;
  exec) case "$*" in
    *'/proc/net/tcp'*) printf 'alive\n0: 00000000:1B9E 00000000:0000 0A\n' ;;
    *) cat >/dev/null ;;
  esac ;;
esac
"#,
        root = root.display()
    );
    let docker = root.join("bin/docker");
    fs::write(&docker, script).unwrap();
    fs::set_permissions(&docker, fs::Permissions::from_mode(0o755)).unwrap();
    let bundle = root.join("bundle");
    fs::create_dir(&bundle).unwrap();
    for name in ["layerfs", "layerfs-daemon", "layerfs-sandbox-helper"] {
        fs::write(bundle.join(name), b"").unwrap();
    }
    fs::write(
        bundle.join("bundle.json"),
        r#"{"hash":"abcd","protocol":3}"#,
    )
    .unwrap();
    std::env::set_var("LAYERFS_BUNDLE", &bundle);
    let path = std::env::var_os("PATH").unwrap();
    std::env::set_var(
        "PATH",
        format!("{}:{}", root.join("bin").display(), path.to_string_lossy()),
    );
    let h = root.join("home");
    let id = disk::ensure(&h).unwrap().id;
    ensure_built_ins(&h, &id).unwrap();
    MachineRecord::of(&h, "docker")
        .unwrap()
        .with("image", SdkValue::text("test-base"))
        .write(&h)
        .unwrap();
    // the machine's worker is of another build: a call that needs it is
    // refused, with the start that replaces it as the fix
    running(&h, "docker", RELATED).unwrap_err();
    let refused = running(&h, "docker", RELATED).unwrap_err();
    assert_eq!(refused.code, "Unavailable");
    assert_eq!(
        refused.detail.get_text("fix"),
        Some("layerfs machine start docker")
    );
    assert!(
        refused.message.contains("1 Sandbox is on it"),
        "{}",
        refused.message
    );
    let record = MachineRecord::of(&h, "docker").unwrap();
    assert_eq!(record.reason(), None, "an older build reads no verdict");
    assert_eq!(record.current_reason(), Some(Reason::Outdated));
    let calls = fs::read_to_string(root.join("calls")).unwrap();

    // a Workspace mounted in one of its Sandboxes: Busy, nothing stopped
    let busy = users(vec![vec!["s1:w1"]], Some(vec!["s1"]), runs_again);
    let refusal = start(&h, &busy).unwrap_err();
    assert_eq!(refusal.code, "Busy", "{}", refusal.message);
    assert!(refusal.message.contains("s1:w1"), "{}", refusal.message);
    let next = refusal
        .detail
        .get("next")
        .and_then(|next| next.get("workspaces"));
    assert_eq!(next, Some(&SdkValue::List(vec![SdkValue::text("s1:w1")])));
    assert_eq!(*busy.steps.borrow(), ["mounted"]);
    assert_eq!(fs::read_to_string(root.join("calls")).unwrap(), calls);
    assert!(layerfs_machine::carried(&h, "docker").unwrap().is_empty());

    // one mounted while the image loaded: Busy just before the old worker
    // stops, nothing carried or stopped
    let late = users(vec![vec![], vec!["s1:w2"]], Some(vec!["s1"]), runs_again);
    let refusal = start(&h, &late).unwrap_err();
    assert_eq!(refusal.code, "Busy", "{}", refusal.message);
    assert!(refusal.message.contains("s1:w2"), "{}", refusal.message);
    assert_eq!(*late.steps.borrow(), ["mounted", "mounted"]);
    assert_eq!(stops(&root, &calls), 0, "nothing was stopped");
    assert!(layerfs_machine::carried(&h, "docker").unwrap().is_empty());
    let record = MachineRecord::of(&h, "docker").unwrap();
    assert_eq!(record.current_reason(), Some(Reason::Outdated));

    // a carry that fails stops nothing and lists nothing
    let failing = users(vec![vec![]], None, runs_again);
    let refusal = start(&h, &failing).unwrap_err();
    assert_eq!(refusal.code, "Failed", "{}", refusal.message);
    assert_eq!(*failing.steps.borrow(), ["mounted", "mounted", "carry"]);
    assert_eq!(stops(&root, &calls), 0, "nothing was stopped");
    assert!(layerfs_machine::carried(&h, "docker").unwrap().is_empty());

    // none mounted: the worker is replaced and its Sandboxes start again;
    // one that will not is dropped, naming `sandbox remove`, and one that
    // may later stays carried
    let free = users(
        vec![vec![]],
        Some(vec!["s1", "s2", "s3"]),
        |name| match name {
            "s1" => Revived::Running(vec!["its daemon of Store st was not reclaimed".to_owned()]),
            "s2" => Revived::Refused(refusal_of("Exists", "of another generation")),
            _ => Revived::Refused(refusal_of("Failed", "its start failed")),
        },
    );
    let answer = start(&h, &free).unwrap();
    assert_eq!(answer.get_text("outcome"), Some("upgraded"), "{answer:?}");
    assert!(stops(&root, &calls) > 0, "the old worker was replaced");
    assert_eq!(
        answer.get("sandboxes"),
        Some(&SdkValue::List(vec![SdkValue::text("s1")]))
    );
    let Some(SdkValue::List(left)) = answer.get("left") else {
        panic!("{answer:?}")
    };
    assert_eq!(left.len(), 3, "{left:?}");
    let s1 = said(left, 0);
    assert!(
        s1.contains("Sandbox s1 started again, but its daemon"),
        "{s1}"
    );
    assert!(
        said(left, 1).contains("`layerfs sandbox remove s2`"),
        "{left:?}"
    );
    assert!(!said(left, 1).contains("machine start"), "{left:?}");
    assert!(
        said(left, 2).contains("`layerfs machine start docker`"),
        "{left:?}"
    );
    assert_eq!(
        *free.steps.borrow(),
        ["mounted", "mounted", "carry", "revive s1,s2,s3"]
    );
    assert_eq!(layerfs_machine::carried(&h, "docker").unwrap(), ["s3"]);
    let record = MachineRecord::of(&h, "docker").unwrap();
    assert_eq!(record.current_reason(), None);
    assert!(record.field("outdated_by").is_none());
    assert!(running(&h, "docker", RELATED).unwrap().is_some());

    // the next start, its worker this build's, tries the one left once
    // more: released now, it is a sentence of `left` and not started
    let next = users(vec![vec![]], Some(vec![]), |name| {
        Revived::Released(format!("Sandbox {name} is no longer recorded running"))
    });
    let answer = start(&h, &next).unwrap();
    assert_eq!(answer.get("sandboxes"), Some(&SdkValue::List(Vec::new())));
    assert_eq!(*next.steps.borrow(), ["revive s3"]);
    assert!(layerfs_machine::carried(&h, "docker").unwrap().is_empty());

    stopped.store(true, Ordering::Relaxed);
    server.join().unwrap();
    std::env::set_var("PATH", path);
    std::env::remove_var("LAYERFS_BUNDLE");
    fs::remove_dir_all(root).unwrap();
}
