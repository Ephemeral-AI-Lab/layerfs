use layerfs_home::reply::events::{Events, PhaseUpdate};
use layerfs_protocol::sdk::SdkValue;
use std::time::Duration;

#[test]
fn uncounted_phases_emit_periodic_alive_ms_while_byte_phases_do_not() {
    let mut seen = Vec::new();
    let mut entered = Vec::new();
    {
        let mut sink = |event: SdkValue| seen.push(event);
        let mut events = Events::new(&mut sink);
        events.run_phased_with_every(
            None,
            Duration::from_millis(25),
            |tx| {
                let _ = tx.send(PhaseUpdate::Phase("mark".to_owned()));
                std::thread::sleep(Duration::from_millis(90));
                let _ = tx.send(PhaseUpdate::Bytes {
                    phase: "build".to_owned(),
                    done: 0,
                    total: Some(100),
                });
                std::thread::sleep(Duration::from_millis(90));
                let _ = tx.send(PhaseUpdate::Bytes {
                    phase: "build".to_owned(),
                    done: 100,
                    total: Some(100),
                });
            },
            &mut |phase| entered.push(phase.to_owned()),
        );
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
    {
        let mut sink = |event: SdkValue| seen.push(event);
        let mut events = Events::new(&mut sink);
        events.phase("convert", None, None, Vec::new());
        let value = events.run_alive_every("convert", Duration::from_millis(25), || {
            std::thread::sleep(Duration::from_millis(85));
            42
        });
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
    events.run_phased(None, |tx| {
        let _ = tx.send(PhaseUpdate::Phase("verify".to_owned()));
        saw_delivered_on_worker.store(delivered.load(Ordering::SeqCst), Ordering::SeqCst);
    });
    assert!(
        saw_delivered_on_worker.load(Ordering::SeqCst),
        "worker resumed before PhaseUpdate::Phase reached sink"
    );
}
