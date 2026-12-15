//! `store.doctor`: one Store (its connection, identity and format, its live
//! mount holders and its buckets' backups; never a data scan, which is
//! `store verify`), then each of its projects; with `--full`, every level
//! below (layerfs-project#227 D3). `--machine` adds the PostgreSQL Store's
//! reach from that one attached machine. Read-only (stopfix J3, owner
//! decision I1): a dead owner's `op` and the Store's leftovers are
//! reported (`store.leftovers`) for the maintenance call that settles and
//! deletes them; the doctor writes no record and deletes nothing.
use crate::dispatch::table::Kind::{Bool, Name};
use crate::dispatch::table::{a, call, opt, phase, Call, PROGRESS};
use crate::dispatch::Context;
use crate::doctor::{self, STORE};
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_inspect::doctor::probe::Options;
use layerfs_inspect::node::kind::{Id, Kind};
use layerfs_protocol::sdk::SdkValue;
use {layerfs_protocol::StoreKind, layerfs_store::admin::record::store::StoreRecord};

/// Its table entry.
pub(crate) const CALL: Call = call(
    "store",
    "doctor",
    &[a("store", Name)],
    &[opt("machine", Name), opt("full", Bool), PROGRESS],
    "check a Store, then each of its projects; with --full, every level below",
    run,
)
.reads()
.unopened()
.form(&STORE)
.phases(&[phase("self"), phase("store_reaches"), phase("projects")]);

fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let store = args.get_text("store").unwrap_or("");
    let machine = args.get_text("machine").map(str::to_owned);
    if let Some(machine) = &machine {
        // a sqlite Store lives on one machine: no other dials it
        let record = StoreRecord::read(&context.home, store)?;
        match record.as_ref().and_then(|record| record.kind().ok()) {
            Some(StoreKind::Sqlite) => {
                return Err(refused(
                    "InvalidInput",
                    format!(
                        "--machine {machine} probes a PostgreSQL Store's connection; {store} is a sqlite Store, which only its own machine reaches"
                    ),
                ))
            }
            Some(StoreKind::Postgresql)
                if !record.as_ref().is_some_and(|r| r.is_attached(machine)) =>
            {
                return Err(layerfs_store::admin::with_users::not_attached(store, machine));
            }
            _ => {}
        }
    }
    let options = Options {
        machine,
        ..doctor::options(args)
    };
    doctor::run(context, Id::new(Kind::Store, store), options)
}
