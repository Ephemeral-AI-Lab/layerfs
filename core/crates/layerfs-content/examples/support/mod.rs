//! The tests' in-memory edit fixtures, for the C1 examples.
//!
//! C1 ships no resident-first convenience sequence, so an example that already
//! holds its replacement bytes supplies the two trait implementations itself.
//! This is example support, not product code.

#[allow(dead_code)]
#[path = "../../tests/support/edits.rs"]
mod edits;

pub use edits::{apply_edits, EditRequest, Edits, Parts};
