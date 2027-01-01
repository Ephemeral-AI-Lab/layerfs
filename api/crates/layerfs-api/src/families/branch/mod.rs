//! The `branch` family: 6 calls, one file each. Reading history is the
//! `commit` family's.
mod fork;
mod get;
mod list;
mod merge;
mod publish;
mod remove;

calls! {
    list::CALL => Host, Immediate;
    get::CALL => Host, Immediate;
    fork::CALL => Host, Immediate;
    merge::CALL => Host, Immediate;
    publish::CALL => Host, Immediate;
    remove::CALL => Host, Immediate;
}
