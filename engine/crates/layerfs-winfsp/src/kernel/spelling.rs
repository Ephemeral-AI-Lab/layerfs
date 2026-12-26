//! Opt-in Windows ordinal lookup. The VFS remains byte-exact. Cache only
//! complete, small directory name sets. Larger directories stream in pages.
use super::*;
use std::collections::HashMap;
pub(super) type Names = HashMap<u64, Vec<String>>;
fn consider(found: &mut Option<String>, requested: &str, name: &str) -> Result<()> {
    if crate::native::same_name(requested, name)? && found.replace(name.to_owned()).is_some() {
        // Never choose between two different case-sensitive bindings.
        return Err(0xc0000035);
    }
    Ok(())
}
impl Kernel {
    pub(crate) fn clear_names(&self) {
        self.flags.lock().unwrap().clear();
        if let Some(cache) = &self.spellings {
            cache.lock().unwrap().clear()
        }
    }

    fn spelling(&self, cache: &Mutex<Names>, dir: Node, requested: &str) -> Result<Option<String>> {
        let mut found = None;
        if let Some(names) = cache.lock().unwrap().get(&dir.serial) {
            for name in names {
                consider(&mut found, requested, name)?
            }
            return Ok(found);
        }
        let mut page = None;
        let mut small = Some(Vec::new());
        loop {
            let mut problem = None;
            let mut last = None;
            let end = self.list(dir, page, |_, name| {
                last = Some(name.to_owned());
                if let Some(names) = &mut small {
                    if names.len() < 256 {
                        names.push(name.to_owned())
                    } else {
                        small = None
                    }
                }
                if let Err(e) = consider(&mut found, requested, name) {
                    problem = Some(e);
                    return false;
                }
                true
            })?;
            if let Some(error) = problem {
                return Err(error);
            }
            if end {
                break;
            }
            page = Some(last.ok_or(IO)?);
        }
        if let Some(names) = small {
            let mut map = cache.lock().unwrap();
            if map.len() >= 64 {
                map.clear()
            }
            map.insert(dir.serial, names);
        }
        Ok(found)
    }

    pub(crate) fn normalize(&self, path: String) -> Result<String> {
        let Some(cache) = &self.spellings else {
            return Ok(path);
        };
        if path == r"\" || path.is_empty() {
            return Ok(path);
        }
        let mut result = String::with_capacity(path.len());
        let mut parent = self.walk("")?;
        let mut parts = path
            .strip_prefix('\\')
            .ok_or(INVALID)?
            .split('\\')
            .peekable();
        while let Some(part) = parts.next() {
            if parent.node.directory == 0 || parent.node.reparse != 0 {
                return Err(0xc0000103);
            }
            let found = self.spelling(cache, parent.node, part)?;
            result.push('\\');
            let stored = found.as_deref().unwrap_or(part);
            result.push_str(stored);
            // Carry exactly one lookup forward. The last component may not
            // exist yet, and the caller owns its eventual lookup or creation.
            if parts.peek().is_some() {
                parent = self.child(parent.node.serial, stored)?;
            }
        }
        Ok(result)
    }

    pub(crate) fn rename_target(&self, old: &str, requested: String) -> Result<String> {
        if self.spellings.is_none() {
            return Ok(requested);
        }
        // Resolve the whole target once, including collision and ambiguity
        // checks. Only a rename of this binding may respell an existing leaf.
        let mut resolved = self.normalize(requested.clone())?;
        if resolved == old {
            let (_, leaf) = requested.rsplit_once('\\').ok_or(INVALID)?;
            resolved.truncate(resolved.rfind('\\').ok_or(INVALID)? + 1);
            resolved.push_str(leaf);
        }
        Ok(resolved)
    }
}
