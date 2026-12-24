//! What a live room tells the person: short notices the host shows, never document text in logs.

use std::fmt;

use protocol::live::RefusedReason;
use serde::Serialize;

use crate::Participant;

/// Something the host shows the person, in ShareCraft's frame. The variants GridCraft also has
/// keep its wire names.
#[derive(Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LiveNotice {
    /// The paragraph is someone else's: the change was refused and nothing changed.
    HeldBy { holder: Participant },
    /// Someone else started editing a free paragraph first (D476); `text` is the person's own
    /// text there, to copy.
    LostRace { winner: Option<Participant>, text: String },
    /// The person's hold ended (it went stale, or the place ended) and their text there was not
    /// kept; `text` is what they had typed, to copy.
    NotKept { text: String },
    /// The change is over the entry limit and was taken back (P13).
    TooLarge,
    /// The change alters a table's structure while someone else edits one of its cells (D478).
    TableHeld,
    /// The command cannot be shared in a live room and was not run, or was taken back.
    Unshared { command: String },
    /// Undo or Redo left this many blocks, and this many document-level parts (a style, the
    /// page setup, a list, a comment), alone, as others changed or hold them since.
    UndoLeft { blocks: usize, parts: usize },
    /// Undo or Redo was refused.
    UndoRefused { reason: String },
    /// The change was not made: a list, comment or part it used was removed by someone else
    /// first. No typed text was lost.
    RemovedFirst,
    /// As [`Self::RemovedFirst`], for a change that carried text; `text` is it, to copy.
    RemovedWithText { text: String },
    /// The log was not made on the document this editor was given, so it cannot follow the
    /// room: it applies no more, keeps no copy, and leaves.
    WrongBase,
    /// The server refused the person's change.
    ChangeRefused { reason: RefusedReason },
    /// New changes wait: the unsaved log is at its limit.
    Paused { entries: u64, bytes: u64 },
    /// Changes may be made again.
    Resumed,
    /// The person's place had ended and they returned; this many of the changes they made while
    /// away did nothing.
    Returned { not_applied: usize },
    /// The person's right to edit changed: `read_only` is the new state.
    ReadOnly { read_only: bool },
    /// The document cannot be opened from the log.
    CannotOpen,
    /// This editor build does not match the session.
    Incompatible,
    /// The room refused this build.
    BuildRefused,
    /// The room runs another engine build.
    EngineMismatch,
    /// A picture's bytes could not be fetched.
    MediaFailed { sha256: String },
    /// A picture the person added could not be uploaded, so the change that brought it in was
    /// taken back.
    MediaNotShared,
    /// A picture is over the room's limit, so it was not added.
    PictureTooLarge,
    /// A checkpoint of the room could not be written here, so this editor keeps none. Told
    /// once for each reason.
    CheckpointFailed { reason: CheckpointFailure },
}

/// Why a checkpoint could not be written.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointFailure {
    /// The file or what goes beside it is over the room's limit.
    TooLarge,
    /// A picture the document shows has not arrived.
    MissingPicture,
    Other,
}

/// Debug shows the length of text, never the text, so a notice in a log names no content.
impl fmt::Debug for LiveNotice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HeldBy { holder } => f.debug_struct("HeldBy").field("holder", holder).finish(),
            Self::LostRace { winner, text } => f.debug_struct("LostRace").field("winner", winner).field("text_len", &text.len()).finish(),
            Self::NotKept { text } => f.debug_struct("NotKept").field("text_len", &text.len()).finish(),
            Self::TooLarge => f.write_str("TooLarge"),
            Self::TableHeld => f.write_str("TableHeld"),
            Self::RemovedFirst => f.write_str("RemovedFirst"),
            Self::RemovedWithText { text } => f.debug_struct("RemovedWithText").field("text_len", &text.len()).finish(),
            Self::WrongBase => f.write_str("WrongBase"),
            Self::Unshared { command } => f.debug_struct("Unshared").field("command", command).finish(),
            Self::UndoLeft { blocks, parts } => f.debug_struct("UndoLeft").field("blocks", blocks).field("parts", parts).finish(),
            Self::UndoRefused { reason } => f.debug_struct("UndoRefused").field("reason_len", &reason.len()).finish(),
            Self::ChangeRefused { reason } => f.debug_struct("ChangeRefused").field("reason", reason).finish(),
            Self::Paused { entries, bytes } => f.debug_struct("Paused").field("entries", entries).field("bytes", bytes).finish(),
            Self::Resumed => f.write_str("Resumed"),
            Self::Returned { not_applied } => f.debug_struct("Returned").field("not_applied", not_applied).finish(),
            Self::ReadOnly { read_only } => f.debug_struct("ReadOnly").field("read_only", read_only).finish(),
            Self::CannotOpen => f.write_str("CannotOpen"),
            Self::Incompatible => f.write_str("Incompatible"),
            Self::BuildRefused => f.write_str("BuildRefused"),
            Self::EngineMismatch => f.write_str("EngineMismatch"),
            Self::MediaFailed { sha256 } => f.debug_struct("MediaFailed").field("sha256", sha256).finish(),
            Self::MediaNotShared => f.write_str("MediaNotShared"),
            Self::PictureTooLarge => f.write_str("PictureTooLarge"),
            Self::CheckpointFailed { reason } => f.debug_struct("CheckpointFailed").field("reason", reason).finish(),
        }
    }
}
