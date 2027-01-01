//! The calls and options a later release removes (layerfs-project#528).
//! They all still work: the CLI says so once on stderr when one is used,
//! and the help marks them. Name what to use instead only when this build
//! has it.
use layerfs_api::Call;
use layerfs_protocol::sdk::SdkValue;

/// Where the plan is written down.
pub const DETAILS: &str = "https://github.com/Ephemeral-AI-Lab/layerfs#planned-removals";

/// Something a later release removes.
pub struct Removal {
    /// The call or option, as the shell writes it.
    what: String,
    /// What to do instead, when this build can do it.
    instead: Option<&'static str>,
}

impl Removal {
    /// The line the CLI writes on stderr and in the call's help.
    pub fn line(&self) -> String {
        let what = &self.what;
        match self.instead {
            Some(instead) => {
                format!("{what} is planned for removal in a later release. {instead}")
            }
            None => format!(
                "{what} is planned for removal in a later release. Its replacement is not \
                 available yet, so keep using it for now. Details: {DETAILS}"
            ),
        }
    }
}

fn shell(call: &Call) -> String {
    format!("layerfs {} {}", call.family, call.call.replace('_', "-"))
}

/// The removal of `call` itself.
pub fn of_call(call: &Call) -> Option<Removal> {
    let instead = match (call.family, call.call) {
        ("machine", "doctor") => Some("Use `layerfs home doctor --full` instead."),
        ("machine" | "backup", _) | ("store", "attach" | "detach" | "move") => None,
        _ => return None,
    };
    Some(Removal {
        what: format!("`{}`", shell(call)),
        instead,
    })
}

/// The removal of `call`'s `--machine`, when the call itself stays.
pub fn of_machine_option(call: &Call) -> Option<Removal> {
    let instead = match (call.family, call.call) {
        ("sandbox", "list") => Some("Leave it out to list every Sandbox."),
        ("store", "list") => Some("Leave it out to list every Store."),
        // without it, the doctor of a Store checks the reach of no machine
        ("store", "doctor") | ("sandbox" | "store", "create") => None,
        _ => return None,
    };
    Some(Removal {
        what: format!("`--machine` on `{}`", shell(call)),
        instead,
    })
}

/// The one removal a command line of `call` with `args` uses.
pub fn used(call: &Call, args: &SdkValue) -> Option<Removal> {
    of_call(call).or_else(|| {
        args.get_text("machine")
            .and_then(|_| of_machine_option(call))
    })
}
