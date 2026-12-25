//! Optional SMB export of a Linux-owned Workspace. No native Store fallback.
mod driver;
mod owner;
mod store;
mod visible;
pub use driver::guest;
pub use owner::serve;
pub(crate) use owner::validate_token;
pub use store::{create, doctor, fork, has_route, initialize, Setup};
pub use visible::visible_links;

mod mount;
use mount::{drive_letter, sid};
pub use mount::{mount, Options};
pub use owner::relative;
