//! `store.list` (call surface 2.0): every Store, from the home's records.
//! Each item is [`crate::admin::status::get::summary`] in its records-only state; each
//! machine's state is derived once for all its Stores. Nothing is probed
//! unless `--with stats` asks for sizes or `--with format` for formats;
//! then the Stores are probed by the server they wait on, the servers at
//! the same time (#1287).
use crate::admin::record::store::StoreRecord;
use crate::admin::route::executor;
use crate::admin::status::formats;
use crate::admin::status::get::summary;
use crate::admin::status::state;
use crate::backend::sqlite::family::step_on;
use crate::backend::sqlite::step_request::StoreStep;
use layerfs_home::disk::paths;
use layerfs_home::record::observed;
use layerfs_home::reply::outcome::Outcome;
use layerfs_home::reply::state::State;
use layerfs_protocol::sdk::SdkValue;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The most servers probed at the same time: each holds one thread and at
/// most one connection to its server.
const AT_ONCE: usize = 8;

/// The fields a probe adds to one item, in order.
type Fields = Vec<(String, SdkValue)>;

/// The bytes of a sqlite Store's file with its write-ahead log, from one
/// `stat` on its machine, starting nothing; none for a PostgreSQL Store
/// and for a machine that does not answer (which is not asked again for
/// its other Stores).
fn size(home: &Path, record: &StoreRecord, unanswered: &mut Vec<String>) -> SdkValue {
    let Some(machine) = state::placed(record) else {
        return SdkValue::Null;
    };
    if unanswered.iter().any(|gone| gone == machine) {
        return SdkValue::Null;
    }
    let stat = (record.store_ref())
        .and_then(|store_ref| executor::plan(home, store_ref))
        .and_then(|mut on| step_on(home, &mut on, record.name(), StoreStep::Stat));
    match stat {
        Ok(stat) if stat.get("exists") == Some(&SdkValue::Bool(true)) => {
            let bytes = stat.get_int("bytes").unwrap_or(0);
            SdkValue::Int(bytes.saturating_add(stat.get_int("wal_bytes").unwrap_or(0)))
        }
        Ok(_) => SdkValue::Null,
        Err(_) => {
            unanswered.push(machine.to_owned());
            SdkValue::Null
        }
    }
}

/// `store.list`: every Store, or with `machine` only the sqlite Stores on
/// that machine, each with its records-only state; with `stats`, each
/// item's `size`.
pub fn list(home: &Path, machine: Option<&str>, stats: bool, machines: state::Machines) -> Outcome {
    list_with(home, machine, stats, false, machines)
}

/// [`list`], with `format` each item's `format` section (#804,
/// [`crate::admin::status::formats`]), read without opening the Store; a
/// machine or PostgreSQL server that did not answer is not asked again for
/// its other Stores.
pub fn list_with(
    home: &Path,
    machine: Option<&str>,
    stats: bool,
    format: bool,
    machines: state::Machines,
) -> Outcome {
    let mut derived: BTreeMap<String, State> = BTreeMap::new();
    let mut records = Vec::new();
    let mut items = Vec::new();
    for record in crate::admin::record::store::stores(home)? {
        let on = state::placed(&record);
        if machine.is_some_and(|wanted| on != Some(wanted)) {
            continue;
        }
        let under = match on {
            Some(on) => {
                if !derived.contains_key(on) {
                    derived.insert(on.to_owned(), machines(home, on)?);
                }
                derived.get(on)
            }
            None => None,
        };
        let state = state::recorded_under(&record, under)?;
        let observed = observed::read(&paths::store_record(home, record.name()));
        items.push(summary(home, &record, &state, observed, false)?);
        records.push(record);
    }
    if stats || format {
        for (item, fields) in items.iter_mut().zip(probed(home, &records, stats, format)) {
            if let SdkValue::Map(item) = item {
                item.extend(fields);
            }
        }
    }
    Ok(SdkValue::map([("items", SdkValue::List(items))]))
}

/// Each Store's probed fields, in `records`' order. The Stores are grouped
/// by the server their probes wait on ([`formats::server`]; a Store with
/// none is a group of its own). Up to [`AT_ONCE`] threads, the calling one
/// among them, take one group at a time, so a server that does not answer
/// costs one wait, beside the other servers' probes.
fn probed(home: &Path, records: &[StoreRecord], stats: bool, format: bool) -> Vec<Fields> {
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut of_server: BTreeMap<String, usize> = BTreeMap::new();
    for (at, record) in records.iter().enumerate() {
        let group = match formats::server(record) {
            Some(server) => *of_server.entry(server).or_insert(groups.len()),
            None => groups.len(),
        };
        match groups.get_mut(group) {
            Some(group) => group.push(at),
            None => groups.push(vec![at]),
        }
    }
    let next = AtomicUsize::new(0);
    // a probe thread works for this thread's home: a worker call made there
    // sends this thread's home id (`disk::guest`), which a new thread does
    // not have of its own
    let home_id = layerfs_home::disk::guest::current_id();
    let take = || {
        let _home = layerfs_home::disk::guest::sent(home_id.as_deref());
        let mut done = Vec::new();
        while let Some(group) = groups.get(next.fetch_add(1, Ordering::Relaxed)) {
            done.push(probe_group(home, records, group, stats, format));
        }
        done
    };
    let done = std::thread::scope(|scope| {
        // a thread the OS refuses narrows the overlap and loses no group
        let helpers: Vec<_> = (1..groups.len().min(AT_ONCE))
            .filter_map(|_| {
                std::thread::Builder::new()
                    .name("layerfs-store-list".into())
                    .spawn_scoped(scope, take)
                    .ok()
            })
            .collect();
        let mut done = take();
        for helper in helpers {
            match helper.join() {
                Ok(more) => done.extend(more),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
        done
    });
    let mut fields = vec![Vec::new(); records.len()];
    for answers in done {
        for (at, answer) in answers {
            fields[at] = answer;
        }
    }
    fields
}

/// The probed fields of one server's Stores, `group` (indexes into
/// `records`), one after another: a machine or server that did not answer
/// one of them is not asked again for the others.
fn probe_group(
    home: &Path,
    records: &[StoreRecord],
    group: &[usize],
    stats: bool,
    format: bool,
) -> Vec<(usize, Fields)> {
    let mut unanswered = Vec::new();
    // the machines and servers a format read did not reach: kept apart from
    // the size reads', where any failure skips a machine's later Stores
    let mut unformatted = Vec::new();
    let probe = |at: usize| {
        let record = &records[at];
        let mut fields = Vec::new();
        if stats {
            fields.push(("size".to_owned(), size(home, record, &mut unanswered)));
        }
        if format {
            let section = formats::of(home, record, &mut unformatted);
            fields.push(("format".to_owned(), section));
        }
        (at, fields)
    };
    group.iter().copied().map(probe).collect()
}
