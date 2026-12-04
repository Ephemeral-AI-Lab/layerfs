//! `machine.log` and `sandbox.log` (`logs.machine` and `logs.sandbox`
//! before the call surface 2.0): a machine's worker log and a Sandbox's
//! daemon log, one window per call (layerfs-project#178), read
//! with `layerfs_home::log::tail` on the side that holds the file. They read
//! `worker.log` with `worker.1.log`, and `daemon.log`, and nothing else:
//! never `log/uncertain.jsonl` (#179 D8) or any other file.
use layerfs_home::disk::paths;
use layerfs_home::log::tail::{self, Pair};
use layerfs_home::names::MachineName;
use layerfs_home::reply::outcome::{refused, shell_word, Outcome};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::deploy::Side;
use layerfs_store::admin::route::executor::Executor;
use std::path::Path;

/// The file a Sandbox's daemon writes in its run folder (the backends'
/// `LOG`): made when the daemon starts, never rotated, removed with the
/// folder when the Sandbox closes.
const DAEMON_LOG: &str = "daemon.log";

/// Which window of a log a call asks for.
#[derive(Clone, Debug, Default)]
pub struct Window {
    /// An answer's `cursor`: the lines after it.
    pub cursor: Option<String>,
    /// An answer's `before`: the lines before it.
    pub before: Option<String>,
    /// At most this many lines.
    pub limit: Option<i64>,
}

impl Window {
    /// The window `args` name.
    pub fn of(args: &SdkValue) -> Self {
        Self {
            cursor: args.get_text("cursor").map(str::to_owned),
            before: args.get_text("before").map(str::to_owned),
            limit: args.get_int("limit"),
        }
    }

    /// The request of inspect `kind` for this window, with `more` fields.
    fn request(&self, more: &[(&str, &str)]) -> SdkValue {
        let mut fields = Vec::new();
        fields.extend(
            (more.iter()).map(|(name, value)| ((*name).to_owned(), SdkValue::text(*value))),
        );
        let text = |value: &Option<String>| value.clone().map(SdkValue::Text);
        fields.extend(text(&self.cursor).map(|value| ("cursor".to_owned(), value)));
        fields.extend(text(&self.before).map(|value| ("before".to_owned(), value)));
        fields.extend(
            self.limit
                .map(|limit| ("limit".to_owned(), SdkValue::Int(limit))),
        );
        SdkValue::Map(fields)
    }

    fn read(&self, pair: &Pair, call: &str) -> Outcome {
        tail::read(
            pair,
            call,
            self.cursor.as_deref(),
            self.before.as_deref(),
            self.limit,
        )
    }
}

/// `Unsupported` `{reason: 'no_worker'}`: the host machine runs its machine
/// and Sandbox calls in the caller's process, so no machine worker keeps a
/// log for this call. Its host worker serves the CLI's Store calls only and
/// writes the home's `log/worker.log`, which this call does not read.
/// `machine` is the one asked, when known.
fn no_worker(machine: Option<&str>) -> SdkRefusal {
    let machine = machine.map_or("the machine".to_owned(), |m| format!("machine {m}"));
    SdkRefusal {
        detail: SdkValue::map([("reason", SdkValue::text("no_worker"))]),
        ..refused(
            "Unsupported",
            format!(
                "{machine} runs its calls in the caller's process, so it has no machine worker log; its host worker's log is the home's log/worker.log"
            ),
        )
    }
}

/// `machine.log(machine, { cursor, before, limit })`: one window of the
/// machine's worker log, `{ lines: [{ text, continued? }], cursor,
/// before?, has_more }` (`layerfs_home::log::tail::read`). A machine whose calls
/// run in this process (the host machine, `macos-host` or `linux-host`) is
/// `Unsupported`; one whose worker does not
/// answer is `Unavailable`; nothing is started.
pub fn machine_log(home: &Path, machine: &MachineName, window: &Window) -> Outcome {
    let machine = machine.as_str();
    tail::check(
        "machine.log",
        window.cursor.is_some(),
        window.before.is_some(),
        window.limit,
    )?;
    if let Executor::Local = layerfs_sandbox::route::inspect::on_owner(home, machine)? {
        return Err(no_worker(Some(machine)));
    }
    crate::ask(home, machine, MACHINE_LOG, window.request(&[]))
}

/// `sandbox.log(sandbox, { before, limit })`: [`daemon_log`] with no
/// Store named.
pub fn sandbox_log(home: &Path, name: &str, window: &Window) -> Outcome {
    daemon_log(home, name, None, window)
}

/// `sandbox.log(sandbox, { store, before, limit })`: one window of the
/// log of Sandbox `name`'s daemon of Store `store` (records layout 4: the
/// `daemon.log` in its folder `daemon/<store>/` of the run folder), shaped
/// as [`machine_log`]'s. With no Store, the Sandbox's one daemon's; one
/// with several daemons is refused `InvalidInput` naming them, and one
/// with none answers its environment's own `daemon.log`, if any. A name
/// with no record is `NoSuchSandbox`, and so is a Sandbox whose machine
/// holds no run folder for it, or no folder of that Store's daemon; a
/// machine whose worker does not answer is `Unavailable`. A daemon that
/// has ended leaves its log readable while its folder is there.
pub fn daemon_log(home: &Path, name: &str, store: Option<&str>, window: &Window) -> Outcome {
    tail::check(
        "sandbox.log",
        window.cursor.is_some(),
        window.before.is_some(),
        window.limit,
    )?;
    if let Some(store) = store {
        layerfs_home::names::StoreName::parse(store)?;
    }
    let record = layerfs_sandbox::family::sandbox_of(home, name)?;
    let mut more = vec![("sandbox", name)];
    more.extend(store.map(|store| ("store", store)));
    crate::ask(home, record.machine(), SANDBOX_LOG, window.request(&more))
}

/// The inspect kind of [`machine_log`].
pub(crate) const MACHINE_LOG: &str = "machine_log";
/// The inspect kind of [`sandbox_log`].
pub(crate) const SANDBOX_LOG: &str = "sandbox_log";

/// [`machine_log`] on the side that holds the file: a worker's root. A
/// worker started by a build that wrote no `log/worker.log` answers an
/// empty log.
pub(crate) fn machine(side: &Side<'_>, args: &SdkValue) -> Outcome {
    let Side::Worker(root) = side else {
        return Err(no_worker(None));
    };
    Window::of(args).read(&Pair::of(paths::worker_log(root)), "machine.log")
}

/// [`daemon_log`] on the side that holds the Sandbox's run folder: the
/// folder of the daemon its `store` names, or of its one daemon.
pub(crate) fn sandbox(side: &Side<'_>, args: &SdkValue) -> Outcome {
    let name = args.get_text("sandbox").unwrap_or("");
    let folder = layerfs_sandbox::route::inspect::run_folder(side, name)?;
    let daemons = folder.join("daemon");
    let folder = match args.get_text("store") {
        Some(store) => {
            layerfs_home::names::StoreName::parse(store)?;
            let daemon = daemons.join(store);
            if !daemon.is_dir() {
                return Err(refused(
                    "NoSuchSandbox",
                    format!("Sandbox {name} runs no daemon of Store {store} on this machine"),
                ));
            }
            daemon
        }
        None => {
            let mut stores = paths::names(&daemons).unwrap_or_default();
            stores.retain(|store| daemons.join(store).is_dir());
            match stores.as_slice() {
                [] => folder,
                [one] => daemons.join(one),
                several => {
                    let fix = format!(
                        "layerfs sandbox log {} --store {}",
                        shell_word(name),
                        shell_word(&several[0])
                    );
                    let refusal = refused(
                        "InvalidInput",
                        format!(
                            "Sandbox {name} runs a daemon of each of the Stores {}: name one with --store",
                            several.join(", ")
                        ),
                    );
                    return Err(layerfs_home::reply::outcome::with_fix(refusal, fix));
                }
            }
        }
    };
    Window::of(args).read(&Pair::of(folder.join(DAEMON_LOG)), "sandbox.log")
}
