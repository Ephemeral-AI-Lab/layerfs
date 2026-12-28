//! Windows can inspect placement and records without acquiring a Unix driver.
#![cfg(all(feature = "machine", windows))]
use layerfs_home::{
    record::{file::with_field, intent::Op},
    reply::state::{Reason, State},
};
use layerfs_machine::{
    daemon_beside, in_process,
    platform::{support, support_json, ExecutorKind, HostOs, Platform},
    record::machine::{MachineRecord, CREATE, REMOVE, START, STOP},
};
use layerfs_protocol::sdk::SdkValue;

#[test]
fn profiles_match_the_published_support_table() {
    assert_eq!(HostOs::current(), HostOs::Windows);
    assert_eq!(
        Platform::Host.executor(HostOs::Windows),
        ExecutorKind::Worker
    );
    assert_eq!(in_process(), None);
    let row = support(Platform::Host, HostOs::Windows);
    assert!(row.kernel.is_none() && row.backend.is_none());
    assert!(!row.postgresql.sandbox);
    assert_eq!(
        support_json().trim(),
        include_str!("../../../SUPPORT.json").trim()
    );
}

#[test]
fn windows_resolves_the_executable_beside_the_cli() {
    let exe = std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
    assert_eq!(
        daemon_beside(&exe),
        Some(exe.with_file_name("layerfs-service.exe"))
    );
}

#[test]
fn records_preserve_unknown_owners_across_admission_and_removal() {
    for name in [CREATE, START, STOP, REMOVE] {
        let own = Op::begin(name, "check", SdkValue::Null).unwrap();
        let record = MachineRecord::built_in("native", "0123456789abcdef0123456789abcdef");
        let busy = record.clone().with_op(&own);
        assert_eq!(busy.not_held().unwrap_err().code, "Busy");
        assert_eq!(busy.not_running().unwrap_err().code, "Busy");
        assert!(matches!(busy.status(false, 0), State::Busy { .. }));
        let foreign = Op::decode(&with_field(
            own.to_record().clone(),
            "owner",
            SdkValue::map([
                ("pid", SdkValue::Int(i64::from(std::process::id()))),
                ("incarnation", SdkValue::text("different-owner")),
            ]),
        ))
        .unwrap();
        let kept = record.with_op(&foreign);
        let before = kept.to_record().clone();
        assert_eq!(kept.not_held().unwrap_err().code, "Unresolved");
        assert_eq!(kept.not_running().unwrap_err().code, "Unresolved");
        assert!(matches!(
            kept.status(false, 0),
            State::Broken {
                reason: Reason::Unresolved,
                ..
            }
        ));
        assert_eq!(kept.to_record(), &before);
        own.end_in_process();
        assert!(busy.not_running().is_ok());
        if matches!(name, START | STOP) {
            assert!(busy.not_held().is_ok());
        } else {
            assert_eq!(busy.not_held().unwrap_err().code, "Unavailable");
        }
        assert_eq!(kept.not_running().unwrap_err().code, "Unresolved");
    }
}
