//! Design D (#848 §6.5): the sweep's record rules and the registration's
//! in-lock re-read, without a Store or a daemon.
//!
//! The pure decisions are the contract the Store-backed sweep uses: the
//! record check (unreadable, orphan, both absent), the same-generation
//! evidence, the phase reset, and the per-generation intent classification.
//! The Store's own exclusion (registration-first / sweep-first) is exercised
//! in `layerfs-persistence`'s `gc` target against a real SQLite Store, and the
//! daemon side of the re-read in the mount fixture.
#![cfg(any(target_os = "linux", target_os = "macos"))]
use layerfs_history::records::{GcIntent, GcIntentKind, GcScopeKind};
use layerfs_history::PlaceAuthority;
use layerfs_home::disk::{self, paths, write_record};
use layerfs_home::names::HOST_MACHINE;
use layerfs_home::record::side::{read_side, reread, Reread, SideRecord};
use layerfs_home::reply::events::Events;
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::lifecycle::collect::{
    evidence, intents_for, read_marker, record_check, records, reset_stale_phase, Reason, Step,
    CONFIRMED_STOPPED, INTENTS_ENDED, MARKER_DIR,
};
use layerfs_sandbox::lifecycle::mount_intents::store_of;
use layerfs_sandbox::lifecycle::trigger::{claim, expired, Window, LAST_SPAWN};
use layerfs_sandbox::record::SandboxTombstone;
use layerfs_sandbox::route::machine::{Call, Host, Started};
use layerfs_store::admin::route::mount_intents::with_name_key;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const GENERATION: &str = "p1:aa11.sandbox:0000000000000010:aa";
const NEXT: &str = "p1:aa11.sandbox:0000000000000011:aa";

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

/// A new home, empty.
fn new_home(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lfs-d-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    disk::private_dir(&dir).unwrap();
    disk::ensure(&dir).unwrap();
    dir
}

/// Sandbox `name`'s started record on `machine` at `generation`, with one
/// daemon of Store `shop`.
fn seed(home: &Path, name: &str, machine: &str, generation: &str) {
    let dir = paths::sandbox_dir(home, name);
    disk::private_dir(&dir).unwrap();
    write_record(
        &dir.join("record.json"),
        &SdkValue::map([
            ("v", SdkValue::Int(1)),
            ("layout", SdkValue::Int(4)),
            ("name", t(name)),
            ("machine", t(machine)),
            ("generation", t(generation)),
            (
                "daemons",
                SdkValue::List(vec![SdkValue::map([
                    ("store", t("shop")),
                    ("workspaces", SdkValue::Int(4)),
                    ("state", t("started")),
                ])]),
            ),
            ("id", t("runtime-1")),
        ]),
    )
    .unwrap();
}

fn tombstone(home: &Path, name: &str, machine: &str, generation: &str) {
    SandboxTombstone {
        name: name.to_owned(),
        machine: machine.to_owned(),
        generation: generation.to_owned(),
        retired_ms: disk::now_ms(),
    }
    .write(home)
    .unwrap();
}

fn marker(home: &Path, name: &str, machine: &str, generation: &str, phase: &str) {
    let path = home
        .join("sandbox")
        .join(MARKER_DIR)
        .join(format!("{name}.json"));
    disk::private_dir(path.parent().unwrap()).unwrap();
    write_record(
        &path,
        &SdkValue::map([
            ("machine", t(machine)),
            ("generation", t(generation)),
            ("phase", t(phase)),
            ("at_ms", SdkValue::Int(disk::now_ms())),
        ]),
    )
    .unwrap();
}

fn intent(name: &str, generation: Option<&str>, tag: u8) -> GcIntent {
    let intent = GcIntent::shared(
        [tag; 16],
        GcIntentKind::Mount,
        GcScopeKind::Branch,
        [tag; 17],
    )
    .placed(Some([tag; 32]), Some(name), Some(HOST_MACHINE));
    match generation {
        Some(generation) => intent.authorized(PlaceAuthority {
            machine_incarnation: Some("p1:aa11.machine:1:aa".to_owned()),
            sandbox_generation: Some(generation.to_owned()),
        }),
        None => intent,
    }
}

/// `reread_in_lock`: the registering side's record is the authority. Absent,
/// unreadable, or a different generation/machine refuses; a place-less
/// registration only needs a present, readable record.
#[test]
fn the_registration_reread_refuses_absent_unreadable_and_mismatched() {
    let home = new_home("reread");
    seed(&home, "s1", HOST_MACHINE, GENERATION);
    let dir = paths::sandbox_dir(&home, "s1");
    assert_eq!(
        reread(&dir, Some(HOST_MACHINE), Some(GENERATION)),
        Reread::Admitted
    );
    // G+1's record under the name: a G mount is stale.
    assert_eq!(
        reread(&dir, Some(HOST_MACHINE), Some(NEXT)),
        Reread::Mismatch
    );
    assert_eq!(
        reread(&dir, Some("another"), Some(GENERATION)),
        Reread::Mismatch
    );
    // Place-less: no generation to compare, presence is enough.
    assert_eq!(reread(&dir, None, None), Reread::Admitted);
    // Absent: the sweep deleted the record before the late registration.
    let gone = paths::sandbox_dir(&home, "s2");
    assert_eq!(
        reread(&gone, Some(HOST_MACHINE), Some(GENERATION)),
        Reread::Absent
    );
    assert_eq!(read_side(&gone), SideRecord::Absent);
    // Unreadable: never "absent", never a delete by name.
    let bad = new_home("reread-bad");
    let bad_dir = paths::sandbox_dir(&bad, "s3");
    disk::private_dir(&bad_dir).unwrap();
    std::fs::write(bad_dir.join("record.json"), b"{not json").unwrap();
    assert_eq!(read_side(&bad_dir), SideRecord::Unreadable);
    assert_eq!(reread(&bad_dir, None, None), Reread::Unreadable);
}

/// The record check: an unreadable present record wins over every other
/// shape; two present records continue; both absent clear the marker; one
/// present and one absent continue only with same-generation evidence, and an
/// orphan (no evidence) leaves — never delete by name (INV-ORPHAN).
#[test]
fn the_record_check_keeps_an_orphan_and_an_unreadable_side() {
    let present = SideRecord::Present {
        machine: HOST_MACHINE.to_owned(),
        generation: Some(GENERATION.to_owned()),
    };
    let absent = SideRecord::Absent;
    let unreadable = SideRecord::Unreadable;
    assert_eq!(
        record_check(&present, Some(&present), false),
        Step::Continue
    );
    assert_eq!(
        record_check(&absent, Some(&absent), false),
        Step::ClearMarker
    );
    assert_eq!(
        record_check(&unreadable, Some(&unreadable), true),
        Step::Leave(Reason::RecordUnreadable)
    );
    assert_eq!(
        record_check(&present, Some(&unreadable), true),
        Step::Leave(Reason::RecordUnreadable)
    );
    // An unfinished sweep: the survivor continues.
    assert_eq!(record_check(&present, Some(&absent), true), Step::Continue);
    assert_eq!(record_check(&absent, Some(&present), true), Step::Continue);
    // No same-generation evidence: an orphan is kept, both ways.
    assert_eq!(
        record_check(&present, Some(&absent), false),
        Step::Leave(Reason::Orphan)
    );
    assert_eq!(
        record_check(&absent, Some(&present), false),
        Step::Leave(Reason::Orphan)
    );
    // The worker side is not visible from this home: never delete either.
    assert_eq!(
        record_check(&present, None, true),
        Step::Leave(Reason::WorkerRecord)
    );
    assert_eq!(record_check(&absent, None, true), Step::ClearMarker);
}

/// Same-generation evidence: the tombstone or the marker of this generation on
/// this machine. A generation of another name, another machine or another home
/// is no evidence, and `Foreign`/older values never select a candidate.
#[test]
fn evidence_is_only_the_same_generation_on_the_same_machine() {
    let home = new_home("evidence");
    seed(&home, "s1", HOST_MACHINE, GENERATION);
    let record = layerfs_sandbox::record::sandbox(&home, "s1")
        .unwrap()
        .expect("record");
    assert!(!evidence(&home, &record));
    tombstone(&home, "s1", HOST_MACHINE, NEXT);
    assert!(
        !evidence(&home, &record),
        "an older tombstone selects nothing"
    );
    tombstone(&home, "s1", HOST_MACHINE, GENERATION);
    assert!(evidence(&home, &record));
    // Another machine's evidence does not select this record.
    let other = new_home("evidence-other");
    seed(&other, "s2", HOST_MACHINE, GENERATION);
    tombstone(&other, "s2", "docker", GENERATION);
    let record = layerfs_sandbox::record::sandbox(&other, "s2")
        .unwrap()
        .unwrap();
    assert!(!evidence(&other, &record));
    // A marker of the same generation is evidence too.
    let marked = new_home("evidence-marker");
    seed(&marked, "s3", HOST_MACHINE, GENERATION);
    marker(&marked, "s3", HOST_MACHINE, GENERATION, CONFIRMED_STOPPED);
    assert!(evidence(
        &marked,
        &layerfs_sandbox::record::sandbox(&marked, "s3")
            .unwrap()
            .unwrap()
    ));
}

/// The phase is advisory: a stale `intents-ended` is reset to
/// `confirmed-stopped` when a fresh read finds a live intent, and a marker of
/// another generation or machine is left alone.
#[test]
fn a_stale_phase_is_reset_on_recovery() {
    let home = new_home("phase");
    seed(&home, "s1", HOST_MACHINE, GENERATION);
    marker(&home, "s1", HOST_MACHINE, GENERATION, INTENTS_ENDED);
    reset_stale_phase(&home, "s1", HOST_MACHINE, GENERATION);
    assert_eq!(
        read_marker(&home, "s1").map(|marker| marker.phase),
        Some(CONFIRMED_STOPPED.to_owned())
    );
    // A marker of another generation is not this recovery's.
    marker(&home, "s1", HOST_MACHINE, NEXT, INTENTS_ENDED);
    reset_stale_phase(&home, "s1", HOST_MACHINE, GENERATION);
    assert_eq!(
        read_marker(&home, "s1").map(|marker| marker.phase),
        Some(INTENTS_ENDED.to_owned())
    );
    // And a confirmed-stopped marker stays.
    marker(&home, "s1", HOST_MACHINE, GENERATION, CONFIRMED_STOPPED);
    reset_stale_phase(&home, "s1", HOST_MACHINE, GENERATION);
    assert_eq!(
        read_marker(&home, "s1").map(|marker| marker.phase),
        Some(CONFIRMED_STOPPED.to_owned())
    );
}

/// The fresh read's classification: the same generation is a live intent
/// (leave, no phase); another generation belongs to a recreated name (not this
/// sweep's); a named row with no generation is place-less and blocks.
#[test]
fn intents_of_one_generation_and_place_less_are_distinguished() {
    let same = intent("s1", Some(GENERATION), 1);
    let next = intent("s1", Some(NEXT), 2);
    let place_less = intent("s1", None, 3);
    let other_name = intent("s2", Some(GENERATION), 4);
    let all = [same, next, place_less, other_name];
    let (matching, place_less) = intents_for(&all, "s1", GENERATION);
    assert_eq!((matching, place_less), (1, 1));
    // A recreated name's row does not block the new generation.
    let (matching, place_less) = intents_for([&intent("s1", Some(GENERATION), 5)], "s1", NEXT);
    assert_eq!((matching, place_less), (0, 0));
}

/// A record that cannot be read is a `left(record-unreadable)` and is kept; a
/// ready record with no confirmed-stop evidence is never a candidate; a
/// candidate whose Store cannot be opened is `left(store-unreadable)`. Each
/// sweep writes exactly one `scan` line.
#[test]
fn the_sweep_leaves_unreadable_ready_and_storeless_records() {
    let home = new_home("sweep");
    seed(&home, "s1", HOST_MACHINE, GENERATION);
    // A ready record with no evidence: not a candidate, no left line.
    let scan = records(&home).expect("sweep");
    assert_eq!(scan.get_text("kind"), Some("scan"));
    assert_eq!(
        scan.get("counts")
            .and_then(|counts| counts.get_int("candidates")),
        Some(0)
    );
    assert!(
        paths::sandbox_dir(&home, "s1").exists(),
        "a ready Sandbox was touched"
    );
    // Unreadable record on this side: left, kept.
    let bad = new_home("sweep-bad");
    let dir = paths::sandbox_dir(&bad, "s1");
    disk::private_dir(&dir).unwrap();
    std::fs::write(dir.join("record.json"), b"{not json").unwrap();
    let scan = records(&bad).expect("sweep");
    assert_eq!(
        scan.get("counts").and_then(|counts| counts.get_int("left")),
        Some(1)
    );
    assert!(dir.exists(), "an unreadable record was deleted");
    // A candidate whose Store record is not in this home: left, kept.
    let storeless = new_home("sweep-storeless");
    seed(&storeless, "s1", HOST_MACHINE, GENERATION);
    tombstone(&storeless, "s1", HOST_MACHINE, GENERATION);
    let scan = records(&storeless).expect("sweep");
    assert_eq!(
        scan.get("counts").and_then(|counts| counts.get_int("left")),
        Some(1)
    );
    assert!(
        paths::sandbox_dir(&storeless, "s1").exists(),
        "a storeless candidate was deleted"
    );
    // The audit log carries both the `left` and the `scan` line.
    let log = std::fs::read_to_string(paths::log_dir(&storeless).join("sweep.jsonl")).unwrap();
    assert!(log.contains("\"kind\":\"left\""), "{log}");
    assert!(log.contains("\"kind\":\"scan\""), "{log}");
}

/// A non-host SQLite Store this home cannot open is `left(store-unreadable)`
/// (design D §6.5 condition 3): the home holds the Sandbox record and the
/// Store's record, but not the Store's own directory — the directory the
/// daemon and the sweep must share is on the worker. The sweep refuses
/// **before** the kind-5 key, the record check and the phase, keeps both
/// records, and never calls the unreadable Store an unreachable worker or a
/// held key.
#[test]
fn a_store_this_home_cannot_open_is_left_unreadable() {
    let home = scratch_home("store-unreadable");
    seed(&home, "s1", "docker", GENERATION);
    tombstone(&home, "s1", "docker", GENERATION);
    // The Store's record resolves here; its file (`store.sqlite`, beside the
    // record in the shared directory) is not here.
    write_store_record(&home, "docker");
    let scan = records(&home).expect("sweep");
    let counts = scan.get("counts").expect("counts");
    assert_eq!(counts.get_int("candidates"), Some(1), "{counts:?}");
    assert_eq!(counts.get_int("removed"), Some(0), "{counts:?}");
    assert_eq!(counts.get_int("left"), Some(1), "{counts:?}");
    // Both records are kept: the home record, and no delete reached the
    // worker, whose record this fixture cannot see (it is on the worker).
    assert!(
        paths::sandbox_dir(&home, "s1").exists(),
        "the home record was deleted"
    );
    assert!(
        layerfs_sandbox::record::sandbox(&home, "s1")
            .unwrap()
            .is_some(),
        "the home record is gone"
    );
    assert!(paths::store_record(&home, "shop").exists());
    // Never a phase.
    assert!(
        !home
            .join("sandbox")
            .join(MARKER_DIR)
            .join("s1.json")
            .exists(),
        "a phase was written"
    );
    // One scan line, one left line, and the refusal that caused it in `why`.
    let lines = logged(&home);
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.get_text("kind") == Some("scan"))
            .count(),
        1,
        "{lines:?}"
    );
    let left = lines
        .iter()
        .find(|line| line.get_text("kind") == Some("left"))
        .expect("one left line");
    assert_eq!(
        left.get_text("reason"),
        Some("store-unreadable"),
        "{left:?}"
    );
    assert!(left.get_text("why").is_some(), "{left:?}");
}

/// The control: with the Store visible from this home the same record is
/// collected normally (the key, the fresh empty read, the phase and the
/// delete). A real SQLite Store needs a filesystem that carries its locks;
/// where none is available (a memory-backed `/tmp`, the workspace's FUSE
/// mount) the control says so and does not run.
#[test]
fn a_visible_store_collects_normally() {
    let home = scratch_home("visible-store");
    if !seed_store(&home) {
        return;
    }
    seed(&home, "s1", HOST_MACHINE, GENERATION);
    tombstone(&home, "s1", HOST_MACHINE, GENERATION);
    let scan = records(&home).expect("sweep");
    let counts = scan.get("counts").expect("counts");
    assert_eq!(counts.get_int("candidates"), Some(1), "{counts:?}");
    assert_eq!(counts.get_int("removed"), Some(1), "{counts:?}");
    assert_eq!(counts.get_int("left"), Some(0), "{counts:?}");
    assert!(
        !paths::sandbox_dir(&home, "s1").exists(),
        "the collected record survived"
    );
}

/// A key another holder has is `left(name-key-busy)`: the sweep takes no
/// phase and deletes neither record, and says another holder has the key —
/// not the worker's word.
#[test]
fn a_held_name_key_is_left_busy() {
    let home = scratch_home("name-key-busy");
    if !seed_store(&home) {
        return;
    }
    seed(&home, "s1", HOST_MACHINE, GENERATION);
    tombstone(&home, "s1", HOST_MACHINE, GENERATION);
    let args = store_of(&home, "shop").expect("the Store's args");
    let mut inside = None;
    with_name_key(&args, "s1", false, |_| {
        inside = Some(records(&home).expect("sweep"));
        Ok(())
    })
    .expect("the held key's section");
    let scan = inside.expect("the sweep ran inside the held key");
    let counts = scan.get("counts").expect("counts");
    assert_eq!(counts.get_int("candidates"), Some(1), "{counts:?}");
    assert_eq!(counts.get_int("removed"), Some(0), "{counts:?}");
    assert_eq!(counts.get_int("left"), Some(1), "{counts:?}");
    assert!(
        paths::sandbox_dir(&home, "s1").exists(),
        "a busy name key deleted a record"
    );
    assert!(
        !home
            .join("sandbox")
            .join(MARKER_DIR)
            .join("s1.json")
            .exists(),
        "a busy name key wrote a phase"
    );
    let lines = logged(&home);
    let left = lines
        .iter()
        .find(|line| line.get_text("kind") == Some("left"))
        .expect("one left line");
    assert_eq!(left.get_text("reason"), Some("name-key-busy"), "{left:?}");
}

/// A base on the machine's disk: a directly opened SQLite Store needs a
/// filesystem that carries its locks (not the workspace's FUSE mount and not
/// a memory-backed `/tmp`). `LAYERFS_TEST_TMPDIR` is where CI puts one;
/// otherwise `$HOME/tmp` is that disk.
fn scratch_home(tag: &str) -> PathBuf {
    let base = std::env::var_os("LAYERFS_TEST_TMPDIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join("tmp")))
        .unwrap_or_else(std::env::temp_dir);
    let home = base.join(format!("lfs-d-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    disk::ensure(&home).unwrap();
    home
}

/// Store `shop`'s record with a sqlite identity, and no `store.sqlite`: the
/// Store's own directory is not here.
fn write_store_record(home: &Path, machine: &str) {
    write_record(
        &paths::store_record(home, "shop"),
        &SdkValue::map([
            ("name", t("shop")),
            ("kind", t("sqlite")),
            ("machine", t(machine)),
            ("binding", SdkValue::Bytes(vec![1; 32])),
            ("cursor", SdkValue::Bytes(vec![2; 32])),
        ]),
    )
    .unwrap();
}

/// A real sqlite Store `shop` on this home, or `false` where this filesystem
/// cannot hold a directly opened Store.
fn seed_store(home: &Path) -> bool {
    match layerfs_store::backend::sqlite::create::create(home, "shop", Some(HOST_MACHINE)) {
        Ok(_) => true,
        Err(refusal) if refusal.message.contains("does not carry SQLite locks") => {
            eprintln!("NOT RUN: this filesystem cannot hold a directly opened Store: {refusal:?}");
            false
        }
        Err(refusal) => panic!("store.create: {refusal:?}"),
    }
}

/// The decoded lines of the home's `log/sweep.jsonl`, in append order.
fn logged(home: &Path) -> Vec<SdkValue> {
    let log = std::fs::read_to_string(paths::log_dir(home).join("sweep.jsonl")).unwrap_or_default();
    (log.lines())
        .filter_map(|line| layerfs_home::json::parse(line).ok())
        .collect()
}

/// The spawn window merges a fresh claim and expires on the scan budget in
/// either direction (older than the budget, or more than one budget in the
/// future after a clock step back): a fresh window starts no second scan, a
/// stale one is claimed by the next caller.
#[test]
fn a_spawn_window_merges_fresh_claims_and_expires_by_budget() {
    let home = new_home("window");
    let first = claim(&home).expect("the first claim");
    assert!(claim(&home).is_none(), "a fresh window must merge");
    let path = home.join("sandbox").join(MARKER_DIR).join(LAST_SPAWN);
    let budget = 30_000;
    let now = disk::now_ms();
    for at in [now - budget - 5_000, now + budget + 5_000] {
        write_record(
            &path,
            &SdkValue::map([
                ("pid", SdkValue::Int(1)),
                ("at_ms", SdkValue::Int(at)),
                ("nonce", t("stale")),
            ]),
        )
        .unwrap();
        assert!(
            expired(
                &Window {
                    pid: 1,
                    at_ms: at,
                    nonce: "stale".to_owned(),
                    child: None,
                },
                now
            ),
            "a window at {at} is stale"
        );
        let claimed = claim(&home);
        assert!(
            claimed.is_some(),
            "a stale window at {at} (now {now}) is claimed: {claimed:?}"
        );
        let claimed = claimed.unwrap();
        assert_ne!(claimed.nonce, "stale", "the claim is a new window");
        assert_eq!(claimed.child, None);
    }
    // A window inside the budget is still fresh (a little margin keeps the
    // claim's own clock read from crossing the bound).
    write_record(
        &path,
        &SdkValue::map([
            ("pid", SdkValue::Int(1)),
            ("at_ms", SdkValue::Int(now - budget + 5_000)),
            ("nonce", t("edge")),
        ]),
    )
    .unwrap();
    assert!(claim(&home).is_none(), "the boundary window is fresh");
    let _ = first;
}

/// A stand-in for a Sandbox's own side: it answers the Sandbox started.
fn started_here(host: Host, _call: Call) -> layerfs_home::reply::outcome::Outcome {
    let text = |s: &str| Some(s.to_owned());
    Ok(Started {
        sandbox: host.sandbox.clone(),
        name: text("lfs-stand-in"),
        image: text("local"),
        platform: text("mac"),
        runtime: text("process"),
        route: text("nfs"),
        runtime_id: Some("ab".repeat(32)),
        network: None,
        control: None,
    }
    .encode())
}

/// A `sandbox create` is one opportunistic trigger point: with no build
/// identity in this test build the executor cannot be resolved, so the create
/// writes **one** `left(executor-unavailable)` (memoised per process and home),
/// claims no spawn window, and still creates its Sandbox. A second create on
/// the same home writes nothing more.
#[test]
fn a_create_fires_the_trigger_once_per_process_and_home() {
    let home = new_home("create-trigger");
    write_record(
        &paths::machine_record(&home, HOST_MACHINE),
        &SdkValue::map([
            ("name", t(HOST_MACHINE)),
            ("platform", t("host")),
            ("daemon", t("/bin/sh")),
            ("image_archive", t("/bin/sh")),
        ]),
    )
    .unwrap();
    for name in ["s1", "s2"] {
        let mut sink = |_| {};
        let mut events = Events::new(&mut sink);
        let request = layerfs_sandbox::family::CreateRequest {
            name: name.to_owned(),
            ..Default::default()
        };
        layerfs_sandbox::family::create_on(&home, &mut events, &request, started_here)
            .unwrap_or_else(|refusal| panic!("{name}: {refusal:?}"));
    }
    let log =
        std::fs::read_to_string(paths::log_dir(&home).join("sweep.jsonl")).unwrap_or_default();
    let left: Vec<SdkValue> = (log.lines())
        .filter_map(|line| layerfs_home::json::parse(line).ok())
        .filter(|line| line.get_text("kind") == Some("left"))
        .collect();
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(
        left[0].get_text("reason"),
        Some("executor-unavailable"),
        "{left:?}"
    );
    assert!(
        !home
            .join("sandbox")
            .join(MARKER_DIR)
            .join(LAST_SPAWN)
            .exists(),
        "an unresolved executor claimed a spawn window"
    );
}

/// Host mode is not a trigger point (#848 §6.1/§6.4): the built-in host
/// environment's create (`ensure_host`) claims no spawn window and starts no
/// child — a spawn is reachable only after a claim — so it writes no
/// `left(executor-unavailable)`; a `sandbox create` on a new home still does
/// (the test above).
#[test]
fn a_host_create_does_not_fire_the_trigger() {
    let home = new_home("host-trigger");
    write_record(
        &paths::machine_record(&home, HOST_MACHINE),
        &SdkValue::map([
            ("name", t(HOST_MACHINE)),
            ("platform", t("host")),
            ("daemon", t("/bin/sh")),
            ("image_archive", t("/bin/sh")),
        ]),
    )
    .unwrap();
    let mut sink = |_| {};
    let mut events = Events::new(&mut sink);
    layerfs_sandbox::lifecycle::ensure_host(&home, &mut events, started_here)
        .unwrap_or_else(|refusal| panic!("{refusal:?}"));
    let reconcile = home.join("sandbox").join(MARKER_DIR);
    assert!(
        !reconcile.join(LAST_SPAWN).exists(),
        "host mode claimed a spawn window"
    );
    let log =
        std::fs::read_to_string(paths::log_dir(&home).join("sweep.jsonl")).unwrap_or_default();
    assert!(
        log.is_empty(),
        "host mode wrote a trigger line, so a scan was spawned: {log}"
    );
}
