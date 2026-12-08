//! The doctors' answer (layerfs-project#227 §3.2): every doctor walks the
//! one node tree (`layerfs_inspect::doctor::walk`) from its own node, and
//! answers the short form (`{"ok":true}` when every node is `ok` or
//! `notice`, otherwise the nested path to each node that is not, each with
//! `status`, `check`, `message` and `fix`), or with `--detail` the long
//! form (every walked node with its status, rollup, evidence, remedy or
//! `no_fix_reason`; `observed_at` and `took_ms` at the root). Both are made
//! by `layerfs_inspect::doctor::answer`, which this hands the [`argv`]
//! deriver, so a remedy's shell line is the call table's own. A node is
//! keyed by its kind word and nests its children in lists named by kind.
//!
//! A doctor changes nothing and exits 0 once its report is made; only a
//! node it cannot find is a refusal. The shell's `--fail-on` exits 1 when
//! the answer's rollup reaches the status it names. Each finished node is
//! one progress event `{ phase, done, total, node }`, except under `backup
//! doctor`, whose row declares no progress.
use crate::dispatch::answer::argv::argv;
use crate::dispatch::{Context, Form};
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::Outcome;
use layerfs_inspect::doctor::probe::Options;
use layerfs_inspect::doctor::remedy::Step;
use layerfs_inspect::doctor::{answer, walk};
use layerfs_inspect::node::kind::{Id, Kind};
use layerfs_protocol::sdk::SdkValue;

/// The answer of a doctor whose node is of kind `word`, with the lists of
/// nodes directly under it. The run function makes both forms (§3.2).
macro_rules! doctor_form {
    ($word:literal, [$($list:literal),*]) => {
        Form::of(
            &[],
            &[
                "ok", $word, "id", "status", "check", "message", "fix", "blocked_by", "reason",
                $($list),*
            ],
            &[
                "ok", $word, "id", "status", "rollup", "check", "message", "fix", "evidence",
                "remedy", "no_fix_reason", "blocked_by", "reason", "observed_at", "took_ms",
                $($list),*
            ],
        )
        .made()
    };
}

/// `home.doctor`: the home, then its machines, Stores and buckets.
pub(crate) const HOME: Form = doctor_form!("home", ["machines", "stores", "buckets"]);
/// `machine.doctor`: a machine, then its worker, Sandboxes and the
/// PostgreSQL Stores it reaches.
pub(crate) const MACHINE: Form = doctor_form!("machine", ["workers", "sandboxes", "store_reaches"]);
/// `store.doctor`: a Store, then its projects (and with `--machine`, its
/// reach from that machine).
pub(crate) const STORE: Form = doctor_form!("store", ["store_reaches", "projects"]);
/// `sandbox.doctor`: a Sandbox, then its daemons (and their Workspaces).
pub(crate) const SANDBOX: Form = doctor_form!("sandbox", ["daemons"]);
/// `project.doctor`: one project, which has nothing under it.
pub(crate) const PROJECT: Form = doctor_form!("project", []);
/// `backup.doctor`: one bucket, which has nothing under it.
pub(crate) const BUCKET: Form = doctor_form!("bucket", []);
/// `workspace.doctor`: one Workspace, which has nothing under it.
pub(crate) const WORKSPACE: Form = doctor_form!("workspace", []);

/// The options of a doctor call: `--full` (D3) where its entry takes it.
pub(crate) fn options(args: &SdkValue) -> Options {
    Options {
        full: args.get("full") == Some(&SdkValue::Bool(true)),
        ..Options::default()
    }
}

/// Runs the doctor of node `id` with `options`: the short form, or the
/// long one when the caller asked for `--detail`.
pub(crate) fn run(context: &mut Context<'_>, id: Id, options: Options) -> Outcome {
    let detail = context.detail();
    let options = Options {
        build: crate::families::home::build(),
        cancel: Some(context.stop().share()),
        ..options
    };
    let (home, events) = context.parts();
    // `backup doctor` declares no progress (its row's `progress` is false)
    let report = if id.kind == Kind::Bucket {
        let mut quiet = |_| {};
        let mut silent = Events::new(&mut quiet);
        walk::run(home, &id, &options, &mut silent)?
    } else {
        walk::run(home, &id, &options, events)?
    };
    let derive = |step: &Step| argv(crate::families::families(), step);
    Ok(match detail {
        true => answer::long(&report, &derive),
        false => answer::short(&report, &derive),
    })
}
