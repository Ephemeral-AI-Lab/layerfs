//! Stateless saved-query continuations. Only authenticated positions are trusted.
use crate::{lookup as args, store::Store};
use layerfs_protocol::daemon::{Answer, Reply};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};

// Leave room for both the result page and continuation in one control record.
const MAXIMUM_PAYLOAD: usize = 4 * 1024;

pub fn encode(store: &Store, query: SdkValue, state: SdkValue) -> Result<SdkValue, SdkRefusal> {
    let payload = payload(query, state)?;
    Ok(SdkValue::text(format!(
        "lfq1:{}:{}",
        args::hex(&payload),
        sign(store, &payload)?
    )))
}

/// The answer bytes of the token [`encode`] makes for `query` and `state`
/// (`lfq1:`, the payload's hex, `:` and a 64-character tag), unsigned.
pub fn token_bytes(query: SdkValue, state: SdkValue) -> Result<usize, SdkRefusal> {
    let text = "lfq1:".len() + 2 * payload(query, state)?.len() + 1 + 64;
    Ok(crate::filesystem::facts::value_bytes(&SdkValue::text(
        "x".repeat(text),
    )))
}

fn payload(query: SdkValue, state: SdkValue) -> Result<Vec<u8>, SdkRefusal> {
    let payload = Answer {
        id: 1,
        reply: Reply::Sdk(SdkValue::map([("query", query), ("state", state)])),
    }
    .encode()
    .map_err(|_| super::query::capacity("continuation payload exceeds control budget"))?;
    if payload.len() > MAXIMUM_PAYLOAD {
        return Err(super::query::capacity(
            "continuation payload exceeds query budget",
        ));
    }
    Ok(payload)
}

pub fn decode(store: &Store, token: &str, query: &SdkValue) -> Result<SdkValue, SdkRefusal> {
    let invalid = || args::invalid("continuation does not match this immutable pin and query");
    if token.len() > 2 * MAXIMUM_PAYLOAD + 70 {
        return Err(invalid());
    }
    let (body, tag) = token
        .strip_prefix("lfq1:")
        .and_then(|s| s.split_once(':'))
        .ok_or_else(invalid)?;
    let payload = args::unhex(body).ok_or_else(invalid)?;
    if !verified(store, &payload, tag)? {
        return Err(invalid());
    }
    let Answer {
        id: 1,
        reply: Reply::Sdk(value),
    } = Answer::decode(&payload).map_err(|_| invalid())?
    else {
        return Err(invalid());
    };
    if without_size(value.get("query")) != without_size(Some(query)) {
        return Err(invalid());
    }
    value.get("state").cloned().ok_or_else(invalid)
}

/// The query a continuation is bound to, without its page size: the size is
/// a paging control of the page that reads the token, and a page may take a
/// different one than the page that made it. Every other field names the
/// query itself and stays bound.
fn without_size(query: Option<&SdkValue>) -> Option<SdkValue> {
    query.map(|query| match query {
        SdkValue::Map(fields) => SdkValue::Map(
            (fields.iter())
                .filter(|(name, _)| name != "size")
                .cloned()
                .collect(),
        ),
        other => other.clone(),
    })
}

pub fn sign(store: &Store, payload: &[u8]) -> Result<String, SdkRefusal> {
    let tag = store
        .history()
        .query_authenticator(payload)
        .map_err(args::history)?;
    Ok(args::hex(&tag))
}

pub fn verified(store: &Store, payload: &[u8], tag: &str) -> Result<bool, SdkRefusal> {
    if tag.len() != 64 {
        return Ok(false);
    }
    let Some(tag) = args::unhex(tag) else {
        return Ok(false);
    };
    let expected = store
        .history()
        .query_authenticator(payload)
        .map_err(args::history)?;
    Ok(tag
        .iter()
        .zip(expected)
        .fold(0u8, |difference, (a, b)| difference | (a ^ b))
        == 0)
}

pub fn page(state: &SdkValue, requested: u64) -> Result<u64, SdkRefusal> {
    let next = state
        .get_int("page")
        .filter(|n| *n > 1)
        .ok_or_else(|| args::invalid("invalid continuation page"))? as u64;
    if requested != 1 && requested != next {
        return Err(args::invalid("page does not match continuation"));
    }
    Ok(next)
}
