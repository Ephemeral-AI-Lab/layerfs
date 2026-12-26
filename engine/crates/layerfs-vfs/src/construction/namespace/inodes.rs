//! One captured inode row to one typed value: file root, symlink target, metadata.
use super::records::{add, key, read_number, Facts, Shared, HEADER};
use crate::construction::file::{kept, Paged, Predecessor};
use crate::construction::outcome::nanos;
use crate::{
    BaseView, CapturedFileEdits, FileDigests, OverlayCapturedNamespace, OverlayOperationRecords,
    Workspace, WorkspaceError,
};
use layerfs_content::{
    construct_bytes_with_predecessor,
    filesystem::{
        name::symlink::emit_symlink,
        tree::attribute::{
            patch::{visit_keys_counted, AttributePatchWork},
            portable_root, read_portable, AttributeReadWork, PortableMetadata,
        },
        FilesystemObjects, SymlinkTarget,
    },
    object::inode_leaf::{InodeKind as CanonicalKind, InodeMetadata, InodeValue},
    AuthenticatedObjects, ConstructionCapacities, ConstructionPolicy, ContentError, ContentResult,
    FileView, FinalizedConsumer, ObjectId, PredecessorBase,
};
use layerfs_overlay::{IndexedOperationRecordScope, Inode, InodeKind};
use layerfs_telemetry::timer::{Active, TimingScope};
use std::time::Instant;

/// Exact inputs of every value this attempt builds. Canonical bytes come only
/// from Content's constructors; this adapter selects their inputs.
pub(crate) struct Builder<'s, 'a, P: OverlayCapturedNamespace + OverlayOperationRecords + ?Sized> {
    pub provider: &'a P,
    pub shared: &'s Shared<'a, P>,
    pub facts: Facts,
    /// The immutable base at exactly the reader's root.
    pub base: &'s BaseView,
    /// The same base under the operation's route, for each file's own binding.
    pub workspace: &'s Workspace,
    pub policy: ConstructionPolicy,
    pub capacities: &'s ConstructionCapacities,
    pub objects: &'s dyn AuthenticatedObjects,
    /// Where fresh files' digests are recorded; None records nothing.
    pub digests: Option<&'a dyn FileDigests>,
    /// Whether base reads whose demands are known are made together: the
    /// Store pays a round trip per demand.
    pub batched: bool,
}
/// What is at hand of a fresh file's content before it is built.
pub(crate) enum Known {
    Nothing,
    /// A saved root that holds its exact bytes.
    Saved(ObjectId),
    /// Its complete bytes, read with those of its neighbours.
    Bytes(Vec<u8>),
}
fn canonical(kind: InodeKind) -> CanonicalKind {
    match kind {
        InodeKind::File => CanonicalKind::RegularFile,
        InodeKind::Directory => CanonicalKind::Directory,
        InodeKind::Symlink => CanonicalKind::Symlink,
    }
}
impl<P: OverlayCapturedNamespace + OverlayOperationRecords + ?Sized> Builder<'_, '_, P> {
    /// `stored` is the immutable base record of a live base inode and None for
    /// a fresh one; `known` is what the page gave of a fresh file's content;
    /// `predecessor` is the file a rename put a fresh file in place
    /// of, or the base file at its path (#88); `window` is its page's base
    /// files, kept or opened together (#810 F5). Base roots are kept except a
    /// file's constructed content and the patched metadata; the supplied
    /// count is derived again by Content.
    #[allow(clippy::too_many_arguments)]
    pub fn value(
        &self,
        inode: &Inode,
        stored: Option<InodeValue>,
        fresh: bool,
        known: Known,
        predecessor: Predecessor,
        window: &super::base_files::Window,
        consumer: &mut dyn FinalizedConsumer,
        timing: &TimingScope<'_, Active>,
    ) -> ContentResult<InodeValue> {
        let root = inode.serial == self.facts.root_serial;
        let kind = canonical(inode.kind);
        if root && kind != CanonicalKind::Directory {
            return Err(ContentError::InvalidRecord("captured root inode kind"));
        }
        let stored = match (fresh, stored) {
            (true, _) => None,
            (false, Some(stored)) if stored.kind == kind => Some(stored),
            (false, Some(_)) => return Err(ContentError::InvalidRecord("captured inode kind")),
            (false, None) => {
                return Err(ContentError::InvalidRecord(
                    "captured inode creation binding",
                ))
            }
        };
        let content_root = match (inode.kind, stored, known) {
            // A fresh file whose bytes a saved root already holds reuses
            // that object: neither read nor built again (#364).
            (InodeKind::File, None, Known::Saved(root)) => {
                add(&mut self.shared.borrow_mut().work.files_reused, 1);
                root
            }
            // A base file whose bytes the capture left as they are keeps
            // its base content root: nothing is read or built (#810 F5).
            (InodeKind::File, Some(stored), _) if window.kept(inode.serial) => stored.content_root,
            (InodeKind::File, None, Known::Bytes(bytes)) => {
                self.small_file(inode.serial, &bytes, predecessor, consumer, timing)?
            }
            (InodeKind::File, _, _) => self.file(
                inode,
                stored.is_none(),
                predecessor,
                &window.files,
                consumer,
                timing,
            )?,
            (InodeKind::Symlink, None, _) => self.symlink(inode.serial, consumer)?,
            // Content builds a fresh directory's page from its header and
            // replaces this root; the zero identity names no object.
            (InodeKind::Directory, None, _) => ObjectId::from_bytes(&[0; 32])?,
            (_, Some(stored), _) => stored.content_root,
        };
        let live = PortableMetadata {
            mode: u32::from(inode.mode),
            mtime_seconds: inode.mtime_seconds,
            mtime_nanoseconds: inode.mtime_nanoseconds,
        };
        #[cfg(windows)]
        let (descriptor, flags) = self
            .provider
            .captured_windows_metadata(self.facts.reader, inode.serial)
            .map_err(|original| self.shared.borrow_mut().original(original))?;
        #[cfg(all(target_os = "linux", feature = "smb-acl"))]
        let [descriptor, flags] = self
            .provider
            .captured_smb_metadata(self.facts.reader, inode.serial)
            .map_err(|original| self.shared.borrow_mut().original(original))?;
        #[cfg(any(windows, all(target_os = "linux", feature = "smb-acl")))]
        if descriptor.is_some() || flags.is_some() {
            use layerfs_content::filesystem::tree::attribute::{
                apply_patches, build_attribute_tree, emit_value, AttributeEntry, AttributeKey,
                AttributePatch,
            };
            let mut objects = FilesystemObjects::new(self.objects, consumer);
            let mut values = vec![
                (
                    AttributeKey::new("portable".into(), b"mode".to_vec())?,
                    live.mode_bytes(kind)?.to_vec(),
                ),
                (
                    AttributeKey::new("portable".into(), b"mtime".to_vec())?,
                    live.mtime_bytes()?.to_vec(),
                ),
            ];
            #[cfg(windows)]
            if let Some(bits) = flags {
                values.push((
                    AttributeKey::new("windows".into(), b"attributes.v1".to_vec())?,
                    bits.to_le_bytes().to_vec(),
                ));
            }
            #[cfg(all(target_os = "linux", feature = "smb-acl"))]
            if let Some(data) = flags {
                values.push((
                    AttributeKey::new("windows".into(), b"smb.dos.v1".to_vec())?,
                    data,
                ));
            }
            if let Some(sd) = descriptor {
                #[cfg(windows)]
                let key = b"security.v1";
                #[cfg(all(target_os = "linux", feature = "smb-acl"))]
                let key = b"smb.ntacl.v1";
                values.push((AttributeKey::new("windows".into(), key.to_vec())?, sd));
            }
            let metadata = if let Some(old) = stored.and_then(|s| s.metadata_root.root()) {
                let changes = values
                    .into_iter()
                    .map(|(key, value)| AttributePatch::Set { key, value })
                    .collect::<Vec<_>>();
                apply_patches(self.objects, &mut objects, old, &changes)?.0
            } else {
                let mut entries = Vec::new();
                for (key, value) in values {
                    entries.push(AttributeEntry {
                        key,
                        value_root: emit_value(&mut objects, &value)?,
                    });
                }
                build_attribute_tree(&mut objects, entries.into_iter().map(Ok))?.0
            };
            return Ok(InodeValue {
                kind,
                namespace_ref_count: if root { 0 } else { inode.nlink },
                content_root,
                metadata_root: InodeMetadata::Root(metadata),
            });
        }
        // An inode whose live facts all match its base row keeps the row
        // exactly, form included. Its mtime is one of those facts: a change
        // to the time alone is saved like a mode change (layerfs-project#387),
        // so build tools that compare times see after a remount what they
        // saw before the Commit.
        if let Some(stored) = stored {
            if self.unchanged(inode, root, kind, content_root, stored, live)? {
                return Ok(stored);
            }
        }
        let metadata_root = self.metadata(
            kind,
            live,
            stored.map(|stored| stored.metadata_root),
            consumer,
        )?;
        Ok(InodeValue {
            kind,
            namespace_ref_count: if root { 0 } else { inode.nlink },
            content_root,
            metadata_root,
        })
    }
    /// True when every value-bearing fact of `inode` equals its base row:
    /// content root (and, for a symlink, the decoded target), directory
    /// entries (no header change record), namespace count, mode and mtime.
    fn unchanged(
        &self,
        inode: &Inode,
        root: bool,
        kind: CanonicalKind,
        content_root: ObjectId,
        stored: InodeValue,
        live: PortableMetadata,
    ) -> ContentResult<bool> {
        if content_root != stored.content_root {
            return Ok(false);
        }
        if kind == CanonicalKind::Directory {
            let header = self.shared.borrow_mut().get(key(HEADER, inode.serial))?;
            let changed = header
                .map(|raw| read_number(&raw, "captured namespace header"))
                .transpose()?
                .unwrap_or(0);
            if changed != 0 {
                return Ok(false);
            }
        }
        if stored.namespace_ref_count != (if root { 0 } else { inode.nlink }) {
            return Ok(false);
        }
        let portable = read_portable(
            self.objects,
            stored.metadata_root,
            kind,
            &mut AttributeReadWork::default(),
        )?;
        Ok(portable == live)
    }
    /// The existing changed-file constructor under its own file scope. It
    /// returns the base root when the content is unchanged. A fresh file has
    /// no base, so it takes the direct route with no edit records, and so does
    /// a small file whose base version is small. A failure
    /// keeps the file's whole custody. A fresh file is offered its recorded
    /// predecessor as a delta base.
    fn file(
        &self,
        inode: &Inode,
        fresh: bool,
        predecessor: Predecessor,
        files: &crate::base::BaseFiles,
        consumer: &mut dyn FinalizedConsumer,
        timing: &TimingScope<'_, Active>,
    ) -> ContentResult<ObjectId> {
        self.shared.borrow().ready()?;
        let started = Instant::now();
        let serial = inode.serial;
        let scope = IndexedOperationRecordScope {
            owner: self.facts.operation,
            file_scope: serial,
        };
        let attempt = if fresh {
            CapturedFileEdits::construct_replacing(
                self.workspace,
                self.provider,
                self.facts.reader,
                serial,
                scope,
                Some(inode),
                predecessor,
                self.policy,
                self.capacities,
                consumer,
                timing.child("file"),
            )
        } else {
            let prepared = match CapturedFileEdits::prepare_in(
                self.workspace,
                self.provider,
                self.facts.reader,
                serial,
                scope,
                Paged {
                    inode: Some(inode),
                    window: Some(files),
                    whole_below: self.policy.small_file_threshold_bytes(),
                },
            ) {
                Ok(prepared) => prepared,
                Err(custody) => return Err(self.shared.borrow_mut().file(custody)),
            };
            prepared.construct(self.policy, self.capacities, consumer, timing.child("file"))
        };
        {
            let mut owner = self.shared.borrow_mut();
            add(&mut owner.work.file_ns, nanos(started));
            add(&mut owner.work.file_bind_ns, attempt.custody.work.bind_ns);
            add(
                &mut owner.work.file_source_ns,
                attempt.custody.work.source_ns,
            );
            add(&mut owner.work.file_chunk_ns, attempt.custody.work.chunk_ns);
        }
        match attempt.result {
            Ok(file) => {
                let mut owner = self.shared.borrow_mut();
                add(&mut owner.work.files_constructed, 1);
                add(
                    &mut owner.work.file_edge_windows,
                    attempt.custody.work.edge_windows,
                );
                add(
                    &mut owner.work.file_edge_read_bytes,
                    attempt.custody.work.edge_read_bytes,
                );
                add(
                    &mut owner.work.file_edge_retained_bytes,
                    attempt.custody.work.edge_retained_bytes,
                );
                if attempt.custody.file.as_ref().map(FileView::root) == Some(file.root) {
                    add(&mut owner.work.files_unchanged, 1);
                }
                Ok(file.root)
            }
            Err(original) => {
                self.shared.borrow_mut().file(attempt.custody);
                Err(original)
            }
        }
    }
    /// A fresh file from its complete bytes: the object its captured runs give,
    /// and on a failure the custody their construction keeps.
    fn small_file(
        &self,
        serial: u64,
        bytes: &[u8],
        predecessor: Predecessor,
        consumer: &mut dyn FinalizedConsumer,
        timing: &TimingScope<'_, Active>,
    ) -> ContentResult<ObjectId> {
        self.shared.borrow().ready()?;
        let started = Instant::now();
        let built = predecessor.root(self.base).and_then(|root| {
            let client = self.base.client();
            let offered = root.map(|root| PredecessorBase::new(client.as_ref(), root));
            let (policy, capacities) = (self.policy, self.capacities);
            let scope = timing.child("file");
            construct_bytes_with_predecessor(policy, capacities, bytes, offered, consumer, scope)
                .map_err(WorkspaceError::Content)
        });
        let mut owner = self.shared.borrow_mut();
        add(&mut owner.work.file_ns, nanos(started));
        match built {
            Ok(file) => {
                add(&mut owner.work.files_constructed, 1);
                Ok(file.root)
            }
            Err(original) => {
                let scope = IndexedOperationRecordScope {
                    owner: self.facts.operation,
                    file_scope: serial,
                };
                let reader = self.facts.reader;
                let custody =
                    kept::refused(self.provider, reader, serial, scope, self.base, original);
                Err(owner.file(custody))
            }
        }
    }
    fn symlink(
        &self,
        serial: u64,
        consumer: &mut dyn FinalizedConsumer,
    ) -> ContentResult<ObjectId> {
        self.shared.borrow().ready()?;
        let target = self
            .provider
            .captured_symlink(self.facts.reader, serial)
            .map_err(|original| self.shared.borrow_mut().original(original))?;
        let mut objects = FilesystemObjects::new(self.objects, consumer);
        let root = emit_symlink(&mut objects, SymlinkTarget::new(target)?)?;
        add(&mut self.shared.borrow_mut().work.symlinks, 1);
        Ok(root)
    }
    /// Mode and mtime in Content's inline form. A stored root whose attribute
    /// tree holds any key beyond the two portable ones keeps the root form,
    /// patched so every key this row does not carry keeps its stored root.
    fn metadata(
        &self,
        kind: CanonicalKind,
        value: PortableMetadata,
        stored: Option<InodeMetadata>,
        consumer: &mut dyn FinalizedConsumer,
    ) -> ContentResult<InodeMetadata> {
        let Some(InodeMetadata::Root(root)) = stored else {
            let mut owner = self.shared.borrow_mut();
            add(&mut owner.work.metadata_built, 1);
            return Ok(InodeMetadata::Inline(value));
        };
        let (mut count, mut other) = (0usize, false);
        visit_keys_counted(
            self.objects,
            root,
            &mut AttributePatchWork::default(),
            |key, _| {
                count += 1;
                other |= key.domain() != "portable" || !matches!(key.key(), b"mode" | b"mtime");
                Ok(())
            },
        )?;
        if !other && count <= 2 {
            let mut owner = self.shared.borrow_mut();
            add(&mut owner.work.metadata_patched, 1);
            return Ok(InodeMetadata::Inline(value));
        }
        let mut objects = FilesystemObjects::new(self.objects, consumer);
        let root = portable_root(self.objects, &mut objects, kind, value, Some(root))?;
        let mut owner = self.shared.borrow_mut();
        add(&mut owner.work.metadata_patched, 1);
        Ok(InodeMetadata::Root(root))
    }
}
