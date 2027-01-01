//! The `machine` family: 15 calls, one file each (call surface 2.0;
//! `machine.status` is `machine get`, `machine.space` is `machine stats
//! --with space`, `machine.platforms` is `home get --with platforms`,
//! `logs.machine` is `machine log`). `stats` also holds the small helpers
//! that rename what a library function answered to the row's keys.
mod lifecycle;
mod load_image;
mod prune;
mod status;
mod update;

calls! {
    status::list::CALL => Direct, Immediate;
    status::get::CALL => Direct, Immediate;
    status::images::CALL => Direct, Immediate;
    load_image::CALL => Direct, Immediate;
    prune::CALL => Direct, Immediate;
    status::stats::CALL => Direct, Immediate;
    status::files::CALL => Direct, Immediate;
    status::log::CALL => Direct, Immediate;
    lifecycle::start::CALL => Direct, Immediate;
    lifecycle::stop::CALL => Direct, Immediate;
    lifecycle::create::CALL => Direct, Immediate;
    lifecycle::remove::CALL => Direct, Immediate;
    update::CALL => Direct, Immediate;
    status::tree::CALL => Direct, Immediate;
    status::doctor::CALL => Direct, Cancellable;
}
