//! The `project` family: one file per call.
mod delete;
mod doctor;
mod export;
mod get;
mod hide_path;
mod init;
mod list;
mod stats;
mod verify;

calls! {
    init::CALL => Direct, Cooperative;
    list::CALL => Direct, Immediate;
    get::CALL => Direct, Immediate;
    stats::CALL => Host, Immediate;
    doctor::CALL => Direct, Cancellable;
    verify::CALL => Direct, Cancellable;
    export::CALL => Direct, Cooperative;
    delete::CALL => Direct, Immediate;
    hide_path::CALL => Host, Immediate;
}
