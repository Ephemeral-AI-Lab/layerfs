//! Current attribute overrides by serial, bounded to one offered directory page.
use crate::{
    db::integer, inode, Generation, Inode, KernelDirectoryAttribute,
    KernelDirectoryAttributeCandidate, KernelDirectoryAttributeScope, KernelDirectoryPage, Overlay,
    OverlayError, OverlayResult, StatementKind, PAGE_ROWS,
};

/// One seek by serial in the existing (inode,generation) primary key. The
/// fixed statement accepts one bounded JSON array of nonnegative integers.
const INODES: &str = "SELECT i.inode,i.kind,i.mode,i.mtime_seconds,i.mtime_nanoseconds,i.nlink,
    i.size,i.inherited_cutoff,i.born,i.entries
    FROM json_each(?1) AS requested JOIN fs_inode i ON i.inode=requested.value
    AND i.generation=(SELECT max(j.generation) FROM fs_inode j
        WHERE j.inode=requested.value AND j.generation>?2 AND j.generation<=?3)";

/// Single-generation form when `active == installed + 1`: only `active` lies
/// in `(installed, active]`, so no correlated `max(j.generation)` scan runs.
const INODES_OWN: &str = "SELECT i.inode,i.kind,i.mode,i.mtime_seconds,i.mtime_nanoseconds,i.nlink,
    i.size,i.inherited_cutoff,i.born,i.entries
    FROM json_each(?1) AS requested JOIN fs_inode i ON i.inode=requested.value
    AND i.generation=?2";

/// On concurrent publication only, check effective bindings against the
/// immutable names the directory already read. A NULL binding with a local
/// row is a whiteout; it is never equivalent to an absent local row.
const BINDINGS: &str = "SELECT requested.key,e.generation,e.inode
    FROM json_each(?1) AS requested
    LEFT JOIN fs_entry e ON e.parent=?2 AND e.name=unhex(requested.value)
    AND e.generation=(SELECT max(j.generation) FROM fs_entry j
        WHERE j.parent=?2 AND j.name=unhex(requested.value)
        AND j.generation>?3 AND j.generation<=?4)";

fn names_json(entries: &[KernelDirectoryAttributeCandidate]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let bytes = entries
        .iter()
        .map(|entry| entry.name.len() * 2 + 3)
        .sum::<usize>();
    let mut out = String::with_capacity(2 + bytes);
    out.push('[');
    for (index, entry) in entries.iter().enumerate() {
        if index != 0 {
            out.push(',');
        }
        out.push('"');
        for &byte in &entry.name {
            out.push(char::from(HEX[(byte >> 4) as usize]));
            out.push(char::from(HEX[(byte & 15) as usize]));
        }
        out.push('"');
    }
    out.push(']');
    out
}

impl Overlay {
    fn kernel_directory_inode_rows(
        &self,
        serials: &[u64],
        active: Generation,
        installed: i64,
    ) -> OverlayResult<Vec<(u64, Inode)>> {
        if serials.is_empty() {
            return Ok(Vec::new());
        }
        if serials.len() > PAGE_ROWS || !serials.windows(2).all(|pair| pair[0] < pair[1]) {
            return Err(OverlayError::Invalid("directory inode batch"));
        }
        let touched = self.touched.borrow();
        let mut filtered = Vec::new();
        for &serial in serials {
            if touched.inode(integer(serial)?) {
                filtered.push(serial);
            }
        }
        drop(touched);
        if filtered.is_empty() {
            return Ok(Vec::new());
        }
        let requested = inode::serials_json(&filtered)?;
        let single = installed.checked_add(1) == Some(active.0);
        let bound: [&dyn rusqlite::ToSql; 3] = if single {
            [&requested, &active.0, &installed]
        } else {
            [&requested, &installed, &active.0]
        };
        let (sql, bound) = if single {
            (INODES_OWN, &bound[..2])
        } else {
            (INODES, &bound[..])
        };
        let mut rows = self.query(
            StatementKind::Inode,
            sql,
            bound,
            requested.len() as u64 + 16,
            |row| inode::decode(row).map(|inode| (inode.serial, inode)),
        )?;
        rows.sort_unstable_by_key(|row| row.0);
        Ok(rows)
    }

    /// Extend the already-read page while its original owner visit still
    /// holds the view. Its merged immutable names came from the resident cache.
    pub fn fill_kernel_directory_inodes(
        &self,
        page: &mut KernelDirectoryPage,
        serials: &[u64],
    ) -> OverlayResult<()> {
        let Some(scope) = page.attributes else {
            return Ok(());
        };
        let state = self.live()?;
        if state.base_root != scope.root
            || state.installed != scope.installed
            || state.revision != scope.revision
            || scope.directory.mount.engine != self.identity
        {
            return Err(OverlayError::Stale);
        }
        let added = self.kernel_directory_inode_rows(serials, state.active, state.installed)?;
        if !added.is_empty() {
            page.local_inodes.extend(added);
            page.local_inodes.sort_unstable_by_key(|row| row.0);
        }
        Ok(())
    }

    /// A cold continuation after the Store reader was returned. Unrelated
    /// publication can keep all offered bindings. Never infer a binding from
    /// an older committed root after installation.
    pub fn read_kernel_directory_attributes(
        &self,
        scope: KernelDirectoryAttributeScope,
        entries: &[KernelDirectoryAttributeCandidate],
    ) -> OverlayResult<Vec<KernelDirectoryAttribute>> {
        use KernelDirectoryAttribute::{Inherited, Local, Unverified};
        if entries.len() > PAGE_ROWS
            || entries
                .iter()
                .any(|entry| entry.serial == 0 || entry.name.is_empty() || entry.name.len() > 255)
        {
            return Err(OverlayError::Invalid("directory attribute batch"));
        }
        let directory = scope.directory;
        let (state, floor) =
            self.directory_fence(directory.mount, directory.serial, directory.owner, true)?;
        if floor != scope.floor {
            return Err(OverlayError::Stale);
        }
        if state.base_root != scope.root || state.installed != scope.installed {
            return Ok(entries.iter().map(|_| Unverified).collect());
        }
        let mut verified = vec![true; entries.len()];
        let parent_touched = state.revision != scope.revision
            && self.touched.borrow().parent(integer(directory.serial)?);
        if parent_touched {
            let names = names_json(entries);
            let bindings = self.query(
                StatementKind::DirectoryEntry,
                BINDINGS,
                &[
                    &names,
                    &integer(directory.serial)?,
                    &state.installed,
                    &state.active.0,
                ],
                names.len() as u64 + 24,
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, Option<i64>>(1)?,
                        inode::optional_serial(row.get(2)?, 2)?,
                    ))
                },
            )?;
            verified.fill(false);
            for (index, generation, serial) in bindings {
                let index = usize::try_from(index)
                    .map_err(|_| OverlayError::Invalid("directory attribute index"))?;
                let entry = entries
                    .get(index)
                    .ok_or(OverlayError::Invalid("directory attribute index"))?;
                verified[index] = if generation.is_some() {
                    serial == Some(entry.serial)
                } else {
                    entry.inherited_binding
                };
            }
        }
        let mut serials: Vec<_> = entries
            .iter()
            .zip(&verified)
            .filter_map(|(entry, &verified)| verified.then_some(entry.serial))
            .collect();
        serials.sort_unstable();
        serials.dedup();
        let rows = self.kernel_directory_inode_rows(&serials, state.active, state.installed)?;
        Ok(entries
            .iter()
            .zip(verified)
            .map(|(entry, verified)| {
                if !verified {
                    return Unverified;
                }
                match rows.binary_search_by_key(&entry.serial, |row| row.0) {
                    Ok(index) if rows[index].1.nlink == 0 => Unverified,
                    Ok(index) => Local(rows[index].1.clone()),
                    Err(_) => Inherited,
                }
            })
            .collect())
    }
}
