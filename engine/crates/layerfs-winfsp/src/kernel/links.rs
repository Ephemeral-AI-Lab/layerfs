//! Links are real LayerFS namespace operations. Do not copy the source.
use super::*;
use layerfs_vfs::requests::link;
use layerfs_win32::links::relative;

impl Kernel {
    pub(super) fn describe(&self, stat: &ViewStat, handle: u64) -> Result<Node> {
        let mut node = Node::new(stat, handle)?;
        if node.reparse != 0 {
            node.directory = u32::from(self.target(node)?.ends_with('/'));
            node.size = 0;
        }
        Ok(node)
    }

    pub(crate) fn parent_acl(&self, path: &str) -> Result<Option<Vec<u8>>> {
        let (parent, _) = self.parent(path)?;
        self.acl(parent.node)
    }
    pub(crate) fn named_target(&self, path: &str) -> Result<String> {
        let held = self.walk(path)?;
        self.target(held.node)
    }

    pub(super) fn listed(&self, parent: u64, label: &str, stat: &ViewStat) -> Result<Node> {
        if stat.kind != InodeKind::Symlink {
            return Node::new(stat, 0);
        }
        let (entry, _) = self.observe(
            parent,
            None,
            Read::Lookup {
                parent,
                name: name(label.as_bytes())?,
            },
        )?;
        self.lookups.fetch_add(1, Relaxed);
        let _held = Lookup {
            kernel: self,
            node: Node {
                serial: entry.serial,
                ..Node::default()
            },
            owned: true,
        };
        if entry.serial != stat.serial {
            return Err(IO);
        }
        self.describe(&entry, 0)
    }

    pub(crate) fn target(&self, node: Node) -> Result<String> {
        if node.reparse == 0 {
            return Err(0xc0000275);
        }
        let (s, id) = self.request()?;
        let data = KernelData::read(s, self.mount, id, node.serial, None, ReadDataInput::Link)
            .map_err(|e| self.fail(e))?
            .map_err(refused)?;
        let value = std::str::from_utf8(data.bytes()).map_err(|_| INVALID)?;
        relative(value, false).map_err(|_| 0xc0000022u32)
    }

    pub(crate) fn symlink(&self, path: &str, target: &str, directory: bool) -> Result<Node> {
        let target = relative(target, directory).map_err(|_| INVALID)?;
        let (parent, leaf) = self.parent(path)?;
        if parent.node.mode & 0o200 == 0 {
            return Err(0xc0000022);
        }
        let serial = parent.node.serial;
        let op = create::symlink(serial, leaf, target.as_bytes(), 4097).map_err(declined)?;
        let mut node = self
            .mutate(serial, None, None, MutationInput::Named(op))?
            .ok_or_else(|| self.fail("missing symlink reply"))?;
        node.directory = u32::from(target.ends_with('/'));
        node.size = 0;
        self.lookups.fetch_add(1, Relaxed);
        Ok(node)
    }

    pub(crate) fn convert(&self, old: Node, path: &str, target: &str) -> Result<Node> {
        use layerfs_content::filesystem::SymlinkTarget;
        let target = relative(target, old.directory != 0).map_err(|_| INVALID)?;
        let (parent, name) = self.parent(path)?;
        let serial = parent.node.serial;
        let op = layerfs_vfs::Operation::ReplacePlaceholder {
            parent: serial,
            name,
            expected: old.serial,
            target: SymlinkTarget::new(target.into_bytes()).map_err(|_| INVALID)?,
        };
        let mut node = self
            .mutate(serial, None, None, MutationInput::Named(op))?
            .ok_or_else(|| self.fail("missing conversion result"))?;
        node.directory = old.directory;
        node.size = 0;
        self.lookups.fetch_add(1, Relaxed);
        self.opens.fetch_add(1, Relaxed);
        self.close(old)?;
        Ok(node)
    }

    pub(crate) fn add_link(&self, source: &str, destination: &str, symbolic: bool) -> Result<u64> {
        let dest = format!(
            "\\{}",
            relative(destination, false)
                .map_err(|_| INVALID)?
                .replace('/', "\\")
        );
        let dest = self.normalize(dest)?;
        if let Some(sd) = self.parent_acl(&dest)? {
            crate::native::authorize(&sd, true)?
        }
        let published = if symbolic {
            self.symlink(&dest, source, false)?
        } else {
            let path = relative(source, false)
                .map_err(|_| INVALID)?
                .replace('/', "\\");
            let original = self.walk(&self.normalize(format!("\\{path}"))?)?;
            if original.node.directory != 0 || original.node.reparse != 0 {
                return Err(UNSUPPORTED);
            }
            if let Some(sd) = self.acl(original.node)? {
                crate::native::authorize(&sd, false)?
            }
            let (parent, leaf) = self.parent(&dest)?;
            if parent.node.mode & 0o200 == 0 {
                return Err(0xc0000022);
            }
            let serial = parent.node.serial;
            let op = link::link(original.node.serial, serial, leaf);
            let node = self
                .mutate(serial, None, None, MutationInput::Named(op))?
                .ok_or_else(|| self.fail("missing hard link reply"))?;
            self.lookups.fetch_add(1, Relaxed);
            node
        };
        // This entry reply is for the control client, not an Open. No
        // WinFsp file context will receive its lookup obligation.
        self.replied();
        self.forget(published.serial);
        Ok(published.serial)
    }
}
