//! Remedies (layerfs-project#227 §2.4, D6): a declared entry, never free
//! text. A remedy is emitted only when the proof table names a test that
//! reaches its finding, runs its steps and sees the node `ok`;
//! [`Remedy::proven`] gives None for any other id, and the probe then
//! answers `no_fix_reason`.
//!
//! `call` and `args` are primary (SDKs and MCP call them); the shell line
//! (`argv`) is derived from the call table in `layerfs-api`, above this
//! crate, when the answer is made.
use layerfs_protocol::sdk::SdkValue;

/// How much a step changes (today's vocabulary).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Safety {
    /// Reads only.
    Read,
    /// Changes nothing anyone is using.
    Safe,
    /// Interrupts something (ends an admission, stops a Sandbox).
    Disruptive,
    /// Loses data (uncommitted changes, a Store's content).
    Destructive,
}

impl Safety {
    /// Its word.
    pub fn word(self) -> &'static str {
        match self {
            Safety::Read => "read",
            Safety::Safe => "safe",
            Safety::Disruptive => "disruptive",
            Safety::Destructive => "destructive",
        }
    }
}

/// One step: a call of the call table with its arguments.
#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    /// The call, `<family>.<verb>` as `calls.json` names it
    /// (`store.repair-mount-holders`).
    pub call: &'static str,
    /// Its arguments, keyed as the call table declares them, filled only
    /// from names the doctor observed.
    pub args: SdkValue,
    /// What it changes.
    pub safety: Safety,
}

/// A proven remedy.
#[derive(Clone, Debug, PartialEq)]
pub struct Remedy {
    /// Its id, a key of [`PROOFS`].
    pub id: &'static str,
    /// Its steps, in order.
    pub steps: Vec<Step>,
    /// What is lost or interrupted, filled from the evidence.
    pub impact: String,
    /// The test that proves it, from [`PROOFS`].
    pub proven_by: &'static str,
}

impl Remedy {
    /// The remedy `id` with `steps`, when [`PROOFS`] names its proof; None
    /// otherwise (D6).
    pub fn proven(id: &'static str, steps: Vec<Step>, impact: impl Into<String>) -> Option<Self> {
        let proof = PROOFS.iter().find(|proof| proof.remedy == id)?;
        Some(Remedy {
            id,
            steps,
            impact: impact.into(),
            proven_by: proof.test,
        })
    }

    /// Its worst step's safety.
    pub fn safety(&self) -> Safety {
        (self.steps.iter().map(|step| step.safety))
            .max()
            .unwrap_or(Safety::Read)
    }
}

/// One proof: a remedy id and the test that proves it,
/// `<path from the crate root>::<test function>`
/// (`tests/standalone/doctor_remedy_proofs.rs::store_mount_holders_settle_release`).
/// The remedy-table test fails when the file or function is absent or the
/// function is `#[ignore]`d.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Proof {
    /// The remedy's id.
    pub remedy: &'static str,
    /// Its proof test.
    pub test: &'static str,
}

/// Every proven remedy.
pub const PROOFS: &[Proof] = &[
    Proof {
        remedy: "store.mount_holders.settle_release",
        test: "tests/standalone/doctor_remedy_proofs.rs::store_mount_holders_settle_release",
    },
    Proof {
        remedy: "daemon.answer.reclaim_workspaces",
        test: "tests/standalone/doctor_remedy_proofs.rs::daemon_answer_reclaim_workspaces",
    },
];
