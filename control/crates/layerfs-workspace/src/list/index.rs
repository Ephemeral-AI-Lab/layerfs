//! Page discovery over the authoritative ID-named records. A missing index
//! (including a read-only home) costs a scan, keeping only the next page's keys.
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod cache;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod flat;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod sort;

use layerfs_home::reply::outcome::failed;
use layerfs_protocol::sdk::SdkRefusal;
use layerfs_sandbox::record::WorkspaceRecord;
use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

type Result<T> = std::result::Result<T, SdkRefusal>;

fn key(record: &WorkspaceRecord) -> &str {
    record.name().or(record.path()).unwrap_or("")
}

/// `remaining` includes the lookahead. When it is one, only existence is
/// needed, so any qualifying record suffices, even in an unindexed Sandbox.
pub(super) fn visit(
    dir: &Path,
    after: Option<&str>,
    remaining: usize,
    matches: &dyn Fn(&WorkspaceRecord) -> bool,
    mut visit: impl FnMut(WorkspaceRecord) -> bool,
) -> Result<()> {
    let records = dir.join("workspace");
    let source = match fs::metadata(&records) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(failed(e)),
    };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(index) = cache::open(dir, &source) {
        return index.visit(&records, after, &mut visit);
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let mut builder = if remaining > 1 {
        cache::Builder::start(dir, &source)
    } else {
        None
    };
    let mut keys = BTreeSet::new();
    let entries = match fs::read_dir(&records) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(failed(error)),
    };
    for entry in entries {
        let entry = entry.map_err(failed)?;
        let Ok(file) = entry.file_name().into_string() else {
            continue;
        };
        if file.starts_with('.') || !file.ends_with(".json") {
            continue;
        }
        let Some(record) = WorkspaceRecord::read(&entry.path())? else {
            continue;
        };
        let name = key(&record);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if builder
            .as_mut()
            .is_some_and(|b| b.insert(name, &file).is_err())
        {
            builder = None;
        }
        if after.is_some_and(|a| name <= a) {
            continue;
        }
        // a filtered-out record is not one of the page's keys either: the
        // scan has read it already, so the test costs nothing here
        if !matches(&record) {
            continue;
        }
        if remaining == 1 {
            visit(record);
            return Ok(());
        }
        keys.insert((name.to_owned(), file));
        if keys.len() > remaining {
            keys.pop_last();
        }
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(builder) = builder {
        builder.finish(dir, &source);
    }
    for (_, file) in keys {
        if let Some(record) = WorkspaceRecord::read(&records.join(file))? {
            if !visit(record) {
                break;
            }
        }
    }
    Ok(())
}
