//! Page discovery over the authoritative ID-named records. Each listing
//! scans the Sandbox's record folder once and keeps, in `(name, file)`
//! order, only the records the page may still take: at most `remaining`,
//! and none past the one whose lower-bound bytes already fill the page's
//! `room` (and the lookahead after it). A kept record is held as its
//! [`Projected`] row fields, read once, while the held ones stay within
//! [`HELD_BYTES`]; past that only its file is kept and read again when
//! emitted, refused when its key changed in between, or when it is gone
//! and records after it were left out by their bytes.
use layerfs_home::reply::outcome::{failed, refused};
use layerfs_protocol::sdk::SdkRefusal;
use layerfs_sandbox::record::WorkspaceRecord;
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// The most text the parsed records one listing holds may carry.
const HELD_BYTES: usize = 2 * super::PAGE_BYTES;

/// The fields of a Workspace record its row shows. A record is projected
/// when it is read, so its unknown fields are not kept.
pub(super) struct Projected {
    pub(super) name: Option<String>,
    pub(super) id: Option<String>,
    pub(super) qualified: Option<String>,
    pub(super) branch: Option<String>,
    pub(super) path: Option<String>,
    pub(super) created: Option<i64>,
    pub(super) caller: Option<String>,
}

impl Projected {
    pub(super) fn of(record: &WorkspaceRecord) -> Self {
        let text = |text: Option<&str>| text.map(str::to_owned);
        Self {
            name: text(record.name()),
            id: text(record.id()),
            qualified: record.qualified(),
            branch: text(record.branch()),
            path: text(record.path()),
            created: record.created(),
            caller: text(record.caller()),
        }
    }

    /// Its place in page order: its name, or its path when it has none (a
    /// record from before every Workspace had a name).
    pub(super) fn key(&self) -> &str {
        self.name.as_deref().or(self.path.as_deref()).unwrap_or("")
    }

    /// The text it holds, each field printed whole in its row: a lower
    /// bound of the row's bytes.
    fn size(&self) -> usize {
        let all = [&self.name, &self.id, &self.qualified];
        let more = [&self.branch, &self.path, &self.caller];
        all.into_iter().chain(more).flatten().map(String::len).sum()
    }
}

fn read(path: &Path) -> Result<Option<Projected>> {
    Ok(WorkspaceRecord::read(path)?.as_ref().map(Projected::of))
}

/// Calls `visit` on each record of Sandbox folder `dir` after `after` that
/// `matches`, in page order, until it answers false. `remaining` includes
/// the lookahead; when it is one, only existence is needed, so the first
/// qualifying record is visited and nothing is kept.
pub(super) fn visit(
    dir: &Path,
    (after, remaining, room): (Option<&str>, usize, usize),
    matches: &dyn Fn(&Projected) -> bool,
    mut visit: impl FnMut(Projected) -> bool,
) -> Result<()> {
    let records = dir.join("workspace");
    let entries = match fs::read_dir(&records) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(failed(error)),
    };
    let mut kept: BTreeMap<(String, String), (usize, Option<Projected>)> = BTreeMap::new();
    // the kept records' lower-bound bytes, and the held ones' text
    let (mut least, mut held, mut pruned) = (0, 0, false);
    for entry in entries {
        let entry = entry.map_err(failed)?;
        let Ok(file) = entry.file_name().into_string() else {
            continue;
        };
        if file.starts_with('.') || !file.ends_with(".json") {
            continue;
        }
        let Some(record) = read(&entry.path())? else {
            continue;
        };
        if after.is_some_and(|a| record.key() <= a) || !matches(&record) {
            continue;
        }
        if remaining == 1 {
            visit(record);
            return Ok(());
        }
        let (name, bytes) = (record.key().to_owned(), record.size());
        let record = (held + bytes <= HELD_BYTES).then(|| {
            held += bytes;
            record
        });
        least += bytes;
        kept.insert((name, file), (bytes, record));
        loop {
            let last_two: usize = kept.values().rev().take(2).map(|(b, _)| b).sum();
            let over = least - last_two > room;
            if kept.len() <= remaining && !over {
                break;
            }
            pruned |= over;
            if let Some((_, (bytes, record))) = kept.pop_last() {
                least -= bytes;
                held -= record.map_or(0, |_| bytes);
            }
        }
    }
    let changed = || {
        refused(
            "Failed",
            "workspace.list: mount record changed during listing",
        )
    };
    for ((name, file), (_, record)) in kept {
        let record = match record {
            Some(record) => record,
            // gone: a record left out by the bytes kept for it may be due
            None => match read(&records.join(file))? {
                Some(record) if record.key() != name => return Err(changed()),
                Some(record) if matches(&record) => record,
                None if pruned => return Err(changed()),
                _ => continue,
            },
        };
        if !visit(record) {
            break;
        }
    }
    Ok(())
}
