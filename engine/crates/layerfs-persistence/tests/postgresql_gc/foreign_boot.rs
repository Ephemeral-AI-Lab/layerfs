//! #1685: a compaction on a shared PostgreSQL Store must not judge another
//! host's in-progress Init dead. The defect was that the compaction's
//! owner-liveness check passed `shared_store = false`, so an Init intent whose
//! `owner_boot` named a different boot read as a dead owner and its working
//! rows were discarded while its process still ran. The fix passes `true`, so
//! a foreign boot stays conservatively live and the compaction refuses with
//! `BusyWorkingRows` instead.
//!
//! The foreign boot is a plain string: `owner_dead` decides it from the
//! recorded `owner_boot` token and this process's own boot, so one database
//! and one boot id are enough; no second host is needed. The Init working row
//! (`init_operation`) and its `gc_intent` are written directly, because the
//! defect is in how compaction reads a row another host left, not in how Init
//! writes it.
//!
//! Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use layerfs_history::records::{GcIntent, GcIntentKind, GcScopeKind};
use layerfs_history::HistoryCatalog;
use layerfs_persistence::{CompactRequest, PostgresHandles, PostgresSelection};
use layerfs_storage::StoragePolicy;

const CURSOR: [u8; 32] = [168; 32];

fn url() -> Option<String> {
    let url = std::env::var("LAYERFS_TEST_POSTGRES_URL").ok();
    if url.is_none() {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
    }
    url
}

struct Schema {
    url: String,
    selection: PostgresSelection,
    binding: Vec<u8>,
}

impl Schema {
    fn new(url: String, tag: &str) -> Self {
        let name = format!("lfs1685_{tag}_{}", std::process::id());
        let selection = PostgresSelection::new(&url, &name);
        let binding = format!("postgresql-1685-{tag}-{}", std::process::id()).into_bytes();
        let schema = Self {
            url,
            selection,
            binding,
        };
        schema.drop_schema();
        schema
    }
    fn create(&self) -> PostgresHandles {
        PostgresHandles::create(
            &self.selection,
            StoragePolicy::frozen_default(),
            &layerfs_history::HistoryCatalogConfig {
                binding_key: self.binding.clone(),
                cursor_key: CURSOR,
                incarnation: 7,
            },
        )
        .unwrap()
    }
    fn client(&self) -> postgres::Client {
        let mut client = postgres::Client::connect(&self.url, postgres::NoTls).unwrap();
        client
            .batch_execute(&format!("SET search_path TO {}", self.selection.schema))
            .unwrap();
        client
    }
    fn drop_schema(&self) {
        if let Ok(mut client) = postgres::Client::connect(&self.url, postgres::NoTls) {
            let _ = client.batch_execute(&format!(
                "DROP SCHEMA IF EXISTS {} CASCADE",
                self.selection.schema
            ));
        }
    }
}

impl Drop for Schema {
    fn drop(&mut self) {
        self.drop_schema();
    }
}

/// An `owner_runtime` token naming a pid above any kernel limit on this boot,
/// so a same-boot owner would be proven gone by the pid check alone and the
/// boot comparison is what decides.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn dead_runtime() -> String {
    let namespace: Option<u64> = {
        #[cfg(target_os = "linux")]
        {
            let target = std::fs::read_link("/proc/self/ns/pid").unwrap();
            let text = target.to_str().unwrap().to_owned();
            Some(
                text.strip_prefix("pid:[")
                    .and_then(|s| s.strip_suffix(']'))
                    .unwrap()
                    .parse()
                    .unwrap(),
            )
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    };
    match namespace {
        Some(ns) => format!("pid:{}@0@ns:{ns}", u32::MAX),
        None => format!("pid:{}@0", u32::MAX),
    }
}

/// A boot token naming a boot that is not this one.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn foreign_boot() -> String {
    let here = layerfs_os::process::boot().unwrap();
    format!("boot:{:032x}:test", here + 1)
}

/// A project Init on another host's boot, its working row left behind: one
/// `init_operation` row and one live `gc_intent` init row at project scope,
/// both naming a foreign boot and a pid that does not run here. Then a
/// compaction on this Store. The compaction must refuse with `BusyWorkingRows`
/// and keep the row, because a shared Store cannot prove another host's owner
/// dead (#1685).
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_foreign_boots_init_is_not_judged_dead_by_compaction() {
    let Some(url) = url() else { return };
    let schema = Schema::new(url, "foreign_boot");
    let handles = schema.create();

    // A project the Init intent is scoped to. The stack id is the scope_id of
    // a project-scoped intent (byte 49, 17 bytes), built the way admission
    // builds it, so the working row and the intent agree on the scope.
    let stack: [u8; 16] = [9; 16];
    let mut scope = vec![49u8];
    scope.extend_from_slice(&stack);

    // The Init working row: an `init_operation` this Store's compaction has no
    // active epoch for (it began on another host), so the compaction's own
    // epoch skip does not fire and the owner-liveness check decides it.
    // `init_operation.scope` is the acquisition's 32-byte source scope, not
    // the 17-byte project scope_id a `gc_intent` carries; the compaction
    // derives the project scope from `stack_id`, so this column only has to
    // satisfy its own length check.
    let operation_id: i64 = schema
        .client()
        .query_one(
            "INSERT INTO init_operation(owner_epoch, phase, source_device, source_inode, stack_id, scope) \
             VALUES(1, 1, $1, $2, $3, $4) RETURNING operation_id",
            &[
                &vec![0u8; 8],
                &vec![0u8; 8],
                &stack.to_vec(),
                &vec![7u8; 32],
            ],
        )
        .unwrap()
        .get(0);

    // The Init intent: live, at project scope, owned by a foreign boot and a
    // pid that does not run here. `gc_register` builds the scope_id and writes
    // the row through the public API.
    let intent = GcIntent::operation(
        [168; 16],
        GcIntentKind::Init,
        GcScopeKind::Project,
        scope.clone(),
    )
    .in_project(stack.as_slice())
    .owned(Some(&dead_runtime()), Some(&foreign_boot()));
    handles.history.gc_register(&intent).unwrap();

    // A compaction on this Store. On the fix the foreign boot stays live, so
    // the working row refuses the compaction. On the defect (`false`) the
    // foreign boot reads as dead, the row is adopted, and the compaction does
    // not refuse on it.
    let error = handles
        .compact(&CompactRequest {
            op_id: [200; 16],
            ..CompactRequest::default()
        })
        .expect_err("a foreign boot's Init is live on a shared Store");
    assert!(
        matches!(
            error,
            layerfs_history::error::HistoryError::BusyWorkingRows(_)
        ),
        "the foreign boot's Init holds the compaction: {error:?}"
    );

    // The row survives: the compaction did not adopt it.
    let kept: i64 = schema
        .client()
        .query_one(
            "SELECT count(*) FROM init_operation WHERE operation_id = $1",
            &[&operation_id],
        )
        .unwrap()
        .get(0);
    assert_eq!(kept, 1, "the foreign boot's Init working row is kept");
    let intent_kept: i64 = schema
        .client()
        .query_one(
            "SELECT count(*) FROM gc_intent WHERE op_id = $1 AND state <> 'done'",
            &[&vec![168u8; 16]],
        )
        .unwrap()
        .get(0);
    assert_eq!(intent_kept, 1, "the matching Init intent stays live");
}
