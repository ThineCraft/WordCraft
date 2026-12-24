//! Where one person's caret is (D485): the block identity and byte offset of the caret and of
//! the selection's other end, sent as a presence note rather than a log entry. Others place it
//! by identity, so their edits elsewhere do not move it.

use protocol::live::MAX_PRESENCE_BYTES;
use serde::{Deserialize, Serialize};

use crate::BlockId;

/// Carets are sent at most this often.
pub const MIN_PRESENCE_INTERVAL_MS: u64 = 100;

/// A caret and the other end of its selection, each a paragraph and a byte offset in it.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PresenceNote {
    pub caret: (BlockId, usize),
    pub anchor: (BlockId, usize),
}

/// Debug says nothing of where the person is.
impl std::fmt::Debug for PresenceNote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PresenceNote")
    }
}

impl PresenceNote {
    /// The note's text, far under the room's limit of 1,024 bytes.
    pub fn encode(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// `None` for a note over the limit or not of this form.
    pub fn decode(text: &str) -> Option<PresenceNote> {
        if text.len() > MAX_PRESENCE_BYTES {
            return None;
        }
        serde_json::from_str(text).ok()
    }
}
