//! Request ownership beside each mount; no daemon-wide request dispatcher.
mod disposition;
mod requests;
mod work;
pub use disposition::{
    receive_slots, DispatchError, FailureView, RequestDisposition, RequestFuture, MAX_INPUT_BYTES,
};
pub use requests::{InputFailure, MountRequests, Received, RequestOwner};
pub use work::MountWork;
