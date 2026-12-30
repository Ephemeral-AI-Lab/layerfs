//! `home.init`: creates an empty home and leaves a current home as it is; a
//! folder that is not a LayerFS 2.0 home is refused with the fix that
//! moves it aside, and a home whose data is there but whose `layerfs.json`
//! is missing is refused until `--adopt` writes the marker without touching
//! the data (layerfs-project#752, c6).
#[cfg(unix)]
use crate::dispatch::table::opt;
#[cfg(unix)]
use crate::dispatch::table::Kind::Bool;
use crate::dispatch::table::{call, Call};
use crate::dispatch::{Context, Form};
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;

/// Its answer: the home; an adopted home also says the id it wrote, where
/// the id came from and what the read only audit found.
const FORM: Form = Form::of(
    &["home"],
    &["unchanged", "id", "id_source", "warnings"],
    &[
        "home",
        "unchanged",
        "outcome",
        "layout",
        "version",
        "id",
        "id_source",
        "warnings",
    ],
);

/// Its table entry: it opens the home itself, to say what it did.
pub(crate) const CALL: Call = call(
    "home",
    "init",
    &[],
    &[#[cfg(unix)] opt("adopt", Bool)],
    #[cfg(windows)]
    "create an empty home or use the current one",
    #[cfg(unix)]
    "create this home, or adopt one whose data is there but layerfs.json is missing; a current home is left as it is",
    run,
)
.unopened()
.form(&FORM);

/// Runs `home.init`.
fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let adopt = args.get("adopt") == Some(&SdkValue::Bool(true));
    layerfs_inspect::home::init::init(&context.home, adopt)
}
