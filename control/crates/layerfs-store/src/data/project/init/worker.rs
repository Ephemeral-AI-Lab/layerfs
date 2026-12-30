//! What host Init shares with `project.init` (`store::project::add::add_project`,
//! `project::postgres_init`): the installed Store's locator, Init's deadline
//! and the worker's half of an Init on another machine. The 1.1 sealed
//! `project.init` into a project volume is gone (#536 step 2).
use super::super::frame::InitFrame;
use super::sqlite::ProjectAdd;
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_home::reply::values::required;
use std::path::Path;
use std::time::{Duration, Instant};

/// Where the daemon opens the installed Store inside its Sandbox.
pub const LOCATOR: &str = "/layerfs-store/global/store.sqlite";
pub fn sixteen(bytes: [u8; 32]) -> [u8; 16] {
    let mut out = [0; 16];
    out.copy_from_slice(&bytes[..16]);
    out
}

/// Init's deadline, counted from now: the caller's required `timeoutMs`, a
/// positive whole number of milliseconds. There is no default here.
pub fn deadline(timeout_ms: Option<i64>) -> Result<Instant, layerfs_protocol::sdk::SdkRefusal> {
    let Some(ms @ 1..) = timeout_ms else {
        return Err(refused(
            "InvalidInput",
            "timeoutMs is required: a positive whole number of milliseconds",
        ));
    };
    Instant::now()
        .checked_add(Duration::from_millis(ms as u64))
        .ok_or_else(|| refused("InvalidInput", "timeoutMs is too large"))
}

/// `project.init` in a worker (H11, H11a) under its `root` (checked by
/// the caller): the add of the folder copy `frame.staged` the caller sent
/// ([`super::staged`]) under the worker's own lease on the Store file under
/// its root. The caller reports the progress (#536 §10b). The copy is
/// removed when the add ends, whatever its outcome. The caller writes the
/// home's project record.
pub fn in_worker(root: &Path, frame: &InitFrame) -> Outcome {
    let staged = super::staged::folder(root, &frame.staged);
    if !staged.is_dir() {
        return Err(refused(
            "NotFound",
            format!("no folder copy at {}", staged.display()),
        ));
    }
    // held while the add reads it, so a `project delete` that settles this
    // Init meanwhile leaves the copy to it (spec v20)
    let Some(_held) = super::staged::hold(&staged)? else {
        return Err(refused(
            "Failed",
            format!("the folder copy at {} is being removed", staged.display()),
        ));
    };
    let add = || {
        // The caller counted what it sent; the copy must hold exactly that
        // before the add changes the Store or an entry. A copy that does not
        // match (a part that did not apply) is refused and removed whole.
        if let Some(expected) = frame.counts {
            let found = super::staged::counts(&staged)?;
            if found != expected {
                return Err(refused(
                    "Failed",
                    format!(
                        "the folder copy at {} holds {} entries, {} files and {} bytes; \
                         the caller sent {} entries, {} files and {} bytes: it does not \
                         match what was sent, so nothing was added",
                        staged.display(),
                        found.entries,
                        found.files,
                        found.bytes,
                        expected.entries,
                        expected.files,
                        expected.bytes,
                    ),
                ));
            }
        }
        let _lease = crate::admin::open::lease::hold_worker(root, &frame.store)?;
        let add = ProjectAdd {
            home: root.to_path_buf(),
            store: frame.store.clone(),
            name: required(frame.name.as_deref(), "name")?.to_owned(),
            source: staged.clone(),
            timeout_ms: frame.timeout_ms,
            store_record: frame.store_record.clone(),
        };
        match frame.stack {
            Some(stack) => super::sqlite::install(&add, None, stack, None),
            None => super::sqlite::add_project(&add),
        }
    };
    let added = add();
    if let Err(why) = super::staged::remove(&staged) {
        // one line of worker.log: the message names an entry of the copy,
        // whose name is the caller's and may hold a newline
        let why: String = (why.message.chars())
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        eprintln!("layerfs worker: left {}: {why}", staged.display());
    }
    added
}
