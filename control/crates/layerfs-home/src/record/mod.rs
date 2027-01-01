//! Records an entity keeps in the home: the record file (`file`), its
//! fields and observed facts, the one in-flight op intent (`intent`), the
//! one settle core that ends a dead intent (`settle`), the process a
//! record names, and ordered tokens.
pub mod fields;
pub mod file;
pub mod intent;
pub mod observed;
pub mod process;
pub mod settle;
pub mod token;
