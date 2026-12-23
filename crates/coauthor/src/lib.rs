//! WordCraft live co-authoring: the identities, holds and session data every editor of one
//! live room keeps beside its [`wordcraft_doc::Document`]. Nothing here is saved into the file.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

mod diff;
mod error;
mod holds;
mod ids;
mod session_data;

/// The lasting identity of a block, or of a tracked-change record: (participant, counter).
/// Participant 0 is what the base file held.
pub use collab_live::ids::LiveId as BlockId;
pub use diff::{BlockOp, Change, ContainerChange, DiffStats, DocPartKind, find_changes, unshareable};
pub use error::CoauthorError;
pub use holds::Holds;
pub use ids::{Container, DocIds};
pub use session_data::{MAX_SESSION_DATA_BYTES, SessionData};

/// A person's number in the live room.
pub type Participant = u32;
