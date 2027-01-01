//! Refuse new work on removed platforms before home creation, locks, or
//! dispatch. Read-only inspection and explicit teardown retain their routes.
//! This also runs in builds without machine adapters, so a recorded worker or
//! a daemon cannot bypass the product policy. Each table entry
//! says which [`Policy`] checks it, so no call name is written here.
use layerfs_home::reply::outcome::refused;
use layerfs_machine::record::machine::MachineRecord;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::record::SandboxRecord;
use layerfs_store::admin::record::store::{StoreKind, StoreRecord};
use std::path::Path;

type Result = std::result::Result<(), SdkRefusal>;

/// What of a call must not be on a removed platform; its table entry says
/// which. Each variant names the argument that holds the thing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Policy {
    /// Nothing: a read, or an explicit teardown.
    None,
    /// The platform this argument names.
    Platform(&'static str),
    /// The machine this argument names.
    Machine(&'static str),
    /// The Store this argument names, and its machine.
    Store(&'static str),
    /// The project this argument names: its Store and that Store's machine.
    Project(&'static str),
    /// The Sandbox this argument names: its platform, machine and its
    /// daemons' Stores.
    Sandbox(&'static str),
    /// The Sandbox of the Workspace (`<sandbox>:<workspace>`) this argument names.
    Workspace(&'static str),
    /// A mount (records layout 4): the Sandbox the first argument names,
    /// then the project the second names, both before any effect.
    Mount(&'static str, &'static str),
    /// A new Sandbox: its `machine` when given (records layout 4: it is
    /// bound to no project).
    NewSandbox,
    /// A Store's move to a machine: the Store this argument names, the
    /// machines of a move it left unfinished, and the `machine` it goes to.
    TransferTo(&'static str),
}

fn platform(name: &str) -> Result {
    match layerfs_machine::table::removed::removed_reason(name) {
        Some(reason) => Err(refused("Unsupported", reason)),
        None => Ok(()),
    }
}

fn machine(home: &Path, name: &str) -> Result {
    layerfs_home::names::MachineName::parse(name)?;
    if let Some(record) = MachineRecord::read(home, name)? {
        platform(record.platform_name().unwrap_or(""))?;
    }
    Ok(())
}

fn store(home: &Path, name: &str) -> Result {
    layerfs_home::names::StoreName::parse(name)?;
    if let Some(record) = StoreRecord::read(home, name)? {
        if record.store_ref()?.kind() == StoreKind::Sqlite {
            machine(home, record.store_ref()?.machine()?)?;
        }
    }
    Ok(())
}

fn project(home: &Path, name: &str) -> Result {
    if let Some((store_name, _)) = name.split_once('/') {
        store(home, store_name)?;
    }
    Ok(())
}

/// The Sandbox's record, on a platform and machine allowed here. The Stores
/// its daemons serve are not looked at.
fn sandbox_host(home: &Path, name: &str) -> std::result::Result<Option<SandboxRecord>, SdkRefusal> {
    layerfs_home::names::SandboxName::parse(name)?;
    let record = SandboxRecord::read(home, name)?;
    if let Some(record) = &record {
        // A saved daemon still names its platform if the machine record is gone.
        platform(record.platform().unwrap_or(""))?;
        machine(home, record.machine())?;
    }
    Ok(record)
}

fn sandbox(home: &Path, name: &str) -> Result {
    // records layout 4: the Stores its daemons serve
    for name in sandbox_host(home, name)?
        .iter()
        .flat_map(SandboxRecord::stores)
    {
        store(home, &name)?;
    }
    Ok(())
}

fn transfer(home: &Path, name: &str) -> Result {
    store(home, name)?;
    if let Some(record) = StoreRecord::read(home, name)? {
        // A new transfer must not implicitly retire a historical copy on a
        // machine of a removed platform before it checks the newly selected destination.
        for left in layerfs_store::backend::sqlite::move_leftover::leftover(&record) {
            machine(home, &left.from)?;
            machine(home, &left.to)?;
        }
    }
    Ok(())
}

/// Checks the fully validated public call, independent of front end or features.
pub(crate) fn check(home: &Path, policy: Policy, args: &SdkValue) -> Result {
    let text = |field| args.get_text(field).unwrap_or("");
    match policy {
        Policy::None => Ok(()),
        Policy::Platform(field) => platform(text(field)),
        Policy::Machine(field) => machine(home, text(field)),
        Policy::Store(field) => store(home, text(field)),
        Policy::Project(field) => project(home, text(field)),
        Policy::Sandbox(field) => sandbox(home, text(field)),
        Policy::Mount(sandbox_field, project_field) => {
            // a host mount (`--host`) names no Sandbox: it runs on this
            // host's built-in machine. Check only the Sandbox host and the
            // mount's own Store, never unrelated Stores in the same Sandbox.
            if let Some(name) = args.get_text(sandbox_field) {
                sandbox_host(home, name)?;
            }
            project(home, text(project_field))
        }
        Policy::Workspace(field) => match text(field).split_once(':') {
            // Check only the Sandbox host; a broken unrelated Store in the same
            // Sandbox must never block this Workspace's exec or commit (#546).
            Some((name, _)) => sandbox_host(home, name).map(drop),
            None => Ok(()),
        },
        Policy::NewSandbox => match args.get_text("machine") {
            Some(name) => machine(home, name),
            None => Ok(()),
        },
        Policy::TransferTo(field) => {
            machine(home, text("machine"))?;
            transfer(home, text(field))
        }
    }
}
