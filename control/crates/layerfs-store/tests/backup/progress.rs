//! The progress `backup.create` and `backup.restore` send (layerfs-project
//! #5, call surface 2.0): the bucket library's byte counts as the public
//! `{ phase, done, total }` (no piece counts), sent while the transfer
//! runs, each phase ending on its exact count, and a failed transfer ending
//! on what it moved.
use layerfs_home::reply::events::Events;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store::backup::bucket::progress as bucket;
use layerfs_store::backup::jobs::progress::{Shown, TransferPanic};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// `(phase, done, total)` of one update.
type Seen = (String, Option<i64>, Option<i64>);

fn seen(event: &SdkValue) -> Seen {
    let progress = event.get("progress").expect("a progress event");
    let SdkValue::Map(fields) = progress else {
        panic!("not a map: {progress:?}")
    };
    let keys: Vec<&str> = fields.iter().map(|(key, _)| key.as_str()).collect();
    assert_eq!(keys, ["phase", "done", "total"], "{progress:?}");
    (
        progress.get_text("phase").unwrap().to_owned(),
        progress.get_int("done"),
        progress.get_int("total"),
    )
}

/// Runs `work` as one transfer and returns its value and what was sent.
fn transfer<T: Send>(work: impl FnOnce() -> T + Send) -> (T, Vec<Seen>) {
    let mut events = Vec::new();
    let mut sink = |event: SdkValue| events.push(seen(&event));
    let mut stream = Events::new(&mut sink);
    let value = Shown::new()
        .transfer(&mut stream, work)
        .expect("the transfer's thread starts")
        .expect("transfer without panic");
    (value, events)
}

/// Every phase's updates count up and the phase ends on its total.
fn counts_up(events: &[Seen]) {
    for pair in events.windows(2) {
        if pair[0].0 == pair[1].0 {
            assert!(pair[0].1 <= pair[1].1, "{events:?}");
        }
    }
}

#[test]
fn phases_end_on_their_exact_counts_and_pieces_are_not_reported() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_, events) = transfer(|| {
        bucket::begin("hash", Some(10));
        bucket::add(4);
        bucket::add(6);
        bucket::begin("upload", Some(10));
        bucket::pieces(0, 2);
        bucket::add(5);
        bucket::pieces(1, 2);
        bucket::add(5);
        bucket::pieces(2, 2);
    });
    counts_up(&events);
    let t = |s: &str| s.to_owned();
    // the hash phase's last update is its total, before upload starts
    let last_hash = events.iter().rposition(|e| e.0 == "hash").unwrap();
    assert_eq!(events[last_hash], (t("hash"), Some(10), Some(10)));
    assert!(events[last_hash + 1..].iter().all(|e| e.0 == "upload"));
    assert_eq!(events.last(), Some(&(t("upload"), Some(10), Some(10))));
    // nothing is sent twice in a row
    assert!(events.windows(2).all(|p| p[0] != p[1]), "{events:?}");
}

#[test]
fn counts_are_sent_while_the_transfer_runs() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let ended = Arc::new(AtomicBool::new(false));
    let mut during = Vec::new();
    // tells the transfer that a count of one was sent
    let (sent, counted) = std::sync::mpsc::channel();
    let mut sink = |event: SdkValue| {
        if !ended.load(Ordering::SeqCst) {
            let event = seen(&event);
            if event.1 == Some(1) {
                let _ = sent.send(());
            }
            during.push(event);
        }
    };
    let mut stream = Events::new(&mut sink);
    let flag = ended.clone();
    Shown::new()
        .transfer(&mut stream, move || {
            bucket::begin("upload", Some(3));
            bucket::add(1);
            let _ = counted.recv_timeout(Duration::from_secs(10));
            bucket::add(2);
            flag.store(true, Ordering::SeqCst);
        })
        .expect("the transfer's thread starts")
        .expect("transfer without panic");
    let partial: Vec<_> = during
        .iter()
        .filter(|e| e.1.is_some_and(|done| (1..3).contains(&done)))
        .collect();
    assert!(!partial.is_empty(), "no update before the end: {during:?}");
}

#[test]
fn a_failed_transfer_ends_on_what_it_moved() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (result, events) = transfer(|| {
        bucket::begin("upload", Some(100));
        bucket::add(40);
        Err::<(), _>("connection reset")
    });
    assert_eq!(result, Err("connection reset"));
    assert_eq!(
        events.last(),
        Some(&("upload".to_owned(), Some(40), Some(100)))
    );
    assert!(events.iter().all(|e| e.1 != Some(100)), "{events:?}");
}

#[test]
fn a_panic_in_the_transfer_returns_an_error_after_its_updates() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let mut events = Vec::new();
    let mut sink = |event: SdkValue| events.push(seen(&event));
    let mut stream = Events::new(&mut sink);
    let mut shown = Shown::new();
    let outcome = shown
        .transfer(&mut stream, || {
            bucket::begin("download", Some(8));
            bucket::add(2);
            panic!("cut");
        })
        .expect("the transfer's thread starts");
    assert!(outcome.is_err());
    assert_eq!(
        events.last(),
        Some(&("download".to_owned(), Some(2), Some(8)))
    );
}

#[test]
fn the_calls_own_phases_carry_no_bytes_and_are_not_repeated() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let mut events = Vec::new();
    let mut sink = |event: SdkValue| events.push(seen(&event));
    let mut stream = Events::new(&mut sink);
    let mut shown = Shown::new();
    shown.phase(&mut stream, "check");
    shown
        .transfer(&mut stream, || bucket::begin("install", None))
        .expect("the transfer's thread starts")
        .expect("transfer without panic");
    shown.phase(&mut stream, "install");
    shown.bytes(&mut stream, "send", 8, None);
    let t = |s: &str| s.to_owned();
    assert_eq!(
        events,
        vec![
            (t("check"), None, None),
            (t("install"), None, None),
            (t("send"), Some(8), None),
        ]
    );
}

#[test]
fn reports_outside_a_transfer_go_nowhere() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    // the observer is the transfer thread's only
    bucket::begin("upload", Some(1));
    let (_, events) = transfer(|| ());
    assert_eq!(events, vec![]);
}

#[test]
fn transfer_with_runs_phase_hook_before_emitting_and_resuming() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let order = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let hook_order = Arc::clone(&order);
    let sink_order = Arc::clone(&order);
    let work_order = Arc::clone(&order);

    let mut sink = move |event: SdkValue| {
        let phase = event
            .get("progress")
            .and_then(|p| p.get_text("phase"))
            .unwrap()
            .to_owned();
        sink_order.lock().unwrap().push(format!("emit:{phase}"));
    };
    let mut stream = Events::new(&mut sink);
    let mut shown = Shown::new();
    let _ = shown
        .transfer_with(
            &mut stream,
            move || {
                bucket::begin("download", Some(4));
                bucket::add(4);
                bucket::begin("install", None);
                work_order
                    .lock()
                    .unwrap()
                    .push("work:after_install".to_owned());
            },
            |phase| {
                hook_order.lock().unwrap().push(format!("hook:{phase}"));
                Ok(())
            },
        )
        .unwrap();

    let trace = order.lock().unwrap().clone();
    let pos = |needle: &str| {
        trace
            .iter()
            .position(|item| item == needle)
            .unwrap_or_else(|| panic!("missing {needle} in {trace:?}"))
    };
    assert!(pos("hook:download") < pos("emit:download"), "{trace:?}");
    assert!(pos("hook:install") < pos("emit:install"), "{trace:?}");
    assert!(pos("emit:install") < pos("work:after_install"), "{trace:?}");
}

/// In the copy: the transfer under the limit, then one once it is gone.
fn limited_copy(copy: &crate::thread_limit::Copy) {
    let sent = Cell::new(0usize);
    let mut sink = |_event: SdkValue| sent.set(sent.get() + 1);
    let mut stream = Events::new(&mut sink);
    let mut shown = Shown::new();
    let said = |outcome: Result<Result<(), TransferPanic>, SdkRefusal>| match outcome {
        Ok(Ok(())) => "answered".to_owned(),
        Ok(Err(panic)) => format!("panicked: {}", panic.0),
        Err(refusal) => format!("{}: {}", refusal.code, refusal.message),
    };
    copy.ready();
    let mut ran = false;
    let outcome = shown.transfer(&mut stream, || {
        ran = true;
        bucket::begin("upload", Some(1));
    });
    copy.limited(format!("ran={ran} {} sent={}", said(outcome), sent.get()));
    let outcome = shown.transfer(&mut stream, || bucket::begin("upload", Some(1)));
    copy.restored(format!("{} sent={}", said(outcome), sent.get()));
}

/// A transfer thread the OS refused to start is the transfer's refusal
/// (layerfs-project#213): none of the work runs and nothing is sent.
#[test]
fn thread_limit_a_transfer_whose_thread_did_not_start_is_refused_unrun() {
    let _gate = crate::FORK_GATE.write().unwrap_or_else(|e| e.into_inner());
    if let Some(copy) = crate::thread_limit::copy("backup-xfer") {
        return limited_copy(&copy);
    }
    let Some(mut parent) = crate::thread_limit::Parent::start(
        "backup-xfer",
        "progress::thread_limit_a_transfer_whose_thread_did_not_start_is_refused_unrun",
        &std::env::temp_dir(),
    ) else {
        eprintln!("NOT_RUN thread_limit: only Linux, through prlimit, denies a copy its threads");
        return;
    };
    parent.deny();
    let line = parent.limited();
    assert_eq!(
        line,
        "ran=false Unavailable: the transfer did not start: its thread did not start \
         (Resource temporarily unavailable (os error 11)) sent=0"
    );
    assert_eq!(parent.restored(), "answered sent=1");
    parent.finish();
}
