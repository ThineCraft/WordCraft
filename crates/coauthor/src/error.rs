use collab_live::ids::IdError;

#[derive(Debug, thiserror::Error)]
pub enum CoauthorError {
    #[error("malformed live data: {0}")]
    Malformed(String),
    #[error("live data version {0} is not supported")]
    UnsupportedVersion(u32),
    #[error("unknown identity: {0}")]
    UnknownIdentity(String),
    #[error("an entry of {bytes} bytes is over the limit of {max}")]
    OversizedPayload { bytes: usize, max: usize },
    #[error("session data of {bytes} bytes is over the limit of {max}")]
    OversizedSessionData { bytes: usize, max: usize },
    #[error(transparent)]
    Identity(#[from] IdError),
    #[error("document: {0}")]
    Docx(String),
    #[error("a picture is over the room's limit")]
    OversizedPicture,
    #[error("the bytes of picture {0} have not arrived")]
    MissingMedia(String),
}

/// Why personal Undo or Redo did nothing.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum HistoryError {
    #[error("there is nothing of yours to undo")]
    NothingToUndo,
    #[error("there is nothing of yours to redo")]
    NothingToRedo,
    /// Nothing of the action could be taken back: others changed or hold all of it, this many
    /// blocks and this many document-level parts.
    #[error("others have changed or hold everything that action did")]
    Left { blocks: usize, parts: usize },
    /// Typing still waits to be sent, behind a change whose numbers are not settled yet.
    #[error("your last change is still being placed")]
    Waiting,
    /// The entry could not be made.
    #[error("the undo could not be made: {0}")]
    Failed(String),
}

/// Why a live room call did not go through.
#[derive(Debug, thiserror::Error)]
pub enum WordLiveError {
    #[error(transparent)]
    Coauthor(#[from] CoauthorError),
    #[error(transparent)]
    Client(#[from] collab_live::client::ClientError),
    #[error(transparent)]
    Local(#[from] collab_live::client::LocalError),
    /// The change was refused in the room and nothing changed; the notice says why.
    #[error("refused in the live room: {0:?}")]
    Refused(crate::LiveNotice),
    /// The command itself failed, as it would outside a live room.
    #[error(transparent)]
    Command(#[from] wordcraft_engine::CmdError),
    #[error(transparent)]
    History(#[from] HistoryError),
}
