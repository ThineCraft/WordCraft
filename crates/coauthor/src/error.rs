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
}
