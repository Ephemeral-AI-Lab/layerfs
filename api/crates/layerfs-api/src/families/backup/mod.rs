//! The `backup` family: 7 calls, one file each. `test_write` is the one
//! that writes to a bucket to check it; `doctor` writes nothing.
mod connect;
mod create;
mod disconnect;
mod doctor;
mod list;
mod restore;
mod test_write;

calls! {
    connect::CALL => Direct, Immediate;
    disconnect::CALL => Direct, Immediate;
    list::CALL => Direct, Immediate;
    create::CALL => Direct, Cooperative;
    restore::CALL => Direct, Cooperative;
    doctor::CALL => Direct, Cancellable;
    test_write::CALL => Direct, Cancellable;
}
