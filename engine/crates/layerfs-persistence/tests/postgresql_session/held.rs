//! A held session's check with the first read of its next call
//! (`PostgresStorage::current`): one message, in which the check alone says
//! whether the session serves the call.
//!
//! * The read leaves with the check: the server runs it while the check's
//!   answer is still on its way.
//! * A first read that takes longer than the check may is waited for as one
//!   sent alone is: its reply is the call's, and nothing is sent twice.
//! * A check that refuses the session, or that is not answered in time,
//!   closes it at once, whatever the first read waits for.
//! * A connection that ends meanwhile leaves that read's outcome unknown,
//!   and it is not sent again.
//! * A reply the call did not ask for answers no later one.
//!
//! Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::support::pg::fault_proxy::{Fault, FaultProxy};
use crate::support::{self, pg};
use layerfs_history::*;
use layerfs_persistence::{FirstRead, PostgresHandles, PostgresSelection, READER_CHECK_TIMEOUT};
use layerfs_storage::port::PackPersistence;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const BINDING: &[u8] = b"postgresql-held";
const CURSOR: [u8; 32] = [78; 32];

/// A table held against its readers by [`Held::hold`].
struct Holder {
    free: mpsc::Sender<()>,
    thread: JoinHandle<()>,
}

impl Holder {
    /// Waits until the hold's time is over.
    fn ended(self) {
        self.thread.join().unwrap();
    }

    /// Ends the hold now.
    fn free(self) {
        let _ = self.free.send(());
        self.thread.join().unwrap();
    }
}

/// A Store with one project, whose Branch `work` the first read asks for.
struct Held {
    schema: pg::Schema,
    writer: PostgresHandles,
    project: HistoryName,
    work: ContextTarget,
    first: FirstRead,
}

impl Held {
    fn new(tag: &str) -> Option<Self> {
        let schema = pg::Schema::new(pg::url()?, tag);
        let writer = schema.create(BINDING, CURSOR);
        pg::project(&writer.history, 1);
        let project = support::name("project-1");
        let work = ContextTarget::Branch(support::name("work"));
        Some(Self {
            schema,
            writer,
            first: FirstRead::Context(project.clone(), work.clone()),
            project,
            work,
        })
    }

    /// A read session opened with the first read.
    fn opened(&self) -> PostgresHandles {
        self.opened_at(&self.schema.url)
    }

    /// [`Self::opened`] on the server `url` names.
    fn opened_at(&self, url: &str) -> PostgresHandles {
        let selection = PostgresSelection::new(url, &self.schema.name);
        PostgresHandles::open_reader(&selection, BINDING, CURSOR, Some(&self.first)).unwrap()
    }

    /// The first read, as its call asks for it.
    fn read(&self, reader: &PostgresHandles) -> Result<ReadContext, HistoryError> {
        reader.history.read_context(&self.project, &self.work)
    }

    /// The head of `work` as the first read answers it.
    fn head(&self, reader: &PostgresHandles) -> Option<CommitId> {
        let found = self.read(reader).unwrap();
        found.branch.and_then(|branch| branch.head_commit)
    }

    /// Holds `table` for `time`, or until it is freed, against every reader
    /// of it.
    fn hold(&self, table: &str, time: Duration) -> Holder {
        let (mut admin, (held, told)) = (self.schema.admin(), mpsc::channel());
        let lock = format!("BEGIN; LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE");
        let (free, freed) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            admin.batch_execute(&lock).unwrap();
            held.send(()).unwrap();
            let _ = freed.recv_timeout(time);
            admin.batch_execute("COMMIT").unwrap();
        });
        told.recv().unwrap();
        Holder { free, thread }
    }
}

/// Round trips and statements of `reader`.
fn sent(reader: &PostgresHandles) -> (u64, u64) {
    let work = reader.diagnostics().unwrap();
    (work.round_trips, work.statements)
}

#[test]
fn the_first_read_leaves_with_the_check() {
    let Some(held) = Held::new("held_together") else {
        return;
    };
    let (proxy, proxied) = FaultProxy::start(&held.schema.url);
    let reader = held.opened_at(&proxied);
    let expected = held.read(&reader).unwrap();
    // The last statement the server ran for the session is a check.
    assert!(reader.storage.current(None));
    let pid = proxy.pids()[0].unwrap();
    let mut admin = held.schema.admin();
    let mut ran = || {
        let last = "SELECT query FROM pg_stat_activity WHERE pid=$1";
        let last: String = admin.query_one(last, &[&pid]).unwrap().get(0);
        last.contains(".layer_stack ")
    };
    assert!(!ran(), "the check reads no project");
    let before = sent(&reader);
    // The answer to the check is held back; the read runs all the same.
    proxy.arm(Some((0, Fault::Pause)));
    std::thread::scope(|threads| {
        let asked = threads.spawn(|| reader.storage.current(Some(&held.first)));
        assert!(proxy.wait_fired(Duration::from_secs(2)));
        let waited = Instant::now();
        while !ran() {
            assert!(waited.elapsed() < Duration::from_secs(2), "not sent yet");
        }
        proxy.release();
        assert!(asked.join().unwrap());
    });
    proxy.disarm();
    assert_eq!(held.read(&reader).unwrap(), expected);
    let after = sent(&reader);
    assert_eq!((after.0 - before.0, after.1 - before.1), (1, 1));
}

/// Both parts wait out the check's limit, so they run at once.
#[test]
fn the_check_has_a_time_limit_and_the_first_read_has_none() {
    std::thread::scope(|threads| {
        threads.spawn(a_first_read_slower_than_the_check_may_be_is_the_answer_of_its_call);
        threads.spawn(a_check_not_answered_in_time_closes_the_session);
    });
}

fn a_first_read_slower_than_the_check_may_be_is_the_answer_of_its_call() {
    let Some(held) = Held::new("held_slow") else {
        return;
    };
    let reader = held.opened();
    let expected = held.read(&reader).unwrap();
    let before = sent(&reader);
    let started = Instant::now();
    let holder = held.hold("branch", READER_CHECK_TIMEOUT + Duration::from_millis(500));
    assert!(reader.storage.current(Some(&held.first)), "the check");
    assert_eq!(held.read(&reader).unwrap(), expected);
    assert!(started.elapsed() > READER_CHECK_TIMEOUT, "it was slow");
    let after = sent(&reader);
    assert_eq!((after.0 - before.0, after.1 - before.1), (1, 1), "once");
    assert_eq!(reader.diagnostics().unwrap().connects, 1);
    holder.ended();
}

fn a_check_not_answered_in_time_closes_the_session() {
    let Some(held) = Held::new("held_silent") else {
        return;
    };
    let reader = held.opened();
    held.read(&reader).unwrap();
    let time = READER_CHECK_TIMEOUT + Duration::from_secs(3);
    let holder = held.hold("store_policy", time);
    let started = Instant::now();
    assert!(!reader.storage.current(Some(&held.first)), "no answer");
    assert!((READER_CHECK_TIMEOUT..time).contains(&started.elapsed()));
    assert!(held.read(&reader).unwrap_err().unknown(), "it is closed");
    holder.free();
}

#[test]
fn a_refused_check_does_not_wait_for_the_first_read() {
    let Some(held) = Held::new("held_refused") else {
        return;
    };
    let reader = held.opened();
    held.read(&reader).unwrap();
    let mut admin = held.schema.admin();
    let next = "UPDATE history_meta SET catalog_incarnation=catalog_incarnation+1";
    admin.batch_execute(next).unwrap();
    let holder = held.hold("branch", Duration::from_secs(4));
    let started = Instant::now();
    assert!(!reader.storage.current(Some(&held.first)), "refused");
    assert!(started.elapsed() < Duration::from_secs(2), "at once");
    assert!(held.read(&reader).unwrap_err().unknown(), "it is closed");
    holder.free();
}

#[test]
fn a_connection_that_ends_leaves_the_first_read_unknown_and_unsent_again() {
    let Some(held) = Held::new("held_ended") else {
        return;
    };
    let reader = held.opened();
    held.read(&reader).unwrap();
    let before = sent(&reader);
    let holder = held.hold("branch", Duration::from_secs(4));
    let mut admin = held.schema.admin();
    let ender = std::thread::spawn(move || {
        let end = "SELECT pg_terminate_backend(pid) FROM pg_locks \
                   WHERE relation='branch'::regclass AND NOT granted";
        let started = Instant::now();
        while admin.query(end, &[]).unwrap().is_empty() {
            assert!(started.elapsed() < Duration::from_secs(3), "no read waits");
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    let started = Instant::now();
    assert!(reader.storage.current(Some(&held.first)), "the check");
    assert!(held.read(&reader).unwrap_err().unknown());
    assert!(started.elapsed() < Duration::from_secs(3), "with the end");
    let after = sent(&reader);
    assert_eq!((after.0 - before.0, after.1 - before.1), (1, 1), "once");
    assert!(!reader.storage.usable(), "it is closed");
    ender.join().unwrap();
    holder.free();
}

#[test]
fn a_first_read_its_call_does_not_ask_for_answers_no_later_call() {
    let Some(held) = Held::new("held_unasked") else {
        return;
    };
    type Use = fn(&PostgresHandles, &HistoryName);
    let uses: [(&str, Use); 6] = [
        ("another history read", |reader, project| {
            assert!(reader.history.layer_stack_named(project).unwrap().is_some());
        }),
        ("a read of objects", |reader, _| {
            let read = reader.storage.locate(&[support::root(9)], &mut Vec::new());
            assert_eq!(read, Ok(()));
        }),
        ("a read whose rows are taken as they come", |reader, _| {
            let (ids, mut rows) = ([support::root(9)], Vec::new());
            let (mut chains, mut bodies) = Default::default();
            let read = (reader.storage).locate_chains_with_all_packs(
                &ids,
                &[],
                &mut rows,
                &mut chains,
                &mut bodies,
                None,
            );
            assert_eq!(read, Ok(()));
        }),
        ("a read transaction", |reader, _| {
            let deleted = reader.history.stack_deleted_ms(support::stack(1));
            assert_eq!(deleted, Ok(None));
        }),
        ("the check of an idle reader", |reader, _| {
            assert!(reader.storage.usable());
        }),
        ("the next call's check", |reader, _| {
            assert!(reader.storage.current(None));
        }),
    ];
    let mut tag = 1;
    for (name, used) in uses {
        for opened in [true, false] {
            let reader = held.opened();
            if !opened {
                held.read(&reader).unwrap();
                assert!(reader.storage.current(Some(&held.first)));
            }
            used(&reader, &held.project);
            tag += 1;
            let commit = pg::commit(&held.writer.history, pg::branch_id(1), tag);
            assert_eq!(held.head(&reader), Some(commit.id), "{name}, {opened}");
        }
    }
}
