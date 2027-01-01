use layerfs_home::reply::events::{refuse_next_phase_thread, Events, PhaseUpdate};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

/// A worker call made on the phase thread sends the caller's home id: the
/// thread works for the home its caller opened (a `sandbox create` on a
/// machine's worker was refused "the caller sent no home id" without it).
#[test]
fn the_phase_thread_works_for_the_callers_home() {
    use layerfs_home::disk::guest;
    let id = "0123456789abcdef0123456789abcdef";
    guest::opened(id);
    let mut sink = |_event: SdkValue| {};
    let mut events = Events::new(&mut sink);
    let phased = events.run_phased(Some("start"), |_tx| guest::current_id());
    assert_eq!(phased.unwrap().as_deref(), Some(id));
    let alive = events.run_alive("load", guest::current_id);
    assert_eq!(alive.unwrap().as_deref(), Some(id));
    assert_eq!(guest::current_id().as_deref(), Some(id));
}

#[test]
fn uncounted_phases_emit_periodic_alive_ms_while_byte_phases_do_not() {
    let mut seen = Vec::new();
    let mut entered = Vec::new();
    let (mark_hb_tx, mark_hb_rx) = mpsc::channel();
    let (build_tick_tx, build_tick_rx) = mpsc::channel();
    let in_build = AtomicBool::new(false);
    let mut mark_heartbeats = 0usize;
    let mut build_ticks = 0usize;
    {
        let mut sink = |event: SdkValue| {
            if let Some(p) = event.get("progress") {
                if p.get_text("phase") == Some("mark") && p.get_int("alive_ms").is_some() {
                    mark_heartbeats += 1;
                    if mark_heartbeats == 2 {
                        let _ = mark_hb_tx.send(());
                    }
                } else if p.get_text("phase") == Some("build") && p.get_int("done") == Some(0) {
                    in_build.store(true, Ordering::SeqCst);
                }
            }
            seen.push(event);
        };
        let mut on_tick = || {
            if in_build.load(Ordering::SeqCst) {
                build_ticks += 1;
                if build_ticks == 2 {
                    let _ = build_tick_tx.send(());
                }
            }
        };
        let mut events = Events::new(&mut sink);
        events
            .run_phased_with_tick(
                None,
                Duration::from_millis(1),
                move |tx| {
                    let _ = tx.send(PhaseUpdate::Phase("mark".to_owned()));
                    mark_hb_rx
                        .recv_timeout(Duration::from_secs(5))
                        .expect("mark phase did not emit periodic alive_ms heartbeats");
                    let _ = tx.send(PhaseUpdate::Bytes {
                        phase: "build".to_owned(),
                        done: 0,
                        total: Some(100),
                    });
                    build_tick_rx
                        .recv_timeout(Duration::from_secs(5))
                        .expect("heartbeat wait did not tick during byte-counted build phase");
                    let _ = tx.send(PhaseUpdate::Bytes {
                        phase: "build".to_owned(),
                        done: 100,
                        total: Some(100),
                    });
                },
                &mut |phase| entered.push(phase.to_owned()),
                &mut on_tick,
            )
            .unwrap();
    }
    assert_eq!(entered, ["mark", "build"]);
    let mark_events: Vec<&SdkValue> = seen
        .iter()
        .filter_map(|e| e.get("progress"))
        .filter(|p| p.get_text("phase") == Some("mark"))
        .collect();
    assert!(
        mark_events.len() >= 2,
        "expected initial mark + at least 1 alive_ms: {mark_events:?}"
    );
    assert_eq!(mark_events[0].get("alive_ms"), None);
    for heartbeat in &mark_events[1..] {
        assert_eq!(heartbeat.get("done"), Some(&SdkValue::Null));
        assert_eq!(heartbeat.get("total"), Some(&SdkValue::Null));
        assert!(heartbeat.get_int("alive_ms").unwrap_or(0) > 0);
    }
    let build_events: Vec<&SdkValue> = seen
        .iter()
        .filter_map(|e| e.get("progress"))
        .filter(|p| p.get_text("phase") == Some("build"))
        .collect();
    assert_eq!(build_events.len(), 2, "{build_events:?}");
    assert!(build_events.iter().all(|p| p.get("alive_ms").is_none()));
}

#[test]
fn run_alive_emits_heartbeats_until_work_returns() {
    let mut seen = Vec::new();
    let (hb_tx, hb_rx) = mpsc::channel();
    let mut heartbeats = 0usize;
    {
        let mut sink = |event: SdkValue| {
            if event
                .get("progress")
                .and_then(|p| p.get_int("alive_ms"))
                .is_some()
            {
                heartbeats += 1;
                if heartbeats == 2 {
                    let _ = hb_tx.send(());
                }
            }
            seen.push(event);
        };
        let mut events = Events::new(&mut sink);
        events.phase("convert", None, None, Vec::new());
        let value = events
            .run_alive_every("convert", Duration::from_millis(1), move || {
                hb_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("run_alive did not emit periodic alive_ms heartbeats");
                42
            })
            .unwrap();
        assert_eq!(value, 42);
    }
    assert!(seen.len() >= 2, "expected initial + heartbeat(s): {seen:?}");
    for heartbeat in &seen[1..] {
        let p = heartbeat.get("progress").unwrap();
        assert_eq!(p.get_text("phase"), Some("convert"));
        assert_eq!(p.get("done"), Some(&SdkValue::Null));
        assert_eq!(p.get("total"), Some(&SdkValue::Null));
        assert!(p.get_int("alive_ms").unwrap_or(0) > 0);
    }
}

#[test]
fn phase_update_waits_for_sink_delivery_before_work_proceeds() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let delivered = AtomicBool::new(false);
    let saw_delivered_on_worker = AtomicBool::new(false);
    let mut sink = |event: SdkValue| {
        if event.get("progress").and_then(|p| p.get_text("phase")) == Some("verify") {
            delivered.store(true, Ordering::SeqCst);
        }
    };
    let mut events = Events::new(&mut sink);
    events
        .run_phased(None, |tx| {
            let _ = tx.send(PhaseUpdate::Phase("verify".to_owned()));
            saw_delivered_on_worker.store(delivered.load(Ordering::SeqCst), Ordering::SeqCst);
        })
        .unwrap();
    assert!(
        saw_delivered_on_worker.load(Ordering::SeqCst),
        "worker resumed before PhaseUpdate::Phase reached sink"
    );
}

trait PhaseResult {
    fn into_err_message(self) -> Result<(), String>;
}

impl<E: std::fmt::Debug> PhaseResult for Result<(), E> {
    fn into_err_message(self) -> Result<(), String> {
        self.map_err(|err| format!("{err:?}"))
    }
}

impl<E1: std::fmt::Debug, E2: std::fmt::Debug> PhaseResult for Result<Result<(), E1>, E2> {
    fn into_err_message(self) -> Result<(), String> {
        match self {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => Err(format!("{err:?}")),
            Err(err) => Err(format!("{err:?}")),
        }
    }
}

#[test]
fn phase_thread_spawn_failure_refuses_without_running_work() {
    let _guard = refuse_next_phase_thread();
    assert_eq!(
        std::thread::spawn(|| 7).join().unwrap(),
        7,
        "non-phase threads must remain unaffected while phase refusal is armed"
    );

    let ran = AtomicBool::new(false);
    let mut seen = Vec::new();
    let mut entered = Vec::new();
    let outcome = {
        let mut sink = |event: SdkValue| seen.push(event);
        let mut events = Events::new(&mut sink);
        events.run_phased_with(
            Some("check"),
            |_tx| {
                ran.store(true, Ordering::SeqCst);
                Ok::<(), SdkRefusal>(())
            },
            &mut |phase| entered.push(phase.to_owned()),
        )
    }
    .into_err_message();

    let work_ran = ran.load(Ordering::SeqCst);
    assert!(
        outcome.is_err() && !work_ran,
        "expected phase thread spawn failure to return Err without running work, got outcome={outcome:?} work_ran={work_ran}"
    );
    assert!(
        entered.is_empty(),
        "expected no phase callback on spawn failure, got {entered:?}"
    );
    assert!(
        seen.is_empty(),
        "expected no progress event on spawn failure, got {seen:?}"
    );

    // One-shot refusal was consumed; a subsequent run_phased call starts normally.
    let ran_after = AtomicBool::new(false);
    let mut seen_after = Vec::new();
    let after = {
        let mut sink = |event: SdkValue| seen_after.push(event);
        let mut events = Events::new(&mut sink);
        events.run_phased(None, |tx| {
            ran_after.store(true, Ordering::SeqCst);
            let _ = tx.send(PhaseUpdate::Phase("verify".to_owned()));
            Ok::<(), SdkRefusal>(())
        })
    }
    .into_err_message();
    assert!(after.is_ok(), "subsequent run_phased failed: {after:?}");
    assert!(ran_after.load(Ordering::SeqCst));
    assert!(
        seen_after
            .iter()
            .any(|e| e.get("progress").and_then(|p| p.get_text("phase")) == Some("verify")),
        "expected verify progress event on subsequent call, got {seen_after:?}"
    );
}

#[test]
fn byte_progress_is_deduplicated_only_within_the_current_phase() {
    let mut seen = Vec::new();
    let mut entered = Vec::new();
    let mut sink = |event: SdkValue| {
        let progress = event.get("progress").unwrap();
        seen.push(progress.get_text("phase").unwrap().to_owned());
    };
    Events::new(&mut sink)
        .run_phased_with(
            None,
            |tx| {
                let bytes = |phase: &str| PhaseUpdate::Bytes {
                    phase: phase.to_owned(),
                    done: 1,
                    total: Some(2),
                };
                tx.send(bytes("build")).unwrap();
                tx.send(bytes("build")).unwrap();
                tx.send(bytes("copy")).unwrap();
                let remote = SdkValue::map([
                    ("phase", SdkValue::text("remote")),
                    ("done", SdkValue::Int(1)),
                ]);
                tx.send(PhaseUpdate::Event(SdkValue::map([("progress", remote)])))
                    .unwrap();
                tx.send(bytes("copy")).unwrap();
            },
            &mut |phase| entered.push(phase.to_owned()),
        )
        .unwrap();
    assert_eq!(entered, ["build", "copy", "copy"]);
    assert_eq!(seen, ["build", "copy", "remote", "copy"]);
}

#[test]
fn cancellation_from_phase_sink_reaches_work_before_acknowledgement_returns() {
    let stop = layerfs_home::reply::events::Stop::new();
    let mut sink = |_: SdkValue| stop.request();
    let stopped = Events::with_stop(&mut sink, stop.clone())
        .run_phased(None, |tx| {
            tx.send(PhaseUpdate::Phase("check".to_owned())).unwrap();
            stop.requested()
        })
        .unwrap();
    assert!(stopped);
}
