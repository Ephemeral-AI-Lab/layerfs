//! What is now where a folder was that has been removed.
//!
//! The names of such a folder are listed as removed, at the path they had. But
//! that path can be taken again: the folder was made anew, an archive was
//! unpacked over it, another folder was moved there. A name that is there now
//! was not removed. And two folders that are both gone can have had one path,
//! when the folder above the one was moved to where the other was. Each has a
//! changed row of a name that both held, and one of them is to list it.
//!
//! [`Places::taken`] follows the old path from its last folder that still
//! stands down, in the tree of now and in the base. It asks nothing when
//! nothing took the place of the removed folder, which is the usual case.
use super::super::Failure;
use super::pass::Bound;
use super::places::{content, Places, DEPTH};
use layerfs_overlay::Standing;
use std::collections::{BTreeMap, BTreeSet};

impl Places<'_> {
    /// Those of `names`, removed names each with the folder that had it, that are
    /// not to be listed: the path is one of the tree of now, or a changed row
    /// of another folder lists it. The folders must have been found.
    pub(super) fn taken(&self, names: &[Bound]) -> Result<BTreeSet<Bound>, Failure> {
        // Of each removed folder, what else has its path: the inode that is
        // there now, and other removed folders that had it as well.
        let mut there: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
        for level in self.gone_above(names) {
            // The highest one gone was in a folder that stands, whose changed
            // row says what has the name now. Below it the names are asked for.
            let mut asked = Vec::new();
            for folder in level {
                let (parent, name) = &self.folders[&folder];
                let found = match there.get(parent) {
                    Some(above) => {
                        asked.extend(above.iter().map(|inode| (folder, (*inode, name.clone()))));
                        Vec::new()
                    }
                    None => self.gone[&folder].into_iter().collect(),
                };
                there.insert(folder, found);
            }
            for (folder, base, standing) in self.look(asked)? {
                let found = there.entry(folder).or_default();
                match standing {
                    // One that was moved elsewhere has another path now.
                    Standing::Lost { removed, now } => {
                        found.extend(now.into_iter().chain(base.filter(|_| removed)));
                    }
                    _ => found.extend(base),
                }
            }
        }
        let mut asked = Vec::new();
        for (index, (folder, name)) in (0..).zip(names) {
            let there = there.get(folder).map_or(&[][..], Vec::as_slice);
            asked.extend(there.iter().map(|inode| (index, (*inode, name.clone()))));
        }
        let taken = self.look(asked)?.into_iter().filter(|(_, base, standing)| {
            base.is_some() || matches!(standing, Standing::Lost { now: Some(_), .. })
        });
        Ok(taken
            .map(|(index, ..)| names[index as usize].clone())
            .collect())
    }

    /// The removed folders among and above those of `names`, each level below
    /// the one it is in.
    fn gone_above(&self, names: &[Bound]) -> Vec<Vec<u64>> {
        let mut levels: Vec<Vec<u64>> = Vec::new();
        let mut level_of: BTreeMap<u64, usize> = BTreeMap::new();
        for (folder, _) in names {
            let (mut chain, mut at) = (Vec::new(), *folder);
            while self.gone.contains_key(&at) && !level_of.contains_key(&at) && chain.len() < DEPTH
            {
                chain.push(at);
                at = self.folders[&at].0;
            }
            let first = level_of.get(&at).map_or(0, |level| level + 1);
            for (level, folder) in (first..).zip(chain.into_iter().rev()) {
                level_of.insert(folder, level);
                levels.resize_with(levels.len().max(level + 1), Vec::new);
                levels[level].push(folder);
            }
        }
        levels
    }

    /// What the base binds to each of `asked`, a name beside what it is asked
    /// for, and how that stands now.
    #[allow(clippy::type_complexity)]
    fn look(&self, asked: Vec<(u64, Bound)>) -> Result<Vec<(u64, Option<u64>, Standing)>, Failure> {
        if asked.is_empty() {
            return Ok(Vec::new());
        }
        let (of, names): (Vec<u64>, Vec<Bound>) = asked.into_iter().unzip();
        let base = (self.tree.lookups(self.reader.as_ref(), &names)).map_err(content)?;
        // The root has no name: of one that the base lacks, a changed row is
        // told whatever it binds.
        let root = self.tree.root_serial();
        let bound = base.iter().map(|serial| serial.unwrap_or(root));
        let stands = self.stands(&bound.zip(names).collect::<Vec<_>>())?;
        Ok((of.into_iter().zip(base).zip(stands))
            .map(|((of, base), standing)| (of, base, standing))
            .collect())
    }
}
