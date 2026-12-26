//! One counted live reclamation turn, independent of terminal file disposal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReclaimStep {
    pub rows: u64,
    /// Payload or record bytes of those rows; 0 when a table went whole, which
    /// looks at no row.
    pub data_bytes: u64,
    pub done: bool,
}
