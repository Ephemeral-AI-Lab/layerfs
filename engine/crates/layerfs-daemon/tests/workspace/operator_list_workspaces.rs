//! `sandbox.list_workspaces` with `history: false` observes only the asked
//! project's Workspaces. A Store holds many projects and this daemon serves a
//! Workspace on each; a caller lists every project in turn. Each list spends
//! one engine observation per Workspace of its own project and none on the
//! others' (layerfs-project#409), and its rows are those of the whole read
//! model and of a daemon serving that project alone. Over the control-only
//! Service: Workspaces are bound, changed and committed with no kernel mount.
use crate::fixture;
use layerfs_daemon::workspace::Service;
use layerfs_history::{
    BranchId, CommitId, ForkRequest, ForkSource, HistoryName, LayerStackId, WorkspaceId,
};
use layerfs_persistence::{PersistenceConfig, SqlitePersistenceProfile};
use layerfs_project::store::{AddRequest, ProjectApi};
use layerfs_protocol::daemon::{CommitControl, Reply, Request, UnmountControl, WorkspaceToken};
use layerfs_protocol::sdk::{SdkCall, SdkRefusal, SdkValue};
use layerfs_store_service::lookup::hex;
use layerfs_telemetry::timer::Timing;
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

/// The project the fixture installs, and the Branch of every project its
/// Workspaces are bound to.
const HOME: &str = "project";
const LANE: &str = "lane";
/// The Workspace ids of Workspaces the listed project holds.
const OURS: u8 = 0xa1;
const THEIRS: u8 = 0xb2;
/// The Workspace id of a third one that keeps its change uncommitted.
const WATCH: u8 = 0xa3;
/// Every field a Workspace row lists.
const FIELDS: [&str; 13] = [
    "workspace",
    "namespace",
    "branch",
    "base",
    "baseLayer",
    "root",
    "activity",
    "mounted",
    "directory",
    "headMovedSinceMount",
    "dirty",
    "pendingMerge",
    "revision",
];

/// An installed Store holding `HOME` and the added projects, each with a
/// Branch `lane`, and the control-only Service over it.
struct Rig {
    fixture: fixture::Fixture,
    lanes: Vec<(String, BranchId)>,
}

/// The names of `count` projects to add beside `HOME`.
fn beside(count: usize) -> Vec<String> {
    (1..=count).map(|n| format!("p{n:02}")).collect()
}

/// A Workspace id whose 32 bytes are all `tag`.
fn id(tag: u8) -> WorkspaceId {
    WorkspaceId::from_authority([tag; 32]).unwrap()
}

/// Adds project `name` to the installed Store: its first Branch is `lane`.
fn add(fixture: &fixture::Fixture, name: &str, n: u8) -> BranchId {
    let source: PathBuf = fixture.host.directory.join(format!("source-{name}"));
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("file"), b"added\n").unwrap();
    let request = AddRequest {
        source,
        store: PersistenceConfig::sqlite(&fixture.host.project.manifest.locator)
            .with_sqlite_profile(SqlitePersistenceProfile::Normal)
            .into(),
        binding: b"kernel-install".to_vec(),
        cursor_key: [53; 32],
        stack: LayerStackId::from_authority([0x40 + n; 16]),
        stack_name: HistoryName::new(name).unwrap(),
        branch: BranchId::from_authority([0x60 + n; 16]),
        branch_name: HistoryName::new(LANE).unwrap(),
        scope_seed: [0x80 + n; 32],
        commands: layerfs_project::CommandUser::default(),
        deadline: Instant::now() + Duration::from_secs(20),
    };
    Timing::disabled("store.add_project", |timer| {
        ProjectApi::new().add_project(request, timer, Arc::new(Default::default()))
    })
    .0
    .map(|added| added.branch.branch.id)
    .unwrap_or_else(|failure| panic!("add {name}: {:?}", failure.error))
}

/// The Store of `label`: `HOME` with a Branch `lane`, and the projects
/// `others` names added to it.
fn rig(label: &str, others: &[&str]) -> Rig {
    let fixture = fixture::Fixture::new(label);
    let store = &fixture.installed.opened.store;
    let home = store
        .history()
        .layer_stack_named(&HistoryName::new(HOME).unwrap())
        .unwrap()
        .expect("the installed project");
    let lane = BranchId::from_authority([0x10; 16]);
    store
        .history()
        .fork(&ForkRequest {
            stack: home.id,
            branch: lane,
            name: HistoryName::new(LANE).unwrap(),
            source: ForkSource::Layer(home.head_layer),
        })
        .unwrap();
    let mut lanes = vec![(HOME.to_owned(), lane)];
    for (n, name) in others.iter().enumerate() {
        let branch = add(&fixture, name, u8::try_from(n).unwrap());
        lanes.push(((*name).to_owned(), branch));
    }
    Rig { fixture, lanes }
}

impl Rig {
    /// The `lane` Branch of `project`.
    fn lane(&self, project: &str) -> BranchId {
        self.lanes
            .iter()
            .find(|(name, _)| name == project)
            .map(|(_, lane)| *lane)
            .unwrap_or_else(|| panic!("no project {project}"))
    }
}

/// Binds the Workspace `tag` on `branch`.
fn mount(service: &Service, branch: BranchId, tag: u8) -> WorkspaceToken {
    match service
        .execute_control(&Request::Mount {
            workspace: id(tag),
            branch,
        })
        .unwrap()
        .reply
    {
        Reply::Bound { token, .. } => token,
        other => panic!("{other:?}"),
    }
}

/// Ends the Workspace `token` names, dropping its changes.
fn unmount(service: &Service, token: WorkspaceToken) {
    let closed = service
        .execute_control(&Request::Unmount(UnmountControl {
            token,
            discard: true,
        }))
        .unwrap();
    assert_eq!(closed.reply, Reply::Unmounted(token));
}

/// Unmounts `tokens`, then closes the Service and the Store.
fn released(rig: Rig, tokens: impl IntoIterator<Item = WorkspaceToken>) {
    for token in tokens {
        unmount(&rig.fixture.service, token);
    }
    let Rig { fixture, .. } = rig;
    fixture.cleanup();
}

/// `sandbox.list_workspaces` with these arguments: its answer or its refusal.
fn list(service: &Service, fields: Vec<(&str, SdkValue)>) -> Result<SdkValue, SdkRefusal> {
    match service
        .execute_control(&Request::Sdk(SdkCall {
            method: "sandbox.list_workspaces".into(),
            args: SdkValue::Map(
                fields
                    .into_iter()
                    .map(|(name, value)| (name.to_owned(), value))
                    .collect(),
            ),
        }))
        .unwrap()
        .reply
    {
        Reply::Sdk(answer) => Ok(answer),
        Reply::SdkRefused(refusal) => Err(refusal),
        other => panic!("{other:?}"),
    }
}

/// The owner jobs of every class, as the Owner counts them.
fn jobs(fixture: &fixture::Fixture) -> u64 {
    fixture
        .owner
        .client()
        .diagnostics()
        .unwrap()
        .jobs
        .into_iter()
        .sum()
}

/// The Workspaces alone (`history: false`) of `project`, and the owner jobs
/// the call spent.
fn listed(rig: &Rig, project: &str) -> (Result<SdkValue, SdkRefusal>, u64) {
    let before = jobs(&rig.fixture);
    let answer = list(
        &rig.fixture.service,
        vec![
            ("project", SdkValue::text(project)),
            ("history", SdkValue::Bool(false)),
        ],
    );
    (answer, jobs(&rig.fixture) - before)
}

/// The whole read model (`history: true`) of `project`, and the owner jobs
/// the call spent.
fn model(rig: &Rig, project: &str) -> (SdkValue, u64) {
    let before = jobs(&rig.fixture);
    let answer = list(
        &rig.fixture.service,
        vec![
            ("project", SdkValue::text(project)),
            ("history", SdkValue::Bool(true)),
        ],
    )
    .unwrap();
    (answer, jobs(&rig.fixture) - before)
}

/// The Workspaces alone of `project` to a caller polling with `since`.
fn polled(service: &Service, project: &str, version: &str) -> SdkValue {
    list(
        service,
        vec![
            ("project", SdkValue::text(project)),
            ("history", SdkValue::Bool(false)),
            ("since", SdkValue::text(version)),
        ],
    )
    .unwrap()
}

/// The Workspace rows of an answer.
fn rows(answer: &SdkValue) -> &[SdkValue] {
    match answer.get("workspaces") {
        Some(SdkValue::List(rows)) => rows,
        other => panic!("no Workspaces in the answer: {other:?}"),
    }
}

/// The row of the Workspace `tag` names, when `answer` lists it.
fn find(answer: &SdkValue, tag: u8) -> Option<&SdkValue> {
    let wanted = hex(&id(tag).to_bytes());
    rows(answer)
        .iter()
        .find(|row| row.get_text("workspace") == Some(wanted.as_str()))
}

/// The hex ids of the Workspaces `answer` lists, in its row order.
fn order(answer: &SdkValue) -> Vec<String> {
    rows(answer)
        .iter()
        .map(|row| row.get_text("workspace").unwrap().to_owned())
        .collect()
}

/// The hex ids of `tags` in the registry's `WorkspaceId` order.
fn sorted(tags: &[u8]) -> Vec<String> {
    let mut ids = tags.iter().map(|tag| id(*tag)).collect::<Vec<_>>();
    ids.sort();
    ids.iter().map(|id| hex(&id.to_bytes())).collect()
}

/// One product Commit of the Workspace `token` names: its reply.
fn commit(service: &Service, token: WorkspaceToken) -> Reply {
    service
        .execute_control(&Request::Commit(CommitControl {
            caller: None,
            token,
            force: false,
            message: None,
            expected: None,
        }))
        .unwrap()
        .reply
}

/// [`commit`] of a change the Branch takes: the Commit it published.
fn committed(service: &Service, token: WorkspaceToken) -> CommitId {
    match commit(service, token) {
        Reply::Committed(outcome) => match outcome {
            layerfs_history::CommitOutcome::Committed { record, .. } => record.id,
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
}

/// The Workspace `tag` names has its one file changed, uncommitted.
fn dirty(service: &Service, token: WorkspaceToken) {
    fixture::write(service, token, 0x77);
}

/// Whether `answer` is a whole snapshot of `HOME` for a poll that began while
/// `ours` was bound (`gone` false) or after its unmount answered: only the
/// project's two Workspaces, each once; `theirs` observed throughout; `ours`
/// listed or absent while its unmount is under way, and absent once that
/// unmount answered (its registry entry departs before the reply).
fn whole(answer: &SdkValue, gone: bool) -> Result<(), String> {
    if answer.get_text("kind") != Some("ok") {
        return Err(format!("the kind is not ok: {answer:?}"));
    }
    let mut ids = order(answer);
    ids.sort();
    ids.dedup();
    let unique = ids.len() == rows(answer).len();
    let (mine, yours) = (hex(&id(OURS).to_bytes()), hex(&id(THEIRS).to_bytes()));
    if !unique || ids.iter().any(|id| id != &mine && id != &yours) {
        return Err(format!("not the project's Workspaces alone: {answer:?}"));
    }
    let observed = |row: Option<&SdkValue>, tag: u8| -> Result<(), String> {
        match row {
            Some(row) if matches!(row.get("dirty"), Some(SdkValue::Map(_))) => Ok(()),
            _ => Err(format!("Workspace {tag:#04x} is not observed: {answer:?}")),
        }
    };
    observed(find(answer, THEIRS), THEIRS)?;
    if gone && find(answer, OURS).is_some() {
        return Err(format!("ours is unmounted yet listed: {answer:?}"));
    }
    Ok(())
}

/// One Workspace on each of `projects` projects, then every project listed:
/// the full list spends one observation per Workspace.
#[test]
fn a_full_list_spends_one_job_per_workspace_not_per_project_and_workspace() {
    for projects in [1usize, 10] {
        let beside = beside(projects - 1);
        let names: Vec<&str> = beside.iter().map(String::as_str).collect();
        let rig = rig(&format!("list-jobs-{projects}"), &names);
        let tokens: Vec<_> = rig
            .lanes
            .iter()
            .enumerate()
            .map(|(n, (_, lane))| {
                mount(&rig.fixture.service, *lane, 0xa0 + u8::try_from(n).unwrap())
            })
            .collect();
        let mut spent_all = 0;
        for (project, _) in &rig.lanes {
            let (answer, spent) = listed(&rig, project);
            assert_eq!(spent, 1, "{projects} projects: listing {project}");
            assert_eq!(order(&answer.unwrap()).len(), 1);
            spent_all += spent;
        }
        assert_eq!(
            spent_all,
            u64::try_from(projects).unwrap(),
            "{projects} projects in a full list"
        );
        released(rig, tokens);
    }
}

/// Two Workspaces of the asked project, each changed, with 0 and then 8
/// changed Workspaces of other projects bound beside them: one list of the
/// project spends two observations whatever else is bound.
#[test]
fn other_projects_workspaces_add_no_job_to_a_projects_list() {
    for others in [0usize, 8] {
        let beside = beside(others);
        let names: Vec<&str> = beside.iter().map(String::as_str).collect();
        let rig = rig(&format!("list-target-{others}"), &names);
        let service = &rig.fixture.service;
        let targets = [
            mount(service, rig.lane(HOME), OURS),
            mount(service, rig.lane(HOME), THEIRS),
        ];
        let unrelated: Vec<_> = names
            .iter()
            .enumerate()
            .map(|(n, project)| mount(service, rig.lane(project), 0xc1 + u8::try_from(n).unwrap()))
            .collect();
        for token in &targets {
            dirty(service, *token);
        }
        for token in &unrelated {
            dirty(service, *token);
        }
        let (answer, spent) = listed(&rig, HOME);
        assert_eq!(spent, 2, "{others} Workspaces of other projects bound");
        assert_eq!(order(&answer.unwrap()), sorted(&[OURS, THEIRS]));
        released(rig, targets.into_iter().chain(unrelated));
    }
}

/// A project's rows among other projects' Workspaces are its rows once those
/// are gone and its rows in the whole read model, field for field and in the
/// registry's order; one `version` answers `unchanged`, and a change in
/// another project leaves it alone.
#[test]
fn a_project_lists_among_others_what_it_lists_alone_and_in_the_whole_model() {
    let beside = beside(8);
    let names: Vec<&str> = beside.iter().map(String::as_str).collect();
    let rig = rig("list-rows", &names);
    let service = &rig.fixture.service;
    let lane = rig.lane(HOME);
    let store = &rig.fixture.installed.opened.store;

    // The lane's head is a Commit by the time the listed Workspaces bind.
    let seed = mount(service, lane, 0x5e);
    fixture::write(service, seed, 0x5e);
    let first = committed(service, seed);
    unmount(service, seed);
    let targets = [
        mount(service, lane, OURS),
        mount(service, lane, THEIRS),
        mount(service, lane, WATCH),
    ];
    let bound = store.history().branch_snapshot(lane).unwrap().unwrap();
    assert_eq!(bound.branch.head_commit, Some(first));
    let unrelated: Vec<_> = names
        .iter()
        .enumerate()
        .map(|(n, project)| mount(service, rig.lane(project), 0xc1 + u8::try_from(n).unwrap()))
        .collect();

    // `ours` and `theirs` change the same file and `watch` its own; `theirs`
    // publishes first, so the head moves under the other two: `watch` keeps
    // its change uncommitted, and the Commit of `ours` conflicts.
    fixture::write(service, targets[0], 0x11);
    fixture::write(service, targets[1], 0x22);
    dirty(service, targets[2]);
    let second = committed(service, targets[1]);
    assert!(matches!(commit(service, targets[0]), Reply::Conflict(_)));
    let moved = store.history().branch_snapshot(lane).unwrap().unwrap();
    assert_eq!(moved.branch.head_commit, Some(second));
    assert_ne!(moved.effective_root, bound.effective_root);

    let (among, spent) = listed(&rig, HOME);
    let among = among.unwrap();
    assert_eq!(spent, 3);
    let (model, spent) = model(&rig, HOME);
    assert_eq!(spent, 11, "the whole model observes every bound Workspace");

    // A change in another project's Workspace leaves rows and version alone.
    dirty(service, unrelated[4]);
    let (again, spent) = listed(&rig, HOME);
    assert_eq!(spent, 3);
    let again = again.unwrap();
    assert_eq!(again, among);
    let version = among.get_text("version").unwrap().to_owned();
    assert_eq!(
        polled(service, HOME, &version).get_text("kind"),
        Some("unchanged")
    );

    // Alone in this daemon: the same answer, `since` alike.
    for token in &unrelated {
        unmount(service, *token);
    }
    let (alone, spent) = listed(&rig, HOME);
    assert_eq!(spent, 3);
    let alone = alone.unwrap();
    assert_eq!(alone, among);
    assert_eq!(
        polled(service, HOME, &version).get_text("kind"),
        Some("unchanged")
    );

    assert_eq!(order(&among), sorted(&[OURS, WATCH, THEIRS]));
    assert_eq!(rows(&model).len(), 3);
    for tag in [OURS, WATCH, THEIRS] {
        for other in [&model, &alone] {
            for field in FIELDS {
                assert_eq!(
                    find(&among, tag).unwrap().get(field),
                    find(other, tag).unwrap().get(field),
                    "{field} of Workspace {tag:#04x}"
                );
            }
        }
    }
    // A conflicted Commit, a head that moved under an uncommitted change and
    // a published Commit: what each row shows of its Branch and its changes.
    let clean = SdkValue::map([("inodes", SdkValue::Int(0)), ("entries", SdkValue::Int(0))]);
    let changed = SdkValue::map([("inodes", SdkValue::Int(1)), ("entries", SdkValue::Int(0))]);
    let text = |bytes: &[u8]| SdkValue::text(hex(bytes));
    let (first, second) = (text(first.as_slice()), text(second.as_slice()));
    let (bound_root, moved_root) = (
        text(bound.effective_root.as_bytes()),
        text(moved.effective_root.as_bytes()),
    );
    for (tag, base, root, moved_since, pending, changes) in [
        (OURS, &second, &moved_root, false, true, &clean),
        (WATCH, &first, &bound_root, true, false, &changed),
        (THEIRS, &second, &moved_root, false, false, &clean),
    ] {
        let row = find(&among, tag).unwrap();
        assert_eq!(row.get("base"), Some(base), "base of {tag:#04x}");
        assert_eq!(row.get("root"), Some(root), "root of {tag:#04x}");
        assert_eq!(
            row.get("headMovedSinceMount"),
            Some(&SdkValue::Bool(moved_since)),
            "{tag:#04x}"
        );
        assert_eq!(
            row.get("pendingMerge"),
            Some(&SdkValue::Bool(pending)),
            "{tag:#04x}"
        );
        assert_eq!(row.get("dirty"), Some(changes), "{tag:#04x}");
        assert_eq!(row.get_text("branch"), Some(LANE), "{tag:#04x}");
        assert_eq!(row.get_text("activity"), Some("idle"), "{tag:#04x}");
        assert!(
            matches!(row.get("revision"), Some(SdkValue::Int(_))),
            "{row:?}"
        );
    }
    for (tag, token) in [(OURS, 0), (THEIRS, 1), (WATCH, 2)] {
        assert_eq!(
            find(&among, tag).unwrap().get("namespace"),
            Some(&SdkValue::Int(targets[token].namespace)),
            "{tag:#04x}"
        );
    }
    released(rig, targets);
}

/// A project of the Store with nothing bound to it lists none, and a project
/// the Store does not hold, or a call naming none, is refused as it always
/// was: none of them observes a Workspace.
#[test]
fn an_empty_project_an_unknown_one_and_an_unnamed_one_observe_no_workspace() {
    let beside = beside(8);
    let names: Vec<&str> = beside.iter().map(String::as_str).collect();
    let rig = rig("list-none", &names);
    let service = &rig.fixture.service;
    let tokens: Vec<_> = rig
        .lanes
        .iter()
        .enumerate()
        .map(|(n, (_, lane))| mount(service, *lane, 0xd0 + u8::try_from(n).unwrap()))
        .collect();

    // A project of this Store with no Workspace bound to it.
    add(&rig.fixture, "vacant", 0x20);
    let (answer, spent) = listed(&rig, "vacant");
    let answer = answer.unwrap();
    assert_eq!(spent, 0);
    assert_eq!(answer.get_text("kind"), Some("ok"));
    assert_eq!(answer.get("workspaces"), Some(&SdkValue::List(Vec::new())));
    let SdkValue::Map(fields) = &answer else {
        panic!("{answer:?}")
    };
    let keys: Vec<&str> = fields.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(keys, ["kind", "version", "workspaces"]);

    // A project the Store does not hold: by a name it could, and by one it
    // could never, have.
    for unknown in ["absent", "-absent", ""] {
        let (answer, spent) = listed(&rig, unknown);
        assert_eq!(spent, 0, "listing {unknown:?}");
        let refusal = answer.expect_err("an unknown project is refused");
        assert_eq!(refusal.code, "NoSuchProject", "{unknown:?}");
        assert_eq!(
            refusal.message,
            format!("project {unknown} does not exist"),
            "{unknown:?}"
        );
        assert_eq!(refusal.detail, SdkValue::Null, "{unknown:?}");
    }

    // No project named: the argument left out, null, or not text.
    for project in [None, Some(SdkValue::Null), Some(SdkValue::Int(7))] {
        let before = jobs(&rig.fixture);
        let fields = project
            .iter()
            .map(|value| ("project", value.clone()))
            .chain([("history", SdkValue::Bool(false))])
            .collect();
        let answer = list(service, fields);
        assert_eq!(
            jobs(&rig.fixture) - before,
            0,
            "no project named: {project:?}"
        );
        let refusal = answer.expect_err("a call naming no project is refused");
        assert_eq!(refusal.code, "InvalidInput", "{project:?}");
        assert_eq!(
            refusal.message, "missing text argument `project`",
            "{project:?}"
        );
    }
    released(rig, tokens);
}

/// Sets its flag when it is dropped while its thread unwinds from a panic.
struct RaiseOnPanic<'a>(&'a AtomicBool);

impl Drop for RaiseOnPanic<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.store(true, Ordering::SeqCst);
        }
    }
}

/// Polls of one project while Workspaces of other projects mount and unmount
/// beside it and one of its own is unmounted midway: every answer is a whole
/// snapshot of the project, and the unmounted Workspace is observed no more.
#[test]
fn polls_of_a_project_stay_whole_through_unmounts_beside_them() {
    /// How long the poller polls at most, however slowly the other thread
    /// goes (the whole `workspace` target takes about 1 s). A panic there
    /// stops the poller at once through `failed`; a hang there still holds
    /// the scope until the test run's own timeout.
    const LIMIT: Duration = Duration::from_secs(30);
    /// Mounts and unmounts the other thread makes.
    const ROUNDS: usize = 60;
    let beside = beside(5);
    let names: Vec<&str> = beside.iter().map(String::as_str).collect();
    let rig = rig("list-polls", &names);
    let service = &rig.fixture.service;
    let targets = [
        mount(service, rig.lane(HOME), OURS),
        mount(service, rig.lane(HOME), THEIRS),
    ];
    let mut others: Vec<Option<WorkspaceToken>> = names[..4]
        .iter()
        .enumerate()
        .map(|(n, project)| {
            Some(mount(
                service,
                rig.lane(project),
                0xc1 + u8::try_from(n).unwrap(),
            ))
        })
        .collect();
    // `ours` was unmounted; the mounts and unmounts ended, or they panicked.
    let (gone, ended, failed) = (
        AtomicBool::new(false),
        AtomicBool::new(false),
        AtomicBool::new(false),
    );
    let (polls, after, broken) = (
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
    );
    let first = Mutex::new(String::new());
    std::thread::scope(|scope| {
        scope.spawn(|| {
            // Raised if this thread panics, so the poller stops at once and
            // the scope re-raises the panic instead of polling out its limit.
            let _raise = RaiseOnPanic(&failed);
            for round in 0..ROUNDS {
                // a Workspace of a fifth project bound, changed and gone
                let extra = mount(
                    service,
                    rig.lane(names[4]),
                    u8::try_from(1 + round).unwrap(),
                );
                dirty(service, extra);
                unmount(service, extra);
                // one of the four bound Workspaces of other projects replaced
                // by another on its Branch, under an id used no time before
                let n = round % others.len();
                unmount(service, others[n].take().unwrap());
                let again = mount(
                    service,
                    rig.lane(names[n]),
                    u8::try_from(0x3d + round).unwrap(),
                );
                others[n] = Some(again);
                if round == ROUNDS / 2 {
                    unmount(service, targets[0]);
                    gone.store(true, Ordering::SeqCst);
                }
            }
            ended.store(true, Ordering::SeqCst);
        });
        scope.spawn(|| {
            // Until the rounds end and a poll that began after the unmount
            // has answered, however fast the host polls, within the limit;
            // at once if the other thread panicked.
            let deadline = Instant::now() + LIMIT;
            while Instant::now() < deadline
                && !failed.load(Ordering::SeqCst)
                && !(ended.load(Ordering::SeqCst) && after.load(Ordering::SeqCst) > 0)
            {
                let was_gone = gone.load(Ordering::SeqCst);
                let answer = list(
                    service,
                    vec![
                        ("project", SdkValue::text(HOME)),
                        ("history", SdkValue::Bool(false)),
                    ],
                );
                polls.fetch_add(1, Ordering::SeqCst);
                after.fetch_add(usize::from(was_gone), Ordering::SeqCst);
                let problem = match &answer {
                    Err(refusal) => Some(format!("refused: {refusal:?}")),
                    Ok(answer) => whole(answer, was_gone).err(),
                };
                if let Some(problem) = problem {
                    broken.fetch_add(1, Ordering::SeqCst);
                    let mut first = first.lock().unwrap();
                    if first.is_empty() {
                        *first = problem;
                    }
                }
            }
        });
    });
    assert!(
        ended.load(Ordering::SeqCst),
        "the mounts and unmounts never ended"
    );
    assert_eq!(
        broken.load(Ordering::SeqCst),
        0,
        "{}",
        first.into_inner().unwrap()
    );
    assert!(polls.load(Ordering::SeqCst) > 0, "nothing was polled");
    assert!(
        after.load(Ordering::SeqCst) > 0,
        "nothing was polled after the unmount"
    );
    let left: Vec<_> = targets[1..]
        .iter()
        .copied()
        .chain(others.into_iter().flatten())
        .collect();
    released(rig, left);
}
