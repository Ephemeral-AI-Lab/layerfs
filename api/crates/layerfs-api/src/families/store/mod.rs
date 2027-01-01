//! The `store` family: one file each (call surface 2.0). A sqlite Store
//! is created, moved between this computer and a machine, and removed; a
//! PostgreSQL database is connected and disconnected with its URL and
//! login, saved on this computer only, and machines attach to it to run
//! its Sandboxes (`attach`, `detach`). `store.get` answers from the
//! home's records (it absorbs `store.status` and `store.stats`), and
//! `store.move` replaces `store.push` and `store.pull`.
mod lifecycle;
mod maintenance;
mod status;

calls! {
    status::list::CALL => Direct, Immediate;
    status::get::CALL => Host, Immediate;
    lifecycle::create::CALL => Direct, Immediate;
    lifecycle::connect::CALL => Direct, Immediate;
    lifecycle::disconnect::CALL => Direct, Immediate;
    lifecycle::attach::CALL => Direct, Immediate;
    lifecycle::detach::CALL => Direct, Immediate;
    lifecycle::r#move::CALL => Direct, Cooperative;
    lifecycle::remove::CALL => Direct, Immediate;
    maintenance::compact::CALL => Direct, Cooperative;
    maintenance::upgrade::CALL => Direct, Cooperative;
    maintenance::repair_mount_holders::CALL => Direct, Immediate;
    status::tree::CALL => Direct, Immediate;
    status::doctor::CALL => Direct, Cancellable;
    status::verify::CALL => Direct, Cancellable;
}
