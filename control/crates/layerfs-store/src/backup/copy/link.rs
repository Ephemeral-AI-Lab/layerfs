//! One Store's link to a bucket, which the Store's record holds under
//! `backups.<bucket>`.
use crate::admin::status::get::hex_text;
use crate::backup::bucket::pieces;
use layerfs_home::disk;
use layerfs_protocol::sdk::hex;
use layerfs_protocol::sdk::SdkValue;

/// The link field naming the copy a `backup.create` is about to send,
/// `{ file, sha256 }`, written before its first upload request.
/// A create that is killed, or loses its answer, after its upload replaced
/// the bucket's copy leaves it, so the next create knows that copy as this
/// home's. A create or restore that works writes a new link without it.
pub const SENDING: &str = "sending";

/// One Store's link to a bucket, its record's `backups.<bucket>`: the file
/// it backs up to, the heads it had and what its last transfer moved.
#[derive(Clone, Debug, PartialEq)]
pub struct StoreLink {
    fields: SdkValue,
}

impl StoreLink {
    /// A link `value` as a Store record holds it.
    pub fn from_record(value: SdkValue) -> Self {
        Self { fields: value }
    }

    /// The link a transfer `op` (`create` or `restore`) of file `file` leaves.
    pub fn new(
        file: &str,
        op: &str,
        bytes: u64,
        sha256: &[u8; 32],
        heads: Option<&[u8; 32]>,
    ) -> Self {
        Self::transfer(file, op, Some(bytes), sha256, heads, Some(disk::now_ms()))
    }

    /// A lost reply can leave only the digest known. Never date a prior
    /// upload from the time of its retry or infer missing logical bytes.
    pub(crate) fn transfer(
        file: &str,
        op: &str,
        bytes: Option<u64>,
        sha256: &[u8; 32],
        heads: Option<&[u8; 32]>,
        at: Option<i64>,
    ) -> Self {
        Self::from_record(SdkValue::map([
            ("file", SdkValue::text(file)),
            (
                "heads",
                heads.map(|heads| hex_text(heads)).unwrap_or_default(),
            ),
            (
                "last",
                SdkValue::map([
                    ("op", SdkValue::text(op)),
                    ("at", at.map(SdkValue::Int).unwrap_or_default()),
                    (
                        "bytes",
                        bytes.map(|n| SdkValue::Int(n as i64)).unwrap_or_default(),
                    ),
                    ("sha256", hex_text(sha256)),
                ]),
            ),
        ]))
    }

    /// The bucket file it backs up to.
    pub fn file(&self) -> Option<&str> {
        self.fields.get_text("file")
    }

    /// The size of the copy its last transfer moved.
    pub fn bytes(&self) -> Option<u64> {
        match self.fields.get("last").and_then(|last| last.get("bytes")) {
            Some(SdkValue::Int(bytes)) => u64::try_from(*bytes).ok(),
            _ => None,
        }
    }

    /// Whether it records a failed transfer (`attempt`), which only a
    /// transfer that works clears.
    pub fn failed(&self) -> bool {
        self.fields
            .get(crate::admin::status::get::ATTEMPT)
            .is_some()
    }

    /// The heads digest it records, as hex.
    pub fn heads(&self) -> Option<String> {
        match self.fields.get("heads") {
            Some(SdkValue::Text(text)) => Some(text.clone()),
            Some(SdkValue::Bytes(bytes)) => Some(hex(bytes)),
            _ => None,
        }
    }

    /// The sha256 of the copy its last transfer moved.
    pub fn sha256(&self) -> Option<[u8; 32]> {
        self.fields.get("last").and_then(|l| match l.get("sha256") {
            Some(SdkValue::Text(t)) => pieces::parse_hex32(t),
            Some(SdkValue::Bytes(b)) => b.as_slice().try_into().ok(),
            _ => None,
        })
    }

    /// The sha256 of the copy of `file` a create began to send ([`SENDING`]).
    pub fn sending(&self, file: &str) -> Option<[u8; 32]> {
        let sending = self.fields.get(SENDING)?;
        if sending.get_text("file") != Some(file) {
            return None;
        }
        sending.get_text("sha256").and_then(pieces::parse_hex32)
    }

    /// Only the target and digest identify an interrupted upload. Keep the
    /// size argument for existing callers. Older records' extra fields are ignored.
    pub fn with_sending(link: Option<Self>, file: &str, _bytes: u64, sha256: &[u8; 32]) -> Self {
        let fields = link.map_or_else(
            || SdkValue::map([("file", SdkValue::text(file))]),
            |link| link.fields,
        );
        let target = SdkValue::text(file);
        let sending = SdkValue::map([("file", target), ("sha256", hex_text(sha256))]);
        Self::from_record(disk::with_field(fields, SENDING, sending))
    }

    /// The link as written.
    pub fn to_record(&self) -> &SdkValue {
        &self.fields
    }

    /// Whether a transfer through it ever worked (it records a `last`): a
    /// link written only for a failed first attempt has none.
    pub fn transferred(&self) -> bool {
        matches!(self.fields.get("last"), Some(SdkValue::Map(_)))
    }

    /// This link with `attempt` recording a transfer `call` (`create` or
    /// `restore`) that did not work, and why: `{call, at, error}`. A link
    /// that did not exist yet names `file` and nothing else.
    pub fn with_attempt(link: Option<Self>, file: &str, call: &str, error: &str) -> Self {
        let fields = link.map_or_else(
            || SdkValue::map([("file", SdkValue::text(file))]),
            |link| link.fields,
        );
        let attempt = SdkValue::map([
            ("call", SdkValue::text(call)),
            ("at", SdkValue::Int(disk::now_ms())),
            ("error", SdkValue::text(error)),
        ]);
        Self::from_record(disk::with_field(
            fields,
            crate::admin::status::get::ATTEMPT,
            attempt,
        ))
    }
}
