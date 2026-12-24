//! WordCraft live co-authoring: the identities, holds and session data every editor of one
//! live room keeps beside its [`wordcraft_doc::Document`], and the `wordcraft/1` entries that
//! change them. Nothing here is saved into the file.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

mod apply;
mod build;
mod coauthor;
mod diff;
mod draft;
mod editor;
mod entry;
mod error;
mod fingerprint;
mod holds;
mod ids;
mod media;
mod named;
mod notice;
mod presence;
mod renumber;
mod restore;
mod save;
mod session_data;
mod undo;

pub use apply::{Applied, Applying, NoEffect, SharedState, apply};
pub use build::build_entry;
pub use coauthor::{IDLE_RELEASE_MS, KEEP_EVERY_MS, LiveBase, TYPING_SEND_MS, WordCoauthor};
/// The lasting identity of a block, or of a tracked-change record: (participant, counter).
/// Participant 0 is what the base file held.
pub use collab_live::ids::LiveId as BlockId;
pub use diff::{BlockOp, Change, ContainerChange, DiffStats, DocPartKind, find_changes, unshareable};
pub use editor::{CrashNote, LostText, WordLiveEditor};
pub use entry::{
    BlocksEntry, ChangedPart, ContainerOps, DocPart, ENTRY_VERSION, Entry, MediaRef, NewPart, NumberingOp, Op, StyleOp, WORDCRAFT_LIVE_FORMAT,
    WireBlock, decode, encode,
};
pub use error::{CoauthorError, HistoryError, WordLiveError};
pub use fingerprint::{MediaHashes, fingerprint};
pub use holds::{Holds, STALE_MS};
pub use ids::{Container, DocIds};
pub use media::{MAX_MEDIA_BYTES, MediaStore, media_key};
pub use notice::{CheckpointFailure, LiveNotice};
pub use presence::{MIN_PRESENCE_INTERVAL_MS, PresenceNote};
pub use save::{MediaSource, SaveStamp, TicketAnswer, WordCheckpoint, checkpoint_bytes, save_stamp};
pub use session_data::{MAX_SESSION_DATA_BYTES, SessionData};
pub use undo::{GuardedBlock, GuardedDocPart, PERSONAL_HISTORY_ACTIONS, PersonalHistory, StoryShape, UndoAction, UndoReport};

/// A person's number in the live room.
pub type Participant = u32;
