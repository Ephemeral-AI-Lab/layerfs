//! Current attribute overrides by serial, bounded to one offered directory page.
use crate::{
    db::integer, inode, Generation, Inode, KernelDirectoryAttribute,
    KernelDirectoryAttributeCandidate, KernelDirectoryAttributeScope, KernelDirectoryPage, Overlay,
    OverlayError, OverlayResult, StatementKind, PAGE_ROWS,
};

/// One seek by serial in the existing (inode,generation) primary key. The
/// fixed statement accepts one bounded JSON array of nonnegative integers.
const INODES: &str = "SELECT i.inode,i.kind,i.mode,i.mtime_seconds,i.mtime_nanoseconds,i.nlink,
    i.size,i.inherited_cutoff,i.born,i.entries,i.subdirs
    FROM json_each(?1) AS requested JOIN fs_inode i ON i.inode=requested.value
    AND i.generation=(SELECT max(j.generation) FROM fs_inode j
        WHERE j.inode=requested.value AND j.generation>?2 AND j.generation<=?3)";

/// One seek by serial in the orphan domain (`generation = -1`) for materialized
/// orphans held in `open.orphans`, matching `Overlay::orphan_inode`.
const ORPHAN_INODES: &str =
    "SELECT i.inode,i.kind,i.mode,i.mtime_seconds,i.mtime_nanoseconds,i.nlink,
    i.size,i.inherited_cutoff,i.born,i.entries,i.subdirs
    FROM json_each(?1) AS requested JOIN fs_inode i ON i.inode=requested.value
    AND i.generation=-1";

/// On concurrent publication only, check effective bindings against the
/// immutable names the directory already read. A NULL binding with a local
/// row is a whiteout; it is never equivalent to an absent local row.
const BINDINGS: &str = "SELECT requested.key,e.generation,e.inode
    FROM json_each(?1) AS requested
    LEFT JOIN fs_entry e ON e.parent=?2 AND e.name=unhex(requested.value)
    AND e.generation=(SELECT max(j.generation) FROM fs_entry j
        WHERE j.parent=?2 AND j.name=unhex(requested.value)
        AND j.generation>?3 AND j.generation<=?4)";

fn serials_json(serials: &[u64]) -> OverlayResult<String> {
    let mut out = String::from("[");
    for (index, &serial) in serials.iter().enumerate() {
        if index != 0 {
            out.push(',');
        }
        out.push_str(&integer(serial)?.to_string());
    }
    out.push(']');
    Ok(out)
}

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
        let mut rows = Vec::new();
        let mut materialized_orphans = Vec::new();
        let mut remaining = Vec::new();
        if self.orphan_seen.get() {
            let open = self.open.borrow();
            for &serial in serials {
                let key = integer(serial)?;
                if open.orphans.owners.rows.contains_key(&key) {
                    if let Some(inode) = open.orphans.deferred_inode(key) {
                        rows.push((serial, inode.clone()));
                    } else {
                        materialized_orphans.push(serial);
                    }
                } else {
                    remaining.push(serial);
                }
            }
        } else {
            remaining.extend_from_slice(serials);
        }
        if !materialized_orphans.is_empty() {
            let requested = serials_json(&materialized_orphans)?;
            let orphan_rows = self.query(
                StatementKind::Inode,
                ORPHAN_INODES,
                &[&requested],
                requested.len() as u64 + 8,
                |row| inode::decode(row).map(|inode| (inode.serial, inode)),
            )?;
            if orphan_rows.len() != materialized_orphans.len() {
                for serial in materialized_orphans {
                    if !orphan_rows.iter().any(|(found, _)| *found == serial) {
                        remaining.push(serial);
                    }
                }
                remaining.sort_unstable();
            }
            rows.extend(orphan_rows);
        }
        if !remaining.is_empty() && self.overlay_write_seen() {
            let requested = serials_json(&remaining)?;
            let local_rows = self.query(
                StatementKind::Inode,
                INODES,
                &[&requested, &installed, &active.0],
                requested.len() as u64 + 16,
                |row| inode::decode(row).map(|inode| (inode.serial, inode)),
            )?;
            rows.extend(local_rows);
        }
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
        page.local_inodes.extend(self.kernel_directory_inode_rows(
            serials,
            state.active,
            state.installed,
        )?);
        page.local_inodes.sort_unstable_by_key(|row| row.0);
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
        if state.revision != scope.revision {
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
