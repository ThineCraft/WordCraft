//! Live co-authoring in the browser: the `wordcraft:live-*` messages between a ShareCraft page
//! and WordCraft, and the seat that runs the live room client beside the app. Adapted from
//! GridCraft's `gridcraft-live-seat`; the message shapes are the same, so the page's
//! `web/live-host.js` serves both.
//!
//! The page owns the socket, the back-off and the HTTP calls; WordCraft owns the live client.
//! Every message goes between same-origin windows by `postMessage`: the editor hears only its
//! parent, on its own origin.
//!
//! Page to editor:
//! - `wordcraft:live-start` `{ document, format, canEdit }`: begin a live session for the
//!   document (`format` must be WordCraft's live format; `canEdit`: this tab may edit).
//! - `wordcraft:live-open`, `wordcraft:live-closed`: the socket opened or closed.
//! - `wordcraft:live-frame` `{ frame }`: one server frame as text, at most [`MAX_FRAME_BYTES`].
//! - `wordcraft:live-tick`: sent every minute and on visibility change; answered with a state.
//! - `wordcraft:live-base` `{ revision, at, bytes, sessionData, stamp: { atMs, seed } }`: the base
//!   the editor asked for; `sessionData` and `stamp` come together, for a checkpoint.
//! - `wordcraft:live-people` `{ people: [{ participant, name, initials, colour, connected }] }`,
//!   at most [`MAX_PEOPLE`].
//! - `wordcraft:live-media` `{ sha256, bytes }` or `{ sha256, failed: true }`: a picture the
//!   editor asked for, at most [`MAX_MEDIA_BYTES`].
//! - `wordcraft:live-media-stored` `{ sha256, ok }`: whether a picture the editor uploaded was kept.
//! - `wordcraft:live-stop`: leave now.
//!
//! Editor to page:
//! - `wordcraft:live-send` `{ frame }`: send this frame on the socket.
//! - `wordcraft:live-reset` `{ kind }`: close and reconnect after back-off; only the error's kind.
//! - `wordcraft:live-load` `{ revision, at }`: fetch this base and send `live-base`.
//! - `wordcraft:live-checkpoint` `{ ticket, at, base, bytes, sessionData, sha256 }`: upload it.
//! - `wordcraft:live-hash` `{ ticket, at, sha256, sessionSha256 }`: report the verifying hashes.
//! - `wordcraft:live-media-put` `{ sha256, mime, bytes }`: keep this picture for the room.
//! - `wordcraft:live-media-get` `{ sha256 }`: fetch this picture and send `live-media`.
//! - `wordcraft:live-notice` `{ notice }`: a notice for the page's banner, as the coauthor's
//!   `LiveNotice` JSON. Only the kinds the page shows go (F25); WordCraft shows every notice
//!   itself ([`LiveSeat::take_shown`]).
//! - `wordcraft:live-state` `{ phase, waiting, canEdit }`: answers every tick, and is sent when it
//!   changes.
//!
//! Frames, ticks and tickets are handled in the message handler ([`LiveSeat::handle`]), never
//! waiting for a frame to be drawn, so a hidden tab keeps its place, keeps its holds and sends
//! its typing. The session the person sees takes the room's changes in
//! [`LiveSeat::after_frame`].
//!
//! Nothing here logs a name, a frame, a payload or typed text: log lines name kinds and positions.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use collab_core::ids::Seq;
use collab_live::client::{ClientError, Event, LiveConfig, LocalError, Phase, Stamp, Step};
use serde_json::{Value as Json, json};
use sha2::{Digest, Sha256};
use wordcraft_coauthor::{
    CheckpointFailure, HistoryError, LiveBase, LiveNotice, MAX_SESSION_DATA_BYTES, MIN_PRESENCE_INTERVAL_MS, MediaSource, PresenceNote,
    TYPING_SEND_MS, TicketAnswer, WORDCRAFT_LIVE_FORMAT, WordCoauthor, WordLiveError,
};
use wordcraft_engine::Session;
use wordcraft_ui_egui::WordApp;
use wordcraft_ui_egui::live::{CheckpointProblem, LiveLink, LiveRefusal, OtherPlace, ShownNotice};

/// The largest server frame taken from the page.
pub const MAX_FRAME_BYTES: usize = 2 << 20;
/// The largest base file taken from the page, as for an ordinary open.
pub const MAX_BASE_BYTES: usize = 512 << 20;
/// The largest picture taken from the page, as the room keeps them.
pub const MAX_MEDIA_BYTES: usize = 32 << 20;
/// The most people a people list may name.
pub const MAX_PEOPLE: usize = 256;
/// The longest document id.
pub const MAX_DOCUMENT_ID_CHARS: usize = 128;
/// The longest stored revision name.
pub const MAX_REVISION_CHARS: usize = 128;
/// The longest person's name.
pub const MAX_NAME_CHARS: usize = 200;
/// The longest initials.
pub const MAX_INITIALS_CHARS: usize = 8;
/// The longest colour.
pub const MAX_COLOUR_CHARS: usize = 32;
/// The longest format name.
const MAX_FORMAT_CHARS: usize = 64;

/// The most page messages held while the app has the seat.
pub const MAX_QUEUED: usize = 4096;
/// The most frame and people bytes held while the app has the seat; one base may wait besides.
pub const MAX_QUEUED_BYTES: usize = 16 << 20;
/// The most picture bytes held while the app has the seat, counted apart from frames (F12): two
/// of the largest pictures.
pub const MAX_QUEUED_MEDIA_BYTES: usize = 2 * MAX_MEDIA_BYTES;
/// What a queued person costs against [`MAX_QUEUED_BYTES`]: the bound on their fields.
const PERSON_BYTES: usize = 4 * (MAX_NAME_CHARS + MAX_INITIALS_CHARS + MAX_COLOUR_CHARS) + 16;
/// The most notices kept for the app between frames; older ones go first.
const MAX_SHOWN: usize = 64;

/// The crash note's key in the frame's storage, before the document id.
pub const CRASH_NOTE_PREFIX: &str = "wordcraft-live-applying:";

/// The prefix every live message type carries.
const LIVE_PREFIX: &str = "wordcraft:live-";

/// A message from the page.
pub enum LivePageMsg {
    Start {
        document: String,
        format: String,
        can_edit: bool,
    },
    Open,
    Closed,
    Frame(String),
    Tick,
    Base(PageBase),
    People(Vec<PagePerson>),
    /// A picture the editor asked for: its bytes, or `None` when it could not be fetched.
    Media {
        sha256: String,
        bytes: Option<Vec<u8>>,
    },
    /// Whether a picture the editor uploaded was kept.
    MediaStored {
        sha256: String,
        ok: bool,
    },
    Stop,
}

/// Debug names the message and sizes, never a frame, a name or file content.
impl fmt::Debug for LivePageMsg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Start { document, format, can_edit } => {
                f.debug_struct("Start").field("document_len", &document.len()).field("format", format).field("can_edit", can_edit).finish()
            }
            Self::Open => f.write_str("Open"),
            Self::Closed => f.write_str("Closed"),
            Self::Frame(frame) => f.debug_struct("Frame").field("len", &frame.len()).finish(),
            Self::Tick => f.write_str("Tick"),
            Self::Base(base) => f
                .debug_struct("Base")
                .field("at", &base.at)
                .field("bytes", &base.bytes.len())
                .field("session_data", &base.session_data.as_ref().map(Vec::len))
                .finish(),
            Self::People(people) => f.debug_list().entries(people).finish(),
            Self::Media { bytes, .. } => f.debug_struct("Media").field("bytes", &bytes.as_ref().map(Vec::len)).finish(),
            Self::MediaStored { ok, .. } => f.debug_struct("MediaStored").field("ok", ok).finish(),
            Self::Stop => f.write_str("Stop"),
        }
    }
}

/// The base the editor asked for.
pub struct PageBase {
    pub revision: Option<String>,
    pub at: u64,
    pub bytes: Vec<u8>,
    pub session_data: Option<Vec<u8>>,
    /// The checkpoint's stamp (`at_ms`, `seed`), given with its session data.
    pub stamp: Option<(i64, u32)>,
}

/// One person in the room, as the page names them.
#[derive(Clone, PartialEq, Eq)]
pub struct PagePerson {
    pub participant: u32,
    pub name: String,
    pub initials: String,
    pub colour: String,
    pub connected: bool,
}

/// Debug shows lengths in place of the name and initials.
impl fmt::Debug for PagePerson {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PagePerson")
            .field("participant", &self.participant)
            .field("name_len", &self.name.chars().count())
            .field("initials_len", &self.initials.chars().count())
            .field("connected", &self.connected)
            .finish()
    }
}

/// The binary fields of a page message, taken from the JavaScript object apart from the rest
/// (they are never turned into JSON).
#[derive(Default)]
pub struct PageBinaries {
    pub bytes: Option<Vec<u8>>,
    pub session_data: Option<Vec<u8>>,
}

/// Why a live message was refused. Names the field only, never its value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveMsgError {
    Invalid(&'static str),
    TooLarge(&'static str),
}

impl fmt::Display for LiveMsgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(field) => write!(f, "invalid `{field}`"),
            Self::TooLarge(field) => write!(f, "`{field}` is too large"),
        }
    }
}

/// Whether a message's `type` is a live message this module reads.
pub fn is_live_type(kind: &str) -> bool {
    kind.starts_with(LIVE_PREFIX)
}

/// The kind of a live message whose binary `bytes` are a picture, not a base.
pub fn is_media_type(kind: &str) -> bool {
    kind.strip_prefix(LIVE_PREFIX) == Some("media")
}

/// Refuses a base over the limits before its bytes are copied (sizes as the browser reports them).
pub fn check_base_sizes(bytes: f64, session_data: Option<f64>) -> Result<(), LiveMsgError> {
    if !(0.0..=MAX_BASE_BYTES as f64).contains(&bytes) {
        return Err(LiveMsgError::TooLarge("bytes"));
    }
    if session_data.is_some_and(|len| !(0.0..=MAX_SESSION_DATA_BYTES as f64).contains(&len)) {
        return Err(LiveMsgError::TooLarge("sessionData"));
    }
    Ok(())
}

/// Refuses a picture over [`MAX_MEDIA_BYTES`] before its bytes are copied.
pub fn check_media_size(bytes: f64) -> Result<(), LiveMsgError> {
    if (0.0..=MAX_MEDIA_BYTES as f64).contains(&bytes) { Ok(()) } else { Err(LiveMsgError::TooLarge("bytes")) }
}

/// Reads one page message. `Ok(None)` for anything that is not a known live message, which is
/// ignored; `Err` for a live message whose fields are missing, malformed or over a limit.
pub fn parse_page_msg(data: &Json, binaries: PageBinaries) -> Result<Option<LivePageMsg>, LiveMsgError> {
    let Some(kind) = data.get("type").and_then(Json::as_str).and_then(|kind| kind.strip_prefix(LIVE_PREFIX)) else {
        return Ok(None);
    };
    let message = match kind {
        "start" => LivePageMsg::Start {
            document: document_id(data)?,
            format: text(data, "format", MAX_FORMAT_CHARS)?,
            can_edit: data.get("canEdit").and_then(Json::as_bool).ok_or(LiveMsgError::Invalid("canEdit"))?,
        },
        "open" => LivePageMsg::Open,
        "closed" => LivePageMsg::Closed,
        "tick" => LivePageMsg::Tick,
        "stop" => LivePageMsg::Stop,
        "frame" => {
            let frame = data.get("frame").and_then(Json::as_str).ok_or(LiveMsgError::Invalid("frame"))?;
            if frame.len() > MAX_FRAME_BYTES {
                return Err(LiveMsgError::TooLarge("frame"));
            }
            LivePageMsg::Frame(frame.to_string())
        }
        "base" => LivePageMsg::Base(base(data, binaries)?),
        "people" => LivePageMsg::People(people(data)?),
        "media" => {
            let sha256 = sha256_field(data)?;
            if data.get("failed").and_then(Json::as_bool) == Some(true) {
                LivePageMsg::Media { sha256, bytes: None }
            } else {
                let bytes = binaries.bytes.ok_or(LiveMsgError::Invalid("bytes"))?;
                check_media_size(bytes.len() as f64)?;
                LivePageMsg::Media { sha256, bytes: Some(bytes) }
            }
        }
        "media-stored" => {
            LivePageMsg::MediaStored { sha256: sha256_field(data)?, ok: data.get("ok").and_then(Json::as_bool).ok_or(LiveMsgError::Invalid("ok"))? }
        }
        _ => return Ok(None),
    };
    Ok(Some(message))
}

fn text(data: &Json, field: &'static str, max_chars: usize) -> Result<String, LiveMsgError> {
    let value = data.get(field).and_then(Json::as_str).ok_or(LiveMsgError::Invalid(field))?;
    if value.chars().count() > max_chars {
        return Err(LiveMsgError::TooLarge(field));
    }
    Ok(value.to_string())
}

/// A picture's SHA-256: 64 lowercase hex digits, as the page checks it.
fn sha256_field(data: &Json) -> Result<String, LiveMsgError> {
    let value = data.get("sha256").and_then(Json::as_str).ok_or(LiveMsgError::Invalid("sha256"))?;
    if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return Err(LiveMsgError::Invalid("sha256"));
    }
    Ok(value.to_string())
}

/// A document id names a storage key: letters, digits, `-` and `_` only.
fn document_id(data: &Json) -> Result<String, LiveMsgError> {
    let id = text(data, "document", MAX_DOCUMENT_ID_CHARS)?;
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err(LiveMsgError::Invalid("document"));
    }
    Ok(id)
}

fn base(data: &Json, binaries: PageBinaries) -> Result<PageBase, LiveMsgError> {
    let revision = match data.get("revision") {
        None | Some(Json::Null) => None,
        Some(_) => Some(text(data, "revision", MAX_REVISION_CHARS)?),
    };
    let at = data.get("at").and_then(Json::as_u64).ok_or(LiveMsgError::Invalid("at"))?;
    let bytes = binaries.bytes.ok_or(LiveMsgError::Invalid("bytes"))?;
    check_base_sizes(bytes.len() as f64, binaries.session_data.as_ref().map(|data| data.len() as f64))?;
    let stamp = match data.get("stamp") {
        None | Some(Json::Null) => None,
        Some(stamp) => {
            let at_ms = stamp.get("atMs").and_then(Json::as_i64).ok_or(LiveMsgError::Invalid("stamp"))?;
            let seed = stamp.get("seed").and_then(Json::as_u64).and_then(|seed| u32::try_from(seed).ok()).ok_or(LiveMsgError::Invalid("stamp"))?;
            Some((at_ms, seed))
        }
    };
    // A stamp comes with identity data: one without it is a checkpoint that lost its data on the
    // way, refused rather than loaded as a file with fresh identities.
    if binaries.session_data.is_none() && stamp.is_some() {
        return Err(LiveMsgError::Invalid("stamp"));
    }
    // Empty session data is a re-stored file with no identities: a file base, which needs no stamp.
    let session_data = binaries.session_data.filter(|data| !data.is_empty());
    if session_data.is_some() && stamp.is_none() {
        return Err(LiveMsgError::Invalid("stamp"));
    }
    let stamp = if session_data.is_some() { stamp } else { None };
    Ok(PageBase { revision, at, bytes, session_data, stamp })
}

fn people(data: &Json) -> Result<Vec<PagePerson>, LiveMsgError> {
    let list = data.get("people").and_then(Json::as_array).ok_or(LiveMsgError::Invalid("people"))?;
    if list.len() > MAX_PEOPLE {
        return Err(LiveMsgError::TooLarge("people"));
    }
    list.iter()
        .map(|person| {
            Ok(PagePerson {
                participant: person
                    .get("participant")
                    .and_then(Json::as_u64)
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or(LiveMsgError::Invalid("participant"))?,
                name: text(person, "name", MAX_NAME_CHARS)?,
                initials: text(person, "initials", MAX_INITIALS_CHARS)?,
                colour: text(person, "colour", MAX_COLOUR_CHARS)?,
                connected: person.get("connected").and_then(Json::as_bool).ok_or(LiveMsgError::Invalid("connected"))?,
            })
        })
        .collect()
}

/// A message to the page.
#[derive(Clone, PartialEq, Eq)]
pub enum LiveEditorMsg {
    Send(String),
    Reset { kind: &'static str },
    Load { revision: Option<String>, at: u64 },
    Checkpoint { ticket: String, at: u64, base: Option<String>, bytes: Vec<u8>, session_data: Vec<u8>, sha256: String },
    Hash { ticket: String, at: u64, sha256: String, session_sha256: String },
    MediaPut { sha256: String, mime: String, bytes: Arc<Vec<u8>> },
    MediaGet { sha256: String },
    Notice(Json),
    State { phase: &'static str, waiting: usize, can_edit: bool },
}

/// Debug names the message, positions and sizes; frames, notices and file content are left out.
impl fmt::Debug for LiveEditorMsg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Send(frame) => f.debug_struct("Send").field("len", &frame.len()).finish(),
            Self::Reset { kind } => f.debug_struct("Reset").field("kind", kind).finish(),
            Self::Load { at, .. } => f.debug_struct("Load").field("at", at).finish(),
            Self::Checkpoint { at, bytes, session_data, .. } => {
                f.debug_struct("Checkpoint").field("at", at).field("bytes", &bytes.len()).field("session_data", &session_data.len()).finish()
            }
            Self::Hash { at, .. } => f.debug_struct("Hash").field("at", at).finish(),
            Self::MediaPut { bytes, .. } => f.debug_struct("MediaPut").field("bytes", &bytes.len()).finish(),
            Self::MediaGet { .. } => f.write_str("MediaGet"),
            Self::Notice(notice) => f.debug_struct("Notice").field("kind", &notice.get("kind").and_then(Json::as_str)).finish(),
            Self::State { phase, waiting, can_edit } => {
                f.debug_struct("State").field("phase", phase).field("waiting", waiting).field("can_edit", can_edit).finish()
            }
        }
    }
}

impl LiveEditorMsg {
    /// The message's `type`.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Send(_) => "wordcraft:live-send",
            Self::Reset { .. } => "wordcraft:live-reset",
            Self::Load { .. } => "wordcraft:live-load",
            Self::Checkpoint { .. } => "wordcraft:live-checkpoint",
            Self::Hash { .. } => "wordcraft:live-hash",
            Self::MediaPut { .. } => "wordcraft:live-media-put",
            Self::MediaGet { .. } => "wordcraft:live-media-get",
            Self::Notice(_) => "wordcraft:live-notice",
            Self::State { .. } => "wordcraft:live-state",
        }
    }

    /// The message's fields other than `type` and its binary ones.
    pub fn fields(&self) -> Json {
        match self {
            Self::Send(frame) => json!({ "frame": frame }),
            Self::Reset { kind } => json!({ "kind": kind }),
            Self::Load { revision, at } => json!({ "revision": revision, "at": at }),
            Self::Checkpoint { ticket, at, base, sha256, .. } => json!({ "ticket": ticket, "at": at, "base": base, "sha256": sha256 }),
            Self::Hash { ticket, at, sha256, session_sha256 } => {
                json!({ "ticket": ticket, "at": at, "sha256": sha256, "sessionSha256": session_sha256 })
            }
            Self::MediaPut { sha256, mime, .. } => json!({ "sha256": sha256, "mime": mime }),
            Self::MediaGet { sha256 } => json!({ "sha256": sha256 }),
            Self::Notice(notice) => json!({ "notice": notice }),
            Self::State { phase, waiting, can_edit } => json!({ "phase": phase, "waiting": waiting, "canEdit": can_edit }),
        }
    }

    /// The binary fields, posted as `Uint8Array`s.
    pub fn binaries(&self) -> Vec<(&'static str, &[u8])> {
        match self {
            Self::Checkpoint { bytes, session_data, .. } => vec![("bytes", bytes.as_slice()), ("sessionData", session_data.as_slice())],
            Self::MediaPut { bytes, .. } => vec![("bytes", bytes.as_slice())],
            _ => Vec::new(),
        }
    }
}

/// Where the crash note is kept: the frame's `localStorage` on the web. A failure to store is
/// logged without content and does not stop the session.
pub trait CrashNotes: Send + Sync {
    fn read(&self, key: &str) -> Option<String>;
    fn write(&self, key: &str, value: &str);
    fn remove(&self, key: &str);
}

/// The pictures fetched or uploaded in this session, by key (`sha256-<hex>`): the coauthor writes
/// checkpoints with them.
#[derive(Clone, Default)]
struct SharedMedia(Arc<Mutex<BTreeMap<String, Arc<Vec<u8>>>>>);

impl SharedMedia {
    fn insert(&self, sha256: &str, bytes: Arc<Vec<u8>>) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).insert(format!("sha256-{sha256}"), bytes);
    }

    fn contains(&self, sha256: &str) -> bool {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).contains_key(&format!("sha256-{sha256}"))
    }
}

impl MediaSource for SharedMedia {
    fn bytes(&self, key: &str) -> Option<Arc<Vec<u8>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).get(key).cloned()
    }
}

/// The live seat: the live room client while a session runs, beside the egui app. The session
/// the person sees stays the app's; the seat is handed it for each change
/// ([`LiveSeat::submit`]) and once per frame ([`LiveSeat::after_frame`]).
pub struct LiveSeat {
    notes: Arc<dyn CrashNotes>,
    coauthor: Option<WordCoauthor>,
    /// Whether the page lets this tab edit; the room decides as well.
    page_may_edit: bool,
    /// The base the editor asked for and waits for.
    expected_base: Option<(Option<String>, u64)>,
    /// Whether that base, if a checkpoint, forgets its deleted identities.
    compact_base: bool,
    /// A base is loaded: until then the session keeps what it showed.
    base_loaded: bool,
    people: Vec<PagePerson>,
    crashed_at: Option<u64>,
    last_state: Option<LiveEditorMsg>,
    /// Notices for the app to show, oldest first.
    shown: VecDeque<ShownNotice>,
    media: SharedMedia,
    /// Pictures asked of the page on this connection.
    asked_media: BTreeSet<String>,
    /// Where the others' carets are, as their latest presence notes say.
    carets: BTreeMap<u32, PresenceNote>,
}

impl LiveSeat {
    pub fn new(notes: Arc<dyn CrashNotes>) -> Self {
        let idle = LiveEditorMsg::State { phase: "idle", waiting: 0, can_edit: false };
        Self {
            notes,
            coauthor: None,
            page_may_edit: false,
            expected_base: None,
            compact_base: false,
            base_loaded: false,
            people: Vec::new(),
            crashed_at: None,
            last_state: Some(idle),
            shown: VecDeque::new(),
            media: SharedMedia::default(),
            asked_media: BTreeSet::new(),
            carets: BTreeMap::new(),
        }
    }

    /// Whether a live session runs.
    pub fn is_active(&self) -> bool {
        self.coauthor.is_some()
    }

    /// The running session's coauthor.
    pub fn coauthor(&self) -> Option<&WordCoauthor> {
        self.coauthor.as_ref()
    }

    pub fn coauthor_mut(&mut self) -> Option<&mut WordCoauthor> {
        self.coauthor.as_mut()
    }

    /// The position the editor stopped in before this load, from the crash note.
    pub fn crashed_at(&self) -> Option<u64> {
        self.crashed_at
    }

    /// Whether the page lets this tab edit.
    pub fn page_may_edit(&self) -> bool {
        self.page_may_edit
    }

    /// Whether a base is loaded, so the session shows the room's document.
    pub fn base_loaded(&self) -> bool {
        self.base_loaded
    }

    /// Runs a command that changes the document on `session` and shares it. Refused, with
    /// nothing changed, when the page said this tab may only view, as well as when the room
    /// does. Returns the command's own result with what to post.
    pub fn submit(&mut self, session: &mut Session, id: &str, params: &Json, now_ms: u64) -> Result<(Json, Vec<LiveEditorMsg>), Refused> {
        let coauthor = self.editable().map_err(Refused::alone)?;
        let result = coauthor.submit(session, id, params, now_ms);
        let mut out = Vec::new();
        let outcome = match result {
            Ok((value, step)) => {
                self.after(Ok(step), &mut out);
                Ok(value)
            }
            Err(error) => Err(error),
        };
        self.finish_local(outcome, now_ms, out)
    }

    /// The person's own Undo while editing together.
    pub fn undo(&mut self, session: &mut Session, now_ms: u64) -> Result<Vec<LiveEditorMsg>, Refused> {
        let result = self.editable().map_err(Refused::alone)?.undo(session, now_ms);
        self.history_step(result, now_ms)
    }

    /// The person's own Redo while editing together.
    pub fn redo(&mut self, session: &mut Session, now_ms: u64) -> Result<Vec<LiveEditorMsg>, Refused> {
        let result = self.editable().map_err(Refused::alone)?.redo(session, now_ms);
        self.history_step(result, now_ms)
    }

    fn history_step(&mut self, result: Result<Step, WordLiveError>, now_ms: u64) -> Result<Vec<LiveEditorMsg>, Refused> {
        let mut out = Vec::new();
        let outcome = match result {
            Ok(step) => {
                self.after(Ok(step), &mut out);
                Ok(())
            }
            Err(error) => Err(error),
        };
        self.finish_local(outcome, now_ms, out).map(|((), out)| out)
    }

    fn editable(&mut self) -> Result<&mut WordCoauthor, WordLiveError> {
        let (may_edit, loaded) = (self.page_may_edit, self.base_loaded);
        let coauthor = self.coauthor.as_mut().ok_or(WordLiveError::Local(LocalError::NotLive))?;
        if !loaded {
            return Err(WordLiveError::Local(LocalError::NotLive));
        }
        if !may_edit {
            return Err(WordLiveError::Local(LocalError::ReadOnly));
        }
        Ok(coauthor)
    }

    /// What a local change produced, plus the frames and notices the flush took from the client.
    /// A refusal carries them too: an entry the flush sent counts as sent, so it must reach the
    /// page whatever happened to this change.
    fn finish_local<T>(
        &mut self,
        outcome: Result<T, WordLiveError>,
        now_ms: u64,
        mut out: Vec<LiveEditorMsg>,
    ) -> Result<(T, Vec<LiveEditorMsg>), Refused> {
        self.flush(now_ms, &mut out);
        self.note_state(false, &mut out);
        match outcome {
            Ok(value) => Ok((value, out)),
            Err(error) => Err(Refused { error, out }),
        }
    }

    /// The person's own Undo list, the most recent first.
    pub fn undo_labels(&self) -> Vec<String> {
        self.coauthor.as_ref().map(WordCoauthor::undo_labels).unwrap_or_default()
    }

    /// The person's own Redo list, the most recent first.
    pub fn redo_labels(&self) -> Vec<String> {
        self.coauthor.as_ref().map(WordCoauthor::redo_labels).unwrap_or_default()
    }

    /// Once per frame, with the session the person sees: the room's changes come into it, and a
    /// change made to it by another route than a command (drag and drop) is shared, or taken
    /// back with a notice. Also sends what is due (typing, releases, keeps).
    pub fn after_frame(&mut self, session: &mut Session, now_ms: u64) -> Vec<LiveEditorMsg> {
        let mut out = Vec::new();
        if let Some(coauthor) = self.coauthor.as_mut()
            && self.base_loaded
        {
            // The room's changes come in first; an edit by another route in a tab that may only
            // view is refused there and taken back.
            match coauthor.sync_outside(session, now_ms) {
                Ok(step) => self.after(Ok(step), &mut out),
                // Refused edits were taken back with a notice; anything else is logged.
                Err(WordLiveError::Refused(_)) => {}
                Err(error) => log::debug!("live: an edit made outside a command was not shared ({})", error_kind(&error)),
            }
        }
        self.flush(now_ms, &mut out);
        if let Some(coauthor) = self.coauthor.as_mut()
            && self.base_loaded
            && let Some(frame) = coauthor.presence(session, now_ms)
        {
            out.push(LiveEditorMsg::Send(frame));
        }
        self.note_state(false, &mut out);
        out
    }

    /// When the app should run [`Self::after_frame`] again at the latest: soon while the person
    /// holds paragraphs or has changes waiting, so typing and keeps go out without input.
    pub fn next_wake(&self) -> Option<Duration> {
        let coauthor = self.coauthor.as_ref().filter(|_| self.base_loaded)?;
        let me = coauthor.participant();
        let holds = me.is_some_and(|me| coauthor.holds().by_block.values().any(|by| *by == me));
        if coauthor.presence_waiting() {
            return Some(Duration::from_millis(MIN_PRESENCE_INTERVAL_MS));
        }
        (holds || coauthor.waiting() > 0).then(|| Duration::from_millis(TYPING_SEND_MS))
    }

    /// Whether the person may make shared changes: the page and the room both allow it.
    pub fn may_edit(&self) -> bool {
        self.page_may_edit && self.base_loaded && self.coauthor.as_ref().is_some_and(WordCoauthor::can_edit)
    }

    /// Whether the connection is not in its live phase (dropped, reconnecting, catching up).
    pub fn offline(&self) -> bool {
        self.coauthor.as_ref().is_some_and(|coauthor| coauthor.phase() != Phase::Live)
    }

    /// The notices for the app, oldest first, each once.
    pub fn take_shown(&mut self) -> Vec<ShownNotice> {
        self.shown.drain(..).collect()
    }

    /// Other people: the paragraphs they hold and where their carets are, with the page's names
    /// and colours. One the page has not named is listed without a name.
    pub fn others(&self) -> Vec<OtherPlace> {
        let Some(coauthor) = self.coauthor.as_ref().filter(|_| self.base_loaded) else { return Vec::new() };
        let me = coauthor.participant();
        let mut held: BTreeMap<u32, Vec<_>> = BTreeMap::new();
        for (id, who) in &coauthor.holds().by_block {
            if let Some(at) = coauthor.ids().block_path(*id) {
                held.entry(*who).or_default().push(at);
            }
        }
        for participant in self.carets.keys() {
            held.entry(*participant).or_default();
        }
        held.into_iter()
            .filter(|(participant, _)| Some(*participant) != me)
            .map(|(participant, holds)| {
                let person = self.people.iter().find(|person| person.participant == participant);
                let place = self.carets.get(&participant).and_then(|note| coauthor.place(note));
                let (caret, anchor) = place.map(|(caret, anchor)| (Some(caret), Some(anchor))).unwrap_or_default();
                OtherPlace {
                    participant,
                    name: person.map(|p| p.name.clone()).unwrap_or_default(),
                    initials: person.map(|p| p.initials.clone()).unwrap_or_default(),
                    colour: colour(person.map_or("", |p| p.colour.as_str())),
                    caret,
                    anchor,
                    holds,
                }
            })
            .filter(|other| other.caret.is_some() || !other.holds.is_empty())
            .collect()
    }

    /// Handles one page message at `now_ms` (a monotonic clock) and returns what to post.
    pub fn handle(&mut self, message: LivePageMsg, now_ms: u64) -> Vec<LiveEditorMsg> {
        let mut out = Vec::new();
        let tick = matches!(message, LivePageMsg::Tick);
        match message {
            LivePageMsg::Start { document, format, can_edit } => self.start(&document, &format, can_edit, now_ms, &mut out),
            LivePageMsg::People(people) => self.people = people,
            LivePageMsg::Stop => self.stop(now_ms, &mut out),
            other => self.handle_live(other, now_ms, &mut out),
        }
        self.flush(now_ms, &mut out);
        self.note_state(tick, &mut out);
        out
    }

    /// Posts the state when it changed, and always when `always`.
    fn note_state(&mut self, always: bool, out: &mut Vec<LiveEditorMsg>) {
        let state = self.state();
        if always || self.last_state.as_ref() != Some(&state) {
            self.last_state = Some(state.clone());
            out.push(state);
        }
    }

    fn handle_live(&mut self, message: LivePageMsg, now_ms: u64, out: &mut Vec<LiveEditorMsg>) {
        let Some(coauthor) = self.coauthor.as_mut() else {
            if !matches!(message, LivePageMsg::Tick) {
                log::info!("live: {} before the session started; ignored", message_name(&message));
            }
            return;
        };
        match message {
            LivePageMsg::Open => {
                // Pictures not yet arrived are asked for again on the new connection.
                self.asked_media.clear();
                // The room sends everyone's caret again.
                self.carets.clear();
                let frames = coauthor.connected(now_ms);
                out.extend(frames.into_iter().map(LiveEditorMsg::Send));
            }
            LivePageMsg::Closed => {
                self.carets.clear();
                coauthor.disconnected(now_ms);
            }
            LivePageMsg::Frame(frame) => {
                let result = coauthor.receive(&frame, now_ms);
                self.after(result, out);
            }
            LivePageMsg::Base(base) => self.load_base(base, now_ms, out),
            LivePageMsg::Media { sha256, bytes } => self.media_arrived(&sha256, bytes),
            LivePageMsg::MediaStored { sha256, ok } => {
                if !ok {
                    log::warn!("live: a picture was not kept by the room");
                    coauthor.media_failed(&sha256);
                }
            }
            LivePageMsg::Tick | LivePageMsg::Start { .. } | LivePageMsg::People(_) | LivePageMsg::Stop => {}
        }
    }

    /// A picture the page fetched: kept for checkpoints when its bytes match its hash.
    fn media_arrived(&mut self, sha256: &str, bytes: Option<Vec<u8>>) {
        let Some(coauthor) = self.coauthor.as_mut() else { return };
        match bytes {
            Some(bytes) if hex(&Sha256::digest(&bytes)) == sha256 => self.media.insert(sha256, Arc::new(bytes)),
            Some(_) => {
                log::warn!("live: a picture's bytes do not match its hash; dropped");
                coauthor.media_failed(sha256);
            }
            None => coauthor.media_failed(sha256),
        }
    }

    fn start(&mut self, document: &str, format: &str, can_edit: bool, now_ms: u64, out: &mut Vec<LiveEditorMsg>) {
        if self.coauthor.is_some() {
            log::warn!("live: a second start while a session runs; ignored");
            return;
        }
        if format != WORDCRAFT_LIVE_FORMAT {
            log::warn!("live: the page expects another format; not started");
            out.push(LiveEditorMsg::Notice(json!({ "kind": "incompatible" })));
            self.push_shown(ShownNotice::Incompatible);
            return;
        }
        let key = format!("{CRASH_NOTE_PREFIX}{document}");
        self.crashed_at = self.notes.read(&key).and_then(|note| note.trim().parse::<u64>().ok());
        let config = LiveConfig { format: WORDCRAFT_LIVE_FORMAT.to_string(), crashed_at: self.crashed_at.map(Seq) };
        let mut coauthor = match WordCoauthor::start(LiveBase::Empty, config) {
            Ok(coauthor) => coauthor,
            Err(_) => {
                log::error!("live: the editor could not be made");
                out.push(LiveEditorMsg::Reset { kind: "editor" });
                return;
            }
        };
        // The socket is not open yet: the join goes when the page says it is.
        coauthor.disconnected(now_ms);
        let notes = Arc::clone(&self.notes);
        coauthor.set_crash_note(Box::new(move |seq: Option<Seq>| match seq {
            Some(seq) => notes.write(&key, &seq.0.to_string()),
            None => notes.remove(&key),
        }));
        coauthor.set_media_source(Box::new(self.media.clone()));
        self.page_may_edit = can_edit;
        self.expected_base = None;
        self.base_loaded = false;
        self.coauthor = Some(coauthor);
    }

    /// Leaves the room: the typing waiting is sent, every hold let go, then the leave frame. The
    /// session keeps showing the document, no longer shared.
    fn stop(&mut self, now_ms: u64, out: &mut Vec<LiveEditorMsg>) {
        if let Some(mut coauthor) = self.coauthor.take() {
            out.extend(coauthor.leave(now_ms).into_iter().map(LiveEditorMsg::Send));
            for notice in coauthor.take_notices() {
                let shown = shown_notice(&notice, &self.people);
                self.push_shown(shown);
            }
        }
        self.expected_base = None;
        self.base_loaded = false;
        self.asked_media.clear();
        self.carets.clear();
    }

    fn load_base(&mut self, base: PageBase, now_ms: u64, out: &mut Vec<LiveEditorMsg>) {
        if self.expected_base.as_ref() != Some(&(base.revision.clone(), base.at)) {
            log::warn!("live: a base for position {} that was not asked for; ignored", base.at);
            return;
        }
        // A password-protected document stays one editor at a time (owner's ruling): the room is
        // left and the session goes on as the person's own.
        if base.revision.is_some() && wordcraft_docx::is_encrypted(&base.bytes) {
            log::info!("live: the document has a password; it is not edited together");
            self.stop(now_ms, out);
            // The page leaves live mode and opens it in its file session, with Save.
            out.push(LiveEditorMsg::Notice(json!({ "kind": "encrypted" })));
            self.push_shown(ShownNotice::Encrypted);
            return;
        }
        let Some(coauthor) = self.coauthor.as_mut() else { return };
        // No revision is the empty document, whatever bytes come with it, so a page fault cannot
        // give one client a different base.
        let loaded = match (&base.revision, &base.session_data, base.stamp) {
            (None, _, _) => {
                if !base.bytes.is_empty() || base.session_data.is_some() {
                    log::warn!("live: a base with no revision carried content; the empty document is used");
                }
                coauthor.load_base(LiveBase::Empty)
            }
            (Some(_), Some(session_data), Some((at_ms, seed))) => coauthor.load_base(LiveBase::Checkpoint {
                bytes: &base.bytes,
                session_data,
                stamp: Stamp { at_ms, seed },
                compact: self.compact_base,
            }),
            (Some(_), _, _) => coauthor.load_base(LiveBase::File { bytes: &base.bytes }),
        };
        if loaded.is_err() {
            log::warn!("live: the base for position {} could not be opened", base.at);
            out.push(LiveEditorMsg::Reset { kind: "base" });
            return;
        }
        self.expected_base = None;
        self.base_loaded = true;
        let result = coauthor.base_ready(now_ms);
        self.after(result, out);
    }

    /// Turns one step into messages: frames to send, the base to fetch, tickets to answer.
    fn after(&mut self, result: Result<Step, WordLiveError>, out: &mut Vec<LiveEditorMsg>) {
        let step = match result {
            Ok(step) => step,
            Err(error) => {
                let kind = reset_kind(&error);
                log::warn!("live: the editor cannot follow the room ({kind}); reconnecting");
                out.push(LiveEditorMsg::Reset { kind });
                return;
            }
        };
        out.extend(step.send.iter().cloned().map(LiveEditorMsg::Send));
        let Some(coauthor) = self.coauthor.as_ref() else { return };
        for event in &step.events {
            match event {
                Event::Presence { participant, payload } => {
                    match payload.as_deref().and_then(PresenceNote::decode) {
                        Some(note) if self.carets.len() < MAX_PEOPLE || self.carets.contains_key(&participant.0) => {
                            self.carets.insert(participant.0, note);
                        }
                        // Cleared, or not a note this editor reads.
                        _ => {
                            self.carets.remove(&participant.0);
                        }
                    }
                }
                Event::LoadBase { revision, at, compact } => {
                    self.expected_base = Some((revision.clone(), at.0));
                    self.compact_base = *compact;
                    out.push(LiveEditorMsg::Load { revision: revision.clone(), at: at.0 });
                }
                Event::CheckpointRequested { .. } | Event::VerifyRequested { .. } => {
                    if let Some(answer) = coauthor.answer_ticket(event) {
                        out.extend(ticket_messages(answer));
                    }
                }
                Event::Expired => out.push(LiveEditorMsg::Reset { kind: "expired" }),
                // The room cannot take this join now: the client is offline with its waiting work
                // kept; the page waits and joins again.
                Event::Unavailable { .. } => out.push(LiveEditorMsg::Reset { kind: "unavailable" }),
                _ => {}
            }
        }
    }

    /// Frames waiting in the client (typing, releases, keeps, heartbeats), pictures to upload or
    /// fetch, and notices for the page and the app.
    fn flush(&mut self, now_ms: u64, out: &mut Vec<LiveEditorMsg>) {
        let Some(coauthor) = self.coauthor.as_mut() else { return };
        out.extend(coauthor.tick(now_ms).into_iter().map(LiveEditorMsg::Send));
        for (sha256, mime, bytes) in coauthor.pending_uploads() {
            self.media.insert(&sha256, Arc::clone(&bytes));
            out.push(LiveEditorMsg::MediaPut { sha256, mime, bytes });
        }
        if self.base_loaded {
            for media in coauthor.state().missing_media.values() {
                if !self.media.contains(&media.sha256) && self.asked_media.insert(media.sha256.clone()) {
                    out.push(LiveEditorMsg::MediaGet { sha256: media.sha256.clone() });
                }
            }
        }
        let notices = coauthor.take_notices();
        for notice in notices {
            if posts_to_page(&notice) {
                match serde_json::to_value(&notice) {
                    Ok(json) => out.push(LiveEditorMsg::Notice(json)),
                    Err(_) => log::warn!("live: a notice could not be written"),
                }
            }
            let shown = shown_notice(&notice, &self.people);
            self.push_shown(shown);
        }
    }

    fn push_shown(&mut self, notice: ShownNotice) {
        if self.shown.len() >= MAX_SHOWN {
            self.shown.pop_front();
        }
        self.shown.push_back(notice);
    }

    fn state(&self) -> LiveEditorMsg {
        match &self.coauthor {
            None => LiveEditorMsg::State { phase: "idle", waiting: 0, can_edit: false },
            Some(coauthor) => LiveEditorMsg::State {
                phase: phase_name(coauthor.phase()),
                waiting: coauthor.waiting(),
                can_edit: self.page_may_edit && coauthor.can_edit(),
            },
        }
    }
}

/// A local change that was refused, with what the client's flush produced meanwhile (to post
/// all the same).
#[derive(Debug)]
pub struct Refused {
    pub error: WordLiveError,
    pub out: Vec<LiveEditorMsg>,
}

impl Refused {
    fn alone(error: WordLiveError) -> Self {
        Self { error, out: Vec::new() }
    }

    /// Why it was refused, as the status line tells it: never the error's own text.
    pub fn refusal(&self) -> LiveRefusal {
        match &self.error {
            WordLiveError::Refused(_) => LiveRefusal::Refused,
            WordLiveError::Local(LocalError::NotLive) => LiveRefusal::NotReady,
            WordLiveError::Local(LocalError::ReadOnly) => LiveRefusal::ViewOnly,
            WordLiveError::Local(LocalError::TooLarge) => LiveRefusal::TooLarge,
            WordLiveError::History(HistoryError::NothingToUndo) => LiveRefusal::NothingToUndo,
            WordLiveError::History(HistoryError::NothingToRedo) => LiveRefusal::NothingToRedo,
            WordLiveError::History(HistoryError::Left { .. }) => LiveRefusal::UndoLeft,
            WordLiveError::History(HistoryError::Waiting) => LiveRefusal::UndoWaiting,
            WordLiveError::Command(error) => LiveRefusal::Command(error.to_string()),
            WordLiveError::Local(LocalError::Crashed)
            | WordLiveError::History(HistoryError::Failed(_))
            | WordLiveError::Coauthor(_)
            | WordLiveError::Client(_) => LiveRefusal::Failed,
        }
    }
}

/// The notices the page shows in its banner (F25): changes the server refused, pauses, returns,
/// access and the kinds that stop the session. WordCraft shows every notice itself.
fn posts_to_page(notice: &LiveNotice) -> bool {
    matches!(
        notice,
        LiveNotice::ChangeRefused { .. }
            | LiveNotice::Paused { .. }
            | LiveNotice::Resumed
            | LiveNotice::Returned { .. }
            | LiveNotice::ReadOnly { .. }
            | LiveNotice::CannotOpen
            | LiveNotice::Incompatible
            | LiveNotice::BuildRefused
            | LiveNotice::EngineMismatch
    )
}

/// The app's copy of a notice, with people named as the page names them.
fn shown_notice(notice: &LiveNotice, people: &[PagePerson]) -> ShownNotice {
    let name = |participant: Option<u32>| {
        participant.and_then(|p| people.iter().find(|person| person.participant == p)).map(|person| person.name.clone()).unwrap_or_default()
    };
    match notice {
        LiveNotice::HeldBy { holder } => ShownNotice::HeldBy { name: name(Some(*holder)) },
        LiveNotice::LostRace { winner, text } => ShownNotice::LostRace { name: name(*winner), text: text.clone() },
        LiveNotice::NotKept { text } => ShownNotice::NotKept { text: text.clone() },
        LiveNotice::TooLarge => ShownNotice::TooLarge,
        LiveNotice::TableHeld => ShownNotice::TableHeld,
        LiveNotice::Unshared { command } => ShownNotice::Unshared { command: command.clone() },
        LiveNotice::UndoLeft { blocks, parts } => ShownNotice::UndoLeft { blocks: *blocks, parts: *parts },
        LiveNotice::UndoRefused { reason } => ShownNotice::UndoRefused { reason: reason.clone() },
        LiveNotice::RemovedFirst => ShownNotice::RemovedFirst,
        LiveNotice::ChangeRefused { reason } => ShownNotice::ChangeRefused {
            reason: serde_json::to_value(reason).ok().and_then(|code| code.as_str().map(str::to_owned)).unwrap_or_default(),
        },
        LiveNotice::Paused { entries, bytes } => ShownNotice::Paused { entries: *entries, bytes: *bytes },
        LiveNotice::Resumed => ShownNotice::Resumed,
        LiveNotice::Returned { not_applied } => ShownNotice::Returned { not_applied: *not_applied },
        LiveNotice::ReadOnly { read_only } => ShownNotice::ReadOnly { read_only: *read_only },
        LiveNotice::CannotOpen => ShownNotice::CannotOpen,
        LiveNotice::Incompatible => ShownNotice::Incompatible,
        LiveNotice::BuildRefused => ShownNotice::BuildRefused,
        LiveNotice::EngineMismatch => ShownNotice::EngineMismatch,
        LiveNotice::MediaFailed { .. } => ShownNotice::MediaFailed,
        LiveNotice::CheckpointFailed { reason } => ShownNotice::CheckpointFailed {
            reason: match reason {
                CheckpointFailure::TooLarge => CheckpointProblem::TooLarge,
                CheckpointFailure::MissingPicture => CheckpointProblem::MissingPicture,
                CheckpointFailure::Other => CheckpointProblem::Other,
            },
        },
    }
}

/// A page colour (`#rrggbb`) as an egui colour; grey for anything else.
fn colour(text: &str) -> egui::Color32 {
    let hex = text.strip_prefix('#').filter(|hex| hex.len() == 6 && hex.is_ascii());
    let channel = |at: usize| hex.and_then(|hex| hex.get(at..at + 2)).and_then(|pair| u8::from_str_radix(pair, 16).ok());
    match (channel(0), channel(2), channel(4)) {
        (Some(r), Some(g), Some(b)) => egui::Color32::from_rgb(r, g, b),
        _ => egui::Color32::GRAY,
    }
}

/// The page messages waiting while the app holds the seat, bounded by count and by bytes. On
/// overflow it sheds what a reconnect sends again (frames, ticks, people, the base, pictures) and
/// keeps the lifecycle messages; the caller resets the connection loudly instead of dropping one.
#[derive(Default)]
pub struct PageQueue {
    items: VecDeque<LivePageMsg>,
    bytes: usize,
    /// Picture bytes, counted apart from frames (F12).
    media_bytes: usize,
    has_base: bool,
    /// An overflow reset the connection: what a reconnect sends again is dropped quietly until
    /// the next lifecycle message, so one overflow gives one reset.
    overflowed: bool,
}

/// The queue overflowed; the connection must be reset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Overloaded;

impl PageQueue {
    pub fn push(&mut self, message: LivePageMsg) -> Result<(), Overloaded> {
        if is_lifecycle(&message) {
            self.push_lifecycle(message);
            return Ok(());
        }
        if self.overflowed {
            return Ok(());
        }
        let base = matches!(message, LivePageMsg::Base(_));
        let media = media_cost(&message);
        let cost = cost(&message);
        let fits = self.items.len() < MAX_QUEUED
            && if base {
                !self.has_base
            } else {
                self.bytes.saturating_add(cost) <= MAX_QUEUED_BYTES && self.media_bytes.saturating_add(media) <= MAX_QUEUED_MEDIA_BYTES
            };
        if fits {
            self.has_base |= base;
            self.bytes = self.bytes.saturating_add(cost);
            self.media_bytes = self.media_bytes.saturating_add(media);
            self.items.push_back(message);
            return Ok(());
        }
        self.shed();
        self.overflowed = true;
        Err(Overloaded)
    }

    /// Lifecycle messages are kept, bounded: an `open` or `closed` right after another replaces
    /// it (only the socket's last state matters), and past [`MAX_QUEUED`] the oldest message is
    /// dropped with a warning. Any lifecycle message ends an overflow.
    fn push_lifecycle(&mut self, message: LivePageMsg) {
        let socket = matches!(message, LivePageMsg::Open | LivePageMsg::Closed);
        self.overflowed = false;
        if socket && matches!(self.items.back(), Some(LivePageMsg::Open | LivePageMsg::Closed)) {
            self.items.pop_back();
        }
        if self.items.len() >= MAX_QUEUED {
            log::warn!("live: too many page messages waiting; the oldest was dropped");
            if let Some(dropped) = self.items.pop_front() {
                self.forget(&dropped);
            }
        }
        self.items.push_back(message);
    }

    pub fn pop(&mut self) -> Option<LivePageMsg> {
        let message = self.items.pop_front()?;
        self.forget(&message);
        Some(message)
    }

    /// How many messages wait.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn forget(&mut self, message: &LivePageMsg) {
        self.bytes = self.bytes.saturating_sub(cost(message));
        self.media_bytes = self.media_bytes.saturating_sub(media_cost(message));
        if matches!(message, LivePageMsg::Base(_)) {
            self.has_base = false;
        }
    }

    fn shed(&mut self) {
        self.items.retain(is_lifecycle);
        // Lifecycle messages cost nothing against the byte bounds.
        self.bytes = 0;
        self.media_bytes = 0;
        self.has_base = false;
    }
}

fn is_lifecycle(message: &LivePageMsg) -> bool {
    matches!(message, LivePageMsg::Start { .. } | LivePageMsg::Open | LivePageMsg::Closed | LivePageMsg::Stop)
}

/// What a waiting message costs against [`MAX_QUEUED_BYTES`]; a base is bounded on its own.
fn cost(message: &LivePageMsg) -> usize {
    match message {
        LivePageMsg::Frame(frame) => frame.len(),
        LivePageMsg::People(people) => people.len().saturating_mul(PERSON_BYTES),
        _ => 0,
    }
}

/// What a waiting picture costs against [`MAX_QUEUED_MEDIA_BYTES`].
fn media_cost(message: &LivePageMsg) -> usize {
    match message {
        LivePageMsg::Media { bytes: Some(bytes), .. } => bytes.len(),
        _ => 0,
    }
}

/// The seat and its queue: what the browser's message handler and the app share. Messages are
/// handled as they arrive; while the app holds the seat they wait for [`Self::drain`]. The live
/// flag follows the seat as each message is handled, so Save sees a start or a stop at once.
pub struct LiveCore {
    seat: RefCell<LiveSeat>,
    queue: RefCell<PageQueue>,
    active: Rc<Cell<bool>>,
}

impl LiveCore {
    pub fn new(notes: Arc<dyn CrashNotes>) -> Self {
        Self::with_flag(notes, Rc::default())
    }

    /// With the live flag the host reads.
    pub fn with_flag(notes: Arc<dyn CrashNotes>, active: Rc<Cell<bool>>) -> Self {
        Self { seat: RefCell::new(LiveSeat::new(notes)), queue: RefCell::default(), active }
    }

    pub fn seat(&self) -> &RefCell<LiveSeat> {
        &self.seat
    }

    /// Whether a live session runs.
    pub fn active(&self) -> Rc<Cell<bool>> {
        Rc::clone(&self.active)
    }

    /// One message from the page: queued, then handled at once if the seat is free.
    pub fn hear(&self, message: LivePageMsg, now_ms: u64) -> Vec<LiveEditorMsg> {
        let mut out = Vec::new();
        if self.queue.borrow_mut().push(message).is_err() {
            log::warn!("live: too many page messages waiting; resetting the connection");
            out.push(LiveEditorMsg::Reset { kind: "overloaded" });
        }
        out.extend(self.drain(now_ms));
        out
    }

    /// Handles the waiting messages in order, unless the app holds the seat.
    pub fn drain(&self, now_ms: u64) -> Vec<LiveEditorMsg> {
        let Ok(mut seat) = self.seat.try_borrow_mut() else { return Vec::new() };
        let mut out = Vec::new();
        loop {
            let next = self.queue.borrow_mut().pop();
            let Some(message) = next else { break };
            out.extend(seat.handle(message, now_ms));
            self.active.set(seat.is_active());
        }
        out
    }
}

/// Whether a `message` event is heard: from the parent window, on this window's own origin.
pub fn accepts_message(event_origin: &str, own_origin: &str, from_parent: bool) -> bool {
    from_parent && event_origin == own_origin
}

fn ticket_messages(answer: TicketAnswer) -> Vec<LiveEditorMsg> {
    match answer {
        TicketAnswer::Write { ticket, at, base, checkpoint } => vec![LiveEditorMsg::Checkpoint {
            ticket,
            at: at.0,
            base,
            sha256: hex(&checkpoint.sha256),
            bytes: checkpoint.bytes,
            session_data: checkpoint.session_data,
        }],
        TicketAnswer::Verify { ticket, at, sha256, session_sha256 } => {
            vec![LiveEditorMsg::Hash { ticket, at: at.0, sha256: hex(&sha256), session_sha256: hex(&session_sha256) }]
        }
        TicketAnswer::Failed { send } => {
            log::warn!("live: a checkpoint ticket could not be honoured");
            send.into_iter().map(LiveEditorMsg::Send).collect()
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

/// The kind of an error that makes the page reconnect; never its text.
fn reset_kind(error: &WordLiveError) -> &'static str {
    match error {
        WordLiveError::Client(ClientError::Malformed { .. }) => "malformed",
        WordLiveError::Client(ClientError::OutOfOrder { .. }) => "out_of_order",
        WordLiveError::Client(ClientError::Desync(_)) => "desync",
        WordLiveError::Client(ClientError::AgreedUnavailable { .. }) => "agreed_unavailable",
        _ => "editor",
    }
}

/// The kind of a local error, for logs.
fn error_kind(error: &WordLiveError) -> &'static str {
    match error {
        WordLiveError::Coauthor(_) => "coauthor",
        WordLiveError::Client(_) => "client",
        WordLiveError::Local(_) => "local",
        WordLiveError::Refused(_) => "refused",
        WordLiveError::Command(_) => "command",
        WordLiveError::History(_) => "history",
    }
}

fn phase_name(phase: Phase) -> &'static str {
    match phase {
        Phase::Offline => "offline",
        Phase::Joining => "joining",
        Phase::LoadingBase => "loading_base",
        Phase::CatchingUp => "catching_up",
        Phase::Live => "live",
        Phase::Resyncing => "resyncing",
        Phase::Stalled { .. } => "stalled",
        Phase::Closed => "closed",
    }
}

fn message_name(message: &LivePageMsg) -> &'static str {
    match message {
        LivePageMsg::Start { .. } => "start",
        LivePageMsg::Open => "open",
        LivePageMsg::Closed => "closed",
        LivePageMsg::Frame(_) => "frame",
        LivePageMsg::Tick => "tick",
        LivePageMsg::Base(_) => "base",
        LivePageMsg::People(_) => "people",
        LivePageMsg::Media { .. } => "media",
        LivePageMsg::MediaStored { .. } => "media-stored",
        LivePageMsg::Stop => "stop",
    }
}

/// Once per frame, before the app runs: the app has the link while a live session runs. With no
/// session the seat's notices are handed over first, as no link is left to ask for them: a
/// stopped room's last ones can carry the person's unsent text.
pub fn link_app(seat: &mut LiveSeat, app: &mut WordApp, link: impl FnOnce() -> Box<dyn LiveLink>) {
    let active = seat.is_active();
    if !active {
        app.queue_live_notices(seat.take_shown());
    }
    if active != app.live.is_some() {
        app.live = active.then(link);
    }
}
