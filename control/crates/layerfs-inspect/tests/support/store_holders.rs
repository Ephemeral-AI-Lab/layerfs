//! Fixtures of the Store and project probes' tests (layerfs-project#227
//! §8.1): a home, a sqlite Store on `native` with project `app` (made by
//! the product's own create and add), Sandbox and machine records, the
//! mount holder a daemon's mount registers, the real `sandbox remove`, and
//! one probe of a node. A Store on a filesystem that cannot carry it
//! (`Unsupported`) makes the caller print `NOT_RUN` and return.
#![allow(dead_code)]
use layerfs_history::{GcIntent, GcIntentKind, GcScopeKind, PlaceAuthority};
use layerfs_home::disk::{self, paths, write_record};
use layerfs_inspect::doctor::probe::{Options, Probe};
use layerfs_inspect::doctor::verdict::Verdict;
use layerfs_inspect::node::kind::{Id, Kind};
use layerfs_inspect::node::Node;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store::admin::open::args::OpenArgs;
use layerfs_store::admin::open::service::with_service;
use layerfs_store::admin::record::store::StoreRecord;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// The project every fixture Store holds.
pub const PROJECT: &str = "app";
/// Its Branch the holders hold.
pub const BRANCH: &str = "main";

pub fn t(text: &str) -> SdkValue {
    SdkValue::text(text)
}

/// A new home, removed when dropped.
pub struct Home {
    pub root: PathBuf,
}

impl Home {
    pub fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "lfs-probe-store-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        disk::private_dir(&root).unwrap();
        disk::ensure(&root).unwrap();
        Self { root }
    }

    /// This home's id, as its place values name it.
    pub fn id(&self) -> String {
        disk::opened(&self.root).unwrap().id
    }

    /// An ordered place value of this home, `n` its time.
    pub fn generation(&self, n: u64) -> String {
        format!("p1:{}.sandbox:{n:016}:aa", self.id())
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        layerfs_store::admin::open::close::close_idle(Duration::ZERO);
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Sqlite Store `store` on `native` with project [`PROJECT`]; false (with
/// `NOT_RUN`) where the filesystem cannot carry a Store.
pub fn native_store(home: &Path, store: &str) -> bool {
    use layerfs_store::data::project::init::sqlite::{add_project, ProjectAdd};
    match layerfs_store::backend::sqlite::create::create(home, store, None) {
        Ok(_) => {}
        Err(refusal) if refusal.code == "Unsupported" => {
            eprintln!("NOT_RUN: unsupported Store filesystem: {refusal:?}");
            return false;
        }
        Err(refusal) => panic!("store create: {refusal:?}"),
    }
    let source = home.join(format!("source-{store}"));
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("a.txt"), b"hello\n").unwrap();
    add_project(&ProjectAdd {
        home: home.to_path_buf(),
        store: layerfs_home::names::StoreName::parse(store).unwrap(),
        name: PROJECT.to_owned(),
        source,
        timeout_ms: Some(60_000),
        store_record: None,
    })
    .unwrap();
    layerfs_store::admin::open::close::close_idle(Duration::ZERO);
    true
}

/// Machine `name`'s record: a Lima VM in `state`.
pub fn machine(home: &Path, name: &str, state: &str) {
    write_record(
        &paths::machine_record(home, name),
        &SdkValue::map([
            ("name", t(name)),
            ("platform", t("lima")),
            ("vm_name", t(&format!("layerfs-00000000-{name}"))),
            ("state", t(state)),
        ]),
    )
    .unwrap();
}

/// Sandbox `name`'s record on `machine` with `generation` (`_stopped` is
/// no longer recorded: one root, one build keeps no stopped Sandbox).
pub fn sandbox(home: &Path, name: &str, machine: &str, generation: &str, _stopped: bool) {
    write_record(
        &paths::sandbox_record(home, name),
        &SdkValue::map([
            ("layout", SdkValue::Int(5)),
            ("name", t(name)),
            ("id", t(name)),
            ("machine", t(machine)),
            ("generation", t(generation)),
            ("platform", t("lima")),
            ("runtime", t("namespaces")),
            ("backend", t("namespaces")),
        ]),
    )
    .unwrap();
}

/// Store `store`'s record and its call arguments.
pub fn opened(home: &Path, store: &str) -> (StoreRecord, OpenArgs) {
    let record = StoreRecord::read(home, store).unwrap().unwrap();
    let open = OpenArgs::of_record(home, store, &record).unwrap();
    (record, open)
}

/// Registers mount holder `op` on [`PROJECT`]'s [`BRANCH`], placed as a
/// daemon's mount places it: Workspace `op`, Sandbox `sandbox` on
/// `machine`, the Sandbox's `generation`; no owner tokens, so only its
/// place decides its liveness.
pub fn hold(home: &Path, store: &str, op: u8, (sandbox, machine): (&str, &str), generation: &str) {
    hold_owned(home, store, op, (sandbox, machine), generation, None);
}

pub fn hold_owned(
    home: &Path,
    store: &str,
    op: u8,
    (sandbox, machine): (&str, &str),
    generation: &str,
    owner: Option<(&str, &str)>,
) {
    let (_, open) = opened(home, store);
    let branch = layerfs_store::data::branch::branch_named(&open, PROJECT, BRANCH).unwrap();
    with_service(&open, |service| {
        let stack = layerfs_store_service::lookup::project(&service.store, PROJECT)?.id;
        let intent = GcIntent::shared(
            [op; 16],
            GcIntentKind::Mount,
            GcScopeKind::Branch,
            branch.as_slice().to_vec(),
        )
        .in_project(stack.as_slice().to_vec())
        .named(Some(PROJECT), Some(BRANCH))
        .placed(Some([op; 32]), Some(sandbox), Some(machine))
        .authorized(PlaceAuthority {
            machine_incarnation: None,
            sandbox_generation: Some(generation.to_owned()),
        });
        let intent = match owner {
            Some((runtime, boot)) => intent.owned(Some(runtime), Some(boot)),
            None => intent,
        };
        let history = service.store.history();
        history.gc_register(&intent).map_err(|e| failed(&e))?;
        Ok(())
    })
    .unwrap();
    layerfs_store::admin::open::close::close_idle(Duration::ZERO);
}

fn failed(error: &dyn std::fmt::Debug) -> SdkRefusal {
    SdkRefusal {
        code: "Failed".to_owned(),
        message: format!("{error:?}"),
        detail: SdkValue::Null,
    }
}

/// The hex an op of `[op; 16]` is shown as.
pub fn op_hex(op: u8) -> String {
    format!("{op:02x}").repeat(16)
}

/// Sandbox `name` closed as a `machine start` or `machine stop` closes the
/// Sandboxes on its stopped machine (one root, one build, 2026-12-09): by
/// its records, the home's retired tombstone written; its `left`.
pub fn remove_sandbox(home: &Path, name: &str) -> Vec<String> {
    use layerfs_machine::{MachineUsers, Reach};
    let record = layerfs_sandbox::record::SandboxRecord::read(home, name)
        .unwrap()
        .unwrap_or_else(|| panic!("no Sandbox {name}"));
    let mut sink = |_| {};
    let mut events = layerfs_home::reply::events::Events::new(&mut sink);
    let close = layerfs_sandbox::users::MACHINE.related().close_on;
    let closed = close(home, record.machine(), Reach::Ended, &mut events)
        .unwrap_or_else(|refusal| panic!("machine close: {refusal:?}"));
    assert!(
        closed.closed.iter().any(|closed| closed == name),
        "{closed:?}"
    );
    closed.left
}

/// A close here has no mounted Workspace to drain.
struct NoDrain;

impl layerfs_sandbox::lifecycle::serve::WorkspaceDrain for NoDrain {
    fn drain(
        &self,
        _: &layerfs_sandbox::route::machine::Host,
        _: &str,
        _: &layerfs_store::data::project::record::discovery::Guard,
    ) {
    }
}

fn local(
    host: layerfs_sandbox::route::machine::Host,
    call: layerfs_sandbox::route::machine::Call,
) -> layerfs_home::reply::outcome::Outcome {
    layerfs_sandbox::route::machine::dispatch::call(host, call, &NoDrain)
}

/// One probe of node `kind` `name`, with its kind's budget.
pub fn probe(home: &Path, kind: Kind, name: &str) -> Verdict {
    let node = Node::new(Id::new(kind, name));
    let options = Options::default();
    let probe = Probe {
        home,
        node: &node,
        options: &options,
        deadline: Instant::now() + layerfs_inspect::doctor::probe::budget(kind),
    };
    let verdict = layerfs_inspect::doctor::probe::probe(&probe);
    layerfs_store::admin::open::close::close_idle(Duration::ZERO);
    verdict
}

/// A text field of a verdict's evidence.
pub fn evidence<'a>(verdict: &'a Verdict, key: &str) -> Option<&'a SdkValue> {
    verdict.evidence.get(key)
}

/// The `holders` of a `store.mount_holders` verdict's evidence.
pub fn holders(verdict: &Verdict) -> Vec<SdkValue> {
    match verdict.evidence.get("holders") {
        Some(SdkValue::List(rows)) => rows.clone(),
        _ => Vec::new(),
    }
}

/// Runs remedy step `step` as an SDK runs `store.repair_mount_holders`
/// (the call's `run`: its arguments into one repair request); its answer.
pub fn run_step(home: &Path, step: &layerfs_inspect::doctor::remedy::Step) -> SdkValue {
    try_step(home, step).unwrap_or_else(|refusal| panic!("{step:?}: {refusal:?}"))
}

pub fn try_step(
    home: &Path,
    step: &layerfs_inspect::doctor::remedy::Step,
) -> Result<SdkValue, SdkRefusal> {
    use layerfs_store::admin::with_users::{repair, RepairRequest};
    assert_eq!(step.call, "store.repair_mount_holders", "{step:?}");
    let text = |name: &str| step.args.get_text(name).map(str::to_owned);
    let request = RepairRequest {
        project: text("project").unwrap_or_default(),
        branch: text("branch").unwrap_or_default(),
        action: text("action").unwrap_or_default(),
        op: text("op"),
        expect_dead: step.args.get_bool("expect_dead"),
        ..RepairRequest::default()
    };
    let answer = repair(home, &request);
    layerfs_store::admin::open::close::close_idle(Duration::ZERO);
    answer
}
