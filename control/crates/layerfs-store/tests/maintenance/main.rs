// Exercises Unix Store maintenance and its worker.
#![cfg(unix)]
mod compact_in_process_call;
mod compact_open_refusal;
mod compact_report_status;
mod diagnostic_structure;

#[test]
fn store_admission_depends_on_live_ownership_and_exclusivity() {
    use layerfs_home::record::intent::Op;
    use layerfs_protocol::sdk::SdkValue;
    use layerfs_store::admin::record::{intent, store::StoreRecord};

    let record =
        |op: &Op| StoreRecord::from_record("app", SdkValue::map([("op", op.to_record().clone())]));
    for (call, phase, exclusive) in [
        (intent::COMPACT, "mark", false),
        (intent::COMPACT, intent::WORKER_CLOSE, true),
        (intent::BACKUP, "check", false),
        (intent::REMOVE, "check", true),
    ] {
        let op = Op::begin(call, phase, SdkValue::Null).unwrap();
        for held in [op.clone(), op.as_uncertain()] {
            let live = record(&held);
            assert_eq!(live.unheld().unwrap_err().code, "Busy");
            if exclusive {
                assert_eq!(live.unblocked().unwrap_err().code, "Busy");
            } else {
                live.unblocked().unwrap();
            }
            let gone = record(&held.unowned());
            gone.unheld().unwrap();
            gone.unblocked().unwrap();
        }
    }
}
