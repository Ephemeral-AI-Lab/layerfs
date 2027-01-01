//! The `commit` family: 3 calls, one file each; the only place history is
//! read.
mod diff;
mod get;
mod list;

calls! {
    list::CALL => Host, Immediate;
    get::CALL => Host, Immediate;
    diff::CALL => Host, Immediate;
}
