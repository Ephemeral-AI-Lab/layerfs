//! LayerFS-project#290 R2: read-only autocommit flights (`Transaction::typed_flight`)
//! and single-statement `read_statement` catalog reads (`branches_from`, `branch`,
//! `layer_stack`, `node_roots`).
//!
//! Coverage for the read flight and the catalog reads that use it:
//! 1. Multi-statement flight on a read-only session runs in 1 round trip (0
//!    prepares warm) while `Session::pipeline` still rejects read-only sessions.
//! 2. Generation fence is appended and checked on every statement in a flight.
//! 3. Mid-flight connection drop quarantines the session with zero retries.
//! 4. Parameter mismatch refuses before sending anything; mid-flight encoding
//!    error leaves later statements unsent without quarantining the session.
//! 5. `branches_from` (missing & present stack) and `node_roots` (commits + layers)
//!    run with `transactions == 0` and 1 round trip warm.
//!
//! Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::support;

use layerfs_history::error::Missing;
use layerfs_history::{
    BranchId, ForkRequest, ForkSource, HistoryCatalog, HistoryCatalogConfig, HistoryError,
    HistoryName, LayerStackId, NodeId,
};
use layerfs_persistence::internals::{
    postgresql_pipeline, postgresql_read_flight, BackendError, PipelineRequest, TypedQuery,
};
use layerfs_persistence::{PostgresHandles, PostgresSelection};
use layerfs_storage::StoragePolicy;
use postgres::types::{IsNull, ToSql, Type};
use std::error::Error as StdError;
use support::pg::{url, Schema};

const BINDING: &[u8] = b"postgresql-read-flight";
const CURSOR: [u8; 32] = [90; 32];

fn init_schema(source: &str, tag: &str) -> (Schema, PostgresSelection) {
    let schema = Schema::new(source.to_owned(), tag);
    let selection = PostgresSelection::new(source, &schema.name);
    let created = PostgresHandles::create(
        &selection,
        StoragePolicy::frozen_default(),
        &HistoryCatalogConfig {
            binding_key: BINDING.to_vec(),
            cursor_key: CURSOR,
            incarnation: 3,
        },
    )
    .unwrap();
    drop(created);
    (schema, selection)
}

/// A parameter whose `to_sql` fails on the client before anything is encoded.
#[derive(Debug)]
struct Unencodable;

impl ToSql for Unencodable {
    fn to_sql(
        &self,
        _ty: &Type,
        _out: &mut postgres::types::private::BytesMut,
    ) -> Result<IsNull, Box<dyn StdError + Sync + Send>> {
        Err("intentional client encoding failure".into())
    }

    fn accepts(_ty: &Type) -> bool {
        true
    }

    postgres::types::to_sql_checked!();
}

#[test]
fn oversized_flight_is_refused_before_prepare() {
    let Some(source) = url() else { return };
    let (_schema, selection) = init_schema(&source, "rf_budget");
    let ro = PostgresHandles::open_read_only(&selection, BINDING, CURSOR).unwrap();
    let queries = [
        TypedQuery {
            sql: "SELECT 1::bigint",
            params: &[],
            bytes: 0,
            reply_bytes: 16 * 1024 * 1024,
        },
        TypedQuery {
            sql: "SELECT 2::bigint",
            params: &[],
            bytes: 0,
            reply_bytes: 16 * 1024 * 1024,
        },
    ];

    let before = ro.diagnostics().unwrap();
    let err = postgresql_read_flight(&ro, &queries).unwrap_err();
    let delta = ro.diagnostics().unwrap().since(&before);
    assert_eq!(err, BackendError::Integrity);
    assert_eq!(delta.prepares, 0);
    assert_eq!(delta.statements, 0);
    assert_eq!(delta.round_trips, 0);
}

#[test]
fn readonly_flight_runs_in_one_round_trip_while_pipeline_still_rejects_readonly() {
    let Some(source) = url() else { return };
    let (_schema, selection) = init_schema(&source, "rf_rt");
    let ro = PostgresHandles::open_read_only(&selection, BINDING, CURSOR).unwrap();

    // `Session::pipeline` must continue rejecting read-only sessions.
    let err = match postgresql_pipeline(&ro, &[PipelineRequest::Simple("SELECT 1")]) {
        Err(err) => err,
        Ok(_) => panic!("pipeline must reject read-only sessions"),
    };
    assert_eq!(err, BackendError::ReadOnly);

    let a: i64 = 11;
    let b: i64 = 22;
    let c: i64 = 33;
    let q1 = "SELECT $1::bigint AS v";
    let q2 = "SELECT $1::bigint + 100 AS v";
    let q3 = "SELECT $1::bigint * 2 AS v";
    let queries = [
        TypedQuery {
            sql: q1,
            params: &[&a],
            bytes: 8,
            reply_bytes: 256,
        },
        TypedQuery {
            sql: q2,
            params: &[&b],
            bytes: 8,
            reply_bytes: 256,
        },
        TypedQuery {
            sql: q3,
            params: &[&c],
            bytes: 8,
            reply_bytes: 256,
        },
    ];

    // Cold flight: 1 prepare flight (3 prepares) + 1 execute flight = 2 round trips.
    let before = ro.diagnostics().unwrap();
    let replies = postgresql_read_flight(&ro, &queries).unwrap();
    let after = ro.diagnostics().unwrap();
    let delta = after.since(&before);
    assert_eq!(delta.prepares, 3, "all 3 distinct statements prepared");
    assert_eq!(delta.round_trips, 2, "1 prepare flight + 1 execute flight");
    assert_eq!(delta.statements, 3);
    assert_eq!(delta.transactions, 0);
    assert!(delta.returned_bytes > 0);
    let vals: Vec<i64> = replies
        .into_iter()
        .map(|r| r.unwrap()[0].get::<_, i64>(0))
        .collect();
    assert_eq!(vals, vec![11, 122, 66]);

    // Warm flight: 0 prepares, 1 round trip for all 3 statements.
    let before = ro.diagnostics().unwrap();
    let replies = postgresql_read_flight(&ro, &queries).unwrap();
    let after = ro.diagnostics().unwrap();
    let delta = after.since(&before);
    assert_eq!(delta.prepares, 0, "cached statements cost zero prepares");
    assert_eq!(delta.round_trips, 1, "all 3 statements in 1 round trip");
    assert_eq!(delta.statements, 3);
    assert_eq!(delta.transactions, 0);
    let vals: Vec<i64> = replies
        .into_iter()
        .map(|r| r.unwrap()[0].get::<_, i64>(0))
        .collect();
    assert_eq!(vals, vec![11, 122, 66]);
}

#[test]
fn readonly_flight_enforces_generation_fence_on_every_statement() {
    let Some(source) = url() else { return };
    let (schema, selection) = init_schema(&source, "rf_fence");
    let ro = PostgresHandles::open_read_only(&selection, BINDING, CURSOR).unwrap();

    // Advance catalog_incarnation on the server to simulate a compaction swap.
    let mut admin = postgres::Client::connect(&source, postgres::NoTls).unwrap();
    admin
        .batch_execute(&format!(
            "UPDATE {}.history_meta SET catalog_incarnation = catalog_incarnation + 1",
            schema.name
        ))
        .unwrap();

    let a: i64 = 1;
    let b: i64 = 2;
    let queries = [
        TypedQuery {
            sql: "SELECT $1::bigint AS v",
            params: &[&a],
            bytes: 8,
            reply_bytes: 256,
        },
        TypedQuery {
            sql: "SELECT $1::bigint + 1 AS v",
            params: &[&b],
            bytes: 8,
            reply_bytes: 256,
        },
    ];
    let replies = postgresql_read_flight(&ro, &queries).unwrap();
    assert_eq!(replies.len(), 2);
    for (idx, reply) in replies.into_iter().enumerate() {
        assert_eq!(
            reply.unwrap_err(),
            BackendError::Stale,
            "statement {idx} must detect stale generation fence"
        );
    }
}

#[test]
fn readonly_flight_drop_mid_flight_quarantines_session_without_retrying() {
    let Some(source) = url() else { return };
    let (_schema, selection) = init_schema(&source, "rf_drop");
    let ro = PostgresHandles::open_read_only(&selection, BINDING, CURSOR).unwrap();

    // Discover the read-only session's backend pid, then terminate it mid-flight.
    let pid_rows = postgresql_read_flight(
        &ro,
        &[TypedQuery {
            sql: "SELECT pg_backend_pid()::bigint",
            params: &[],
            bytes: 0,
            reply_bytes: 256,
        }],
    )
    .unwrap();
    let pid: i64 = pid_rows[0].as_ref().unwrap()[0].get(0);

    let kill_url = source.clone();
    let killer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(80));
        let mut admin = postgres::Client::connect(&kill_url, postgres::NoTls).unwrap();
        let _ = admin.query("SELECT pg_terminate_backend($1::int4)", &[&(pid as i32)]);
    });

    let before = ro.diagnostics().unwrap();
    let queries = [
        TypedQuery {
            sql: "SELECT pg_sleep(0.5)::text",
            params: &[],
            bytes: 0,
            reply_bytes: 256,
        },
        TypedQuery {
            sql: "SELECT 42::bigint",
            params: &[],
            bytes: 0,
            reply_bytes: 256,
        },
    ];
    let outcome = postgresql_read_flight(&ro, &queries);
    killer.join().unwrap();
    let after = ro.diagnostics().unwrap();
    let delta = after.since(&before);
    assert_eq!(delta.reopens, 0, "read flight must never retry or reopen");
    assert_eq!(delta.connects, 0, "no hidden reconnect on drop");
    match outcome {
        Err(BackendError::Unknown) => {}
        Ok(replies) => {
            assert!(
                replies
                    .iter()
                    .any(|r| matches!(r, Err(BackendError::Unknown))),
                "dropped flight must report Unknown"
            );
        }
        Err(other) => panic!("expected Unknown on dropped connection, got {other:?}"),
    }

    // Session must now be quarantined and refuse subsequent calls with zero SQL sent.
    let before2 = ro.diagnostics().unwrap();
    let next = postgresql_read_flight(
        &ro,
        &[TypedQuery {
            sql: "SELECT 1::bigint",
            params: &[],
            bytes: 0,
            reply_bytes: 256,
        }],
    );
    let after2 = ro.diagnostics().unwrap();
    assert_eq!(
        next.unwrap_err(),
        BackendError::Unknown,
        "quarantined session refuses further calls"
    );
    assert_eq!(
        after2.since(&before2).statements,
        0,
        "quarantined session sends nothing"
    );
}

#[test]
fn readonly_flight_unsent_and_param_mismatch_fail_definitely_without_quarantine() {
    let Some(source) = url() else { return };
    let (_schema, selection) = init_schema(&source, "rf_unsent");
    let ro = PostgresHandles::open_read_only(&selection, BINDING, CURSOR).unwrap();

    // Wrong parameter count is refused before sending anything.
    let before = ro.diagnostics().unwrap();
    let err = postgresql_read_flight(
        &ro,
        &[TypedQuery {
            sql: "SELECT $1::bigint",
            params: &[],
            bytes: 0,
            reply_bytes: 256,
        }],
    )
    .unwrap_err();
    let after = ro.diagnostics().unwrap();
    assert_eq!(err, BackendError::Integrity);
    assert_eq!(after.since(&before).statements, 0);

    // Mid-flight encoding error leaves the failing and trailing statements unsent
    // without quarantining the session.
    let ok_val: i64 = 7;
    let bad = Unencodable;
    let queries = [
        TypedQuery {
            sql: "SELECT $1::bigint",
            params: &[&ok_val],
            bytes: 8,
            reply_bytes: 256,
        },
        TypedQuery {
            sql: "SELECT $1::bigint",
            params: &[&bad],
            bytes: 8,
            reply_bytes: 256,
        },
        TypedQuery {
            sql: "SELECT $1::bigint",
            params: &[&ok_val],
            bytes: 8,
            reply_bytes: 256,
        },
    ];
    let replies = postgresql_read_flight(&ro, &queries).unwrap();
    assert_eq!(replies.len(), 3);
    assert_eq!(replies[0].as_ref().unwrap()[0].get::<_, i64>(0), 7);
    assert_eq!(replies[1].as_ref().unwrap_err(), &BackendError::Integrity);
    assert_eq!(replies[2].as_ref().unwrap_err(), &BackendError::Integrity);

    // Session stays healthy after definite unsent refusal.
    let probe = postgresql_read_flight(
        &ro,
        &[TypedQuery {
            sql: "SELECT 99::bigint",
            params: &[],
            bytes: 0,
            reply_bytes: 256,
        }],
    )
    .unwrap();
    assert_eq!(probe[0].as_ref().unwrap()[0].get::<_, i64>(0), 99);
}

#[test]
fn new_single_statement_catalog_read_leaves_a_lost_reply_unknown() {
    use support::pg::fault_proxy::{Fault, FaultProxy};

    let Some(source) = url() else { return };
    let (schema, selection) = init_schema(&source, "rf_catalog_once");
    let rw = PostgresHandles::open_writable(&selection, BINDING, CURSOR).unwrap();
    let (stack, _, _) = support::pg::project(&rw.history, 1);
    drop(rw);

    let (proxy, through_proxy) = FaultProxy::start(&source);
    let reader = PostgresHandles::open_read_only(
        &PostgresSelection::new(&through_proxy, &schema.name),
        BINDING,
        CURSOR,
    )
    .unwrap();
    reader.storage.enable_reopen();
    reader.history.branches_from(stack, "", true, 10).unwrap();
    let before = reader.diagnostics().unwrap();
    proxy.arm(Some((1, Fault::Drop)));
    let answer = reader.history.branches_from(stack, "", true, 10);
    assert!(proxy.disarm().fired.is_some());
    assert!(answer.is_err(), "a lost reply cannot become success");
    let delta = reader.diagnostics().unwrap().since(&before);
    assert_eq!(delta.statements, 1);
    assert_eq!(delta.reopens, 0);
}

#[test]
fn branches_from_and_node_roots_run_without_transactions_and_in_one_warm_flight() {
    let Some(source) = url() else { return };
    let (_schema, selection) = init_schema(&source, "rf_catalog");
    let rw = PostgresHandles::open_writable(&selection, BINDING, CURSOR).unwrap();

    let (stack_id, work_branch, layer_id) = support::pg::project(&rw.history, 1);
    let root_layer = rw.history.layer(layer_id).unwrap().unwrap().root;
    let b2 = BranchId::from_authority([6; 16]);
    rw.history
        .fork(&ForkRequest {
            stack: stack_id,
            branch: b2,
            name: HistoryName::new("alpha").unwrap(),
            source: ForkSource::Layer(layer_id),
        })
        .unwrap();
    let c1_rec = support::pg::commit(&rw.history, work_branch, 9);
    let c1 = c1_rec.id;
    let root_commit = c1_rec.root;
    drop(rw);

    let ro = PostgresHandles::open_read_only(&selection, BINDING, CURSOR).unwrap();

    // Warm prepare + verify branches_from uses 0 transactions & 1 round trip warm.
    let first = ro.history.branches_from(stack_id, "", true, 10).unwrap();
    let names: Vec<_> = first.iter().map(|record| record.name.as_str()).collect();
    assert_eq!(names, ["alpha", "work"]);
    let before = ro.diagnostics().unwrap();
    let second = ro.history.branches_from(stack_id, "", true, 10).unwrap();
    let delta = ro.diagnostics().unwrap().since(&before);
    assert_eq!(second.len(), 2);
    assert_eq!(delta.transactions, 0, "branches_from uses no transaction");
    assert_eq!(delta.round_trips, 1, "branches_from is 1 round trip warm");

    // Exclusive resume & missing stack parity.
    let excl = ro
        .history
        .branches_from(stack_id, "alpha", false, 10)
        .unwrap();
    assert_eq!(excl.len(), 1);
    assert_eq!(excl[0].name.as_str(), "work");
    let missing = ro
        .history
        .branches_from(LayerStackId::from_authority([99; 16]), "", true, 10)
        .unwrap_err();
    assert!(matches!(
        missing,
        HistoryError::Missing(Missing::LayerStack)
    ));

    // node_roots with BOTH commits and layers: 1 round trip warm, 0 transactions.
    let nodes = [NodeId::Layer(layer_id), NodeId::Commit(c1)];
    let _ = ro.history.node_roots(&nodes).unwrap();
    let before = ro.diagnostics().unwrap();
    let roots = ro.history.node_roots(&nodes).unwrap();
    let delta = ro.diagnostics().unwrap().since(&before);
    assert_eq!(roots.get(&NodeId::Layer(layer_id)), Some(&root_layer));
    assert_eq!(roots.get(&NodeId::Commit(c1)), Some(&root_commit));
    assert_eq!(delta.transactions, 0, "node_roots uses no transaction");
    assert_eq!(
        delta.round_trips, 1,
        "commit_roots + layer_roots fly together in 1 round trip"
    );
    assert_eq!(delta.statements, 2);

    // Observational sessions accept ordinary single statements, not flights.
    let mut resolve = |host: &str, port: u16, _| {
        use std::net::ToSocketAddrs;
        Ok((host, port).to_socket_addrs()?.collect())
    };
    let diagnostic = PostgresHandles::open_diagnostic(
        &selection,
        BINDING,
        CURSOR,
        Some(std::time::Instant::now() + std::time::Duration::from_secs(10)),
        &mut resolve,
    )
    .unwrap();
    assert_eq!(diagnostic.history.node_roots(&nodes).unwrap(), roots);
}
