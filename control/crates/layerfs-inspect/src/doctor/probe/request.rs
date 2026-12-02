//! Options, budgets and routing for individual node probes.
use super::super::verdict::Verdict;
use super::{
    bucket, daemon, home, machine, project, sandbox, store, store_reach, worker, workspace,
};
use crate::home::get::Build;
use crate::node::kind::Kind;
use crate::node::Node;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// What a doctor call asks beyond its node.
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// Every level below (`--full`, D3); else the node and its direct
    /// children.
    pub full: bool,
    /// The build making the call, which the home's and machines' daemon
    /// checks compare stamps with.
    pub build: Build<'static>,
    /// One more machine to reach a PostgreSQL Store from
    /// (`store doctor --machine`).
    pub machine: Option<String>,
    /// Set by Ctrl-C or an SDK abort: unfinished nodes become
    /// `not_checked, reason: cancelled`.
    pub cancel: Option<Arc<AtomicBool>>,
}

impl Options {
    /// Whether the walk was cancelled.
    pub fn cancelled(&self) -> bool {
        layerfs_home::cancel::requested()
            || self
                .cancel
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }
}

/// What a probe is given for one node.
pub struct Probe<'a> {
    /// The home.
    pub home: &'a Path,
    /// The node.
    pub node: &'a Node,
    /// The call's options.
    pub options: &'a Options,
    /// When its budget ends ([`budget`] from its start).
    pub deadline: Instant,
}

impl Probe<'_> {
    /// Time left, at most `maximum`.
    pub fn limit(&self, maximum: Duration) -> Duration {
        (self.deadline.saturating_duration_since(Instant::now())).min(maximum)
    }

    /// Whether its budget has run out.
    pub fn expired(&self) -> bool {
        Instant::now() >= self.deadline
    }

    /// Whether the walk was cancelled.
    pub fn cancelled(&self) -> bool {
        self.options.cancelled()
    }
}

/// A kind's probe.
pub type ProbeFn = fn(&Probe<'_>) -> Verdict;

/// The probe of `kind`.
pub fn of(kind: Kind) -> ProbeFn {
    match kind {
        Kind::Home => home::probe,
        Kind::Machine => machine::probe,
        Kind::Worker => worker::probe,
        Kind::Sandbox => sandbox::probe,
        Kind::Daemon => daemon::probe,
        Kind::Workspace => workspace::probe,
        Kind::Store => store::probe,
        Kind::StoreReach => store_reach::probe,
        Kind::Project => project::probe,
        Kind::Bucket => bucket::probe,
    }
}

/// Probes `probe.node` with its kind's probe.
pub fn probe(probe: &Probe<'_>) -> Verdict {
    of(probe.node.id.kind)(probe)
}

/// The budget of one node of `kind` (§2.3).
pub fn budget(kind: Kind) -> Duration {
    match kind {
        Kind::Sandbox | Kind::Project => Duration::from_secs(2),
        _ => Duration::from_secs(5),
    }
}
