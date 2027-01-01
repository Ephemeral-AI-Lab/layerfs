//! A stored earlier version of a file, offered as the delta base of a new one.

use crate::object::{AuthenticatedObjects, ObjectId};

/// A stored earlier version offered as a delta base.
#[derive(Clone, Copy)]
pub struct PredecessorBase<'a> {
    reader: &'a dyn AuthenticatedObjects,
    root: ObjectId,
}

impl<'a> PredecessorBase<'a> {
    /// Offers the stored object `root`, served by `reader`, as the base.
    pub const fn new(reader: &'a dyn AuthenticatedObjects, root: ObjectId) -> Self {
        Self { reader, root }
    }

    /// Identity of the offered root.
    pub const fn root(self) -> ObjectId {
        self.root
    }

    /// The provider that serves the offered root and its mapping.
    pub(crate) fn reader(self) -> &'a dyn AuthenticatedObjects {
        self.reader
    }
}
