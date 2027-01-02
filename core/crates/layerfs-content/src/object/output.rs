//! Finalized canonical output: the owned object handed to a bounded consumer.
//!
//! Construction emits an object only after its bytes, role and direct references
//! are established, and only when later input cannot change them. Ownership of
//! the allocation moves to the consumer; C1 keeps no payload copy.

use crate::error::{ContentError, ContentResult};
use crate::object::predecessor::AdvisoryPredecessors;
use crate::object::{codec, ObjectId};

/// Logical meaning of a canonical object; not a physical FULL/DELTA choice.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum ObjectRole {
    /// Complete payload of a nonempty regular file below the construction cutoff.
    WholeFile,
    /// One canonical chunk payload produced by the frozen CDC profile.
    Chunk,
    /// Extent-tree leaf: a page of payload slices.
    ExtentLeaf,
    /// Extent-tree branch: a page of child node summaries.
    ExtentBranch,
    /// File state: the logical root of a chunked file.
    FileState,
    /// One compact inode-value leaf: the checked physical-pooling input grammar.
    ///
    /// The role carries logical structure only; C2 owns whether such a leaf is
    /// stored pooled or whole.
    InodeLeaf,
    /// One compact directory leaf: rows of `name -> inode serial`.
    DirectoryLeaf,
    /// One compact directory branch: child summaries of the directory tree.
    DirectoryBranch,
    /// One compact inode-table branch: child summaries of the inline inode table.
    InodeBranch,
    /// Scoped filesystem root: profile, allocation scope, root serial, table root.
    FilesystemRoot,
    /// One attribute-tree leaf: generic `domain + key -> value root` entries.
    AttributeLeaf,
    /// One attribute-tree branch: child summaries of the attribute tree.
    AttributeBranch,
    /// One symbolic-link target object.
    Symlink,
}

impl ObjectRole {
    /// Stable persisted role code.
    pub const fn code(self) -> u8 {
        match self {
            Self::WholeFile => 1,
            Self::Chunk => 2,
            Self::ExtentLeaf => 3,
            Self::ExtentBranch => 4,
            Self::FileState => 5,
            Self::InodeLeaf => 6,
            Self::DirectoryLeaf => 7,
            Self::DirectoryBranch => 8,
            Self::InodeBranch => 9,
            Self::FilesystemRoot => 10,
            Self::AttributeLeaf => 11,
            Self::AttributeBranch => 12,
            Self::Symlink => 13,
        }
    }

    /// Whether a canonical body of this role names other objects.
    ///
    /// A role without logical references is fully described by its identity,
    /// stored width and delta base, so a mark never decodes its payload. This
    /// is what makes the object closure metadata-only for file payloads.
    pub const fn has_references(self) -> bool {
        !matches!(
            self,
            Self::WholeFile | Self::Chunk | Self::Symlink | Self::DirectoryLeaf
        )
    }

    /// Rebuilds a role from its persisted code.
    pub const fn from_code(code: u8) -> ContentResult<Self> {
        match code {
            1 => Ok(Self::WholeFile),
            2 => Ok(Self::Chunk),
            3 => Ok(Self::ExtentLeaf),
            4 => Ok(Self::ExtentBranch),
            5 => Ok(Self::FileState),
            6 => Ok(Self::InodeLeaf),
            7 => Ok(Self::DirectoryLeaf),
            8 => Ok(Self::DirectoryBranch),
            9 => Ok(Self::InodeBranch),
            10 => Ok(Self::FilesystemRoot),
            11 => Ok(Self::AttributeLeaf),
            12 => Ok(Self::AttributeBranch),
            13 => Ok(Self::Symlink),
            _ => Err(ContentError::InvalidRecord("object role code")),
        }
    }
}

/// One finalized canonical object: identity, role, owned bytes, direct references.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FinalizedObject {
    id: ObjectId,
    role: ObjectRole,
    canonical: Vec<u8>,
    references: Vec<ObjectId>,
    predecessors: AdvisoryPredecessors,
}

impl FinalizedObject {
    /// Wraps trusted constructor output and computes its identity once.
    ///
    /// This checks the envelope only. Untrusted runtime input must use
    /// [`Self::admit`] to authenticate identity, decode the role and derive refs.
    pub fn new(role: ObjectRole, canonical: Vec<u8>) -> ContentResult<Self> {
        // A leaf or whole-file object must still be a decodable canonical object.
        codec::decode_bytes_object(&canonical)?;
        let id = ObjectId::for_bytes(&canonical);
        Ok(Self {
            id,
            role,
            canonical,
            references: Vec::new(),
            predecessors: AdvisoryPredecessors::new(),
        })
    }

    /// Authenticates untrusted canonical bytes and derives their direct refs.
    ///
    /// Uses the selected Store policy and expected inode allocation scope. No
    /// supplied reference list or predecessor claim is trusted. This validates
    /// local grammar; the runtime must separately establish authority, saved
    /// dependency closure and contextual tree/topology invariants before use.
    /// Frame admission must bound allocation before passing ownership here.
    pub fn admit(
        id: ObjectId,
        role: ObjectRole,
        canonical: Vec<u8>,
        policy: crate::policy::ConstructionPolicy,
        inode_scope: crate::filesystem::InodeScope,
        timing: layerfs_telemetry::timer::TimingScope<'_>,
    ) -> ContentResult<Self> {
        let references =
            crate::verify::decode::references(id, role, &canonical, policy, inode_scope, timing)?;
        Ok(Self {
            id,
            role,
            canonical,
            references,
            predecessors: AdvisoryPredecessors::new(),
        })
    }

    /// Derives direct references from an already-authenticated canonical object
    /// without hashing its bytes a second time. Policy, envelope, role, grammar
    /// and scope checks match [`Self::admit`].
    pub fn admit_verified(
        verified: crate::object::VerifiedObject,
        role: ObjectRole,
        policy: crate::policy::ConstructionPolicy,
        inode_scope: crate::filesystem::InodeScope,
        timing: layerfs_telemetry::timer::TimingScope<'_>,
    ) -> ContentResult<Self> {
        let (id, references) = timing.run(|scope| {
            let policy = policy.validated()?;
            codec::decode_bytes_object(verified.as_bytes())?;
            let references = scope.child("content.admission.decode").run(|_| {
                crate::verify::decode::decode_references(
                    role,
                    verified.as_bytes(),
                    policy,
                    inode_scope,
                )
            })?;
            Ok((verified.id(), references))
        })?;
        Ok(Self {
            id,
            role,
            canonical: verified.into_bytes(),
            references,
            predecessors: AdvisoryPredecessors::new(),
        })
    }

    /// Validates direct child meanings in the expected filesystem context.
    ///
    /// Uses owning canonical decoders, the selected Store policy and an
    /// authenticated provider. A Save caller supplies that same Save's provider
    /// so earlier accepted children are visible. Local references are derived
    /// again and compared with the retained list; identity needs no second hash
    /// because this type's canonical allocation and ID cannot be mutated.
    ///
    /// Child demands use one-ID windows. Checks cover child grammar, fill,
    /// level, keys and summaries, inode content kinds and portable metadata,
    /// and the expected filesystem-root scope and serial. A provider failure
    /// ends validation once, with its original error. This does not establish
    /// peer authority, saved closure, serial membership, reverse bindings,
    /// aliases, cycles or complete descendant topology. Those remain caller
    /// obligations before root use.
    pub fn validate_context(
        &self,
        provider: &dyn crate::object::AuthenticatedObjects,
        policy: crate::policy::ConstructionPolicy,
        inode_scope: crate::filesystem::InodeScope,
        root_serial: u64,
        timing: layerfs_telemetry::timer::TimingScope<'_>,
    ) -> ContentResult<()> {
        crate::verify::validate(self, provider, policy, inode_scope, root_serial, timing)
    }

    /// Validates direct stored children even when no owning history survives.
    /// Checks roles, grammar, child summaries, content kinds and attributes.
    /// Root-serial binding rules require separate whole-root qualification;
    /// this method neither fabricates that context nor asserts reachability.
    pub fn validate_stored_children(
        &self,
        provider: &dyn crate::object::AuthenticatedObjects,
        policy: crate::policy::ConstructionPolicy,
        timing: layerfs_telemetry::timer::TimingScope<'_>,
    ) -> ContentResult<()> {
        crate::verify::validate_unbound(self, provider, policy, timing)
    }

    /// Attaches the direct logical references this object was built from.
    pub fn with_references(mut self, references: Vec<ObjectId>) -> Self {
        self.references = references;
        self
    }

    /// Attaches bounded advisory predecessors for physical representation.
    pub fn with_predecessors(mut self, predecessors: AdvisoryPredecessors) -> Self {
        self.predecessors = predecessors;
        self
    }

    /// Identity of the canonical bytes.
    pub const fn id(&self) -> ObjectId {
        self.id
    }

    /// Established semantic role.
    pub const fn role(&self) -> ObjectRole {
        self.role
    }

    /// Canonical bytes, including the envelope.
    pub fn canonical(&self) -> &[u8] {
        &self.canonical
    }

    /// Canonical length in bytes.
    pub fn canonical_len(&self) -> usize {
        self.canonical.len()
    }

    /// Direct logical child identities, in canonical order.
    pub fn references(&self) -> &[ObjectId] {
        &self.references
    }

    /// Bounded advisory predecessors, in preference order.
    pub fn predecessors(&self) -> &AdvisoryPredecessors {
        &self.predecessors
    }

    /// Moves the owned pieces to a consumer that stores or forwards them.
    ///
    /// The pieces are the identity, the role, the canonical bytes, the direct
    /// references **and the advisory predecessors**. A predecessor is an input the
    /// production save path consumes to choose a physical representation, so a
    /// consumer that takes ownership through this call has to receive it: a form
    /// that dropped it silently discarded an input the object was built with.
    pub fn into_parts(self) -> ObjectParts {
        ObjectParts {
            id: self.id,
            role: self.role,
            canonical: self.canonical,
            references: self.references,
            predecessors: self.predecessors,
        }
    }
}

/// Owned pieces of one finalized object, as [`FinalizedObject::into_parts`] moves
/// them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ObjectParts {
    /// Canonical identity.
    pub id: ObjectId,
    /// Logical role.
    pub role: ObjectRole,
    /// Canonical bytes.
    pub canonical: Vec<u8>,
    /// Direct logical child identities, in canonical order.
    pub references: Vec<ObjectId>,
    /// Bounded advisory predecessors, in preference order.
    pub predecessors: AdvisoryPredecessors,
}

/// Bounded sink for finalized canonical objects.
///
/// `accept` takes ownership. Returning an error ends construction: the caller
/// receives that error once and no retry, resend or alternative path is taken.
pub trait FinalizedConsumer {
    /// Accepts one finalized object.
    fn accept(&mut self, object: FinalizedObject) -> ContentResult<()>;

    /// Accepts one mapping page that starts at logical `start` of the file or
    /// replacement under construction. Only an edit, which places the pages of
    /// a replacement later, needs the start.
    fn accept_page(&mut self, object: FinalizedObject, start: u64) -> ContentResult<()> {
        let _ = start;
        self.accept(object)
    }
}

/// Non-persisting consumer that charges and counts what construction emitted.
///
/// It performs no storage work, so construction can complete with no database,
/// pack or file involved. Its counters describe the emitted object set, not a
/// stored one.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DiscardingConsumer {
    objects: u64,
    canonical_bytes: u64,
    peak_object_bytes: u64,
}

impl DiscardingConsumer {
    /// Empty consumer.
    pub const fn new() -> Self {
        Self {
            objects: 0,
            canonical_bytes: 0,
            peak_object_bytes: 0,
        }
    }

    /// Number of accepted objects.
    pub const fn objects(self) -> u64 {
        self.objects
    }

    /// Total accepted canonical bytes.
    pub const fn canonical_bytes(self) -> u64 {
        self.canonical_bytes
    }

    /// Largest single accepted canonical object.
    pub const fn peak_object_bytes(self) -> u64 {
        self.peak_object_bytes
    }
}

impl FinalizedConsumer for DiscardingConsumer {
    fn accept(&mut self, object: FinalizedObject) -> ContentResult<()> {
        let length = object.canonical_len() as u64;
        self.objects = self.objects.saturating_add(1);
        self.canonical_bytes = self.canonical_bytes.saturating_add(length);
        self.peak_object_bytes = self.peak_object_bytes.max(length);
        Ok(())
    }
}
