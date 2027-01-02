//! Private Workspace mutations used by one atomic public filesystem call.
use crate::lookup as args;
use crate::store::{BoundWorkspace, StoreOperation};
use layerfs_content::filesystem::PathName;
use layerfs_content::object::inode_leaf::InodeKind;
use layerfs_overlay::IndexedOperationRecordScope;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_vfs::{Operation, Outcome, OverlayJobs, SourceView, Time, ViewStat, WorkspaceError};
use std::collections::BTreeSet;
pub type Result<T> = std::result::Result<T, SdkRefusal>;
pub struct Mutation<'a> {
    pub workspace: &'a BoundWorkspace,
    pub op: StoreOperation,
    pub view: SourceView,
    pub now: Time,
    serials: (u64, u64),
    pub(super) parent_floor: Option<&'a str>,
    pub(super) create_parents: bool,
    /// Track shared files updated in place across the whole guarded call.
    pub(super) guard_links: bool,
    pub(super) linked: BTreeSet<u64>,
    pub(super) overflow: Option<IndexedOperationRecordScope>,
}
/// A name of the caller's `path`; one the name grammar refuses (a `\` or
/// more than 255 bytes) is invalid input, as on the read route.
fn checked(path: &str, name: &str) -> Result<PathName> {
    PathName::new(name).map_err(|_| args::invalid(format!("`{path}` is not valid")))
}
/// A caller's `mode` for the entry of `kind` at `path`: the permission bits
/// LayerFS stores, as `project.init` accepts them. Set-user-ID, set-group-ID
/// and the sticky bit on a file are refused as `InvalidInput` with reason
/// `Mode`; a symbolic link has no mode of its own.
pub(super) fn permitted(path: &str, kind: InodeKind, mode: u32) -> Result<u32> {
    let mask = match kind {
        InodeKind::Directory => 0o1777,
        InodeKind::RegularFile => 0o777,
        InodeKind::Symlink => {
            return Err(args::refuse(
                "NotFile",
                format!("`{path}` is a symbolic link, which has no mode of its own"),
                SdkValue::Null,
            ))
        }
    };
    if mode & !mask != 0 {
        return Err(args::refuse(
            "InvalidInput",
            format!(
                "mode {mode:04o} has bits LayerFS cannot store (set-user-ID, set-group-ID, or sticky on a file)"
            ),
            SdkValue::map([
                ("reason", SdkValue::text("Mode")),
                ("path", SdkValue::text(path)),
                ("mode", SdkValue::text(format!("{mode:04o}"))),
            ]),
        ));
    }
    Ok(mode)
}
/// The refusal an engine error is to a call, with a plain sentence for each
/// definite refusal; only an unexpected engine error keeps its own text.
pub fn failure(e: WorkspaceError) -> SdkRefusal {
    use layerfs_vfs::Refusal as R;
    let (code, message) = match &e {
        WorkspaceError::Refused(r) => match r {
            R::Missing => ("NoSuchPath", "no such file or folder"),
            R::Exists => ("Exists", "the destination already exists"),
            R::IsDirectory => ("IsDirectory", "expected a file, found a folder"),
            R::NotDirectory => ("NotDirectory", "a parent in the path is not a folder"),
            R::NotEmpty => ("NotEmpty", "the folder is not empty"),
            R::TooLarge => ("InvalidInput", "the file would pass the largest size"),
            R::Invalid => ("InvalidInput", "the change is not valid here"),
            _ => ("InvalidInput", "the change is not allowed on this entry"),
        },
        WorkspaceError::Content(layerfs_content::ContentError::PathNotFound) => {
            ("NoSuchPath", "no such file or folder")
        }
        _ => match store_refusal(&e) {
            Some(refusal) => refusal,
            None if overlay_full(&e) => (
                "Capacity",
                "there is no disk space left for this change. Nothing was changed",
            ),
            None => return args::refuse("Unknown", e.to_string(), SdkValue::Null),
        },
    };
    args::refuse(code, message, SdkValue::Null)
}
/// A walk's read refusal at `at`: an absent entry names it.
fn missing(at: &str, e: WorkspaceError) -> SdkRefusal {
    match read_failure(e) {
        r if r.code == "NoSuchPath" => {
            args::refuse("NoSuchPath", format!("{at} does not exist"), SdkValue::Null)
        }
        r => r,
    }
}
/// `NotDirectory` at `at`, an entry that is not a folder.
pub fn not_folder(at: &str) -> SdkRefusal {
    args::refuse(
        "NotDirectory",
        format!("{at} is not a folder"),
        SdkValue::Null,
    )
}
/// A refusal met before the call's Commit. Nothing is published there, so a
/// failure whose own outcome is `Unknown` is a known `Failed` to the caller:
/// `Unknown` is only for a Commit that may exist.
pub fn unpublished(refusal: SdkRefusal) -> SdkRefusal {
    args::before("Commit", refusal)
}
/// A refused view read. A read changes nothing in the overlay, so an engine
/// error is a known `Failed`, never the uncertain `Unknown`.
pub fn read_failure(e: WorkspaceError) -> SdkRefusal {
    unpublished(failure(e))
}
/// Whether the private overlay refused a change for lack of space. The first
/// overlay error of the chain decides: one that is itself uncertain is not
/// classified by its cause.
fn overlay_full(error: &WorkspaceError) -> bool {
    std::iter::successors(std::error::Error::source(error), |cause| cause.source())
        .find_map(|cause| cause.downcast_ref::<layerfs_overlay::OverlayError>())
        .is_some_and(layerfs_overlay::OverlayError::is_no_space)
}
/// A definite port refusal's code; any other port failure is `Unknown`.
fn store_refusal(error: &WorkspaceError) -> Option<(&'static str, &'static str)> {
    use crate::store::PortError;
    use layerfs_history::HistoryError;
    let WorkspaceError::Service(inner) = error else {
        return None;
    };
    let busy = (
        "Busy",
        "the Store is busy with another operation. Nothing was changed; retrying the call is safe",
    );
    let capacity = ("Capacity", "the Store has no space for this change");
    match inner.downcast_ref::<std::sync::Arc<PortError>>()?.as_ref() {
        port if port.is_busy() => Some(busy),
        PortError::History(error) if matches!(error.cause(), HistoryError::Capacity(_)) => {
            Some(capacity)
        }
        PortError::Storage(error) if error.is_capacity_refusal() => Some(capacity),
        _ => None,
    }
}
impl<'a> Mutation<'a> {
    pub fn new(workspace: &'a BoundWorkspace) -> Result<Self> {
        let op = workspace.operation().map_err(failure)?;
        let source = op
            .overlay()
            .acquire_diagnostic_source(workspace.route())
            .map_err(args::failed)?;
        let view = op.workspace().view_for_source(source).map_err(failure)?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        Ok(Self {
            workspace,
            op,
            view,
            now: Time {
                seconds: now.as_secs() as i64,
                nanoseconds: now.subsec_nanos(),
            },
            serials: (0, 0),
            parent_floor: None,
            create_parents: false,
            guard_links: false,
            linked: BTreeSet::new(),
            overflow: None,
        })
    }
    /// Keep the first serial window local. Index further serials in the
    /// private overlay, using the copy map with its own owner and identity
    /// values. Repeated pieces of one streamed write need only one record.
    fn track_link(&mut self, serial: u64) -> Result<()> {
        if self.linked.len() < super::guard::SERIALS {
            self.linked.insert(serial);
            return Ok(());
        }
        if self.linked.contains(&serial) {
            return Ok(());
        }
        let scope = match self.overflow {
            Some(scope) => scope,
            None => {
                let owner = self
                    .op
                    .overlay()
                    .acquire_operation(self.workspace.route(), 1)
                    .map_err(args::failed)?;
                let scope = IndexedOperationRecordScope {
                    owner,
                    file_scope: 0,
                };
                self.overflow = Some(scope);
                scope
            }
        };
        if self.copied(scope, serial)?.is_none() {
            self.remember(scope, serial, serial)?;
        }
        Ok(())
    }

    pub fn finish(self) -> Result<()> {
        if let Some(scope) = self.overflow {
            self.op
                .overlay()
                .release_operation(self.workspace.route(), scope.owner)
                .map_err(args::failed)?;
        }
        self.op
            .overlay()
            .release_base_source(self.workspace.route(), self.view.source())
            .map_err(args::failed)
    }
    fn serial(&mut self) -> Result<u64> {
        if self.serials.0 == self.serials.1 {
            let (start, count) = self.op.ports().reserve_pooled(64).map_err(failure)?;
            self.serials = (start, start + count);
        }
        let value = self.serials.0;
        self.serials.0 += 1;
        Ok(value)
    }
    pub fn apply(&mut self, operation: Operation) -> Result<Option<ViewStat>> {
        let in_place = self.guard_links
            && matches!(
                operation,
                Operation::Write { .. } | Operation::SetAttributes { .. }
            );
        let serial = if operation.creates() {
            Some(self.serial()?)
        } else {
            None
        };
        let mut plan = self
            .op
            .workspace()
            .prepare_mutation(&self.view, operation, self.now, serial)
            .map_err(|e| failure(e.error))?;
        loop {
            let result = OverlayJobs::namespace(
                self.op.overlay(),
                plan.job().ok_or_else(|| args::failed("mutation stage"))?,
            );
            match plan.accept(result).map_err(failure)? {
                Some(Outcome::Applied { publication, stat }) => {
                    self.op
                        .overlay()
                        .reply_attempted(publication)
                        .map_err(args::failed)?;
                    if let Some(file) = stat.as_ref().filter(|s| {
                        in_place && s.kind == InodeKind::RegularFile && s.namespace_refs > 1
                    }) {
                        self.track_link(file.serial)?;
                    }
                    return Ok(stat);
                }
                Some(Outcome::Unchanged { stat }) => return Ok(stat),
                None => plan.supply(&self.view).map_err(failure)?,
            }
        }
    }
    /// The entry at `path`. A name below an entry that is not a directory (a
    /// file or a symlink, which is not followed) is `NotDirectory` at that
    /// entry, as `mkdir` answers, not an engine failure.
    pub fn resolve(&self, path: &str) -> Result<ViewStat> {
        if !self.workspace.store.batched_reads() {
            return self.stat_walk(path);
        }
        match self.walk(path, true)? {
            (_, Some(stat)) => Ok(stat),
            (serial, None) => (self.view)
                .stat(self.op.overlay(), serial)
                .map_err(read_failure),
        }
    }
    /// [`Self::resolve`] with a full stat of every component, on a Store
    /// that plans no reads (SQLite): a directory's stat reads its children's
    /// values, which a lookup below it then reuses, so the kind-only walk
    /// would cost statements there (SPEC §3 SQLite guardrail).
    fn stat_walk(&self, path: &str) -> Result<ViewStat> {
        let mut stat = self
            .view
            .stat(self.op.overlay(), self.view.root_serial())
            .map_err(read_failure)?;
        let mut at = String::new();
        for name in path.split('/').filter(|s| !s.is_empty()) {
            let name = checked(path, name)?;
            if stat.kind != InodeKind::Directory {
                return Err(not_folder(&at));
            }
            at.push('/');
            at.push_str(name.as_str());
            stat = (self.view)
                .lookup(self.op.overlay(), stat.serial, &name)
                .map_err(|e| missing(&at, e))?;
        }
        Ok(stat)
    }
    /// The serial at `path`, each component bound by kind only (#818 W6),
    /// on a Store that plans its reads (PostgreSQL, [`super::plan`]): with
    /// `stat_last`, the last one's full stat too. A walk needs only the
    /// kinds of the directories it passes; the checks keep their order (the
    /// name, then `NotDirectory` at the entry before it, then `NoSuchPath`),
    /// so the answers are the full-stat walk's.
    fn walk(&self, path: &str, stat_last: bool) -> Result<(u64, Option<ViewStat>)> {
        let overlay = self.op.overlay();
        let (mut serial, mut kind) = (self.view.root_serial(), InodeKind::Directory);
        let names: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        let mut at = String::new();
        for (index, name) in names.iter().enumerate() {
            let name = checked(path, name)?;
            if kind != InodeKind::Directory {
                return Err(not_folder(&at));
            }
            at.push('/');
            at.push_str(name.as_str());
            if stat_last && index + 1 == names.len() {
                let stat =
                    (self.view.lookup(overlay, serial, &name)).map_err(|e| missing(&at, e))?;
                return Ok((stat.serial, Some(stat)));
            }
            (serial, kind) =
                (self.view.lookup_kind(overlay, serial, &name)).map_err(|e| missing(&at, e))?;
        }
        Ok((serial, None))
    }
    pub fn optional(&self, path: &str) -> Result<Option<ViewStat>> {
        match self.resolve(path) {
            Ok(v) => Ok(Some(v)),
            Err(e) if e.code == "NoSuchPath" => Ok(None),
            Err(e) => Err(e),
        }
    }
    pub fn parent(&self, path: &str) -> Result<(u64, PathName)> {
        if path == "/" {
            return Err(args::invalid("cannot replace the root"));
        }
        let (parent, name) = path
            .rsplit_once('/')
            .ok_or_else(|| args::invalid("absolute path"))?;
        let parent = if parent.is_empty() { "/" } else { parent };
        let parent = match self.workspace.store.batched_reads() {
            true => self.walk(parent, false)?.0,
            false => self.stat_walk(parent)?.serial,
        };
        Ok((parent, checked(path, name)?))
    }
    pub fn read(&self, serial: u64, offset: u64, length: u32) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        self.view
            .read(self.op.overlay(), serial, offset, length, &mut bytes)
            .map_err(read_failure)?;
        Ok(bytes)
    }
    /// Writes `bytes` at `offset` one write window at a time, as one write
    /// takes no more; an empty write still checks the file.
    pub fn write_at(&mut self, serial: u64, mut offset: u64, bytes: &[u8]) -> Result<()> {
        let mut rest = bytes;
        loop {
            let (piece, tail) = rest.split_at(rest.len().min(layerfs_overlay::WRITE_WINDOW));
            self.apply(Operation::Write {
                serial,
                position: layerfs_vfs::Position::At(offset),
                data: piece.into(),
            })?;
            if tail.is_empty() {
                return Ok(());
            }
            offset = offset
                .checked_add(piece.len() as u64)
                .ok_or_else(|| args::invalid("the write ends past the largest offset"))?;
            rest = tail;
        }
    }
    pub fn write(&mut self, path: &str, bytes: &[u8], mode: Option<u32>) -> Result<()> {
        let (serial, existing) = self.target(path, mode)?;
        let same = existing == Some(bytes.len() as u64);
        let mut offset = 0;
        for piece in bytes.chunks(layerfs_protocol::duplex::MAX_PLAINTEXT_BYTES) {
            self.put(serial, same, offset, piece)?;
            offset += piece.len() as u64;
        }
        self.cut(serial, existing, offset)
    }
    /// Writes the file at `path` from `next`'s pieces, read one at a time as
    /// they are needed, so only one piece is held whatever the file's size.
    /// The length is known only at the end: a piece of an existing file is
    /// compared while every byte before it was the same and it lies within
    /// the old length; after the first difference the rest is written.
    pub fn write_stream(
        &mut self,
        path: &str,
        mode: Option<u32>,
        next: &mut dyn super::run::Source,
    ) -> Result<()> {
        let (serial, existing) = self.target(path, mode)?;
        let (mut changed, mut offset) = (existing.is_none(), 0u64);
        while let Some(piece) = next.piece()? {
            for part in piece.chunks(layerfs_protocol::duplex::MAX_PLAINTEXT_BYTES) {
                let end = offset + part.len() as u64;
                let same = !changed && existing.is_some_and(|length| end <= length);
                changed |= self.put(serial, same, offset, part)?;
                offset = end;
            }
        }
        self.cut(serial, existing, offset)
    }
    /// Writes `piece` at `offset` unless the file, of the same length, holds
    /// it already; true when written. Pieces are at most one record, so a
    /// write's overlay jobs stay bounded whatever the file's size.
    fn put(&mut self, serial: u64, same: bool, offset: u64, piece: &[u8]) -> Result<bool> {
        if same && self.read(serial, offset, piece.len() as u32)? == piece {
            return Ok(false);
        }
        self.write_at(serial, offset, piece)?;
        Ok(true)
    }
    /// Refills the existing regular file `target` with `length` bytes that
    /// `read` answers from an offset, a window at a time, and gives it
    /// `mode`. Like [`Self::write_stream`], a piece is compared while every
    /// byte before it was the same and only what differs is written.
    pub(super) fn refill<B: AsRef<[u8]>>(
        &mut self,
        target: &ViewStat,
        mode: u32,
        length: u64,
        mut read: impl FnMut(&Self, u64) -> Result<B>,
    ) -> Result<()> {
        let existing = target.logical_len;
        let (mut changed, mut offset) = (false, 0u64);
        while offset < length {
            let piece = read(self, offset)?;
            let piece = piece.as_ref();
            if piece.is_empty() {
                return Err(args::failed("copy shortened"));
            }
            for part in piece.chunks(layerfs_protocol::duplex::MAX_PLAINTEXT_BYTES) {
                let end = offset + part.len() as u64;
                let same = !changed && end <= existing;
                changed |= self.put(target.serial, same, offset, part)?;
                offset = end;
            }
        }
        self.cut(target.serial, Some(existing), offset)?;
        if target.metadata.mode != mode {
            self.set_mode(target.serial, mode)?;
        }
        Ok(())
    }
    fn set_mode(&mut self, serial: u64, mode: u32) -> Result<()> {
        self.apply(Operation::SetAttributes {
            serial,
            mode: Some(mode),
            mtime: None,
            size: None,
        })?;
        Ok(())
    }
    /// Sets the permission bits of the entry at `path`.
    pub fn chmod(&mut self, path: &str, mode: u32) -> Result<()> {
        let stat = self.resolve(path)?;
        let mode = permitted(path, stat.kind, mode)?;
        self.set_mode(stat.serial, mode)
    }
    /// Cuts the file to the `size` its writes gave it, when it was longer
    /// before them; `existing` is `None` for a file they made.
    pub(super) fn cut(&mut self, serial: u64, existing: Option<u64>, size: u64) -> Result<()> {
        if existing.is_none_or(|existing| existing <= size) {
            return Ok(());
        }
        self.apply(Operation::SetAttributes {
            serial,
            mode: None,
            mtime: None,
            size: Some(size),
        })?;
        Ok(())
    }
    /// The regular file a write goes to, created when absent with `mode`
    /// (default 0o644), and the length it had when it existed. An existing
    /// file takes `mode` only when one is given.
    fn target(&mut self, path: &str, mode: Option<u32>) -> Result<(u64, Option<u64>)> {
        Ok(match self.optional(path)? {
            Some(stat) => {
                if stat.kind != InodeKind::RegularFile {
                    return Err(args::refuse(
                        if stat.kind == InodeKind::Directory {
                            "IsDirectory"
                        } else {
                            "NotFile"
                        },
                        "expected a regular file",
                        SdkValue::Null,
                    ));
                }
                if let Some(mode) = mode {
                    let mode = permitted(path, InodeKind::RegularFile, mode)?;
                    self.set_mode(stat.serial, mode)?;
                }
                (stat.serial, Some(stat.logical_len))
            }
            None => {
                let mode = permitted(path, InodeKind::RegularFile, mode.unwrap_or(0o644))?;
                let (parent, name) = self.write_parent(path)?;
                let serial = self
                    .apply(Operation::Create { parent, name, mode })?
                    .ok_or_else(|| args::failed("created inode"))?
                    .serial;
                (serial, None)
            }
        })
    }
    /// The destination directory of a write, creating missing parents.
    pub(super) fn write_parent(&mut self, path: &str) -> Result<(u64, PathName)> {
        match self.parent(path) {
            Err(error) if error.code == "NoSuchPath" => {
                let (parent, _) = path
                    .rsplit_once('/')
                    .ok_or_else(|| args::invalid("paths are absolute"))?;
                self.mkdir(parent, None)?;
                self.parent(path)
            }
            result => result,
        }
    }

    /// Creates the directory `path` with `mode` (default 0o755) and its
    /// missing parents with 0o755; an existing directory keeps its mode.
    pub fn mkdir(&mut self, path: &str, mode: Option<u32>) -> Result<()> {
        if let Some(floor) = self.parent_floor {
            self.parent(floor)?;
        }
        let mode = permitted(path, InodeKind::Directory, mode.unwrap_or(0o755))?;
        let mut at = String::new();
        let mut names = path.split('/').filter(|s| !s.is_empty()).peekable();
        while let Some(name) = names.next() {
            at.push('/');
            at.push_str(name);
            match self.optional(&at)? {
                Some(s) if s.kind == InodeKind::Directory => {}
                Some(_) => return Err(not_folder(&at)),
                None => {
                    let (parent, name) = self.parent(&at)?;
                    let mode = if names.peek().is_none() { mode } else { 0o755 };
                    self.apply(Operation::Mkdir { parent, name, mode })?;
                }
            }
        }
        Ok(())
    }
}
