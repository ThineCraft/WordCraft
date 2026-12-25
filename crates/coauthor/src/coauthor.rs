//! One person's WordCraft in a live room: their session's commands become `wordcraft/1` entries,
//! the room's entries become their document, and the draft layer keeps typing cheap (D477).
//!
//! The session the person edits is the host's. After every call that may change the shared
//! state ([`WordCoauthor::receive`], [`WordCoauthor::base_ready`]) the host calls
//! [`WordCoauthor::show`], which puts the shared document with the draft on top into the session
//! and keeps the caret in its block by identity (D485).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use collab_core::ids::Seq;
use collab_live::client::{AgreedSnapshot, Effect, Event, LiveClient, LiveConfig, LocalError, Mode, Phase, Stamp, Step};
use protocol::live::{AGREEMENT_EVERY, LiveBuild, LiveClientMsg, MAX_PAYLOAD_BYTES, MajorReason, RefusedReason};
use serde_json::Value;
use sha2::{Digest, Sha256};
use wordcraft_doc::edit::{Renumber, block_refs};
use wordcraft_doc::{Block, Document, Pos};
use wordcraft_engine::{Selection, Session};

use crate::apply::{Applying, apply};
use crate::build::Picture;
use crate::build::{build_blocks, name_pictures};
use crate::draft::{Draft, block_size};
use crate::editor::{CrashNote, LostText, WordLiveEditor, block_lines, entry_lines};
use crate::entry::{Entry, NumberingOp, Op, map_revisions};
use crate::fingerprint::shown_media;
use crate::media::{recorded_hash, sha256_hex};
use crate::renumber::settle_numbers;
use crate::save::checkpoint_of;
use crate::undo::{PersonalHistory, TYPING_LABEL, action_from_applied};
use crate::{
    BlockId, BlockOp, Change, CheckpointFailure, CoauthorError, DocIds, HistoryError, Holds, LiveNotice, MIN_PRESENCE_INTERVAL_MS, MediaHashes,
    MediaSource, MediaStore, Participant, PresenceNote, STALE_MS, SessionData, SharedState, TicketAnswer, WordCheckpoint, WordLiveError, encode,
    find_changes, fingerprint, unshareable,
};

/// Typing is sent at most this often (D477).
pub const TYPING_SEND_MS: u64 = 500;
/// A paragraph is let go this long after its holder's last edit in it (D475).
pub const IDLE_RELEASE_MS: u64 = 10_000;
/// While holding anything, the person says they are still there this often (D475).
pub const KEEP_EVERY_MS: u64 = 10_000;

/// The longest command id a notice repeats.
const MAX_NOTICE_COMMAND_CHARS: usize = 64;

/// The most a draft may grow to before an edit goes as an ordinary entry, which can then be
/// refused whole as too large: half the entry limit, leaving room for JSON escaping.
const MAX_DRAFT_BYTES: usize = MAX_PAYLOAD_BYTES / 2;

/// Commands that are typing or deleting, whose single-paragraph changes may wait in the draft
/// (F20). Any other command's change is sent at once.
const TYPING: &[&str] = &[
    "text.insert",
    "text.backspace",
    "text.delete",
    "text.deleteWordBack",
    "text.deleteWordForward",
    "text.deleteSentenceBack",
    "text.lineBreak",
    "text.tab",
    "text.nbsp",
    "text.nbHyphen",
    "text.optionalHyphen",
    "text.emDash",
    "text.ellipsis",
    "text.copyright",
    "text.registered",
    "text.trademark",
    "text.typeCode",
];

/// What a live editor starts from.
pub enum LiveBase<'a> {
    /// The empty document, for a log with no stored revision.
    Empty,
    /// The document's stored file, for the first live session: identities numbered afresh,
    /// nothing held.
    File { bytes: &'a [u8] },
    /// A durable checkpoint with its session data. `stamp` and `compact` come from the room;
    /// block identities are never reused, so there is nothing for `compact` to forget.
    Checkpoint { bytes: &'a [u8], session_data: &'a [u8], stamp: Stamp, compact: bool },
}

impl LiveBase<'_> {
    fn state(&self) -> Result<SharedState, CoauthorError> {
        match self {
            LiveBase::Empty => SharedState::from_base(Document::new()),
            LiveBase::File { bytes } => SharedState::from_base(read(bytes)?),
            LiveBase::Checkpoint { bytes, session_data, .. } => {
                let mut doc = read(bytes)?;
                let data = SessionData::restore(&mut doc, session_data)?;
                Ok(SharedState {
                    doc,
                    ids: Arc::new(data.ids),
                    holds: Arc::new(data.holds),
                    last_author: data.last_author,
                    last_stamp_ms: data.last_stamp_ms,
                    modified_stamp_ms: data.modified_stamp_ms,
                    missing_media: BTreeMap::new(),
                })
            }
        }
    }
}

fn read(bytes: &[u8]) -> Result<Document, CoauthorError> {
    wordcraft_docx::read(bytes).map_err(|e| CoauthorError::Docx(e.to_string()))
}

/// A content entry held back until the pictures it brings in are stored in the room; entries
/// made after it wait behind it, in order (D481, F11). It shows at once all the same.
struct Queued {
    entry: Entry,
    payload: String,
    /// The pictures it waits for, by SHA-256.
    needs: BTreeSet<String>,
    makes_numbers: bool,
    /// The numbers its parts, comments and lists have as shown now.
    numbers: Option<Renumber>,
    undo: bool,
    /// The person's history before this entry, put back if it is taken back.
    history: PersonalHistory,
}

/// An own entry the server has not put in order yet.
struct OwnSent {
    /// Its local number, which [`WordLiveEditor`] keeps its result under; `None` for a hold,
    /// release or keep, which has nothing to report.
    key: Option<u64>,
    /// For an entry that made parts, comments or lists: the numbers they had when the draft was
    /// last brought in line with them.
    numbers: Option<Renumber>,
    /// Its lost text was already told, when the draft built on it was dropped.
    told: bool,
    /// An undo or redo: one that has no effect is told as refused, not as lost text.
    undo: bool,
}

/// A notice about text the person lost in one block, waiting for the draft to be checked.
struct Lost {
    winner: Option<Participant>,
    text: String,
    race: bool,
}

/// One person's live editing of a WordCraft document.
pub struct WordCoauthor {
    client: LiveClient<WordLiveEditor>,
    editor: WordLiveEditor,
    draft: Draft,
    /// The person was told the base does not fit the log ([`Self::wrong_base`]).
    wrong_base_told: bool,
    /// Frames made outside a call that returns them (the first join).
    outbox: Vec<String>,
    notices: Vec<LiveNotice>,
    checkpoint_failures: Mutex<CheckpointFailures>,
    /// What the session was last given: the shared document with the draft on top, and the
    /// identities it was shown with.
    shown: Document,
    shown_ids: Arc<DocIds>,
    /// The shared state changed since the session was last shown it.
    behind: bool,
    /// The paragraph the caret was in when last seen.
    caret: Option<BlockId>,
    /// When the person last changed each paragraph they hold.
    last_edit: BTreeMap<BlockId, u64>,
    /// When a hold, a hold-taking entry or a keep was last sent.
    last_alive_ms: Option<u64>,
    /// The newest log stamp seen, and when by the person's clock it was first seen.
    log_clock: Option<(i64, u64)>,
    /// When a keep was last sent to move the log's clock past a stale hold.
    last_nudge_ms: Option<u64>,
    /// Whether the host lets this person write ([`Self::set_page_may_edit`]).
    page_may_edit: bool,
    /// Own entries waiting for the server, oldest first, as the client queues them.
    own: VecDeque<OwnSent>,
    /// The highest log position applied, so an own entry met again in a catch-up settles nothing.
    highest_applied: u64,
    /// Text the person lost, by block, until the draft has been checked against the holds.
    lost: BTreeMap<BlockId, Lost>,
    /// Whether the person was told changes wait.
    paused_told: bool,
    /// Whether a session was ever given [`Self::shown`]: before that, its document is not one
    /// this editor showed, so there is no direct edit to report.
    shown_once: bool,
    /// The person's display name, carried by every content entry (D483).
    author: String,
    /// The local number the client gives the next entry.
    next_local: u64,
    /// The pictures hashed so far.
    hashes: MediaHashes,
    /// Where the bytes of pictures named by entries come from.
    media: Option<Box<dyn MediaSource>>,
    /// The person's old shown copy, written when the room archives an expired return, for the
    /// archive ticket that follows.
    archived: Option<WordCheckpoint>,
    /// The person's own actions, for personal Undo and Redo (D484).
    history: PersonalHistory,
    /// The label of the action the draft's changes belong to.
    draft_label: Option<String>,
    /// Pictures whose bytes the host still has to upload: (SHA-256 in hex, type, bytes).
    uploads: Vec<(String, String, Arc<Vec<u8>>)>,
    /// The bytes of pictures added or fetched, outside the editor's snapshots (P11).
    pictures: MediaStore,
    /// Uploads the room has not answered yet, by SHA-256: the type.
    uploading: BTreeMap<String, String>,
    /// Pictures the room is known to keep.
    stored: BTreeSet<String>,
    /// Pictures already asked for on this connection.
    asked: BTreeSet<String>,
    /// Entries waiting for their pictures.
    queue: VecDeque<Queued>,
    /// The shared state with the queued entries on top, while any wait.
    projected: Option<Box<SharedState>>,
    /// The caret last given to the client, and when.
    presence: Option<(PresenceNote, u64)>,
    /// A moved caret waits for [`MIN_PRESENCE_INTERVAL_MS`] to pass.
    presence_waiting: bool,
}

impl WordCoauthor {
    /// A live editor on `base`, with the join frame ready for the first [`Self::tick`].
    pub fn start(base: LiveBase<'_>, config: LiveConfig) -> Result<WordCoauthor, WordLiveError> {
        let state = base.state()?;
        let editor = WordLiveEditor::new(state.clone()).on_empty_base(matches!(base, LiveBase::Empty));
        let build = if cfg!(target_arch = "wasm32") { LiveBuild::Browser } else { LiveBuild::Desktop };
        let mut client = LiveClient::new(config).with_live_capabilities(true, build);
        let outbox = client.connected(0);
        let shown = state.doc.clone();
        let shown_ids = state.ids.clone();
        Ok(WordCoauthor {
            client,
            editor,
            wrong_base_told: false,
            draft: Draft::default(),
            outbox,
            notices: Vec::new(),
            checkpoint_failures: Mutex::default(),
            shown,
            shown_ids,
            behind: true,
            caret: None,
            last_edit: BTreeMap::new(),
            last_alive_ms: None,
            log_clock: None,
            last_nudge_ms: None,
            page_may_edit: true,
            own: VecDeque::new(),
            highest_applied: 0,
            lost: BTreeMap::new(),
            paused_told: false,
            shown_once: false,
            next_local: 1,
            author: String::new(),
            hashes: MediaHashes::default(),
            media: None,
            archived: None,
            history: PersonalHistory::default(),
            draft_label: None,
            uploads: Vec::new(),
            pictures: MediaStore::default(),
            uploading: BTreeMap::new(),
            stored: BTreeSet::new(),
            asked: BTreeSet::new(),
            queue: VecDeque::new(),
            projected: None,
            presence: None,
            presence_waiting: false,
        })
    }

    /// A new connection is open: returns the join frame.
    pub fn connected(&mut self, now_ms: u64) -> Vec<String> {
        // Frames kept for the old connection go again from the client, which counts every
        // waiting entry as unsent once it reconnects.
        self.outbox.clear();
        // Answers lost with the old connection are asked for again.
        self.asked.clear();
        self.uploads = self.uploading.iter().filter_map(|(sha256, mime)| Some((sha256.clone(), mime.clone(), self.pictures.get(sha256)?))).collect();
        self.client.connected(now_ms)
    }

    /// The connection dropped. Typing goes on into the draft, which is sent once live again.
    pub fn disconnected(&mut self, now_ms: u64) {
        self.outbox.clear();
        self.client.disconnected(now_ms);
    }

    /// Handles one frame from the room; call [`Self::show`] after it.
    pub fn receive(&mut self, frame: &str, now_ms: u64) -> Result<Step, WordLiveError> {
        let agreed = self.client.agreed_seq();
        let mut step = self.client.receive(&mut self.editor, frame, now_ms)?;
        self.note_log_time(now_ms);
        self.after_step(&step);
        self.report_agreement(agreed, &mut step);
        Ok(self.outbox_first(step))
    }

    /// Resets the editor to the base [`Event::LoadBase`] named; call [`Self::base_ready`] next.
    /// A base that cannot be opened leaves the current editor as it was.
    pub fn load_base(&mut self, base: LiveBase<'_>) -> Result<(), WordLiveError> {
        let mut editor = WordLiveEditor::new(base.state()?).on_empty_base(matches!(base, LiveBase::Empty));
        editor.take_over(&mut self.editor);
        self.editor = editor;
        self.wrong_base_told = false;
        self.projected = None;
        self.behind = true;
        // The history names blocks and versions of the state just left (D484).
        self.history.clear();
        Ok(())
    }

    /// The base is loaded; call [`Self::show`] after it.
    pub fn base_ready(&mut self, now_ms: u64) -> Result<Step, WordLiveError> {
        let agreed = self.client.agreed_seq();
        let mut step = self.client.base_ready(&mut self.editor, now_ms)?;
        self.note_log_time(now_ms);
        self.after_step(&step);
        self.report_agreement(agreed, &mut step);
        Ok(self.outbox_first(step))
    }

    /// Runs a command on the person's session and shares what it changed.
    ///
    /// Returns the command's own result with the frames to send. A command that would change a
    /// paragraph someone else holds, replace the document, or make an entry over the limit
    /// changes nothing and is refused with a notice (P3, P13, P14).
    pub fn submit(&mut self, session: &mut Session, id: &str, params: &Value, now_ms: u64) -> Result<(Value, Step), WordLiveError> {
        if self.behind {
            self.show(session);
        }
        match id {
            "edit.undo" => return self.history_move(session, false, 1, now_ms).map(|step| (Value::Null, step)),
            "edit.redo" => return self.history_move(session, true, 1, now_ms).map(|step| (Value::Null, step)),
            "edit.undoTo" => {
                let count = params.get("count").and_then(Value::as_u64).unwrap_or(1).max(1);
                return self.history_move(session, false, count, now_ms).map(|step| (Value::Null, step));
            }
            _ => {}
        }
        if replaces_document(id, params) || runs_history(session, id, params, 0) {
            return Err(self.refuse(LiveNotice::Unshared { command: id.chars().take(MAX_NOTICE_COMMAND_CHARS).collect() }));
        }
        let mutates = session.registry.get(id).is_some_and(|spec| spec.mutates);
        if mutates && self.client.phase() == Phase::Live && !self.client.can_edit() {
            return Err(LocalError::ReadOnly.into());
        }
        let before_doc = session.doc.clone();
        let before_sel = session.sel.clone();
        let document = session.document_id();
        let rev = session.rev();
        let value = session.run(id, params)?;
        if session.document_id() != document {
            put_back_document(session, document);
            self.put_back(session, before_doc, before_sel);
            return Err(self.refuse(LiveNotice::Unshared { command: id.chars().take(MAX_NOTICE_COMMAND_CHARS).collect() }));
        }
        let mut step = Step::default();
        if mutates || session.rev() != rev {
            self.share_or_keep(session, before_doc, before_sel, Some(id), now_ms, &mut step)?;
        } else {
            self.note_caret(session);
        }
        self.housekeeping(now_ms, &mut step);
        Ok((value, self.outbox_first(step)))
    }

    /// Shares whatever changed the session's document outside [`Self::submit`] (drag and drop,
    /// a direct edit), with the same checks (P4, F19). Call it once per frame.
    ///
    /// The session must show the latest shared state ([`Self::show`] after every receive): a
    /// direct edit made on an older one cannot be placed and is dropped.
    pub fn sync_outside(&mut self, session: &mut Session, now_ms: u64) -> Result<Step, WordLiveError> {
        if self.behind {
            self.show(session);
            return Ok(self.outbox_first(Step::default()));
        }
        let before_doc = self.shown.clone();
        let before_sel = session.sel.clone();
        let mut step = Step::default();
        self.share_or_keep(session, before_doc, before_sel, None, now_ms, &mut step)?;
        self.housekeeping(now_ms, &mut step);
        Ok(self.outbox_first(step))
    }

    /// Puts the shared document, with the draft on top, into the session. The caret and the
    /// selection's other end stay in their blocks by identity; the session's own undo history is
    /// emptied, as it would take back other people's work (F8).
    pub fn show(&mut self, session: &mut Session) {
        self.report_dropped_edit(session);
        let anchor = self.shown_ids.pos_to_block(&self.shown, &session.sel.anchor);
        let focus = self.shown_ids.pos_to_block(&self.shown, &session.sel.focus);
        self.reconcile_draft();
        let doc = self.to_show();
        let place = |at: Option<(BlockId, usize)>, old: &Pos, doc: &Document, ids: &DocIds| {
            at.and_then(|(id, off)| ids.block_to_pos(doc, id, off)).unwrap_or_else(|| doc.clamp(old))
        };
        let ids = self.view().ids.clone();
        let sel = Selection { anchor: place(anchor, &session.sel.anchor, &doc, &ids), focus: place(focus, &session.sel.focus, &doc, &ids) };
        self.set_shown(session, doc, ids, sel);
    }

    /// Time passed: sends the draft once it is [`TYPING_SEND_MS`] old, lets go of paragraphs the
    /// caret left or that went [`IDLE_RELEASE_MS`] without an edit, and says the person is still
    /// there every [`KEEP_EVERY_MS`] while they hold anything. Moves the log's clock on when a
    /// holder has gone silent with nobody writing ([`Self::awaits_stale_hold`]). Works without
    /// frames being drawn, so a hidden tab still sends its typing.
    pub fn tick(&mut self, now_ms: u64) -> Vec<String> {
        let mut step = Step { send: std::mem::take(&mut self.outbox), events: Vec::new() };
        self.housekeeping(now_ms, &mut step);
        step.send.extend(self.client.tick(now_ms));
        step.send
    }

    /// Whether the log turned out not to be made on the base given: an entry named a block of
    /// the base file that the empty document never had. From then on nothing is applied, sent
    /// or checkpointed, and the host should [`Self::leave`].
    pub fn wrong_base(&self) -> bool {
        self.editor.wrong_base()
    }

    /// The person leaves: sends the draft, lets go of everything held, then the leave frame.
    pub fn leave(&mut self, now_ms: u64) -> Vec<String> {
        let mut step = Step { send: std::mem::take(&mut self.outbox), events: Vec::new() };
        // Entries still waiting for a picture cannot go.
        self.abandon_queue();
        self.flush(now_ms, &mut step);
        // What could not be sent (offline, read only, or waiting on an own entry's numbers) is
        // gone once the person has left: they are told, with the text.
        for id in self.draft.ids().collect::<Vec<_>>() {
            if let Some(block) = self.draft.remove(id) {
                self.notices.push(LiveNotice::NotKept { text: block.as_para().map(|p| p.plain_text()).unwrap_or_default() });
            }
        }
        let held = self.my_holds();
        if !held.is_empty() && !self.wrong_base() {
            self.send_entry(&Entry::Release { blocks: held }, now_ms, &mut step);
        }
        step.send.extend(self.client.tick(now_ms));
        step.send.extend(self.client.leave());
        step.send
    }

    /// Notices for the host to show, oldest first, each once.
    pub fn take_notices(&mut self) -> Vec<LiveNotice> {
        let mut notices = std::mem::take(&mut self.notices);
        notices.append(&mut self.checkpoint_failures().waiting);
        notices
    }

    pub fn phase(&self) -> Phase {
        self.client.phase()
    }

    pub fn can_edit(&self) -> bool {
        self.client.can_edit()
    }

    /// How many of the person's entries wait for the server, or for their pictures.
    pub fn waiting(&self) -> usize {
        self.client.pending().saturating_add(self.queue.len())
    }

    /// Who is editing a block, as the person's document shows it.
    pub fn holder_of(&self, id: BlockId) -> Option<Participant> {
        self.editor.state().holds.holder(id)
    }

    /// The identities of the shared document.
    pub fn ids(&self) -> &DocIds {
        &self.editor.state().ids
    }

    /// The shared document, without the draft.
    pub fn shared(&self) -> &Document {
        &self.editor.state().doc
    }

    /// The whole shared state: document, identities, holds and what goes beside them.
    pub fn state(&self) -> &SharedState {
        self.editor.state()
    }

    pub fn holds(&self) -> &Holds {
        &self.editor.state().holds
    }

    /// The person's number in the room, once joined.
    pub fn participant(&self) -> Option<Participant> {
        self.me()
    }

    /// The pictures the person's entries bring in, for the host to upload beside the log, each
    /// once: (SHA-256 in hex, type, bytes). An entry waits until [`Self::media_stored`] says its
    /// pictures are kept.
    pub fn pending_uploads(&mut self) -> Vec<(String, String, Arc<Vec<u8>>)> {
        std::mem::take(&mut self.uploads)
    }

    /// The room answered an upload. Kept: the entries waiting for the picture go. Not kept: the
    /// change that brought it in is taken back, with what was made on top of it, and the person
    /// is told. Call [`Self::show`] after it.
    pub fn media_stored(&mut self, sha256: &str, ok: bool, now_ms: u64) -> Result<Step, WordLiveError> {
        if self.uploading.remove(sha256).is_none() {
            return Ok(Step::default());
        }
        if ok {
            self.stored.insert(sha256.to_owned());
        } else {
            self.notices.push(LiveNotice::MediaNotShared);
            self.take_back(sha256);
        }
        self.behind = true;
        let mut step = Step::default();
        self.housekeeping(now_ms, &mut step);
        Ok(self.outbox_first(step))
    }

    /// Bytes fetched for the picture with this SHA-256: kept when they match it. Call
    /// [`Self::show`] after it.
    pub fn media_arrived(&mut self, sha256: &str, bytes: Vec<u8>) {
        if sha256_hex(&bytes) != sha256 {
            log::warn!(target: "wordcraft_coauthor", "a picture's bytes do not match its hash; dropped");
            self.media_failed(sha256);
            return;
        }
        self.pictures.add(Arc::new(bytes));
        self.behind = true;
    }

    /// The pictures to fetch from the room, by SHA-256: those the document names and the store
    /// does not have, each once a connection, and those a checkpoint lacked.
    pub fn wanted_media(&mut self) -> Vec<String> {
        let again = std::mem::take(&mut self.checkpoint_failures().wanted);
        for sha256 in &again {
            self.asked.remove(sha256);
        }
        let missing: Vec<String> = self.view().missing_media.values().map(|m| m.sha256.clone()).chain(again).collect();
        missing.into_iter().filter(|sha256| self.pictures.get(sha256).is_none() && self.asked.insert(sha256.clone())).collect()
    }

    /// The bytes of the picture with this SHA-256 could not be fetched: the person is told.
    pub fn media_failed(&mut self, sha256: &str) {
        self.notices.push(LiveNotice::MediaFailed { sha256: sha256.to_owned() });
    }

    /// The person's caret as a presence frame to send, when it moved since the last one and
    /// [`MIN_PRESENCE_INTERVAL_MS`] passed. Call it after [`Self::sync_outside`], so the session
    /// shows what was shared. A caret outside a paragraph says nothing.
    pub fn presence(&mut self, session: &Session, now_ms: u64) -> Option<String> {
        self.presence_waiting = false;
        if !self.shown_once || self.behind {
            return None;
        }
        let at = |pos: &Pos| self.shown_ids.pos_to_block(&self.shown, pos);
        let caret = at(&session.sel.focus)?;
        let note = PresenceNote { caret, anchor: at(&session.sel.anchor).unwrap_or(caret) };
        if let Some((sent, at_ms)) = &self.presence {
            if *sent == note {
                return None;
            }
            if now_ms.saturating_sub(*at_ms) < MIN_PRESENCE_INTERVAL_MS {
                self.presence_waiting = true;
                return None;
            }
        }
        // While not live the client keeps the newest note and sends it on rejoining.
        let frame = self.client.presence(note.encode()).ok()?;
        self.presence = Some((note, now_ms));
        frame
    }

    /// Whether a moved caret waits to be sent, so the host should call [`Self::presence`] soon.
    pub fn presence_waiting(&self) -> bool {
        self.presence_waiting
    }

    /// Where `note`'s caret and selection anchor are in the document the session was last
    /// shown; `None` when the caret's paragraph is gone.
    pub fn place(&self, note: &PresenceNote) -> Option<(Pos, Pos)> {
        let at = |(id, off): (BlockId, usize)| self.shown_ids.block_to_pos(&self.shown, id, off);
        let caret = at(note.caret)?;
        let anchor = at(note.anchor).unwrap_or_else(|| caret.clone());
        Some((caret, anchor))
    }

    /// Takes back the person's newest own action (D484): an ordinary entry that puts back what
    /// the action changed, where others have not changed it since and nobody else holds it.
    /// What was left alone is told in [`LiveNotice::UndoLeft`]. The session shows the result.
    pub fn undo(&mut self, session: &mut Session, now_ms: u64) -> Result<Step, WordLiveError> {
        self.history_move(session, false, 1, now_ms)
    }

    /// Brings back the person's newest undone action, as [`Self::undo`] does.
    pub fn redo(&mut self, session: &mut Session, now_ms: u64) -> Result<Step, WordLiveError> {
        self.history_move(session, true, 1, now_ms)
    }

    /// The labels of the person's own actions Undo would take back, newest first.
    pub fn undo_labels(&self) -> Vec<String> {
        self.history.undo_labels()
    }

    /// The labels of the person's own actions Redo would bring back, newest first.
    pub fn redo_labels(&self) -> Vec<String> {
        self.history.redo_labels()
    }

    /// Where the bytes of pictures named by entries come from, for checkpoints.
    pub fn set_media_source(&mut self, source: Box<dyn MediaSource>) {
        self.media = Some(source);
    }

    /// The checkpoint at `at` of the agreed state, without anything shown that still waits.
    pub fn checkpoint(&self, at: Seq) -> Result<WordCheckpoint, WordLiveError> {
        if self.wrong_base() {
            return Err(CoauthorError::Malformed("the log was not made on this base".into()).into());
        }
        let snapshot = self.client.agreed_snapshot(&self.editor, at).inspect_err(|_| self.checkpoint_failed(CheckpointFailure::Other))?;
        let state = match snapshot {
            AgreedSnapshot::Editor(editor) => editor.state(),
            AgreedSnapshot::Saved(state) => state,
        };
        let written = checkpoint_of(state, at, &self.hashes, Some(&self.sources()));
        Ok(written.inspect_err(|error| {
            if matches!(error, CoauthorError::MissingMedia(_)) {
                self.want_shown_pictures(state);
            }
            self.checkpoint_failed(failure(error));
        })?)
    }

    fn sources(&self) -> Sources<'_> {
        Sources { pictures: &self.pictures, other: self.media.as_deref() }
    }

    /// Fetch every picture `state` shows and lacks, for the next offer of a checkpoint ticket
    /// (D481).
    fn want_shown_pictures(&self, state: &SharedState) {
        let lacking: Vec<String> = shown_media(&state.doc)
            .iter()
            .filter(|key| !state.doc.media.contains_key(*key) && self.sources().bytes(key).is_none())
            .filter_map(|key| recorded_hash(key).map(str::to_owned))
            .collect();
        self.checkpoint_failures().wanted.extend(lacking);
    }

    fn checkpoint_failures(&self) -> MutexGuard<'_, CheckpointFailures> {
        self.checkpoint_failures.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Tells the person, once for each reason, that a checkpoint could not be written.
    fn checkpoint_failed(&self, reason: CheckpointFailure) {
        let mut failures = self.checkpoint_failures();
        if failures.told.insert(reason) {
            failures.waiting.push(LiveNotice::CheckpointFailed { reason });
        }
    }

    /// Answers a checkpoint or verify ticket; `None` for any other event. What cannot be
    /// written is answered with the `checkpoint_failed` frame.
    pub fn answer_ticket(&self, event: &Event) -> Option<TicketAnswer> {
        let (ticket, at, base, write, archive) = match event {
            Event::CheckpointRequested { ticket, at, base, major } => {
                (*ticket, *at, base.clone(), true, *major == Some(MajorReason::ReturningClientArchive))
            }
            Event::VerifyRequested { ticket, at, base } => (*ticket, *at, base.clone(), false, false),
            _ => return None,
        };
        // An archive ticket keeps the person's old copy, never the agreed state.
        let checkpoint = if self.wrong_base() {
            None
        } else if archive {
            self.archived.clone()
        } else {
            self.checkpoint(at).map_err(|error| log::warn!(target: "wordcraft_coauthor", "no checkpoint at {}: {error}", at.0)).ok()
        };
        let Some(checkpoint) = checkpoint else {
            return Some(TicketAnswer::Failed { send: serde_json::to_string(&LiveClientMsg::CheckpointFailed { ticket }).ok() });
        };
        let ticket = ticket.to_string();
        Some(if write {
            TicketAnswer::Write { ticket, at, base, checkpoint }
        } else {
            let session_sha256 = Sha256::digest(&checkpoint.session_data).into();
            TicketAnswer::Verify { ticket, at, sha256: checkpoint.sha256, session_sha256 }
        })
    }

    /// Keeps the crash note where it survives the editor stopping.
    pub fn set_crash_note(&mut self, note: CrashNote) {
        self.editor.set_crash_note(note);
    }

    // ---------------------------------------------------------------------------------------

    /// Reports the fingerprint when the agreed state has just reached a multiple of
    /// [`AGREEMENT_EVERY`]: the room compares editors' reports there and resyncs one that
    /// disagrees. A catch-up that passes over one in a single step does not report it.
    fn report_agreement(&self, before: Seq, step: &mut Step) {
        let at = self.client.agreed_seq();
        if at == before || at.0 == 0 || !at.0.is_multiple_of(AGREEMENT_EVERY) || !self.client.can_edit() || self.wrong_base() {
            return;
        }
        let Ok(snapshot) = self.client.agreed_snapshot(&self.editor, at) else { return };
        let state = match snapshot {
            AgreedSnapshot::Editor(editor) => editor.state(),
            AgreedSnapshot::Saved(state) => state,
        };
        if let Ok(frame) = self.client.fingerprint(at, fingerprint(&state.doc, &self.hashes)) {
            step.send.push(frame);
        }
    }

    /// The copy the person sees now, waiting changes included. It carries no session data: the
    /// room keeps it below the current file and never loads it as a base.
    fn shown_copy(&self) -> Result<WordCheckpoint, CoauthorError> {
        let mut shown = self.view().clone();
        shown.doc = self.draft.overlay(&shown);
        let mut copy = checkpoint_of(&shown, self.client.agreed_seq(), &self.hashes, Some(&self.sources()))?;
        copy.session_data = Vec::new();
        Ok(copy)
    }

    /// Puts the kept frames ahead of `step`'s, so entries leave in the order the client numbered
    /// them: the room refuses a local number lower than one it already stored.
    fn outbox_first(&mut self, mut step: Step) -> Step {
        if !self.outbox.is_empty() {
            let mut send = std::mem::take(&mut self.outbox);
            send.append(&mut step.send);
            step.send = send;
        }
        step
    }

    fn me(&self) -> Option<Participant> {
        self.client.participant().map(|p| p.0)
    }

    fn my_holds(&self) -> Vec<BlockId> {
        self.me().map(|me| self.editor.state().holds.held_by(me)).unwrap_or_default()
    }

    fn refuse(&mut self, notice: LiveNotice) -> WordLiveError {
        self.notices.push(notice.clone());
        WordLiveError::Refused(notice)
    }

    /// Personal Undo or Redo (D484), `count` times (F37); stops early, keeping what was done,
    /// when one cannot go. The session shows the result, the caret kept in its block.
    fn history_move(&mut self, session: &mut Session, redo: bool, count: u64, now_ms: u64) -> Result<Step, WordLiveError> {
        if self.behind {
            self.show(session);
        }
        self.author.clone_from(&session.author);
        let mut step = Step::default();
        let moved = self.history_steps(redo, count, now_ms, &mut step);
        if moved.is_err() {
            // The draft sent first still goes, at the next tick.
            self.outbox.append(&mut step.send);
        }
        self.behind = true;
        self.show(session);
        moved?;
        self.housekeeping(now_ms, &mut step);
        Ok(self.outbox_first(step))
    }

    fn history_steps(&mut self, redo: bool, count: u64, now_ms: u64, step: &mut Step) -> Result<(), WordLiveError> {
        let Some(me) = self.me() else { return Err(LocalError::NotLive.into()) };
        if self.client.phase() != Phase::Live || self.wrong_base() {
            return Err(LocalError::NotLive.into());
        }
        if !self.client.can_edit() {
            return Err(LocalError::ReadOnly.into());
        }
        // Typing still in the draft is part of the newest action.
        self.flush(now_ms, step);
        if !self.draft.is_empty() || !self.queue.is_empty() {
            return Err(self.refuse_history(HistoryError::Waiting));
        }
        for done in 0..count {
            if let Err(error) = self.history_step(redo, me, now_ms, step) {
                if done == 0 {
                    return Err(error);
                }
                break;
            }
        }
        Ok(())
    }

    /// One undo or redo, sent as an ordinary entry; the history is as it was if it cannot go.
    fn history_step(&mut self, redo: bool, me: Participant, now_ms: u64, step: &mut Step) -> Result<(), WordLiveError> {
        let saved = self.history.clone();
        let before = self.editor.state().clone();
        let comments_before: Vec<u32> = before.doc.comments.keys().copied().collect();
        let prepared = {
            let (client, history, author, state) = (&mut self.client, &mut self.history, &self.author, self.editor.state());
            let mut new_ids = |count: u32| client.new_ids(count);
            if redo { history.prepare_redo(state, me, author, &mut new_ids) } else { history.prepare_undo(state, me, author, &mut new_ids) }
        };
        let (entry, report) = prepared.map_err(|error| self.refuse_history(error))?;
        let mut entry = entry;
        let uploads = match self.name_entry(&mut entry, &before.doc) {
            Ok(uploads) => uploads,
            Err(error) => {
                self.history = saved;
                return Err(self.refuse_picture(error));
            }
        };
        let payload = match encode(&entry) {
            Ok(payload) => payload,
            Err(CoauthorError::OversizedPayload { .. }) => {
                self.history = saved;
                return Err(self.refuse(LiveNotice::TooLarge));
            }
            Err(error) => {
                self.history = saved;
                return Err(error.into());
            }
        };
        let makes_numbers = makes_numbers(&entry, &comments_before);
        match self.send_content(&entry, payload, uploads, makes_numbers, now_ms, step) {
            Ok(queued) => {
                if let Some(waiting) = self.queue.back_mut().filter(|_| queued) {
                    waiting.undo = true;
                    waiting.history = saved.clone();
                } else if let Some(own) = self.own.back_mut() {
                    own.undo = true;
                }
            }
            Err(LocalError::TooLarge) => {
                self.history = saved;
                return Err(self.refuse(LiveNotice::TooLarge));
            }
            Err(error) => {
                self.history = saved;
                return Err(error.into());
            }
        }
        let after = self.projected.as_deref().unwrap_or_else(|| self.editor.state());
        self.history.finish(&entry, &before, after);
        if report.left > 0 || report.parts > 0 {
            self.notices.push(LiveNotice::UndoLeft { blocks: report.left, parts: report.parts });
        }
        if let Entry::Blocks(blocks) = &entry {
            for id in &blocks.holds {
                self.last_edit.insert(*id, now_ms);
            }
        }
        Ok(())
    }

    /// The notice for an undo or redo that did not go.
    fn refuse_history(&mut self, error: HistoryError) -> WordLiveError {
        self.notices.push(match error {
            HistoryError::Left { blocks, parts } => LiveNotice::UndoLeft { blocks, parts },
            _ => LiveNotice::UndoRefused { reason: error.to_string() },
        });
        error.into()
    }

    /// Who holds `id` other than the person, with a hold that is not stale by the log time the
    /// person has seen (F21).
    fn held_by_other(&self, id: BlockId) -> Option<Participant> {
        let state = self.editor.state();
        let holder = state.holds.holder(id)?;
        if Some(holder) == self.me() {
            return None;
        }
        let alive = state.holds.alive_ms.get(&holder)?;
        (state.last_stamp_ms.saturating_sub(*alive) < STALE_MS).then_some(holder)
    }

    /// Whether the host lets this person write, apart from what the room allows: without it
    /// nothing is sent to move the log's clock.
    pub fn set_page_may_edit(&mut self, may_edit: bool) {
        self.page_may_edit = may_edit;
    }

    /// Whether someone else holds a paragraph whose hold the log does not yet show as stale:
    /// the host should go on calling [`Self::tick`], as only that notices a holder gone silent
    /// when nobody writes.
    pub fn awaits_stale_hold(&self) -> bool {
        self.page_may_edit
            && self.client.phase() == Phase::Live
            && self.client.can_edit()
            && !self.wrong_base()
            && self.others_holds().next().is_some()
    }

    /// The blocks others hold, with their holders, leaving out holds the log shows as stale.
    pub fn others_holds(&self) -> impl Iterator<Item = (BlockId, Participant)> + '_ {
        self.editor.state().holds.by_block.keys().filter_map(|id| Some((*id, self.held_by_other(*id)?)))
    }
    fn note_log_time(&mut self, now_ms: u64) {
        let stamp = self.editor.state().last_stamp_ms;
        if self.log_clock.is_none_or(|(seen, _)| seen != stamp) {
            self.log_clock = Some((stamp, now_ms));
        }
    }

    /// Log time moves only when an entry is stamped, so a holder who has gone keeps their
    /// paragraphs for as long as nobody writes. Once the log's clock, carried on by the
    /// person's own, says such a hold is stale, a keep is sent: its stamp makes the hold stale
    /// for every editor. It takes and changes nothing, so a holder who comes back still has
    /// their paragraph until someone edits it.
    fn move_log_clock(&mut self, now_ms: u64, step: &mut Step) {
        let Some((stamp, seen_ms)) = self.log_clock else { return };
        // An own entry still on its way moves the log's clock itself.
        if !self.page_may_edit || !self.own.is_empty() || self.last_nudge_ms.is_some_and(|at| now_ms.saturating_sub(at) < KEEP_EVERY_MS) {
            return;
        }
        let log_now = stamp.saturating_add_unsigned(now_ms.saturating_sub(seen_ms));
        let alive = &self.editor.state().holds.alive_ms;
        let overdue = self.others_holds().any(|(_, holder)| alive.get(&holder).is_some_and(|at| log_now.saturating_sub(*at) >= STALE_MS));
        if overdue && self.send_entry(&Entry::Keep, now_ms, step) {
            self.last_nudge_ms = Some(now_ms);
        }
    }
    /// The session goes back to what it showed before the command.
    fn put_back(&mut self, session: &mut Session, doc: Document, sel: Selection) {
        session.doc = doc;
        session.sel = sel;
        session.reset_history();
        session.touch();
        self.note_caret(session);
    }

    /// [`Self::share`], keeping any frame it made before failing (the draft it sent first) for
    /// the next [`Self::tick`]: the client counts such a frame as sent once it is in a step.
    fn share_or_keep(
        &mut self,
        session: &mut Session,
        before_doc: Document,
        before_sel: Selection,
        command: Option<&str>,
        now_ms: u64,
        step: &mut Step,
    ) -> Result<(), WordLiveError> {
        let shared = self.share(session, before_doc, before_sel, command, now_ms, step);
        if shared.is_err() {
            self.outbox.append(&mut step.send);
        }
        shared
    }

    /// Shares the difference between what the session was shown and what it holds now.
    fn share(
        &mut self,
        session: &mut Session,
        before_doc: Document,
        before_sel: Selection,
        command: Option<&str>,
        now_ms: u64,
        step: &mut Step,
    ) -> Result<(), WordLiveError> {
        let started = web_time::Instant::now();
        self.author.clone_from(&session.author);
        if self.wrong_base() {
            self.put_back(session, before_doc, before_sel);
            return Err(LocalError::NotLive.into());
        }
        if unshareable(&self.shown, &session.doc) {
            self.put_back(session, before_doc, before_sel);
            let command = command.unwrap_or("edit").chars().take(MAX_NOTICE_COMMAND_CHARS).collect();
            return Err(self.refuse(LiveNotice::Unshared { command }));
        }
        let (change, _) = find_changes(&self.shown, &session.doc, &self.shown_ids);
        if change.is_empty() {
            self.shown = session.doc.clone();
            session.reset_history();
            self.note_caret(session);
            return Ok(());
        }
        if let Some(notice) = self.held_notice(&change) {
            self.put_back(session, before_doc, before_sel);
            return Err(self.refuse(notice));
        }
        let label = action_label(session, command);
        if self.draftable(&change, command) {
            if self.draft.is_empty() {
                self.draft_label = Some(label);
            }
            for (id, block) in replaced_paragraphs(&change) {
                self.draft.put(id, block, now_ms);
                self.last_edit.insert(id, now_ms);
            }
            self.shown = session.doc.clone();
            session.reset_history();
            self.note_caret(session);
            log::debug!(target: "wordcraft_coauthor", "keystroke kept in the draft in {:?}", started.elapsed());
            return Ok(());
        }
        let Some(me) = self.me() else {
            self.put_back(session, before_doc, before_sel);
            return Err(LocalError::NotLive.into());
        };
        if self.client.phase() != Phase::Live {
            self.put_back(session, before_doc, before_sel);
            return Err(LocalError::NotLive.into());
        }
        self.flush(now_ms, step);
        let shared_comments_before: Vec<u32> = self.view().doc.comments.keys().copied().collect();
        let built = {
            let (client, state) = (&mut self.client, self.projected.as_deref().unwrap_or_else(|| self.editor.state()));
            build_blocks(state, &session.doc, &change, &session.author, me, &mut |count| client.new_ids(count))
        };
        let built = built.and_then(|mut blocks| {
            let state = self.projected.as_deref().unwrap_or_else(|| self.editor.state());
            let pictures = name_pictures(state, &mut blocks, &|key| session.doc.media.get(key).cloned())?;
            Ok((Entry::Blocks(Box::new(blocks)), pictures))
        });
        let (entry, pictures) = match built {
            Ok(built) => built,
            Err(error) => {
                self.put_back(session, before_doc, before_sel);
                return Err(self.refuse_picture(error));
            }
        };
        let uploads = self.keep_pictures(pictures);
        let payload = match encode(&entry) {
            Ok(payload) => payload,
            Err(CoauthorError::OversizedPayload { .. }) => {
                self.put_back(session, before_doc, before_sel);
                return Err(self.refuse(LiveNotice::TooLarge));
            }
            Err(error) => {
                self.put_back(session, before_doc, before_sel);
                return Err(error.into());
            }
        };
        let makes_numbers = makes_numbers(&entry, &shared_comments_before);
        let before_state = self.view().clone();
        match self.send_content(&entry, payload, uploads, makes_numbers, now_ms, step) {
            Ok(queued) => {
                let history = queued.then(|| self.history.clone());
                let after = self.projected.as_deref().unwrap_or_else(|| self.editor.state());
                self.history.record(action_from_applied(&label, &entry, &before_state, after));
                if let Some((waiting, history)) = self.queue.back_mut().zip(history) {
                    waiting.history = history;
                }
            }
            Err(LocalError::TooLarge) => {
                self.put_back(session, before_doc, before_sel);
                return Err(self.refuse(LiveNotice::TooLarge));
            }
            Err(error) => {
                self.put_back(session, before_doc, before_sel);
                return Err(error.into());
            }
        }
        // The entry carries the draft's content for every block it names.
        let touched = change.touched();
        for id in &touched {
            self.draft.remove(*id);
        }
        for id in self.view().holds.held_by(me) {
            if touched.contains(&id) || !self.last_edit.contains_key(&id) {
                self.last_edit.insert(id, now_ms);
            }
        }
        // The applied entry has the command's own structure, so the selection stays as it is.
        let doc = self.to_show();
        let sel = Selection { anchor: doc.clamp(&session.sel.anchor), focus: doc.clamp(&session.sel.focus) };
        let ids = self.view().ids.clone();
        self.set_shown(session, doc, ids, sel);
        log::debug!(target: "wordcraft_coauthor", "change found and applied in {:?}", started.elapsed());
        Ok(())
    }

    /// The notice that refuses `change` when it touches what someone else holds.
    fn held_notice(&self, change: &Change) -> Option<LiveNotice> {
        if change.touches_table_structure() && change.enclosed.iter().any(|id| self.held_by_other(*id).is_some()) {
            return Some(LiveNotice::TableHeld);
        }
        change.touched().into_iter().find_map(|id| self.held_by_other(id)).map(|holder| LiveNotice::HeldBy { holder })
    }

    /// Whether `change` may wait in the draft: typing or deleting that only replaces paragraphs
    /// the person holds, with no tracked change, part, comment or document-level change (F20).
    /// While an own entry that made numbers waits, any such change waits, so that it is built on
    /// the numbers that entry ends with.
    fn draftable(&self, change: &Change, command: Option<&str>) -> bool {
        let Some(me) = self.me() else { return false };
        let typing = command.is_some_and(|id| TYPING.contains(&id));
        let numbers_waiting = self.numbers_waiting() || !self.queue.is_empty();
        if !(typing || numbers_waiting) {
            return false;
        }
        if change.revisions_changed
            || !change.parts_created.is_empty()
            || !change.parts_removed.is_empty()
            || !change.parts_changed.is_empty()
            || !change.comments_changed.is_empty()
            || !change.comments_removed.is_empty()
            || !change.doc_parts.is_empty()
            || !change.media_added.is_empty()
            || !change.enclosed.is_empty()
        {
            return false;
        }
        let ops: Vec<&BlockOp> = change.containers.iter().flat_map(|c| &c.ops).collect();
        if ops.is_empty() || (typing && !numbers_waiting && ops.len() != 1) {
            return false;
        }
        let mut size = self.draft.size();
        for op in ops {
            let BlockOp::Replace { id, block, table_structure: false } = op else { return false };
            if block.as_para().is_none() || self.view().holds.holder(*id) != Some(me) || has_revisions(block) {
                return false;
            }
            size = size.saturating_add(block_size(block));
        }
        size <= MAX_DRAFT_BYTES
    }

    /// Whether an own entry that made parts, comments or lists still waits for the server.
    fn numbers_waiting(&self) -> bool {
        self.own.iter().any(|o| o.numbers.is_some())
    }

    /// Sends the draft as one entry, unless it must wait for an own entry's numbers.
    fn flush(&mut self, now_ms: u64, step: &mut Step) {
        let waits = self.numbers_waiting() || !self.queue.is_empty();
        let cannot = self.client.phase() != Phase::Live || !self.client.can_edit() || self.wrong_base();
        if self.draft.is_empty() || waits || cannot {
            return;
        }
        let Some(me) = self.me() else { return };
        let doc = self.draft.overlay(self.editor.state());
        let (change, _) = find_changes(&self.editor.state().doc, &doc, &self.editor.state().ids);
        let built = {
            let (client, state) = (&mut self.client, self.editor.state());
            build_blocks(state, &doc, &change, &self.author, me, &mut |count| client.new_ids(count))
        };
        let built = built.and_then(|blocks| {
            let mut entry = Entry::Blocks(Box::new(blocks));
            let uploads = self.name_entry(&mut entry, &doc)?;
            Ok((entry, uploads))
        });
        let (entry, uploads) = match built {
            Ok(built) => built,
            Err(error) => {
                log::warn!(target: "wordcraft_coauthor", "the draft could not be made into an entry: {error}");
                return;
            }
        };
        let payload = match encode(&entry) {
            Ok(payload) => payload,
            Err(error) => {
                log::warn!(target: "wordcraft_coauthor", "the draft's entry could not be encoded: {error}");
                return;
            }
        };
        let before_state = self.editor.state().clone();
        if let Ok(queued) = self.send_content(&entry, payload, uploads, false, now_ms, step) {
            let label = self.draft_label.take().unwrap_or_else(|| TYPING_LABEL.to_owned());
            let history = queued.then(|| self.history.clone());
            let after = self.projected.as_deref().unwrap_or_else(|| self.editor.state());
            self.history.record(action_from_applied(&label, &entry, &before_state, after));
            if let Some((waiting, history)) = self.queue.back_mut().zip(history) {
                waiting.history = history;
            }
            let last = self.draft.last_edit_ms();
            for id in self.draft.ids().collect::<Vec<_>>() {
                self.last_edit.insert(id, last);
            }
            self.draft.clear();
            // Typing goes on as one action only while the caret stays in its paragraph.
            self.history.caret_in(self.caret);
        }
    }

    /// The shared state with the entries waiting for their pictures on top.
    fn view(&self) -> &SharedState {
        self.projected.as_deref().unwrap_or_else(|| self.editor.state())
    }

    /// The document to show: [`Self::view`] with the draft on top and the pictures kept here.
    fn to_show(&self) -> Document {
        let view = self.view();
        let mut doc = self.draft.overlay(view);
        self.pictures.fill(&mut doc, &mut view.missing_media.clone());
        doc
    }

    /// Puts the waiting entries on the shared state again, after it changed. A number another
    /// person took first is chosen again, in the draft and history too (D480).
    fn rebuild_projected(&mut self) {
        let Some(me) = self.me().filter(|_| !self.queue.is_empty()) else {
            self.projected = None;
            return;
        };
        let mut state = self.editor.state().clone();
        for waiting in &mut self.queue {
            if let (Entry::Blocks(blocks), Some(was)) = (&waiting.entry, waiting.numbers.as_mut()) {
                let now = settle_numbers(&state, blocks);
                if now != *was {
                    let delta = delta(was, &now);
                    self.draft.renumber(&delta);
                    self.history.renumber(&delta);
                    *was = now;
                }
            }
            // One that no longer applies shows nothing; the room's answer to it says why.
            let _ = apply(&mut state, &waiting.entry, Applying { participant: me, stamp_ms: None });
        }
        self.projected = Some(Box::new(state));
    }

    /// Names the pictures of a `blocks` entry that was not built from the session, its bytes
    /// found in `doc`, the store or the shared document; returns those to upload.
    fn name_entry(&mut self, entry: &mut Entry, doc: &Document) -> Result<BTreeSet<String>, CoauthorError> {
        let Entry::Blocks(blocks) = entry else { return Ok(BTreeSet::new()) };
        let state = self.editor.state();
        let pictures = name_pictures(state, blocks, &|key| {
            doc.media.get(key).or_else(|| state.doc.media.get(key)).cloned().or_else(|| self.sources().bytes(key))
        })?;
        Ok(self.keep_pictures(pictures))
    }

    /// Keeps the bytes of the pictures an entry brings in, and asks for the upload of those the
    /// room may not have; returns the ones the entry must wait for.
    fn keep_pictures(&mut self, pictures: Vec<Picture>) -> BTreeSet<String> {
        let mut needs = BTreeSet::new();
        for (media, bytes) in pictures {
            let Some(bytes) = bytes else { continue };
            self.pictures.add(bytes.clone());
            let shared = self.editor.state();
            let key = media.key();
            // What the room's own entries or base already name is kept there.
            if self.stored.contains(&media.sha256) || shared.missing_media.contains_key(&key) || shared.doc.media.contains_key(&key) {
                continue;
            }
            if !self.uploading.contains_key(&media.sha256) {
                self.uploading.insert(media.sha256.clone(), media.mime.clone());
                self.uploads.push((media.sha256.clone(), media.mime, bytes));
            }
            needs.insert(media.sha256);
        }
        needs
    }

    fn refuse_picture(&mut self, error: CoauthorError) -> WordLiveError {
        match error {
            CoauthorError::OversizedPicture => self.refuse(LiveNotice::PictureTooLarge),
            error => error.into(),
        }
    }

    /// Sends a content entry, or queues it behind the pictures it or an earlier one waits for;
    /// `true` when queued. Either way it shows at once.
    fn send_content(
        &mut self,
        entry: &Entry,
        payload: String,
        needs: BTreeSet<String>,
        makes_numbers: bool,
        now_ms: u64,
        step: &mut Step,
    ) -> Result<bool, LocalError> {
        if needs.is_empty() && self.queue.is_empty() {
            step.send.extend(self.local(entry, payload, makes_numbers, None, now_ms)?.send);
            return Ok(false);
        }
        let Some(me) = self.me().filter(|_| self.client.phase() == Phase::Live) else { return Err(LocalError::NotLive) };
        if !self.client.can_edit() {
            return Err(LocalError::ReadOnly);
        }
        // Hold what the entry changes meanwhile, so nobody else starts on it.
        if let Entry::Blocks(blocks) = entry {
            let shared = self.editor.state();
            let take: Vec<BlockId> =
                blocks.holds.iter().copied().filter(|id| shared.ids.locate(*id).is_some() && shared.holds.holder(*id) != Some(me)).collect();
            if !take.is_empty() && self.send_entry(&Entry::Hold { blocks: take.clone() }, now_ms, step) {
                for id in take {
                    self.last_edit.insert(id, now_ms);
                }
            }
        }
        let numbers = match entry {
            Entry::Blocks(blocks) if makes_numbers => Some(settle_numbers(self.view(), blocks)),
            _ => None,
        };
        self.queue.push_back(Queued { entry: entry.clone(), payload, needs, makes_numbers, numbers, undo: false, history: self.history.clone() });
        self.rebuild_projected();
        Ok(true)
    }

    /// Sends the waiting entries whose pictures are all stored, in order.
    fn drain(&mut self, now_ms: u64, step: &mut Step) {
        let mut sent_any = false;
        while self.client.phase() == Phase::Live
            && self.client.can_edit()
            && self.queue.front().is_some_and(|q| q.needs.iter().all(|sha256| self.stored.contains(sha256)))
        {
            let Some(waiting) = self.queue.pop_front() else { break };
            match self.local(&waiting.entry, waiting.payload.clone(), waiting.makes_numbers, waiting.numbers.clone(), now_ms) {
                Ok(sent) => {
                    step.send.extend(sent.send);
                    if let Some(own) = self.own.back_mut() {
                        own.undo = waiting.undo;
                    }
                    sent_any = true;
                }
                Err(LocalError::NotLive | LocalError::ReadOnly) => {
                    self.queue.push_front(waiting);
                    break;
                }
                Err(error) => {
                    log::warn!(target: "wordcraft_coauthor", "a waiting entry could not be sent: {error}");
                    if matches!(error, LocalError::TooLarge) {
                        self.notices.push(LiveNotice::TooLarge);
                    }
                    self.offer_text(&waiting.entry);
                    // Those behind it were made on top of it. The history goes back to before
                    // it, so Undo forgets what never reached the room.
                    self.abandon_queue();
                    self.history = waiting.history;
                    self.projected = None;
                    self.behind = true;
                }
            }
        }
        if sent_any {
            self.renumber_draft();
            self.rebuild_projected();
        }
    }

    /// The upload of `sha256` failed: takes back every waiting entry that needs it, and those
    /// made on top of them.
    fn take_back(&mut self, sha256: &str) {
        let Some(first) = self.queue.iter().position(|q| q.needs.contains(sha256) || names_picture(&q.entry, sha256)) else { return };
        let later = self.queue.split_off(first);
        if let Some(waiting) = later.front() {
            self.history = waiting.history.clone();
        }
        let me = self.me().unwrap_or_default();
        let mut state = self.editor.state().clone();
        for waiting in &self.queue {
            let _ = apply(&mut state, &waiting.entry, Applying { participant: me, stamp_ms: None });
        }
        for waiting in later {
            let applying = Applying { participant: me, stamp_ms: None };
            if !waiting.needs.contains(sha256) && !names_picture(&waiting.entry, sha256) && apply(&mut state, &waiting.entry, applying).effect.is_ok()
            {
                self.queue.push_back(waiting);
            } else {
                self.offer_text(&waiting.entry);
            }
        }
        self.drop_draft_with(|block| block_refs(block).media.iter().any(|key| recorded_hash(key) == Some(sha256)));
        self.rebuild_projected();
    }

    /// Gives up the waiting entries: they cannot be sent any more.
    fn abandon_queue(&mut self) {
        if self.queue.is_empty() {
            return;
        }
        // Undo forgets what never reached the room.
        if let Some(first) = self.queue.front() {
            self.history = first.history.clone();
        }
        let unstored: BTreeSet<String> = self.uploading.keys().cloned().collect();
        self.drop_draft_with(|block| block_refs(block).media.iter().any(|key| recorded_hash(key).is_some_and(|h| unstored.contains(h))));
        for waiting in std::mem::take(&mut self.queue) {
            self.offer_text(&waiting.entry);
        }
        self.projected = None;
        self.behind = true;
    }

    /// Gives the person the text of an entry that will not reach the room, to copy back.
    fn offer_text(&mut self, entry: &Entry) {
        let text = entry_text(entry);
        if !text.is_empty() {
            self.notices.push(LiveNotice::NotKept { text });
        }
    }

    /// Drops the draft blocks `lost` picks, telling the person their text.
    fn drop_draft_with(&mut self, lost: impl Fn(&Block) -> bool) {
        let state = self.editor.state();
        let shown = self.draft.overlay(state);
        let gone: Vec<BlockId> = self.draft.ids().filter(|id| crate::apply::block_at(&shown, &state.ids, *id).is_some_and(|b| lost(b))).collect();
        for id in gone {
            if let Some(block) = self.draft.remove(id) {
                self.notices.push(LiveNotice::NotKept { text: block.as_para().map(|p| p.plain_text()).unwrap_or_default() });
            }
        }
    }

    /// Hands an entry to the client, shown at once, and remembers it until it settles.
    fn local(&mut self, entry: &Entry, payload: String, makes_numbers: bool, was: Option<Renumber>, now_ms: u64) -> Result<Step, LocalError> {
        // The client numbers its entries from 1, one per entry it accepts.
        let local = self.next_local;
        let key = matches!(entry, Entry::Blocks(_)).then_some(local);
        if key.is_some() {
            self.editor.expect(local, &payload);
        }
        // Whether the entry will mark the person alive, as `apply` decides it: a content entry
        // only when it takes a free paragraph, or their first. Read before it is applied.
        let alive = match entry {
            Entry::Hold { .. } | Entry::Keep => true,
            Entry::Blocks(blocks) => {
                let state = self.editor.state();
                !blocks.holds.is_empty()
                    && (self.me().is_some_and(|me| !state.holds.holds_any(me))
                        || blocks.holds.iter().any(|id| state.ids.locate(*id).is_some() && state.holds.holder(*id).is_none()))
            }
            Entry::Release { .. } => false,
        };
        let step = match self.client.local(&mut self.editor, payload, Mode::ShowAtOnce, now_ms) {
            Ok(step) => step,
            Err(error) => {
                self.editor.forget_own(local);
                return Err(error);
            }
        };
        self.next_local = local.saturating_add(1);
        let numbers = if makes_numbers { was.or_else(|| key.and_then(|k| self.editor.own_result(k)).map(|r| r.numbers.clone())) } else { None };
        self.own.push_back(OwnSent { key, numbers, told: false, undo: false });
        if alive {
            self.last_alive_ms = Some(now_ms);
        }
        Ok(step)
    }

    /// Sends a hold, release or keep; failures (offline, read only) are left for the next tick.
    fn send_entry(&mut self, entry: &Entry, now_ms: u64, step: &mut Step) -> bool {
        let Ok(payload) = encode(entry) else { return false };
        match self.local(entry, payload, false, None, now_ms) {
            Ok(sent) => {
                // What is held changed under the waiting entries.
                self.rebuild_projected();
                step.send.extend(sent.send);
                true
            }
            Err(_) => false,
        }
    }

    /// The draft, releases and keeps that are due, the log's clock included.
    fn housekeeping(&mut self, now_ms: u64, step: &mut Step) {
        self.note_log_time(now_ms);
        if self.client.phase() != Phase::Live || !self.client.can_edit() || self.wrong_base() {
            return;
        }
        self.drain(now_ms, step);
        let caret_left_draft = self.draft.ids().any(|id| Some(id) != self.caret);
        if self.draft.due(now_ms, TYPING_SEND_MS) || caret_left_draft {
            self.flush(now_ms, step);
        }
        let held = self.my_holds();
        let mut release = Vec::new();
        for id in &held {
            let last = *self.last_edit.entry(*id).or_insert(now_ms);
            let idle = now_ms.saturating_sub(last) >= IDLE_RELEASE_MS;
            let left = self.caret.is_some() && self.caret != Some(*id);
            // While an own entry's numbers may still change, the paragraphs that name them stay
            // held, so typing there waits in the draft (D480).
            // Nothing is let go while an entry waits for its pictures.
            if (idle || left) && !self.draft.contains(*id) && !self.numbers_waiting() && self.queue.is_empty() {
                release.push(*id);
            }
        }
        if !release.is_empty() && self.send_entry(&Entry::Release { blocks: release.clone() }, now_ms, step) {
            for id in &release {
                self.last_edit.remove(id);
            }
        }
        let still_held = held.len() > release.len();
        if still_held && self.last_alive_ms.is_none_or(|at| now_ms.saturating_sub(at) >= KEEP_EVERY_MS) {
            self.send_entry(&Entry::Keep, now_ms, step);
        }
        self.last_edit.retain(|id, _| held.contains(id));
        self.move_log_clock(now_ms, step);
    }

    /// A change made to the session outside [`Self::submit`] and not shared before the room
    /// moved on cannot be placed any more: the person is told, with its text (M2).
    fn report_dropped_edit(&mut self, session: &Session) {
        if !self.shown_once || session.doc == self.shown {
            return;
        }
        let (change, _) = find_changes(&self.shown, &session.doc, &self.shown_ids);
        if change.is_empty() {
            return;
        }
        let mut lines = Vec::new();
        for op in change.containers.iter().flat_map(|c| &c.ops) {
            match op {
                BlockOp::Replace { block, .. } => block_lines(block, &mut lines),
                BlockOp::Insert { blocks, .. } => blocks.iter().for_each(|b| block_lines(b, &mut lines)),
                BlockOp::Remove { .. } => {}
            }
        }
        let text = lines.join("\n");
        // An edit that only removed blocks has no text to copy back.
        if !text.is_empty() {
            self.notices.push(LiveNotice::NotKept { text });
        }
    }

    /// Remembers the paragraph the caret is in; the session shows [`Self::shown`].
    fn note_caret(&mut self, session: &Session) {
        self.caret = self.shown_ids.pos_to_block(&self.shown, &session.sel.focus).map(|(id, _)| id);
        // Typing still in the draft belongs to its run, wherever the caret went since.
        if self.draft.is_empty() {
            self.history.caret_in(self.caret);
        }
    }

    fn set_shown(&mut self, session: &mut Session, doc: Document, ids: Arc<DocIds>, sel: Selection) {
        session.doc = doc.clone();
        session.sel = sel;
        session.also_selected.clear();
        session.reset_history();
        session.touch();
        self.shown = doc;
        self.shown_ids = ids;
        self.shown_once = true;
        self.behind = false;
        self.note_caret(session);
    }

    /// After the client handled a frame or a base: settles own entries, turns events into
    /// notices, and checks the draft against what the person now holds.
    fn after_step(&mut self, step: &Step) {
        // Others' carets change nothing in the document, so the session is not shown again.
        if !step.events.is_empty() && step.events.iter().all(|e| matches!(e, Event::Presence { .. })) {
            return;
        }
        self.behind = true;
        if self.wrong_base() {
            if !std::mem::replace(&mut self.wrong_base_told, true) {
                log::warn!(target: "wordcraft_coauthor", "the log was not made on the base given");
                self.notices.push(LiveNotice::WrongBase);
            }
            return;
        }
        self.renumber_draft();
        self.rebuild_projected();
        let mut returned: Option<usize> = None;
        for event in &step.events {
            match event {
                Event::Applied { seq, own, effect } => {
                    let new = seq.0 > self.highest_applied;
                    self.highest_applied = self.highest_applied.max(seq.0);
                    if *own && new {
                        let failed = matches!(effect, Effect::NoEffect { .. });
                        self.settle(failed);
                        if failed && let Some(count) = returned.as_mut() {
                            *count = count.saturating_add(1);
                        }
                    }
                }
                Event::Refused { reason, .. } => {
                    self.settle(false);
                    self.notices.push(LiveNotice::ChangeRefused { reason: *reason });
                }
                Event::DroppedPending { count } => {
                    for _ in 0..*count {
                        self.settle(false);
                    }
                    if *count > 0 {
                        self.notices.push(LiveNotice::ChangeRefused { reason: RefusedReason::ReadOnly });
                    }
                }
                Event::ArchiveReturn { .. } => {
                    self.archived = self
                        .shown_copy()
                        .map_err(|error| {
                            log::warn!(target: "wordcraft_coauthor", "the old copy could not be kept: {error}");
                            self.checkpoint_failed(failure(&error));
                        })
                        .ok();
                    self.own.clear();
                    self.editor.forget_all_own();
                    self.queue.clear();
                    self.uploading.clear();
                    self.uploads.clear();
                    self.projected = None;
                }
                Event::Returned { .. } => returned = Some(0),
                Event::AccessChanged { can_edit } => {
                    self.notices.push(LiveNotice::ReadOnly { read_only: !can_edit });
                    if !can_edit {
                        self.abandon_queue();
                    }
                }
                Event::ChangesPaused { entries, bytes } => {
                    if !std::mem::replace(&mut self.paused_told, true) {
                        self.notices.push(LiveNotice::Paused { entries: *entries, bytes: *bytes });
                    }
                }
                Event::ChangesResumed => {
                    if std::mem::replace(&mut self.paused_told, false) {
                        self.notices.push(LiveNotice::Resumed);
                    }
                }
                Event::CannotOpen { .. } => self.notices.push(LiveNotice::CannotOpen),
                Event::Incompatible { .. } => self.notices.push(LiveNotice::Incompatible),
                Event::EngineMismatch { .. } => self.notices.push(LiveNotice::EngineMismatch),
                Event::BuildRefused => self.notices.push(LiveNotice::BuildRefused),
                _ => {}
            }
        }
        if let Some(not_applied) = returned {
            self.notices.push(LiveNotice::Returned { not_applied });
        }
        self.reconcile_draft();
    }

    /// The oldest own entry settled; one that had no effect gives back the text it carried.
    fn settle(&mut self, failed: bool) {
        let Some(sent) = self.own.pop_front() else { return };
        let Some(key) = sent.key else { return };
        let result = self.editor.forget_own(key);
        if failed && sent.undo {
            self.notices.push(LiveNotice::UndoRefused { reason: UNDO_OVERTAKEN.to_owned() });
            return;
        }
        if failed
            && !sent.told
            && let Some(LostText { block, winner, text, took_hold, removed_first, typed }) = result.and_then(|r| r.lost)
        {
            if removed_first {
                self.notices.push(if typed { LiveNotice::RemovedWithText { text } } else { LiveNotice::RemovedFirst });
            } else {
                self.lost.insert(block, Lost { winner, text, race: took_hold });
            }
        }
    }

    /// Brings draft blocks in line with the numbers waiting own entries now have (D480): an
    /// entry made footnote 7, someone else's footnote 7 came first, so the draft's reference to
    /// it becomes 8 as the entry's own did.
    fn renumber_draft(&mut self) {
        for sent in &mut self.own {
            let (Some(key), Some(was)) = (sent.key, sent.numbers.as_mut()) else { continue };
            let Some(now) = self.editor.own_result(key).map(|r| r.numbers.clone()) else { continue };
            if now != *was {
                let delta = delta(was, &now);
                self.draft.renumber(&delta);
                self.history.renumber(&delta);
                *was = now;
            }
        }
    }

    /// Drops draft blocks the person no longer holds, and tells them what text they lost.
    fn reconcile_draft(&mut self) {
        let me = self.me();
        let state = self.view();
        let gone: Vec<BlockId> =
            self.draft.ids().filter(|id| me.is_none() || state.holds.holder(*id) != me || state.ids.locate(*id).is_none()).collect();
        for id in gone {
            let Some(block) = self.draft.remove(id) else { continue };
            let text = block.as_para().map(|p| p.plain_text()).unwrap_or_default();
            if let Some(lost) = self.lost.get_mut(&id) {
                lost.text = text;
                continue;
            }
            // An own entry still waiting may already have had no effect on this block: a lost
            // race or a stale hold is final without the stamp, so it is told now, once.
            let mut lost = Lost { winner: self.view().holds.holder(id), text, race: false };
            for sent in self.own.iter_mut().filter(|sent| !sent.told) {
                let Some(failed) = sent.key.and_then(|key| self.editor.own_result(key)).and_then(|r| r.lost.as_ref()) else { continue };
                if failed.block == id {
                    lost.race = failed.took_hold;
                    lost.winner = failed.winner.or(lost.winner);
                    sent.told = true;
                    break;
                }
            }
            self.lost.insert(id, lost);
        }
        for (_, lost) in std::mem::take(&mut self.lost) {
            self.notices.push(if lost.race {
                LiveNotice::LostRace { winner: lost.winner, text: lost.text }
            } else {
                LiveNotice::NotKept { text: lost.text }
            });
        }
    }
}

fn failure(error: &CoauthorError) -> CheckpointFailure {
    match error {
        CoauthorError::OversizedSessionData { .. } | CoauthorError::OversizedPayload { .. } => CheckpointFailure::TooLarge,
        CoauthorError::MissingMedia(_) => CheckpointFailure::MissingPicture,
        _ => CheckpointFailure::Other,
    }
}

/// The reasons the person has been told, and the notices not yet taken. Behind a lock, as
/// [`WordCoauthor::checkpoint`] only borrows the editor.
#[derive(Default)]
struct CheckpointFailures {
    told: BTreeSet<CheckpointFailure>,
    waiting: Vec<LiveNotice>,
    /// Pictures a checkpoint lacked, to be fetched again, by SHA-256.
    wanted: BTreeSet<String>,
}

/// Where a checkpoint finds pictures the document lacks: the store, then the host's source.
struct Sources<'a> {
    pictures: &'a MediaStore,
    other: Option<&'a dyn MediaSource>,
}

impl MediaSource for Sources<'_> {
    fn bytes(&self, key: &str) -> Option<Arc<Vec<u8>>> {
        self.pictures.bytes(key).or_else(|| self.other.and_then(|source| source.bytes(key)))
    }
}

/// Whether a block the entry sends shows the picture with this SHA-256.
fn names_picture(entry: &Entry, sha256: &str) -> bool {
    let Entry::Blocks(blocks) = entry else { return false };
    let sent = blocks.containers.iter().flat_map(|c| &c.ops).flat_map(|op| match op {
        Op::Replace { block, .. } => vec![&block.block],
        Op::Insert { blocks, .. } => blocks.iter().map(|(_, b)| &b.block).collect(),
        Op::Remove { .. } => Vec::new(),
    });
    sent.chain(blocks.parts_created.iter().flat_map(|p| p.blocks.iter().map(|(_, b)| &b.block)))
        .any(|block| block_refs(block).media.iter().any(|key| recorded_hash(key) == Some(sha256)))
}

/// The text an entry sends, for the person to copy back.
fn entry_text(entry: &Entry) -> String {
    let Entry::Blocks(blocks) = entry else { return String::new() };
    let mut lines = entry_lines(blocks);
    lines.retain(|line| !line.is_empty());
    lines.join("\n")
}

/// Why an undo or redo sent had no effect: what it would put back changed before it arrived.
const UNDO_OVERTAKEN: &str = "someone else changed it first";

/// What the person's history calls a change: the label the command gave its own undo step.
fn action_label(session: &Session, command: Option<&str>) -> String {
    session
        .undo_label()
        .map(str::to_owned)
        .or_else(|| command.and_then(|id| session.registry.get(id)).map(|spec| spec.label.to_owned()))
        .unwrap_or_else(|| "Edit".to_owned())
}

/// The paragraphs a draftable change replaces, with their new content.
fn replaced_paragraphs(change: &Change) -> Vec<(BlockId, Arc<Block>)> {
    change
        .containers
        .iter()
        .flat_map(|c| &c.ops)
        .filter_map(|op| match op {
            BlockOp::Replace { id, block, .. } => Some((*id, block.clone())),
            _ => None,
        })
        .collect()
}

/// Whether a block names any tracked change: a draft never holds one, as a remote accept would
/// renumber it under the draft (F20).
fn has_revisions(block: &Block) -> bool {
    let mut found = false;
    let _ = map_revisions(block, &mut |n| {
        found = true;
        Some(n)
    });
    found
}

/// Whether an entry makes numbers another person's entry may take first (D480).
fn makes_numbers(entry: &Entry, comments_before: &[u32]) -> bool {
    let Entry::Blocks(blocks) = entry else { return false };
    !blocks.parts_created.is_empty()
        || blocks.numbering.iter().any(|op| matches!(op, NumberingOp::AddNum(_) | NumberingOp::AddAbstract(_)))
        || blocks.comments.iter().any(|(id, _)| !comments_before.contains(id))
}

/// The map from the numbers `was` gave to the ones `now` gives.
fn delta(was: &Renumber, now: &Renumber) -> Renumber {
    fn field(was: &BTreeMap<u32, u32>, now: &BTreeMap<u32, u32>) -> BTreeMap<u32, u32> {
        was.keys()
            .chain(now.keys())
            .filter_map(|chosen| {
                let (from, to) = (*was.get(chosen).unwrap_or(chosen), *now.get(chosen).unwrap_or(chosen));
                (from != to).then_some((from, to))
            })
            .collect()
    }
    Renumber {
        nums: field(&was.nums, &now.nums),
        abstracts: field(&was.abstracts, &now.abstracts),
        notes: field(&was.notes, &now.notes),
        parts: field(&was.parts, &now.parts),
        comments: field(&was.comments, &now.comments),
        ..Renumber::default()
    }
}

/// Commands that replace the document or open another beside it: refused in every live room
/// before they run (P14, F7). The list follows ui-egui's `swaps_document` and
/// `merge_opens_document`, which this crate cannot depend on.
fn replaces_document(id: &str, params: &Value) -> bool {
    let has = |key: &str| params.get(key).is_some_and(|v| !v.is_null());
    match id {
        "file.new"
        | "file.newFromTemplate"
        | "file.open"
        | "file.close"
        | "file.closeDocument"
        | "file.recover"
        | "ui.openFileDialog"
        | "ui.saveAsTemplate"
        | "ui.quit"
        | "review.compare"
        | "review.combine"
        | "insert.textFromFile"
        | "mailings.labels"
        | "mailings.printDocuments" => true,
        "mailings.finish" => !has("path"),
        "mailings.envelopes" => {
            params.get("add").and_then(Value::as_bool) != Some(true) && params.as_object().is_some_and(|fields| !fields.is_empty())
        }
        _ => false,
    }
}

/// Whether running `id` would run the session's own Undo or Redo, which swap in whole earlier
/// documents and so would take back other people's work (F8): a macro or Repeat that holds one.
fn runs_history(session: &Session, id: &str, params: &Value, depth: usize) -> bool {
    const DEEPEST: usize = 8;
    if depth > DEEPEST {
        return true;
    }
    match id {
        "edit.undo" | "edit.undoTo" | "edit.redo" => true,
        "edit.repeat" => session.last_command.as_ref().is_some_and(|(id, params)| runs_history(session, id, params, depth + 1)),
        "tools.macros" => params
            .get("run")
            .and_then(Value::as_str)
            .and_then(|name| session.macros.get(name))
            .is_some_and(|steps| steps.iter().any(|(id, params)| runs_history(session, id, params, depth + 1))),
        _ => false,
    }
}

/// The backstop for a command that switched the session to another document: go back to the
/// one shown and close what was opened.
fn put_back_document(session: &mut Session, document: u64) {
    let opened = session.document_id();
    if session.is_open(document) {
        let _ = session.switch_document(document);
    }
    if opened != document && session.is_open(opened) {
        let _ = session.close_document(opened);
    }
}
