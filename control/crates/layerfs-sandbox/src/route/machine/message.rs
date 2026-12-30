//! Commit message shared by host requests and direct Workspace calls.
use layerfs_protocol::sdk::SdkValue;

/// A Commit `message` as a request carries it. The untyped request checked
/// it for every operation (`dispatch::checked`), so every request has one.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Message {
    /// Not sent.
    #[default]
    Absent,
    /// Sent as null.
    Null,
    /// Sent as text.
    Text(String),
    /// Sent as another value: refused before any effect.
    NotText,
}

impl Message {
    /// The message as text, when it is.
    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            _ => None,
        }
    }
}

impl Message {
    /// A request's `message` field as sent (`None`: not sent).
    pub fn read(value: Option<&SdkValue>) -> Self {
        match value {
            None => Self::Absent,
            Some(SdkValue::Null) => Self::Null,
            Some(SdkValue::Text(text)) => Self::Text(text.clone()),
            Some(_) => Self::NotText,
        }
    }
}
