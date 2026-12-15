//! The shared check code catalogue.
use super::super::verdict::Status;
use crate::node::kind::Kind;

/// One check code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Check {
    /// Its code, `<kind word>.<check>`.
    pub code: &'static str,
    /// The kind whose probe gives it.
    pub kind: Kind,
    /// The statuses it can give.
    pub statuses: &'static [Status],
    /// What it finds, one line.
    pub meaning: &'static str,
}

const fn check(
    code: &'static str,
    kind: Kind,
    statuses: &'static [Status],
    meaning: &'static str,
) -> Check {
    Check {
        code,
        kind,
        statuses,
        meaning,
    }
}

use Status::{Error as E, NotChecked as NC, Notice as N, Warning as W};

/// Every check code, by kind in §1.1 order, each kind's in the order its
/// probe runs them (§2.3).
pub const CHECKS: &[Check] = &[
    check("home.layout", Kind::Home, &[E], "the home's folder layout is not current"),
    check("home.record", Kind::Home, &[E], "a record cannot be read"),
    check("home.disk", Kind::Home, &[W], "under 2 GiB free at the home"),
    check("machine.provider", Kind::Machine, &[E, N], "the provider is silent, the VM missing or broken (error), or stopped (notice)"),
    check("machine.daemon", Kind::Machine, &[E, W], "the daemon beside this CLI cannot be located (error), is missing or cannot run, or is of another build (warning)"),
    check("machine.allow_other", Kind::Machine, &[N], "on WSL2, /etc/fuse.conf lacks user_allow_other, so Windows programs cannot open a host mount (--allow-other is refused)"),
    check("machine.macos_route", Kind::Machine, &[E, N], "on macOS host, NFSv3 is active instead of APFSX (notice), or macOS route environment settings are invalid, conflicting, or unsupported (error)"),
    check("machine.bundle", Kind::Machine, &[E], "the sealed bundle for this version is missing"),
    check("machine.disk", Kind::Machine, &[W], "under 2 GiB free on the data disk"),
    check("worker.answer", Kind::Worker, &[E], "the worker does not answer an authenticated hello"),
    check("worker.build", Kind::Worker, &[E], "the worker is of another build"),
    check("worker.retained", Kind::Worker, &[N], "the worker retains write records"),
    check("sandbox.runtime", Kind::Sandbox, &[E], "the runtime is not the recorded one (pid, start time, boot)"),
    check("sandbox.network", Kind::Sandbox, &[E], "a namespaces Sandbox's network is not there"),
    check("daemon.ended", Kind::Daemon, &[N], "the daemon is recorded nowhere or, on the host, its endpoint says it is gone: ended: its Workspaces are closed and it is replaced at the next mount"),
    check("daemon.answer", Kind::Daemon, &[E], "the daemon does not connect, authenticate or answer Hello"),
    check("daemon.phase", Kind::Daemon, &[W, E], "the daemon is installing or starting (warning) or retains a startup failure (error)"),
    check("daemon.store_session", Kind::Daemon, &[E], "the daemon's Store session is quarantined, uncertain or stale"),
    check("workspace.listed", Kind::Workspace, &[E], "a recorded Workspace is not listed by its daemon, or a listed one is not recorded"),
    check("workspace.root", Kind::Workspace, &[E], "the Workspace's root does not answer"),
    check("workspace.activity", Kind::Workspace, &[E], "an uncertain outcome or retained custody (Ephemeral-AI-Lab/layerfs#747)"),
    check("store.connection", Kind::Store, &[E], "the Store cannot be connected to or logged in to"),
    check("store.identity", Kind::Store, &[E], "the Store's id does not match its record"),
    check("store.format", Kind::Store, &[E], "the Store's format is not this build's"),
    check("store.mount_holders", Kind::Store, &[E, N, NC], "a mount holder this home owns is not live (error), another home's holders (notice), or more than 64 rows (not_checked, incomplete)"),
    check("store.backup", Kind::Store, &[N], "a linked bucket's backup is behind"),
    check("store.leftovers", Kind::Store, &[W], "a dead owner's operation or a leftover of an ended one waits for a maintenance call"),
    check("store_reach.connection", Kind::StoreReach, &[E], "the machine cannot reach the PostgreSQL Store"),
    check("project.record", Kind::Project, &[E], "the project's record cannot be read"),
    check("project.listed", Kind::Project, &[N], "the Store lists a project the home does not record"),
    check("project.manifest", Kind::Project, &[E], "the project's manifest is missing or incomplete (Ephemeral-AI-Lab/layerfs#749)"),
    check("bucket.reach", Kind::Bucket, &[E], "the bucket does not answer a signed request"),
    check("bucket.credentials", Kind::Bucket, &[E], "the bucket refuses the credentials"),
];

/// The check `code`, when it is one.
pub fn check_of(code: &str) -> Option<&'static Check> {
    CHECKS.iter().find(|check| check.code == code)
}
