//! Independent #768 verification helpers (not the author's harness): fault
//! injection by server-side triggers, raw row counts, and amcheck, all on a
//! [`TestStore`](super::adversary::TestStore)'s private PostgreSQL schema.
//!
//! A trigger installed here fires once (a sequence, which a rollback does
//! not undo, gates it) and only inside a fused Commit's transaction. That
//! transaction sets the transaction-local `layerfs.attempt` token, so every
//! other write (the separate path, a fallback, a later Commit) passes; a
//! Save's reservation sets one too and is told apart by the counters of
//! `store_policy`, which it raises and a fused Commit never does.
use super::adversary::TestStore;

/// A table a fused Commit writes, the event a trigger watches there, and the
/// fused step that writes it (`backend/postgresql/history/fused.rs`).
#[derive(Clone, Copy, Debug)]
pub struct Target {
    pub table: &'static str,
    pub event: &'static str,
    pub step: Step,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Step {
    Packs,
    Rows,
    Hints,
    Commit,
    Lineage,
    Advance,
}

/// Every table the fused message writes, in message order.
pub const TARGETS: &[Target] = &[
    Target {
        table: "pack",
        event: "INSERT",
        step: Step::Packs,
    },
    Target {
        table: "object_location",
        event: "INSERT",
        step: Step::Rows,
    },
    Target {
        table: "inode_value_block",
        event: "INSERT",
        step: Step::Rows,
    },
    Target {
        table: "content_signature",
        event: "INSERT",
        step: Step::Rows,
    },
    Target {
        table: "store_totals",
        event: "UPDATE",
        step: Step::Rows,
    },
    Target {
        table: "store_policy",
        event: "UPDATE",
        step: Step::Rows,
    },
    Target {
        table: "binding_hint_block",
        event: "INSERT",
        step: Step::Hints,
    },
    Target {
        table: "history_meta",
        event: "UPDATE",
        step: Step::Commit,
    },
    Target {
        table: "\"commit\"",
        event: "INSERT",
        step: Step::Commit,
    },
    Target {
        table: "commit_lineage",
        event: "INSERT",
        step: Step::Lineage,
    },
    Target {
        table: "branch",
        event: "UPDATE",
        step: Step::Advance,
    },
];

fn schema(store: &TestStore) -> String {
    store
        .postgres
        .as_ref()
        .expect("a PostgreSQL Store")
        .1
        .clone()
}

/// Installs the one-shot trigger on `target`, raising SQLSTATE `code` the
/// first time a fused transaction touches a row there.
pub fn arm(store: &TestStore, target: Target, code: &str) {
    let s = schema(store);
    let mut admin = store.observe();
    admin
        .batch_execute(&format!(
            "CREATE SEQUENCE IF NOT EXISTS {s}.v768_fire; \
             ALTER SEQUENCE {s}.v768_fire RESTART; \
             CREATE OR REPLACE FUNCTION {s}.v768_fail() RETURNS trigger LANGUAGE plpgsql AS $f$ \
             BEGIN \
               IF coalesce(current_setting('layerfs.attempt', true), '') <> '' \
                  AND (TG_TABLE_NAME <> 'store_policy' \
                    OR (to_jsonb(NEW)->>'next_ordinal')::bigint <= (to_jsonb(OLD)->>'next_ordinal')::bigint \
                     AND (to_jsonb(NEW)->>'next_pack_id')::bigint <= (to_jsonb(OLD)->>'next_pack_id')::bigint) \
                  AND nextval('{s}.v768_fire') = 1 THEN \
                 RAISE EXCEPTION 'v768 injected abort on %', TG_TABLE_NAME USING ERRCODE = TG_ARGV[0]; \
               END IF; \
               IF TG_OP = 'DELETE' THEN RETURN OLD; END IF; \
               RETURN NEW; \
             END $f$; \
             DROP TRIGGER IF EXISTS v768_t ON {s}.{table}; \
             CREATE TRIGGER v768_t BEFORE {event} ON {s}.{table} FOR EACH ROW \
               EXECUTE FUNCTION {s}.v768_fail('{code}');",
            table = target.table,
            event = target.event,
        ))
        .unwrap();
}

/// Whether the armed trigger fired since it was armed.
pub fn fired(store: &TestStore) -> bool {
    let s = schema(store);
    store
        .observe()
        .query_one(&format!("SELECT is_called FROM {s}.v768_fire"), &[])
        .unwrap()
        .get(0)
}

/// Removes the trigger, its function and its sequence.
pub fn disarm(store: &TestStore, target: Target) {
    let s = schema(store);
    store
        .observe()
        .batch_execute(&format!(
            "DROP TRIGGER IF EXISTS v768_t ON {s}.{table}; \
             DROP FUNCTION IF EXISTS {s}.v768_fail(); \
             DROP SEQUENCE IF EXISTS {s}.v768_fire;",
            table = target.table
        ))
        .unwrap();
}

/// Everything a Commit could have written, read with admin SQL. The serial
/// sequence (#389) is left out: `nextval` is not transactional, so a refused
/// Commit may take a value, and serials may have gaps.
pub fn written(store: &TestStore) -> String {
    store
        .observe()
        .query_one(
            "SELECT (SELECT count(*) FROM \"commit\")::text || '/' || \
             (SELECT count(*) FROM commit_lineage)::text || '/' || \
             (SELECT count(*) FROM object_location)::text || '/' || \
             (SELECT count(*) FROM pack)::text || '/' || \
             (SELECT count(*) FROM inode_value_block)::text || '/' || \
             (SELECT count(*) FROM content_signature)::text || '/' || \
             (SELECT count(*) FROM binding_hint_block)::text || '/' || \
             (SELECT coalesce(sum(canonical),0)::bigint::text || ':' || coalesce(sum(stored),0)::bigint::text || ':' || coalesce(sum(metadata),0)::bigint::text \
              FROM store_totals) || '/' || \
             (SELECT string_agg(encode(branch_id, 'hex') || '=' || \
                coalesce(encode(head_commit_id, 'hex'), '-'), ',' ORDER BY branch_id) FROM branch)",
            &[],
        )
        .unwrap()
        .get(0)
}

/// amcheck over every B-tree index of the Store's schema (`bt_index_check`
/// with heap verification) and `verify_heapam` over every table: each
/// failure as text. Needs the `amcheck` extension in the test database.
pub fn amcheck(store: &TestStore) -> Vec<String> {
    let s = schema(store);
    let mut admin = store.admin();
    // Concurrent `CREATE EXTENSION IF NOT EXISTS` on a server without it
    // races (one fails 23505 on `pg_extension_name_index`): tests and
    // binaries take one transaction-scoped advisory lock first (the two-key
    // form, apart from the Store's one-key locks).
    admin
        .batch_execute(
            "BEGIN; SELECT pg_advisory_xact_lock(768, 1); \
             CREATE EXTENSION IF NOT EXISTS amcheck WITH SCHEMA public; COMMIT",
        )
        .unwrap();
    let mut failures = Vec::new();
    let indexes = admin
        .query(
            "SELECT c.oid::bigint, c.relname::text FROM pg_index i \
             JOIN pg_class c ON c.oid = i.indexrelid \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             JOIN pg_am a ON a.oid = c.relam \
             WHERE n.nspname = $1 AND a.amname = 'btree'",
            &[&s],
        )
        .unwrap();
    for row in &indexes {
        let (oid, name): (i64, String) = (row.get(0), row.get(1));
        if let Err(error) =
            admin.batch_execute(&format!("SELECT public.bt_index_check({oid}::oid, true)"))
        {
            failures.push(format!("index {name}: {error}"));
        }
    }
    // Check every heap in the same statement, keeping each table's count.
    let tables = admin
        .query(
            "SELECT c.relname::text, (SELECT count(*) FROM public.verify_heapam(c.oid)) \
             FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = $1 AND c.relkind = 'r'",
            &[&s],
        )
        .unwrap();
    for row in &tables {
        let (name, corrupt): (String, i64) = (row.get(0), row.get(1));
        if corrupt != 0 {
            failures.push(format!("heap {name}: {corrupt} corruption rows"));
        }
    }
    failures
}

/// Object ids referenced by the Store's locators more than once, and pack
/// ids or inode-value ordinal ranges used twice (duplicated allocation).
pub fn duplicate_allocations(store: &TestStore) -> Vec<String> {
    let mut admin = store.observe();
    let mut out = Vec::new();
    let checks = [
        (
            "duplicate object locators",
            "SELECT count(*) FROM (SELECT object_id FROM object_location \
             GROUP BY object_id HAVING count(*) > 1) d",
        ),
        (
            "overlapping inode value blocks",
            "SELECT count(*) FROM inode_value_block a JOIN inode_value_block b \
             ON a.first_ordinal < b.first_ordinal AND b.first_ordinal <= a.last_ordinal",
        ),
        (
            "locators into a missing pack",
            "SELECT count(*) FROM object_location o WHERE NOT EXISTS \
             (SELECT 1 FROM pack p WHERE p.pack_id = o.pack_id)",
        ),
        (
            "inode values past the allocator",
            "SELECT count(*) FROM inode_value_block, store_policy p \
             WHERE p.id = 1 AND last_ordinal >= p.next_ordinal",
        ),
        (
            "packs past the allocator",
            "SELECT count(*) FROM pack, store_policy p WHERE p.id = 1 AND pack_id >= p.next_pack_id",
        ),
    ];
    // Read all five allocator invariants at the same snapshot.
    let columns = checks
        .iter()
        .map(|(_, sql)| format!("({sql})"))
        .collect::<Vec<_>>()
        .join(", ");
    let counts = admin.query_one(&format!("SELECT {columns}"), &[]).unwrap();
    for (index, (what, _)) in checks.into_iter().enumerate() {
        let n: i64 = counts.get(index);
        if n != 0 {
            out.push(format!("{what}: {n}"));
        }
    }
    out
}

/// Sweeps one test process runs at once. Each sweep opens and drops many
/// short connections (a proxied run is two sockets each way); ten at once
/// exhausted macOS's ephemeral ports (about 16k, each closed socket held
/// about 30 s in TIME_WAIT) and later dials failed `Refused { status:
/// "Closed" }`. The independent verification ran at most three or four.
pub const SWEEPS: usize = 3;

/// A slot among [`SWEEPS`], held for the returned guard's lifetime. The
/// wait is bounded: a slot not free within 100 s panics, so a binary that
/// queues more sweeps than fit the 120 s test ceiling fails as a hang
/// instead of waiting on.
pub fn sweep_slot() -> SweepSlot {
    use std::time::{Duration, Instant};
    let (lock, freed) = &SLOTS;
    let deadline = Instant::now() + Duration::from_secs(100);
    let mut busy = lock.lock().unwrap_or_else(|e| e.into_inner());
    while *busy >= SWEEPS {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "no sweep slot within 100 s");
        busy = freed
            .wait_timeout(busy, left)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
    *busy += 1;
    SweepSlot
}

static SLOTS: (std::sync::Mutex<usize>, std::sync::Condvar) =
    (std::sync::Mutex::new(0), std::sync::Condvar::new());

/// Releases its [`sweep_slot`] when dropped, also when the sweep panics.
pub struct SweepSlot;

impl Drop for SweepSlot {
    fn drop(&mut self) {
        let (lock, freed) = &SLOTS;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        freed.notify_one();
    }
}
