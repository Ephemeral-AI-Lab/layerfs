//! Full read-only Store data audit.
use crate::dispatch::answer::verify;
use crate::dispatch::table::{a, call, phase, Call, Kind::Name, PROGRESS};
use crate::dispatch::Context;
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;

pub(crate) const CALL: Call = call(
    "store",
    "verify",
    &[a("store", Name)],
    &[PROGRESS],
    "audit the Store's physical integrity, history and every stored object",
    run,
)
.reads()
.unopened()
.form(&verify::STORE)
.phases(&[phase("physical"), phase("structural"), phase("content")]);

fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    verify::run(context, args.get_text("store").unwrap_or_default(), None)
}
