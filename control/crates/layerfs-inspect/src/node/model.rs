//! Recorded nodes and their child lists.
use super::kind::{Id, Kind};
use layerfs_protocol::sdk::SdkValue;

/// One node, as its records describe it.
#[derive(Clone, Debug, PartialEq)]
pub struct Node {
    /// Its id.
    pub id: Id,
    /// What the records say, without the kind key and `id`, in the order
    /// `tree` shows them: its link fields (`machine`, `store`, `sandbox`),
    /// its kind's own fields (`image`, `engine`, ..), then `state` and its
    /// companions (`reason`, `blocked_by`, `fix`). An unreadable record is
    /// `state: broken, reason: failed`.
    pub fields: Vec<(String, SdkValue)>,
    /// The nodes it depends on (§1.2), which need not be its parent: the
    /// walk does not probe it while any of them is `error` or
    /// `not_checked`, and names the first such one in `blocked_by`.
    pub depends: Vec<Id>,
}

impl Node {
    /// A node with no fields and no dependencies.
    pub fn new(id: Id) -> Self {
        Node {
            id,
            fields: Vec::new(),
            depends: Vec::new(),
        }
    }

    /// Its field `key`, when it has one.
    pub fn field(&self, key: &str) -> Option<&SdkValue> {
        (self.fields.iter())
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
    }

    /// Its text field `key`, when it has one.
    pub fn text(&self, key: &str) -> Option<&str> {
        match self.field(key)? {
            SdkValue::Text(text) => Some(text),
            _ => None,
        }
    }
}

/// The nodes directly under one node (§1.1), ordered by kind, then name.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Children {
    /// The nodes, every list's entries (none cut: the 20-entry rule is
    /// `tree`'s).
    pub nodes: Vec<Node>,
    /// The kinds whose list could not be read: a daemon on a worker machine
    /// whose worker answered `Busy` or `Unavailable` to inspect
    /// `workspaces` has `[Kind::Workspace]` here and shows
    /// `workspaces_not_listed: true`, never an error.
    pub not_listed: Vec<Kind>,
}
