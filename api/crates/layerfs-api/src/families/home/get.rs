//! `home.get`: the home's state and build, changing nothing; with
//! `--with`, the platforms this computer supports or the tree of everything
//! in the home.
use crate::dispatch::table::{call, Call};
use crate::dispatch::{Context, Form};
#[cfg(unix)]
use crate::dispatch::{Part, Section};
use layerfs_home::reply::outcome::Outcome;
use layerfs_inspect::home::get::{Build, With};
use layerfs_protocol::sdk::SdkValue;

/// Its answer: `state` always, with `reason` and `fix` when it is broken.
const FORM: Form = Form::of(
    &["home", "state", "version"],
    &["generation", "reason", "fix"],
    &[
        "home",
        "state",
        "version",
        "generation",
        "reason",
        "fix",
        "message",
        "layout",
        "mode",
        "bundle",
        "daemon",
        "cache",
    ],
);

#[cfg(unix)]
/// One row of `--with platforms`.
const PLATFORM: Form = Form::of(
    &["platform", "ready"],
    &["missing"],
    &[
        "platform",
        "how",
        "backend",
        "route",
        "sqlite",
        "postgresql",
        "ready",
        "missing",
        "version",
        "options",
        "description",
        "socket",
        "candidates",
    ],
);
#[cfg(unix)]
const PLATFORMS: Form = Form::of(&["host", "items"], &[], &["host", "items"])
    .parts(&[("items", Part::Rows(&PLATFORM))]);

// The tree's nodes (layerfs-project#227 §3.1), one form per kind, as
// `tree::build` answers them: the kind key and `id`, the link fields, the
// kind's own fields, `state` and its companions, then the lists of its
// children (`<list>_count` beside a list cut at 20, `<list>_not_listed`
// for one that could not be read), and `more` on a node shown without its
// children. `machine.tree`, `sandbox.tree` and `store.tree` answer the same
// nodes.

#[cfg(unix)]
/// A project under its Store.
pub(crate) const PROJECT_NODE: Form =
    Form::of(&["project", "id"], &[], &["project", "id", "store"]);
#[cfg(unix)]
/// A Store: a sqlite one names its `machine`, a PostgreSQL one the
/// `machines` attached to it.
pub(crate) const STORE_NODE: Form = Form::of(
    &["store", "id", "engine"],
    &[
        "machine",
        "machines",
        "state",
        "op",
        "blocked_by",
        "reason",
        "fix",
        "projects",
        "projects_count",
        "projects_not_listed",
        "more",
    ],
    &[
        "store",
        "id",
        "machine",
        "engine",
        "machines",
        "state",
        "op",
        "blocked_by",
        "reason",
        "fix",
        "projects",
        "projects_count",
        "projects_not_listed",
        "more",
    ],
)
.parts(&[
    ("projects", Part::Rows(&PROJECT_NODE)),
    ("machines", Part::Scalars("machine")),
]);
#[cfg(unix)]
/// A Workspace under its daemon.
pub(crate) const WORKSPACE_NODE: Form = Form::of(
    &["workspace", "id"],
    &["branch"],
    &["workspace", "id", "sandbox", "project", "branch"],
);
#[cfg(unix)]
/// A Sandbox's daemon of one Store.
pub(crate) const DAEMON_NODE: Form = Form::of(
    &["daemon", "id"],
    &[
        "workspaces",
        "workspaces_count",
        "workspaces_not_listed",
        "more",
    ],
    &[
        "daemon",
        "id",
        "sandbox",
        "store",
        "workspaces",
        "workspaces_count",
        "workspaces_not_listed",
        "more",
    ],
)
.parts(&[("workspaces", Part::Rows(&WORKSPACE_NODE))]);
#[cfg(unix)]
/// A Sandbox on its machine.
pub(crate) const SANDBOX_NODE: Form = Form::of(
    &["sandbox", "id"],
    &[
        "image",
        "state",
        "op",
        "blocked_by",
        "reason",
        "fix",
        "daemons",
        "daemons_count",
        "more",
    ],
    &[
        "sandbox",
        "id",
        "machine",
        "image",
        "state",
        "op",
        "blocked_by",
        "reason",
        "fix",
        "daemons",
        "daemons_count",
        "more",
    ],
)
.parts(&[("daemons", Part::Rows(&DAEMON_NODE))]);
#[cfg(unix)]
/// A worker machine's worker.
pub(crate) const WORKER_NODE: Form = Form::of(
    &["worker", "id"],
    &[],
    &["worker", "id", "machine", "recorded"],
);
#[cfg(unix)]
/// A PostgreSQL Store as reached from one machine.
pub(crate) const STORE_REACH_NODE: Form = Form::of(
    &["store_reach", "id"],
    &["reached"],
    &["store_reach", "id", "store", "machine", "reached"],
);
#[cfg(unix)]
/// A machine.
pub(crate) const MACHINE_NODE: Form = Form::of(
    &["machine", "id", "platform"],
    &[
        "cpus",
        "memory_bytes",
        "state",
        "op",
        "reason",
        "fix",
        "workers",
        "sandboxes",
        "sandboxes_count",
        "store_reaches",
        "store_reaches_count",
        "more",
    ],
    &[
        "machine",
        "id",
        "platform",
        "cpus",
        "memory_bytes",
        "state",
        "op",
        "reason",
        "fix",
        "workers",
        "sandboxes",
        "sandboxes_count",
        "store_reaches",
        "store_reaches_count",
        "more",
    ],
)
.parts(&[
    ("workers", Part::Rows(&WORKER_NODE)),
    ("sandboxes", Part::Rows(&SANDBOX_NODE)),
    ("store_reaches", Part::Rows(&STORE_REACH_NODE)),
]);
#[cfg(unix)]
/// A bucket; its long form adds the URL it was connected with and its key's
/// id, never the secret.
pub(crate) const BUCKET_NODE: Form = Form::of(
    &["bucket", "id", "provider"],
    &[],
    &["bucket", "id", "provider", "url", "access_key"],
);
#[cfg(unix)]
/// The home: its lists alone.
const TREE: Form = Form::of(
    &["machines", "stores", "buckets"],
    &["machines_count", "stores_count", "buckets_count"],
    &[
        "machines",
        "machines_count",
        "stores",
        "stores_count",
        "buckets",
        "buckets_count",
    ],
)
.parts(&[
    ("machines", Part::Rows(&MACHINE_NODE)),
    ("stores", Part::Rows(&STORE_NODE)),
    ("buckets", Part::Rows(&BUCKET_NODE)),
]);

/// Its table entry: never opens the home and writes no log line.
pub(crate) const CALL: Call = call(
    "home",
    "get",
    &[],
    &[],
    #[cfg(windows)]
    "inspect the state and build of this home",
    #[cfg(unix)]
    "the home's state and build; with --with, the platforms this computer supports or the tree of everything in the home",
    run,
)
.reads()
.unopened()
.quiet()
.form(&FORM)
.with(&[
    #[cfg(unix)]
    Section::own("platforms", &["host", "items"]).shaped(&PLATFORMS),
    #[cfg(unix)]
    Section::own("tree", &["machines", "stores", "buckets"]).shaped(&TREE),
]);

/// The commit this library was built from (`LAYERFS_BUILD_COMMIT`), empty
/// when the build named none.
const COMMIT: &str = env!("LAYERFS_API_BUILD_COMMIT");

/// The build this library was compiled from, as `home.get` compares the
/// bundle and the host machine's daemon with, and `doctor`'s
/// `home.host_daemon` the host machine's daemon.
pub(crate) fn build() -> Build<'static> {
    Build {
        commit: Some(COMMIT).filter(|commit| !commit.is_empty()),
        dirty: env!("LAYERFS_API_BUILD_DIRTY") == "true",
    }
}

/// Runs `home.get`: the platforms are probed and the records read only
/// when their section was asked for.
fn run(context: &mut Context<'_>, _args: &SdkValue) -> Outcome {
    let with = With {
        platforms: context.with("platforms"),
        tree: context.with("tree"),
    };
    layerfs_inspect::home::get::get(&context.home, build(), with)
}
