//! The `store_reach` probe (layerfs-project#227 §2.3, 5 s): PostgreSQL
//! Store `<store>` as machine `<m>` reaches it, `<store>@<m>`, with the
//! check `store.attach` makes (`layerfs_store::admin::with_users::check_from`):
//! the worker op `store.reach` (`reach_in_worker`) on that machine, or this
//! process for a machine whose calls run here. It dials the Store's URL
//! with its login, as the machine's Sandboxes do; what was seen is recorded
//! as `store get` shows it (`layerfs_store::admin::status::observed`). The
//! answer names the host it dialled, never the URL.
use super::Probe;
use crate::doctor::verdict::{Reason, Status, Verdict};
use layerfs_home::reply::events::Events;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::admin::record::store::StoreRecord;
use layerfs_store::admin::status::observed::{self, Reach};

/// The machine cannot reach the PostgreSQL Store.
pub const CONNECTION: &str = "store_reach.connection";

/// Probes `probe.node`, `<store>@<machine>`.
pub fn probe(probe: &Probe<'_>) -> Verdict {
    let Some((store, machine)) = probe.node.id.parts() else {
        return failed("its name is not <store>@<machine>", SdkValue::Null);
    };
    let record = match StoreRecord::of(probe.home, store) {
        Ok(record) => record,
        Err(refusal) => {
            let message = format!("Store {store}'s record cannot be read: {}", refusal.message);
            return failed(&message, code(&refusal.code));
        }
    };
    let mut sink = |_| {};
    let mut events = Events::new(&mut sink);
    let users = &layerfs_sandbox::users::STORE;
    let (host, checked) = layerfs_store::admin::with_users::check_from_before(
        probe.home,
        &mut events,
        &record,
        machine,
        users,
        probe.deadline,
    );
    if probe.cancelled() {
        return Verdict::unchecked(Reason::Cancelled, Some(CONNECTION));
    }
    if probe.expired() || matches!(&checked, Err(refusal) if refusal.code == "Timeout") {
        return Verdict::unchecked(Reason::Timeout, Some(CONNECTION));
    }
    observed::record(probe.home, store, Some(machine), &Reach::of(&checked));
    match checked {
        Ok(_) => Verdict::ok(),
        Err(refusal) => {
            let mut evidence = vec![
                ("machine", SdkValue::text(machine)),
                ("code", SdkValue::text(refusal.code.as_str())),
            ];
            if let Some(step) = refusal.detail.get_text("step") {
                evidence.push(("step", SdkValue::text(step)));
            }
            if let Some(host) = host {
                evidence.push(("host", SdkValue::text(host)));
            }
            failed(
                &refusal.message,
                layerfs_home::reply::values::map_of(evidence),
            )
        }
    }
}

fn code(code: &str) -> SdkValue {
    SdkValue::map([("code", SdkValue::text(code))])
}

/// `store_reach.connection` failed with `message`; no remedy is proven: the
/// cause (an address the machine cannot dial, a login, a server that does
/// not answer) is the operator's to clear.
fn failed(message: &str, evidence: SdkValue) -> Verdict {
    Verdict::found(Status::Error, CONNECTION, message)
        .evidence(evidence)
        .no_fix("no proven remedy: the address, login or network the message names is cleared by hand, then `layerfs store attach` checks it again")
}
