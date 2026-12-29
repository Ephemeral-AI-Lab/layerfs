//! #810 F5: the fault sweep of a Commit whose Workspace reader opens base
//! files in one window (`commit_fault_base_files_*` binaries). One Workspace
//! Commit on PostgreSQL through [`FaultProxy`], first clean (to count its `K`
//! server messages), then once per selected message `N` with one fault at
//! `N`. Each run has its own Branch forked from the project's initial Layer
//! and its own Store service dialing through the proxy, so every run sends
//! the same flight: a warm-up Commit of `/warm`, then the armed Commit,
//! which edits `EDITED` base files in place and changes only the mode of
//! `KEPT` others, then one follow-up Commit with no new change. The armed
//! Commit's Workspace reader sends one message: the batched prefetch of the
//! edited files' content roots (one `ranges` read). Their lengths are one
//! batched demand too, answered from the locators the changes' own stats
//! read, so it sends nothing; the kept files are not read at all.
//!
//! After each run, from fresh sessions that do not go through the proxy
//! (`adversary::check_attempt`): the Branch is exactly at its old head or
//! exactly one Commit past it whose tree is the seed plus the edits; a
//! Commit answered `Committed` is that head; a definite refusal left the old
//! head (unless the follow-up published the change); after an unknown
//! outcome the follow-up is refused. With [`Lengths::Elsewhere`] the Store's
//! control reader stated the files first, so the armed Commit's reader also
//! sends its batched length demand. With [`Lengths::Replaced`]
//! the edited files, `CHUNKED` larger ones among them, are unlinked and
//! written again (#414), one of them with the bytes it had, so the reader
//! resolves the versions they replace: their roots, and the larger ones'
//! mapping pages, which an earlier Commit of another service stored apart
//! from the pages the Workspace read. At the end: the flight is the same as
//! the clean one, every position fired, the Store's audit reports nothing,
//! no backend is left idle in a transaction, no object is located twice, and
//! a new Commit through a direct service still publishes.
use super::adversary::{
    self, commit, random_bytes, seed_tree, verdict, wait_until, write, Node, Service, TestStore,
    Tree, Verdict,
};
use super::fault_proxy::{Fault, FaultProxy, Window};
use layerfs_content::object::inode_leaf::InodeKind;
use layerfs_history::ForkSource;
use layerfs_persistence::Handles;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store_service::{
    families::args::snapshot,
    filesystem::{change::mutation::Mutation, text::window},
};
use layerfs_vfs::{FileLengths, Operation};
use std::time::{Duration, Instant};

const LOCK_TIMEOUT_MS: u32 = 5_000;
const EDITED: usize = 6;
const KEPT: usize = 4;
/// Bytes of each base file (whole files).
const LENGTH: usize = 2_000;
/// How many of the edited files a [`Lengths::Replaced`] run finds stored in
/// chunks, and their bytes. The file after them is whole and grows to as
/// many, so its earlier version's root is compared too.
const CHUNKED: usize = 1;
const CHUNKED_LENGTH: usize = 140_000;

fn seed() -> Vec<(String, Vec<u8>)> {
    (0..EDITED + KEPT)
        .map(|n| (format!("/base/f{n}"), random_bytes(n as u64 + 7, LENGTH)))
        .collect()
}

/// The file a [`Lengths::Replaced`] run writes again with the bytes it had.
/// An edit in place gave it those, a run's own, so no digest names them and
/// the armed Commit builds it again.
const SAME: usize = EDITED - 1;

/// The files the armed Commit of `run` changes, as it finds them.
fn base(lengths: Lengths, run: &str) -> Vec<(String, Vec<u8>)> {
    let mut base = seed();
    if lengths == Lengths::Replaced {
        base[SAME].1[16..24].copy_from_slice(&own(run));
        for (n, (_, bytes)) in base.iter_mut().enumerate().take(CHUNKED) {
            *bytes = random_bytes(n as u64 + 107, CHUNKED_LENGTH);
        }
    }
    base
}

/// Eight bytes only `run` writes.
fn own(run: &str) -> [u8; 8] {
    format!("{run:>8}").into_bytes().try_into().unwrap()
}

fn edit(n: usize) -> Vec<u8> {
    format!("edit{n}").into_bytes()
}

/// Base file `n` as the armed Commit of `run` leaves it. A replaced file is
/// written whole and has a digest: were its bytes another run's too, the
/// Commit would find them stored and construct nothing.
fn edited(lengths: Lengths, n: usize, run: &str, mut bytes: Vec<u8>) -> Vec<u8> {
    if lengths == Lengths::Replaced && n == SAME {
        return bytes;
    }
    if lengths == Lengths::Replaced && n == CHUNKED {
        bytes.extend(random_bytes(n as u64 + 107, CHUNKED_LENGTH - LENGTH));
    }
    if lengths == Lengths::Replaced {
        bytes[16..24].copy_from_slice(&own(run));
    }
    bytes[..edit(n).len()].copy_from_slice(&edit(n));
    bytes
}

fn expected(lengths: Lengths, run: &str) -> Tree {
    let base = base(lengths, run);
    let pairs: Vec<(&str, &[u8])> = base
        .iter()
        .map(|(path, bytes)| (path.as_str(), bytes.as_slice()))
        .collect();
    let mut tree = seed_tree(&pairs);
    for (n, (path, bytes)) in base.into_iter().enumerate().take(EDITED) {
        tree.insert(path, Node::File(edited(lengths, n, run, bytes)));
    }
    tree.insert("/warm".into(), Node::File(b"warm\n".to_vec()));
    tree
}

/// Where the base files' lengths come from when the armed Commit starts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Lengths {
    /// The changes' own stats asked them on the Workspace's reader, so its
    /// batched length demand is answered from the locators that read and
    /// sends nothing.
    Stated,
    /// The Store's control reader stated the files first: the lengths are
    /// remembered in the shared cache, so the changes' stats demand nothing
    /// on a pooled reader, and the Commit then sends its batched length
    /// demand (one locate) and its prefetch. Another Workspace cannot state
    /// them: Workspaces borrow their readers from one pool (#394), so the
    /// Commit would borrow the reader that kept the locators and send no
    /// length demand.
    Elsewhere,
    /// As `Stated`, and the edited files are new inodes at their paths.
    Replaced,
}

/// Remembers the base files' lengths in the service's shared cache, asked on
/// the Store's control reader: no pooled reader keeps their locators.
fn state_on_control(service: &Service, branch: &str) {
    let args = SdkValue::map([
        ("project", SdkValue::text(adversary::PROJECT)),
        ("branch", SdkValue::text(branch)),
    ]);
    let (_, control, snap) = snapshot(&service.service.store, &args).unwrap();
    let client = control.client();
    let mut stated = 0;
    window::walk(&control, &snap, "/base", |_, entry| {
        if entry.value.kind == InodeKind::RegularFile {
            let length = client.file_length(entry.value.content_root).unwrap();
            assert_eq!(length, LENGTH as u64);
            stated += 1;
        }
        Ok(true)
    })
    .unwrap();
    assert_eq!(stated, EDITED + KEPT);
}

struct Run {
    window: Window,
    first: Verdict,
    follow: Verdict,
    old: Option<layerfs_history::CommitId>,
}

fn run(
    store: &TestStore,
    (forks, preparer): (&Handles, Option<&Service>),
    proxy: &FaultProxy,
    name: &str,
    lengths: Lengths,
    target: Option<(u64, Fault)>,
) -> Run {
    let branch = store.fork_on(forks, name, ForkSource::Layer(store.layer));
    let original = base(lengths, name);
    if let Some(service) = preparer {
        let workspace = service.bind(branch);
        for (path, bytes) in original.iter().take(CHUNKED) {
            write(&workspace, path, bytes);
        }
        let mut m = Mutation::new(&workspace).unwrap();
        let serial = m.resolve(&format!("/base/f{SAME}")).unwrap().serial;
        m.write_at(serial, 16, &own(name)).unwrap();
        m.finish().unwrap();
        let chunked = verdict(&commit(&workspace));
        assert!(matches!(chunked, Verdict::Committed(_)), "{chunked:?}");
        service.unmount(workspace);
    }
    let (url, _) = store.postgres.as_ref().unwrap();
    let proxied = super::fault_proxy::proxied_url(url, proxy.port).0;
    let selection = store.with_lock_timeout(&store.selection_via(&proxied), LOCK_TIMEOUT_MS);
    let service = Service::open(store, selection);
    let workspace = service.bind(branch);
    write(&workspace, "/warm", b"warm\n");
    let old = match verdict(&commit(&workspace)) {
        Verdict::Committed(id) => Some(id),
        other => panic!("{name}: warm-up Commit: {other:?}"),
    };
    if lengths == Lengths::Elsewhere {
        state_on_control(&service, name);
    }
    {
        let mut m = Mutation::new(&workspace).unwrap();
        m.now = adversary::NOW;
        for (n, (path, bytes)) in original.into_iter().enumerate() {
            if n < EDITED && lengths == Lengths::Replaced {
                let bytes = edited(lengths, n, name, bytes);
                let (parent, name) = m.parent(&path).unwrap();
                m.apply(Operation::Unlink { parent, name }).unwrap();
                m.write(&path, &bytes, None).unwrap();
            } else if n < EDITED {
                let serial = m.resolve(&path).unwrap().serial;
                m.write_at(serial, 0, &edit(n)).unwrap();
            } else {
                m.chmod(&path, 0o600).unwrap();
            }
        }
        m.finish().unwrap();
    }
    proxy.arm(target);
    let first = verdict(&commit(&workspace));
    let window = proxy.disarm();
    let follow = verdict(&commit(&workspace));
    let _ = service.try_unmount(workspace);
    service.abandon();
    Run {
        window,
        first,
        follow,
        old,
    }
}

/// The sweep at the steps (`fault_proxy::steps`) that are due in this run.
pub fn sweep(tag: &str, fault: Fault, lengths: Lengths) {
    let seed = seed();
    let pairs: Vec<(&str, &[u8])> = seed
        .iter()
        .map(|(path, bytes)| (path.as_str(), bytes.as_slice()))
        .collect();
    let Some(store) = TestStore::postgres(tag, &pairs) else {
        return;
    };
    let started = Instant::now();
    let (url, _) = store.postgres.clone().unwrap();
    let (proxy, _) = FaultProxy::start(&url);
    // Share only the direct Branch setup. Each flight still opens its own
    // service through the proxy, including the clean flights.
    let forks = store.handles();
    let preparer = (lengths == Lengths::Replaced).then(|| store.open());
    let setup = (&forks, preparer.as_ref());
    let check = |name: &str, run: &Run| {
        adversary::check_attempt(
            &store,
            store.branch(name),
            run.old,
            &expected(lengths, name),
            &run.first,
            &run.follow,
            &format!("{name}: fired {:?}", run.window.fired),
        )
    };
    // The first service on a new Store sends a shorter flight; prime once.
    let prime = run(&store, setup, &proxy, "prime", lengths, None);
    check("prime", &prime);
    let clean = run(&store, setup, &proxy, "clean", lengths, None);
    assert!(
        matches!(clean.first, Verdict::Committed(_)),
        "{:?}",
        clean.first
    );
    check("clean", &clean);
    let k = clean.window.seen;
    let kinds: String = clean.window.log.iter().map(|(_, kind)| *kind).collect();
    // The flight by connection, each tagged by its order in the flight: the
    // Workspace reader's batched demands come before the writer's Save.
    let mut order = Vec::new();
    let mut runs = String::new();
    let mut last = None;
    for (connection, kind) in &clean.window.log {
        if !order.contains(connection) {
            order.push(*connection);
        }
        if last != Some(*connection) {
            let at = order.iter().position(|c| c == connection).unwrap();
            runs.push_str(&format!(" s{at}:"));
            last = Some(*connection);
        }
        runs.push(*kind);
    }
    println!(
        "FAULT_FLIGHT {{\"tag\":\"{tag}\",\"fault\":\"{fault:?}\",\"lengths\":\"{lengths:?}\",\"K\":{k},\"kinds\":\"{kinds}\",\"by_connection\":\"{}\"}}",
        runs.trim()
    );
    assert!(
        order.len() >= 2,
        "the armed Commit's Workspace reader and writer both send"
    );
    // The reader sends first (construction reads before the Save writes):
    // its batched prefetch, and with `Elsewhere` its length demand before.
    // A file written whole is first looked up by its digest, on the writer.
    let reader = order[usize::from(lengths == Lengths::Replaced)];
    let reader_replies = clean
        .window
        .log
        .iter()
        .filter(|(c, kind)| *c == reader && *kind == 'Z')
        .count();
    let wanted = match lengths {
        Lengths::Stated => 1,
        Lengths::Elsewhere => 2,
        Lengths::Replaced => 2,
    };
    assert_eq!(
        reader_replies, wanted,
        "{lengths:?}: the Workspace reader's batched messages in the flight"
    );
    let mut states = std::collections::BTreeMap::<String, u64>::new();
    let mut unfired = Vec::new();
    let mut names = vec!["prime".to_owned(), "clean".to_owned(), "again".to_owned()];
    for n in super::fault_sweep::commit_steps(tag, &clean.window.log, fault, Some(reader)) {
        let name = format!("n{n}");
        names.push(name.clone());
        let outcome = run(&store, setup, &proxy, &name, lengths, Some((n, fault)));
        if outcome.window.fired.is_none() {
            unfired.push(n);
        }
        let reached: String = outcome
            .window
            .log
            .iter()
            .take(n as usize + 1)
            .map(|(_, kind)| *kind)
            .collect();
        assert_eq!(reached, kinds[..=n as usize], "{name}: the clean flight");
        if let (Some(fired), true) = (&outcome.window.fired, fault != Fault::Drop) {
            assert_eq!(fired.killed, Some(true), "{name}: the backend was killed");
        }
        let state = check(&name, &outcome);
        let class = match &outcome.first {
            Verdict::Committed(_) => "committed",
            Verdict::Refused(_) => "refused",
            Verdict::Unknown(_) => "unknown",
            Verdict::PublishedThenFailed(_) => "published_then_failed",
            Verdict::UpToDate => "up_to_date",
            Verdict::Conflicted => "conflicted",
        };
        println!(
            "FAULT_RUN {{\"n\":{n},\"at\":\"{}\",\"first\":\"{class}\",\"state\":\"{state}\",\"follow\":\"{:?}\"}}",
            outcome
                .window
                .fired
                .as_ref()
                .map(|f| format!("c{}:{}", f.connection, f.kind))
                .unwrap_or_default(),
            outcome.follow
        );
        *states.entry(format!("{class}/{state}")).or_default() += 1;
    }
    println!(
        "FAULT_SUMMARY {{\"tag\":\"{tag}\",\"K\":{k},\"states\":{states:?},\"unfired\":{unfired:?},\"seconds\":{:.1}}}",
        started.elapsed().as_secs_f64()
    );
    let again = run(&store, setup, &proxy, "again", lengths, None);
    if let Some(service) = preparer {
        service.stop();
    }
    forks.close();
    check("again", &again);
    assert_eq!(
        again
            .window
            .log
            .iter()
            .map(|(_, kind)| *kind)
            .collect::<String>(),
        kinds,
        "the flight is deterministic"
    );
    assert!(unfired.is_empty(), "every position fired: {unfired:?}");
    let mut admin = store.admin();
    assert!(
        wait_until(Duration::from_secs(10), || {
            let open: i64 = admin
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() \
                     AND pid <> pg_backend_pid() AND state LIKE 'idle in transaction%'",
                    &[],
                )
                .unwrap()
                .get(0);
            open == 0
        }),
        "a backend is left idle in a transaction"
    );
    let failures = store.integrity_failures();
    assert!(failures.is_empty(), "audit: {failures:#?}");
    assert_eq!(store.duplicate_locators(), 0, "no object located twice");
    let reached: usize = store.chains(&names).iter().map(Vec::len).sum();
    assert_eq!(
        store.commit_rows(),
        reached as i64,
        "Commit rows off every chain"
    );
    let branch = store.fork("after");
    let service = store.open();
    let workspace = service.bind(branch);
    write(&workspace, "/after", b"after\n");
    assert!(matches!(
        verdict(&commit(&workspace)),
        Verdict::Committed(_)
    ));
    service.unmount(workspace);
    service.stop();
}
