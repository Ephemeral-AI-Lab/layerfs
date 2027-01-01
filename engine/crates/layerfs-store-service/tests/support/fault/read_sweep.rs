//! The fault sweep the `sdk_read_fault_rh_*` binaries run (#818 lane RH):
//! one SDK read call on PostgreSQL through [`FaultProxy`], first clean (to
//! count the `K` server messages it causes), then once per message `N` that
//! `fault_proxy::steps` picks of them, with one fault injected at `N`; every
//! faulted run is checked to send the clean run's messages up to `N`. The
//! call is `file.stat` of a visible
//! path on Branch `work` of a project that holds a `project.hide_path`
//! marker, on a newly opened Store service (cold: the control reader
//! connects and prepares inside the window), so the window holds every
//! message R1 changed: the Branch-by-name read and the marker read, each one
//! fenced statement now, with their prepares. Since R5 the read's context
//! is one statement: the sweep runs the call twice over, naming the Branch
//! (`read_context_named`) and then the Branch's head Commit by its full
//! identity (`read_context_node`).
//!
//! [`sweep_blame`] runs the same sweep over a cold `file.blame` of a file
//! that 18 Commits changed (#818 H4): its walk reads the Commits' rows and
//! serials in two `lineage_chain_window` statements (16, then the rest),
//! each one fenced statement, with its prepare.
//!
//! After each run:
//!
//! * the armed call answered exactly the clean answer, or a refusal whose
//!   code says the read failed (`Unknown` or `Failed`): a lost reply never
//!   reads as an absent Branch, path or marker, nor as another answer;
//! * the same service answers the call again exactly (a quarantined control
//!   reader reopens on its next read, once);
//! * a fresh service, not through the proxy, answers it exactly.
//!
//! At the end no backend of the Store is left idle in a transaction.
use super::adversary::{self, Service, TestStore};
use super::fault_proxy::{assert_reached, steps, Fault, FaultProxy, Take};
use layerfs_persistence::StoreSelection;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};

const SEED: &[(&str, &[u8])] = &[
    ("/seed", b"seed\n"),
    ("/dir/inner", b"inner\n"),
    ("/dir/gone", b"gone\n"),
];
const BRANCH: &str = "work";
const PATH: &str = "/dir/inner";

/// The read's snapshot argument: `branch` or `commit`, and its value.
type Named<'a> = (&'static str, &'a str);

fn stat(service: &Service, (argument, value): Named<'_>) -> Result<SdkValue, SdkRefusal> {
    service.call(
        "file.stat",
        vec![
            (argument, SdkValue::text(value)),
            ("path", SdkValue::text(PATH)),
        ],
    )
}

fn outcome(result: &Result<SdkValue, SdkRefusal>) -> String {
    match result {
        Ok(_) => "ok".to_owned(),
        Err(refusal) => format!("refused {}", refusal.code),
    }
}

/// The sweep: `fault` at every step of the cold `file.stat`.
pub fn sweep(tag: &str, fault: Fault, take: Take) {
    let Some(store) = TestStore::postgres(tag, SEED) else {
        return;
    };
    store.fork(BRANCH);
    // The marker (not swept): on a direct service.
    let direct = store.open();
    let removed = direct
        .call(
            "project.hide_path",
            vec![("path", SdkValue::text("/dir/gone"))],
        )
        .unwrap();
    assert_eq!(removed.get_text("kind"), Some("Removed"));
    let expected = stat(&direct, ("branch", BRANCH)).expect("the direct answer");
    let head = expected
        .get("at")
        .and_then(|at| at.get_text("id"))
        .expect("the head Commit's id")
        .to_owned();
    let by_id = stat(&direct, ("commit", &head)).expect("the direct answer by id");
    direct.stop();

    let (url, _) = store.postgres.clone().unwrap();
    let (proxy, proxied) = FaultProxy::start(&url);
    let selection = store.selection_via(&proxied);
    for (shape, named, expected) in [
        ("named", ("branch", BRANCH), expected),
        ("node", ("commit", head.as_str()), by_id),
    ] {
        let tag = format!("{tag}_{shape}");
        let call = |service: &Service| stat(service, named);
        let faults = (fault, take);
        sweep_one(&tag, faults, &store, &proxy, &selection, &call, expected);
    }
    let _ = adversary::tmp;
}

/// Commits that change the blamed file: more than one window's worth.
const VERSIONS: usize = 18;

fn blame(service: &Service) -> Result<SdkValue, SdkRefusal> {
    service.call(
        "file.blame",
        vec![
            ("branch", SdkValue::text(BRANCH)),
            ("path", SdkValue::text("/dir/blamed.txt")),
        ],
    )
}

/// The sweep over a cold `file.blame` whose walk reads windows (#818 H4).
pub fn sweep_blame(tag: &str, fault: Fault, take: Take) {
    let Some(store) = TestStore::postgres(tag, SEED) else {
        return;
    };
    store.fork(BRANCH);
    // The history (not swept): on a direct service, one line a Commit.
    let direct = store.open();
    let mut text = String::new();
    for n in 0..VERSIONS {
        text.push_str(&format!("v{n}\n"));
        direct
            .call(
                "file.write",
                vec![
                    ("branch", SdkValue::text(BRANCH)),
                    ("path", SdkValue::text("/dir/blamed.txt")),
                    ("bytes", SdkValue::Bytes(text.clone().into_bytes())),
                ],
            )
            .expect("a Commit");
    }
    let expected = blame(&direct).expect("the direct answer");
    direct.stop();

    let (url, _) = store.postgres.clone().unwrap();
    let (proxy, proxied) = FaultProxy::start(&url);
    let selection = store.selection_via(&proxied);
    let faults = (fault, take);
    sweep_one(tag, faults, &store, &proxy, &selection, &blame, expected);
    let _ = adversary::tmp;
}

/// One call shape's sweep: the clean run, then `fault` at the steps that `take`
/// takes.
fn sweep_one(
    tag: &str,
    (fault, take): (Fault, Take),
    store: &TestStore,
    proxy: &FaultProxy,
    selection: &StoreSelection,
    call: &dyn Fn(&Service) -> Result<SdkValue, SdkRefusal>,
    expected: SdkValue,
) {
    // The clean run: the flight's message count.
    let service = Service::open(store, selection.clone());
    proxy.arm(None);
    let clean = call(&service);
    let flight = proxy.disarm();
    assert_eq!(clean.as_ref().ok(), Some(&expected), "the clean answer");
    service.stop();
    let k = flight.seen;
    let kinds: String = flight.log.iter().map(|(_, kind)| *kind).collect();
    println!(
        "READ_FAULT_FLIGHT {{\"tag\":\"{tag}\",\"fault\":\"{fault:?}\",\"K\":{k},\"kinds\":\"{kinds}\"}}"
    );
    assert!(k > 0, "the call sends something");

    let mut states = std::collections::BTreeMap::<String, Vec<u64>>::new();
    for n in take.of(tag, steps(&flight.log, fault)) {
        let name = format!("n{n}");
        let service = Service::open(store, selection.clone());
        proxy.arm(Some((n, fault)));
        let armed = call(&service);
        let window = proxy.disarm();
        assert!(window.fired.is_some(), "{name}: the fault fired");
        assert_reached(&flight.log, &window.log, n, &name);
        match &armed {
            Ok(answer) => assert_eq!(answer, &expected, "{name}: an answer is the clean one"),
            Err(refusal) => assert!(
                matches!(refusal.code.as_str(), "Unknown" | "Failed"),
                "{name}: a lost reply refuses as a failed read, not {}: {}",
                refusal.code,
                refusal.message
            ),
        }
        let again = call(&service);
        assert_eq!(
            again.as_ref().ok(),
            Some(&expected),
            "{name}: the same service answers again: {}",
            outcome(&again)
        );
        service.abandon();
        states.entry(outcome(&armed)).or_default().push(n);
    }
    let fresh = store.open();
    assert_eq!(call(&fresh).ok(), Some(expected), "a fresh service answers");
    fresh.stop();
    println!("READ_FAULT_STATES {{\"tag\":\"{tag}\",\"K\":{k},\"states\":{states:?}}}");
    assert!(
        store.no_open_transaction(),
        "no backend left in a transaction"
    );
}

/// layerfs-project#283: the reader's backend ends while it is idle, and its
/// end (the server's `57P01` and the closed socket) reaches the client
/// only after the next read was sent, as when a read follows its last
/// reply closely. The read finds the connection alive, sends its statement
/// to the ended backend and is refused; the same call then reads it again
/// on a new connection and answers exactly.
pub fn ended_while_idle(tag: &str) {
    let Some(store) = TestStore::postgres(tag, SEED) else {
        return;
    };
    store.fork(BRANCH);
    let direct = store.open();
    let expected = stat(&direct, ("branch", BRANCH)).expect("the direct answer");
    direct.stop();
    let (url, _) = store.postgres.clone().unwrap();
    let (proxy, proxied) = FaultProxy::start(&url);
    let service = Service::open(&store, store.selection_via(&proxied));
    let read = |service: &Service| stat(service, ("branch", BRANCH));
    proxy.arm(None);
    assert_eq!(
        read(&service).ok(),
        Some(expected.clone()),
        "the clean answer"
    );
    let window = proxy.disarm();
    let readers: std::collections::BTreeSet<usize> = window
        .log
        .iter()
        .map(|(connection, _)| *connection)
        .collect();
    assert_eq!(readers.len(), 1, "one reader answers the read: {readers:?}");
    let reader = *readers.first().unwrap();
    let pid = proxy.pids()[reader].expect("the reader's backend");
    // The backend's end is held: its `57P01` is the window's first message.
    proxy.arm(Some((0, Fault::Pause)));
    let ended: bool = store
        .admin()
        .query_one("SELECT pg_terminate_backend($1, 10000)", &[&pid])
        .unwrap()
        .get(0);
    assert!(ended, "the reader's backend {pid} ended");
    assert!(
        proxy.wait_fired(std::time::Duration::from_secs(10)),
        "its end is held"
    );
    let answer = std::thread::scope(|scope| {
        let reading = scope.spawn(|| read(&service));
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(
            !reading.is_finished(),
            "the read was sent to the ended backend and waits for its answer"
        );
        proxy.release();
        reading.join().unwrap()
    });
    let window = proxy.disarm();
    let fired = window.fired.expect("held");
    assert_eq!(fired.connection, reader, "the reader's end was held");
    assert!(
        fired.delivered.first().is_some_and(|kind| kind == "E57P01"),
        "the read met the backend's end: {:?}",
        fired.delivered
    );
    assert_eq!(
        answer.as_ref().ok(),
        Some(&expected),
        "the same call reads again on a new connection: {}",
        outcome(&answer)
    );
    service.stop();
}
