//! What a streamed call holds ahead of the change it applies. The plan
//! ([`super::plan`]) needs the paths of the next changes, and a stream
//! gives one change at a time, so on a Store whose provider pays a round
//! trip per demand (PostgreSQL) the next ones are taken from it together,
//! with the content of the writes among them.
use super::run::Source;
use crate::lookup as args;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::collections::VecDeque;

/// Changes taken at once.
const CHANGES: usize = 128;
/// Bytes of changes and content past which no more is taken: with the last
/// change or piece, what one call holds. The rest of a content that passes
/// it is read as it is written.
const BYTES: usize = 512 * 1024;

/// What the source gave, in its order.
enum Held {
    Change(SdkValue),
    Piece(Vec<u8>),
    EndContent,
    End,
    /// The input was lost here: refused when the call comes to it, after
    /// the changes before it.
    Lost(SdkRefusal),
}

/// A source whose next changes are known before the first of them applies.
pub struct Ahead<'s> {
    source: &'s mut dyn Source,
    held: VecDeque<Held>,
    piece: Vec<u8>,
    /// The content of the last change taken has not ended in the source.
    content: bool,
}

impl<'s> Ahead<'s> {
    pub fn new(source: &'s mut dyn Source) -> Self {
        Self {
            source,
            held: VecDeque::new(),
            piece: Vec::new(),
            content: false,
        }
    }

    fn take(&mut self) -> Held {
        if self.content {
            return match self.source.piece() {
                Ok(Some(piece)) => Held::Piece(piece.to_vec()),
                Ok(None) => Held::EndContent,
                Err(lost) => Held::Lost(lost),
            };
        }
        match self.source.next() {
            Ok(Some(change)) => Held::Change(change),
            Ok(None) => Held::End,
            Err(lost) => Held::Lost(lost),
        }
    }
}

impl Source for Ahead<'_> {
    fn ahead(&mut self) -> Vec<&SdkValue> {
        if !self.held.is_empty() {
            return Vec::new();
        }
        let (mut changes, mut bytes) = (0, 0);
        while changes < CHANGES && bytes < BYTES {
            let held = self.take();
            let last = matches!(held, Held::End | Held::Lost(_));
            match &held {
                Held::Change(change) => {
                    self.content = change.get("streamed") == Some(&SdkValue::Bool(true));
                    changes += 1;
                    bytes += size(change);
                }
                Held::Piece(piece) => bytes += piece.len(),
                _ => self.content = false,
            }
            self.held.push_back(held);
            if last {
                break;
            }
        }
        (self.held.iter())
            .filter_map(|held| match held {
                Held::Change(change) => Some(change),
                _ => None,
            })
            .collect()
    }

    fn next(&mut self) -> Result<Option<SdkValue>, SdkRefusal> {
        match self.held.pop_front() {
            Some(Held::Change(change)) => Ok(Some(change)),
            Some(Held::End) => Ok(None),
            Some(Held::Lost(lost)) => Err(lost),
            Some(Held::Piece(_) | Held::EndContent) => Err(out_of_order()),
            None => self.source.next(),
        }
    }

    fn piece(&mut self) -> Result<Option<&[u8]>, SdkRefusal> {
        match self.held.pop_front() {
            Some(Held::Piece(piece)) => {
                self.piece = piece;
                Ok(Some(&self.piece))
            }
            Some(Held::EndContent) => Ok(None),
            Some(Held::Lost(lost)) => Err(lost),
            Some(Held::Change(_) | Held::End) => Err(out_of_order()),
            None => match self.source.piece()? {
                Some(piece) => Ok(Some(piece)),
                None => {
                    self.content = false;
                    Ok(None)
                }
            },
        }
    }
}

fn out_of_order() -> SdkRefusal {
    args::invalid("streamed input: a content that belongs to no write")
}

/// The text and bytes `value` holds, with an allowance for each field.
fn size(value: &SdkValue) -> usize {
    match value {
        SdkValue::Text(text) => text.len(),
        SdkValue::Bytes(bytes) => bytes.len(),
        SdkValue::List(values) => values.iter().map(|value| 32 + size(value)).sum(),
        SdkValue::Map(fields) => (fields.iter())
            .map(|(name, value)| 64 + name.len() + size(value))
            .sum(),
        _ => 0,
    }
}
