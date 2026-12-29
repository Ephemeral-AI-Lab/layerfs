//! Create only a new SQLite Store on this Windows host.
use crate::dispatch::table::{a, call, Call, Kind::Name};
use crate::dispatch::{Context, Form};
use layerfs_home::{names::StoreName, reply::outcome::Outcome};
use layerfs_protocol::sdk::SdkValue;

const FORM: Form = Form::of(
    &["ok"],
    &[],
    &[
        "ok",
        "outcome",
        "store",
        "engine",
        "machine",
        "profile",
        "sqlite_version",
        "created_at",
    ],
);

pub(crate) fn calls() -> crate::dispatch::Calls {
    &[CALL]
}

const CALL: Call = call(
    "store",
    "create",
    &[a("name", Name)],
    &[],
    "create a private local NTFS SQLite Store with the Normal profile",
    run,
)
.form(&FORM);

fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let name = StoreName::parse(args.get_text("name").unwrap_or_default())?;
    layerfs_store::backend::sqlite::create(&context.home, &name)
}
