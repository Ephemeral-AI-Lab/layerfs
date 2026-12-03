//! The `store_reach` probe (layerfs-project#227 §2.3, §8.1): a PostgreSQL
//! Store as one machine reaches it, with the check `store.attach` makes.
//! Each failure is `store_reach.connection` with its machine, code and step
//! as evidence and no remedy; the answer never holds the password or the
//! URL. What was seen is recorded as `store get` shows it. Reaching a real
//! server is the PostgreSQL lane's (`layerfs-store` `tests/postgresql`).
use crate::probe_store::store_holders::{probe, t, Home};
use layerfs_home::disk::{paths, write_entity};
use layerfs_inspect::doctor::verdict::Status;
use layerfs_inspect::node::kind::Kind;
use layerfs_protocol::sdk::SdkValue;

const PASSWORD: &str = "s3cret-pw-4711";

/// PostgreSQL Store `pg` at `url`, its login saved.
fn postgresql(home: &std::path::Path, url: &str) {
    let record = SdkValue::map([
        ("name", t("pg")),
        ("kind", t("postgresql")),
        ("url", t(url)),
        ("user", t("layerfs_pg")),
        ("schema", t("layerfs")),
        ("synchronous_commit", t("local")),
        ("binding", SdkValue::Bytes(b"reach".to_vec())),
        ("cursor", SdkValue::Bytes(vec![9; 32])),
    ]);
    write_entity(&paths::store_record(home, "pg"), &record).unwrap();
    layerfs_store::backend::postgresql::login::save(home, "pg", PASSWORD).unwrap();
}

fn failed(verdict: &layerfs_inspect::doctor::verdict::Verdict) {
    assert_eq!(verdict.status, Status::Error, "{verdict:?}");
    assert_eq!(verdict.check, Some("store_reach.connection"), "{verdict:?}");
    assert!(verdict.message.is_some(), "{verdict:?}");
    assert!(verdict.remedy.is_none(), "{verdict:?}");
    assert!(verdict.no_fix_reason.is_some(), "{verdict:?}");
}

#[test]
fn a_server_the_machine_cannot_reach_fails_naming_the_machine_and_hiding_the_login() {
    let home = Home::new("reach-down");
    postgresql(&home.root, "postgresql://127.0.0.1:1/layerfs");
    let machine = layerfs_home::names::HOST_MACHINE;
    let verdict = probe(&home.root, Kind::StoreReach, &format!("pg@{machine}"));
    failed(&verdict);
    assert_eq!(verdict.evidence.get_text("machine"), Some(machine));
    assert!(verdict.evidence.get_text("code").is_some(), "{verdict:?}");
    let shown = format!("{verdict:?}");
    assert!(!shown.contains(PASSWORD), "{shown}");
    assert!(!shown.contains("127.0.0.1:1/layerfs"), "{shown}");
    // what was seen is recorded for `store get`
    let seen = layerfs_store::admin::status::observed::read(&home.root, "pg");
    assert!(seen.of(machine).is_some(), "no reach recorded");
}

#[test]
fn a_store_that_is_not_postgresql_fails_at_its_configuration() {
    let home = Home::new("reach-sqlite");
    write_entity(
        &paths::store_record(&home.root, "s"),
        &SdkValue::map([
            ("name", t("s")),
            ("kind", t("sqlite")),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("binding", SdkValue::Bytes(b"reach".to_vec())),
            ("cursor", SdkValue::Bytes(vec![9; 32])),
        ]),
    )
    .unwrap();
    let verdict = probe(&home.root, Kind::StoreReach, "s@box");
    failed(&verdict);
    assert_eq!(verdict.evidence.get_text("machine"), Some("box"));
}

#[test]
fn a_store_without_a_record_fails_with_its_code() {
    let home = Home::new("reach-none");
    let verdict = probe(&home.root, Kind::StoreReach, "gone@box");
    failed(&verdict);
    assert!(verdict.evidence.get_text("code").is_some(), "{verdict:?}");
}
