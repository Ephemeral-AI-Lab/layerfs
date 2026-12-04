//! The `backup` family: 7 calls, one file each. `test_write` is the one
//! that writes to a bucket to check it; `doctor` writes nothing.
mod connect;
mod create;
mod disconnect;
mod doctor;
mod list;
mod restore;
mod test_write;

use crate::dispatch::Calls;

/// Its calls, in the order help lists them.
pub(crate) fn calls() -> Calls {
    &[
        connect::CALL,
        disconnect::CALL,
        list::CALL,
        create::CALL,
        restore::CALL,
        doctor::CALL,
        test_write::CALL,
    ]
}
