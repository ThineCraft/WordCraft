//! The part of a live checkpoint only editors read: what a late joiner needs beyond the file.

use serde::{Deserialize, Serialize};
use wordcraft_doc::Document;

use crate::restore::Restore;
use crate::{CoauthorError, DocIds, Holds, SharedState};

/// The largest session data a live room accepts (ShareCraft's `live_room.rs`).
pub const MAX_SESSION_DATA_BYTES: usize = 8 << 20;

/// 2 added `restore`.
const VERSION: u32 = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionData {
    pub ids: DocIds,
    pub holds: Holds,
    pub last_author: String,
    pub last_stamp_ms: i64,
    pub modified_stamp_ms: i64,
}

impl SessionData {
    /// What a checkpoint of `state` carries.
    pub(crate) fn of(state: &SharedState) -> SessionData {
        SessionData {
            ids: (*state.ids).clone(),
            holds: (*state.holds).clone(),
            last_author: state.last_author.clone(),
            last_stamp_ms: state.last_stamp_ms,
            modified_stamp_ms: state.modified_stamp_ms,
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>, CoauthorError> {
        self.encode_with(Restore::default())
    }

    /// [`Self::encode`] with what the checkpoint's file does not keep.
    pub(crate) fn encode_with(&self, restore: Restore) -> Result<Vec<u8>, CoauthorError> {
        let wire = Wire {
            v: VERSION,
            ids: self.ids.clone(),
            holds: self.holds.clone(),
            last_author: self.last_author.clone(),
            last_stamp_ms: self.last_stamp_ms,
            modified_stamp_ms: Some(self.modified_stamp_ms),
            restore,
        };
        let bytes = serde_json::to_vec(&wire).map_err(malformed)?;
        check_size(&bytes)?;
        Ok(bytes)
    }

    /// Reads stored session data for `doc`, the document of the same checkpoint.
    pub fn decode(doc: &Document, bytes: &[u8]) -> Result<SessionData, CoauthorError> {
        SessionData::restore(&mut doc.clone(), bytes)
    }

    /// Reads stored session data and turns `doc`, as read from the checkpoint's file, into the
    /// document the checkpoint was written from.
    pub(crate) fn restore(doc: &mut Document, bytes: &[u8]) -> Result<SessionData, CoauthorError> {
        check_size(bytes)?;
        // The version first: a newer format may well have fields this one refuses.
        let Version { v } = serde_json::from_slice(bytes).map_err(malformed)?;
        if v != VERSION {
            return Err(CoauthorError::UnsupportedVersion(v));
        }
        let wire: Wire = serde_json::from_slice(bytes).map_err(malformed)?;
        wire.restore.apply(doc)?;
        wire.ids.check_against(doc)?;
        Ok(SessionData {
            ids: wire.ids,
            holds: wire.holds,
            last_author: wire.last_author,
            last_stamp_ms: wire.last_stamp_ms,
            // Data written before this was kept apart had the one stamp for both.
            modified_stamp_ms: wire.modified_stamp_ms.unwrap_or(wire.last_stamp_ms),
        })
    }
}

#[derive(Deserialize)]
struct Version {
    v: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Wire {
    v: u32,
    ids: DocIds,
    holds: Holds,
    last_author: String,
    last_stamp_ms: i64,
    #[serde(default)]
    modified_stamp_ms: Option<i64>,
    #[serde(default)]
    restore: Restore,
}

fn check_size(bytes: &[u8]) -> Result<(), CoauthorError> {
    if bytes.len() > MAX_SESSION_DATA_BYTES {
        return Err(CoauthorError::OversizedSessionData { bytes: bytes.len(), max: MAX_SESSION_DATA_BYTES });
    }
    Ok(())
}

fn malformed(e: serde_json::Error) -> CoauthorError {
    CoauthorError::Malformed(e.to_string())
}
