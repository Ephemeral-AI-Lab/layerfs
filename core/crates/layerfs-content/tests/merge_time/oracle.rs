//! The merge time stamp of a Branch merge rebuilt from the public `compare`
//! functions, with pass 2 done as it was before the co-walk: two tree
//! lookups (`result`, then `theirs`) per file `ours` changed. [`check`]
//! stamps a merge with `stamp_branch_merge` and holds the result to it.

use std::collections::{HashMap, HashSet};

use layerfs_content::compare::bytes::same_content;
use layerfs_content::compare::changes::ChangeWalk;
use layerfs_content::compare::{binding_changes, inode_differences, same_value, DifferenceWork};
use layerfs_content::filesystem::tree::attribute::{
    read_portable, AttributeReadWork, PortableMetadata,
};
use layerfs_content::filesystem::tree::entries::{EntryFacts, TreeTable};
use layerfs_content::filesystem::FilesystemRootId;
use layerfs_content::inode_leaf::{InodeKind, InodeMetadata, InodeValue};
use layerfs_content::merge::Rules;
use layerfs_content::{AuthenticatedObjects, ContentResult};
use layerfs_telemetry::timer::{Active, Timing, TimingScope};

use crate::model::{stamped, Store, NOW};

/// How often each branch of pass 2 decided a file.
#[derive(Clone, Copy, Debug, Default)]
pub struct Seen {
    /// Files pass 2 added to the files to stamp.
    pub stamped: u64,
    /// Files pass 1 had already marked.
    pub already: u64,
    /// Files whose bytes `ours` kept from `base`.
    pub unchanged: u64,
    /// Files the merge changed or removed.
    pub merged: u64,
    /// Of those, files whose only change is their reference count.
    pub ref_count_only: u64,
    /// Files `theirs` changed to the same bytes.
    pub converged: u64,
}

impl Seen {
    pub fn add(&mut self, other: Self) {
        self.stamped += other.stamped;
        self.already += other.already;
        self.unchanged += other.unchanged;
        self.merged += other.merged;
        self.ref_count_only += other.ref_count_only;
        self.converged += other.converged;
    }

    /// Every branch decided at least one file.
    pub fn all(&self) -> bool {
        [
            self.stamped,
            self.already,
            self.unchanged,
            self.merged,
            self.ref_count_only,
            self.converged,
        ]
        .iter()
        .all(|count| *count > 0)
    }
}

/// What the stamp must answer.
struct Expected {
    content_changed: bool,
    stamped_time: (i64, u32),
    /// Every serial whose time the stamp sets, and that time.
    times: HashMap<u64, (i64, u32)>,
    seen: Seen,
}

/// Stamps the merge of `roots` (base, ours, theirs, result) onto `ours` and
/// holds its root, `content_changed` and stamped time to the oracle.
/// Returns what the oracle's pass 2 decided.
pub fn check(
    store: &Store,
    roots: [FilesystemRootId; 4],
    derived: Option<&Rules>,
    case: &str,
) -> Seen {
    let expected = Timing::disabled("test.oracle", |timing| {
        expected(store, roots, derived, timing)
    })
    .0
    .expect("oracle");
    let (root, content_changed, stamped_time) = stamped(store, roots, derived);
    assert_eq!(
        (content_changed, stamped_time),
        (expected.content_changed, expected.stamped_time),
        "{case}: content changed and stamped time"
    );
    compare(store, roots[3], root, &expected.times, case);
    expected.seen
}

fn portable(
    reader: &dyn AuthenticatedObjects,
    value: &InodeValue,
) -> ContentResult<PortableMetadata> {
    read_portable(
        reader,
        value.metadata_root,
        value.kind,
        &mut AttributeReadWork::default(),
    )
}

pub fn time_of(reader: &dyn AuthenticatedObjects, value: &InodeValue) -> ContentResult<(i64, u32)> {
    let metadata = portable(reader, value)?;
    Ok((metadata.mtime_seconds, metadata.mtime_nanoseconds))
}

fn same(
    reader: &dyn AuthenticatedObjects,
    timing: &TimingScope<'_, Active>,
    left: &InodeValue,
    right: &InodeValue,
) -> ContentResult<bool> {
    same_content(reader, left, right, u64::MAX, timing.child("bytes"))
}

fn expected(
    store: &Store,
    roots: [FilesystemRootId; 4],
    derived: Option<&Rules>,
    timing: &TimingScope<'_, Active>,
) -> ContentResult<Expected> {
    let reader: &dyn AuthenticatedObjects = store;
    let [base, before, theirs, after] = roots;
    let mut expected = Expected {
        content_changed: false,
        stamped_time: NOW,
        times: HashMap::new(),
        seen: Seen::default(),
    };
    if before == after {
        return Ok(expected);
    }
    let (ours, result) = (
        TreeTable::open(reader, before)?,
        TreeTable::open(reader, after)?,
    );
    // Pass 1: the files the merge changed against `ours`, and the files and
    // folders that keep `ours`' time.
    let mut changed: HashMap<u64, InodeValue> = HashMap::new();
    let mut times: HashMap<u64, (i64, u32)> = HashMap::new();
    let mut directories: Vec<(InodeValue, InodeValue)> = Vec::new();
    inode_differences(
        reader,
        Some(&ours),
        &result,
        &mut DifferenceWork::default(),
        |serial, old, new| {
            let Some(new) = new else {
                return Ok(());
            };
            if new.kind == InodeKind::Directory {
                if let Some(old) = old.filter(|old| old.kind == InodeKind::Directory) {
                    if old.content_root != new.content_root {
                        directories.push((*old, *new));
                    } else if old.metadata_root != new.metadata_root {
                        times.insert(serial, time_of(reader, old)?);
                    }
                }
                return Ok(());
            }
            if let Some(old) = old.filter(|old| old.kind == new.kind) {
                if same(reader, timing, old, new)? {
                    if old.metadata_root != new.metadata_root && !changed.contains_key(&serial) {
                        times.insert(serial, time_of(reader, old)?);
                    }
                    return Ok(());
                }
            }
            changed.insert(serial, *new);
            Ok(())
        },
    )?;
    // A name of a changed folder bound to another file with other bytes.
    while let Some((old, new)) = directories.pop() {
        let mut rebound = Vec::new();
        binding_changes(
            reader,
            Some(old.content_root),
            Some(new.content_root),
            &mut DifferenceWork::default(),
            |_, left, right| {
                if let (Some(left), Some(right)) = (left, right) {
                    rebound.push((left, right));
                }
                Ok(())
            },
        )?;
        for (left, right) in rebound {
            let (Some(old), Some(new)) = (ours.value(reader, left)?, result.value(reader, right)?)
            else {
                panic!("a binding without a value");
            };
            if new.kind == InodeKind::Directory {
                if old.kind == InodeKind::Directory && old.content_root != new.content_root {
                    directories.push((old, new));
                }
            } else if !same(reader, timing, &old, &new)? {
                changed.insert(right, new);
            }
        }
    }
    expected.content_changed = !changed.is_empty();
    let base_tree = TreeTable::open(reader, base)?;
    let derived_serials = match derived {
        Some(rules) if expected.content_changed && !rules.is_empty() => {
            derived_files(reader, &base_tree, &result, rules)?
        }
        _ => HashSet::new(),
    };
    if expected.content_changed && !derived_serials.is_empty() && base != before {
        let theirs = TreeTable::open(reader, theirs)?;
        expected.seen = pass_two_by_lookups(
            reader,
            timing,
            [&base_tree, &ours, &result, &theirs],
            &mut changed,
        )?;
    }
    // The merge clock, moved past the latest changed time; derived files
    // stay strictly below it.
    let mut latest = None;
    for value in changed.values() {
        latest = latest.max(Some(time_of(reader, value)?));
    }
    let mut effective = NOW;
    if let Some(latest) = latest.filter(|latest| *latest >= NOW) {
        effective = (latest.0.saturating_add(1), 0);
    }
    for (serial, value) in &changed {
        if !derived_serials.contains(serial) {
            times.insert(*serial, effective);
        } else if time_of(reader, value)? >= effective {
            times.insert(*serial, (effective.0.saturating_sub(1), 0));
        }
    }
    expected.stamped_time = effective;
    expected.times = times;
    Ok(expected)
}

/// The files the `/.lww` rules match among those `base`→`result` changed,
/// less those also bound at a path they do not match.
fn derived_files(
    reader: &dyn AuthenticatedObjects,
    base: &TreeTable,
    result: &TreeTable,
    rules: &Rules,
) -> ContentResult<HashSet<u64>> {
    let (mut matched, mut other) = (HashSet::new(), HashSet::new());
    let mut walk = ChangeWalk::full(reader, base, result, None)?;
    while let Some(pair) = walk.next_pair()? {
        let (path, left, right) = &pair;
        if let Some(entry) = right
            .as_ref()
            .filter(|entry| entry.value.kind != InodeKind::Directory)
        {
            if rules.matching(path).is_some() {
                matched.insert(entry.serial);
            } else {
                other.insert(entry.serial);
            }
        }
        let directory = |side: &Option<EntryFacts>| {
            side.as_ref()
                .is_some_and(|entry| entry.value.kind == InodeKind::Directory)
        };
        if directory(left) || directory(right) {
            walk.enter(&pair)?;
        }
    }
    matched.retain(|serial| !other.contains(serial));
    Ok(matched)
}

/// Pass 2 as it was: every file `ours` changed from `base` that the result
/// holds exactly as `ours` does, unless `theirs` holds the same bytes, found
/// by looking it up in `result` and `theirs`.
fn pass_two_by_lookups(
    reader: &dyn AuthenticatedObjects,
    timing: &TimingScope<'_, Active>,
    [base, ours, result, theirs]: [&TreeTable; 4],
    changed: &mut HashMap<u64, InodeValue>,
) -> ContentResult<Seen> {
    let mut seen = Seen::default();
    inode_differences(
        reader,
        Some(base),
        ours,
        &mut DifferenceWork::default(),
        |serial, base_value, ours_value| {
            let Some(ours_value) = ours_value else {
                return Ok(());
            };
            if ours_value.kind == InodeKind::Directory {
                return Ok(());
            }
            if changed.contains_key(&serial) {
                seen.already += 1;
                return Ok(());
            }
            let changed_from_base = match base_value.filter(|base| base.kind == ours_value.kind) {
                Some(base) => !same(reader, timing, base, ours_value)?,
                None => true,
            };
            if !changed_from_base {
                seen.unchanged += 1;
                return Ok(());
            }
            let Some(merged) = result.value(reader, serial)? else {
                seen.merged += 1;
                return Ok(());
            };
            if merged != *ours_value {
                seen.merged += 1;
                seen.ref_count_only += u64::from(same_value(&merged, ours_value));
                return Ok(());
            }
            if let Some(incoming) = theirs.value(reader, serial)? {
                if incoming.kind == ours_value.kind && same(reader, timing, ours_value, &incoming)?
                {
                    seen.converged += 1;
                    return Ok(());
                }
            }
            changed.insert(serial, merged);
            seen.stamped += 1;
            Ok(())
        },
    )?;
    Ok(seen)
}

/// The stamped root differs from the merge result only in the times the
/// oracle names: same serials, kinds, contents, reference counts, modes and
/// metadata form.
pub fn compare(
    store: &Store,
    result: FilesystemRootId,
    stamped: FilesystemRootId,
    times: &HashMap<u64, (i64, u32)>,
    case: &str,
) {
    let reader: &dyn AuthenticatedObjects = store;
    let (result, stamped) = (
        TreeTable::open(reader, result).expect("result"),
        TreeTable::open(reader, stamped).expect("stamped"),
    );
    let mut rewritten = HashSet::new();
    inode_differences(
        reader,
        Some(&result),
        &stamped,
        &mut DifferenceWork::default(),
        |serial, before, after| {
            let (Some(before), Some(after)) = (before, after) else {
                panic!("{case}: the stamp added or removed serial {serial}");
            };
            assert_eq!(
                (before.kind, before.content_root, before.namespace_ref_count),
                (after.kind, after.content_root, after.namespace_ref_count),
                "{case}: serial {serial}"
            );
            assert_eq!(
                matches!(before.metadata_root, InodeMetadata::Inline(_)),
                matches!(after.metadata_root, InodeMetadata::Inline(_)),
                "{case}: serial {serial} metadata form"
            );
            let (old, new) = (portable(reader, before)?, portable(reader, after)?);
            assert_eq!(old.mode, new.mode, "{case}: serial {serial} mode");
            assert_eq!(
                Some(&(new.mtime_seconds, new.mtime_nanoseconds)),
                times.get(&serial),
                "{case}: serial {serial} time"
            );
            rewritten.insert(serial);
            Ok(())
        },
    )
    .expect("difference");
    for (serial, time) in times {
        if !rewritten.contains(serial) {
            let value = result
                .value(reader, *serial)
                .expect("value")
                .expect("a serial the oracle times is in the result");
            assert_eq!(
                time_of(reader, &value).expect("time"),
                *time,
                "{case}: serial {serial} keeps its time"
            );
        }
    }
}
