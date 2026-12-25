//! Writing a live checkpoint, the same bytes on every editor (D483): the save stamps come from
//! the log, never from the clock or the person saving.

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::DateTime;
use collab_core::ids::Seq;
use sha2::{Digest, Sha256};
use wordcraft_doc::Document;

use crate::fingerprint::{fingerprint, shown_media};
use crate::restore::Restore;
use crate::{CoauthorError, MediaHashes, SessionData, SharedState};

/// What a save writes about itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveStamp {
    /// ISO 8601, UTC.
    pub modified: String,
    pub last_modified_by: String,
    pub revision: u32,
}

/// The stamp of the checkpoint of `state` at `at`: when the log last changed the content, the
/// author of the last content entry, and the position. Where the log has recorded no content,
/// the document's own values stay.
pub fn save_stamp(state: &SharedState, at: Seq) -> SaveStamp {
    let core = &state.doc.core;
    let logged = (state.modified_stamp_ms != 0).then(|| DateTime::from_timestamp_millis(state.modified_stamp_ms)).flatten();
    SaveStamp {
        modified: logged.map_or_else(|| core.modified.clone(), |t| t.format("%Y-%m-%dT%H:%M:%SZ").to_string()),
        last_modified_by: if state.last_author.is_empty() { core.last_modified_by.clone() } else { state.last_author.clone() },
        revision: u32::try_from(at.0).unwrap_or(u32::MAX),
    }
}

/// Where the bytes of pictures named by entries come from: pictures travel beside the log, and
/// a checkpoint carries their bytes.
pub trait MediaSource: Send + Sync {
    /// The bytes of the picture with key `key`, if they are here.
    fn bytes(&self, key: &str) -> Option<Arc<Vec<u8>>>;
}

impl MediaSource for BTreeMap<String, Arc<Vec<u8>>> {
    fn bytes(&self, key: &str) -> Option<Arc<Vec<u8>>> {
        self.get(key).cloned()
    }
}

/// The file of `doc` saved with `stamp`. Refused when a picture the document shows has no bytes,
/// as the file would lose it.
pub fn checkpoint_bytes(doc: &Document, stamp: &SaveStamp) -> Result<Vec<u8>, CoauthorError> {
    write(&shown_only(doc, None)?, stamp)
}

/// `doc` with exactly the pictures it shows, those it lacks taken from `source`. The writer
/// names pictures from all it is given, and only the shown ones are the same for everyone: a
/// cut picture stays with whoever saw it cut, and one added live is not in their document.
fn shown_only(doc: &Document, source: Option<&dyn MediaSource>) -> Result<Document, CoauthorError> {
    let mut media = BTreeMap::new();
    for key in shown_media(doc) {
        let bytes = doc.media.get(&key).cloned().or_else(|| source.and_then(|s| s.bytes(&key)));
        let bytes = bytes.ok_or_else(|| CoauthorError::MissingMedia(key.clone()))?;
        media.insert(key, bytes);
    }
    let mut out = doc.clone();
    out.media = media;
    Ok(out)
}

/// Stamps `doc` and writes it.
fn write(doc: &Document, stamp: &SaveStamp) -> Result<Vec<u8>, CoauthorError> {
    let mut stamped = doc.clone();
    stamped.core.modified.clone_from(&stamp.modified);
    stamped.core.last_modified_by.clone_from(&stamp.last_modified_by);
    stamped.core.revision = stamp.revision;
    wordcraft_docx::write(&stamped).map_err(|e| CoauthorError::Docx(e.to_string()))
}

/// One checkpoint of a live room.
#[derive(Clone, PartialEq, Eq)]
pub struct WordCheckpoint {
    /// The .docx file.
    pub bytes: Vec<u8>,
    /// What an editor loading the file needs beyond it.
    pub session_data: Vec<u8>,
    /// The SHA-256 of `bytes`.
    pub sha256: [u8; 32],
    /// The fingerprint of the document written.
    pub entered: [u8; 32],
}

impl std::fmt::Debug for WordCheckpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WordCheckpoint").field("bytes_len", &self.bytes.len()).field("session_data_len", &self.session_data.len()).finish()
    }
}

/// What the host does for one checkpoint ticket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TicketAnswer {
    /// Upload the checkpoint under the ticket.
    Write { ticket: String, at: Seq, base: Option<String>, checkpoint: WordCheckpoint },
    /// Report the hashes of the independently written checkpoint.
    Verify { ticket: String, at: Seq, sha256: [u8; 32], session_sha256: [u8; 32] },
    /// The ticket cannot be honoured: send the `checkpoint_failed` frame, and upload nothing.
    Failed { send: Option<String> },
}

/// The checkpoint of `state` at `at`.
pub(crate) fn checkpoint_of(
    state: &SharedState,
    at: Seq,
    hashes: &MediaHashes,
    source: Option<&dyn MediaSource>,
) -> Result<WordCheckpoint, CoauthorError> {
    let doc = shown_only(&state.doc, source)?;
    let bytes = write(&doc, &save_stamp(state, at))?;
    let session_data = SessionData::of(state).encode_with(Restore::between(&doc, &bytes)?)?;
    let sha256 = Sha256::digest(&bytes).into();
    Ok(WordCheckpoint { bytes, session_data, sha256, entered: fingerprint(&doc, hashes) })
}
