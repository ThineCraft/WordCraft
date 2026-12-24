//! Editors of one live room in one process, and a server the test drives by hand, adapted from
//! GridCraft's `tests/support/live.rs`. The test decides when each proposed entry is put in
//! order and who receives it, so every log order and every late arrival can be tried.

use std::sync::Arc;

use collab_core::ids::{ClientId, Seq};
use collab_live::client::{Event, LiveConfig, Phase, Stamp};
use protocol::live::{LiveClientMsg, LocalNo};
use serde_json::{Value, json};
use wordcraft_coauthor::{Entry, LiveBase, LiveNotice, WORDCRAFT_LIVE_FORMAT, WordCheckpoint, WordCoauthor, WordLiveError, decode};
use wordcraft_doc::{Block, CharProps, Document, Paragraph, Path, Pos, StoryRef, Table, para_block};
use wordcraft_engine::{Selection, Session};

/// The server's clock for the first entry of a test.
pub(crate) const T0: i64 = 1_795_219_200_000;
/// Where the table is in [`base`].
pub(crate) const TABLE: usize = 5;

pub(crate) fn para(text: &str) -> Arc<Block> {
    para_block(Paragraph::with_text(text, CharProps::default()))
}

/// Five paragraphs, a two by two table, a last paragraph.
pub(crate) fn base() -> Document {
    let mut d = Document::new();
    let mut table = Table::new(2, 2, 300.0);
    for (r, row) in table.rows.iter_mut().enumerate() {
        for (c, cell) in row.cells.iter_mut().enumerate() {
            cell.blocks = vec![para(&format!("cell {r}{c}"))];
        }
    }
    d.body = vec![
        para("alpha paragraph"),
        para("beta paragraph"),
        para("gamma paragraph"),
        para("delta paragraph"),
        para("epsilon paragraph"),
        Arc::new(Block::Table(table)),
        para("zeta paragraph"),
    ];
    d
}

/// The file every editor of a test opens.
pub(crate) fn file(doc: &Document) -> Vec<u8> {
    wordcraft_docx::write(doc).expect("the base saves")
}

pub(crate) fn body(block: usize, off: usize) -> Pos {
    Pos::body(block, off)
}

/// A place in the first paragraph of cell (`row`, `cell`) of the table.
pub(crate) fn cell(row: u32, cell: u32, off: usize) -> Pos {
    Pos::new(StoryRef::Body, Path(vec![TABLE as u32, row, cell, 0]), off)
}

/// One person: their live editor, their session, and their place in the room.
pub(crate) struct Ed {
    pub(crate) co: WordCoauthor,
    pub(crate) s: Session,
    pub(crate) client: Option<ClientId>,
    pub(crate) participant: u32,
    file: Vec<u8>,
    /// The session data of the checkpoint `file` holds; empty for a plain file.
    session_data: Vec<u8>,
    /// The frames the editor sent on receiving entries.
    pub(crate) sent: Vec<String>,
}

/// The base of an editor opening `file`, with `session_data` when it is a checkpoint.
fn live_base<'a>(file: &'a [u8], session_data: &'a [u8]) -> LiveBase<'a> {
    if file.is_empty() {
        LiveBase::Empty
    } else if session_data.is_empty() {
        LiveBase::File { bytes: file }
    } else {
        LiveBase::Checkpoint { bytes: file, session_data, stamp: Stamp { at_ms: T0, seed: 0 }, compact: false }
    }
}

impl Ed {
    pub(crate) fn new(file: &[u8], name: &str) -> Ed {
        Ed::open(file, &[], name)
    }

    /// An editor the room gives the empty document as its base.
    pub(crate) fn on_nothing(name: &str) -> Ed {
        Ed::open(&[], &[], name)
    }

    /// An editor that will load checkpoint as its base.
    pub(crate) fn from_checkpoint(checkpoint: &WordCheckpoint, name: &str) -> Ed {
        Ed::open(&checkpoint.bytes, &checkpoint.session_data, name)
    }

    fn open(file: &[u8], session_data: &[u8], name: &str) -> Ed {
        let config = LiveConfig { format: WORDCRAFT_LIVE_FORMAT.to_owned(), crashed_at: None };
        let mut co = WordCoauthor::start(live_base(file, session_data), config).expect("the editor starts");
        let mut s = Session::new(Document::new());
        s.author = name.to_owned();
        co.show(&mut s);
        Ed { co, s, client: None, participant: 0, file: file.to_vec(), session_data: session_data.to_vec(), sent: Vec::new() }
    }

    pub(crate) fn caret(&mut self, at: Pos) {
        self.s.sel = Selection::caret(at);
    }

    pub(crate) fn select(&mut self, anchor: Pos, focus: Pos) {
        self.s.sel = Selection { anchor, focus };
    }

    pub(crate) fn submit(&mut self, id: &str, params: Value, now: u64) -> Result<Vec<String>, WordLiveError> {
        self.co.submit(&mut self.s, id, &params, now).map(|(_, step)| step.send)
    }

    /// Types `text` at `at`.
    pub(crate) fn type_at(&mut self, at: Pos, text: &str, now: u64) -> Vec<String> {
        self.caret(at);
        self.submit("text.insert", json!({ "text": text }), now).expect("typing is shared")
    }

    /// Types `text` where the caret is.
    pub(crate) fn type_on(&mut self, text: &str, now: u64) -> Vec<String> {
        self.submit("text.insert", json!({ "text": text }), now).expect("typing is shared")
    }

    pub(crate) fn tick(&mut self, now: u64) -> Vec<String> {
        self.co.tick(now)
    }

    /// The text of body block `block` as the person sees it.
    pub(crate) fn text(&self, block: usize) -> String {
        text_of(&self.s.doc, block)
    }

    pub(crate) fn notices(&mut self) -> Vec<LiveNotice> {
        self.co.take_notices()
    }
}

/// Tells `ed` that the room kept every picture it asked to upload; returns the frames that sends.
pub(crate) fn uploaded(ed: &mut Ed, now: u64) -> Vec<String> {
    let uploads = ed.co.pending_uploads();
    uploads.iter().flat_map(|(sha256, ..)| ed.co.media_stored(sha256, true, now).expect("the answer is taken").send).collect()
}

/// The text of body block `block` of `doc`.
pub(crate) fn text_of(doc: &Document, block: usize) -> String {
    doc.body.get(block).and_then(|b| b.as_para()).map(|p| p.plain_text()).unwrap_or_default()
}

/// The entries among `frames`, decoded.
pub(crate) fn entries(frames: &[String]) -> Vec<Entry> {
    frames
        .iter()
        .filter_map(|frame| match serde_json::from_str::<LiveClientMsg>(frame).expect("client frame is valid") {
            LiveClientMsg::Entry { payload, .. } => Some(decode(&payload).expect("payload decodes")),
            _ => None,
        })
        .collect()
}

#[derive(Clone, Debug)]
pub(crate) struct Proposed {
    client: ClientId,
    participant: u32,
    local: LocalNo,
    seen: Seq,
    payload: String,
}

#[derive(Clone, Debug)]
pub(crate) struct Ordered {
    pub(crate) seq: Seq,
    frame: String,
}

/// A server the test drives: it orders what the test hands it and delivers what the test says.
pub(crate) struct DeterministicServer {
    seq: u64,
    next_participant: u32,
    log: Vec<Ordered>,
    /// The highest local number stored for each client: as the live room does, a lower or
    /// equal one arriving later is refused as out of order.
    last_local: Vec<(ClientId, u64)>,
}

impl DeterministicServer {
    pub(crate) fn new() -> DeterministicServer {
        DeterministicServer { seq: 0, next_participant: 1, log: Vec::new(), last_local: Vec::new() }
    }

    /// `ed` joins with a new place and loads the base and every entry so far.
    pub(crate) fn join(&mut self, ed: &mut Ed, now: u64) {
        self.join_as(ed, now, true);
    }

    /// `ed` joins with a new place, allowed to edit or only to read.
    pub(crate) fn join_as(&mut self, ed: &mut Ed, now: u64, can_edit: bool) {
        let client = join_client(&ed.co.tick(now));
        let participant = self.next_participant;
        self.next_participant += 1;
        ed.client = Some(client);
        ed.participant = participant;
        self.accept(ed, json!({"is":"new"}), 0, 0, now, can_edit);
    }

    /// `ed`, made with [`Ed::from_checkpoint`] of the state at `at`, joins and loads it.
    pub(crate) fn join_at(&mut self, ed: &mut Ed, at: u64, now: u64) {
        let client = join_client(&ed.co.tick(now));
        ed.client = Some(client);
        ed.participant = self.next_participant;
        self.next_participant += 1;
        self.accept(ed, json!({"is":"new"}), at, at, now, true);
    }

    /// The position of the last entry.
    pub(crate) fn head(&self) -> Seq {
        Seq(self.seq)
    }

    /// `ed` connects again after `disconnected` and gets its place back, then the entries it
    /// missed.
    pub(crate) fn rejoin(&mut self, ed: &mut Ed, now: u64) {
        let frames = ed.co.connected(now);
        let seen = frames
            .iter()
            .find_map(|frame| match serde_json::from_str::<LiveClientMsg>(frame).expect("client frame is valid") {
                LiveClientMsg::LiveJoin { seen, .. } => Some(seen),
                _ => None,
            })
            .expect("the editor sends a join")
            .map_or(0, |seen| seen.0);
        self.accept(ed, json!({"is":"kept"}), 0, seen, now, true);
    }

    fn accept(&mut self, ed: &mut Ed, place: Value, base: u64, from: u64, now: u64, can_edit: bool) {
        let joined = json!({
            "type":"live_joined",
            "session":"00000000-0000-0000-0000-00000000005e",
            "participant":ed.participant,
            "place":place,
            "can_edit":can_edit,
            "heartbeat_ms":60_000,
            "people":[]
        });
        ed.co.receive(&joined.to_string(), now).expect("the join is accepted");
        let revision = (base > 0).then_some("checkpoint");
        let catchup = json!({"type":"catchup","base":base,"revision":revision,"from":from,"head":self.seq});
        let step = ed.co.receive(&catchup.to_string(), now).expect("the catch-up is accepted");
        if step.events.iter().any(|event| matches!(event, Event::LoadBase { .. })) {
            let (file, session_data) = (ed.file.clone(), ed.session_data.clone());
            ed.co.load_base(live_base(&file, &session_data)).expect("the base loads");
            ed.co.base_ready(now).expect("the base is accepted");
        }
        for entry in self.log.iter().filter(|entry| entry.seq.0 > from) {
            ed.co.receive(&entry.frame, now).expect("a missed entry applies");
        }
        ed.co.show(&mut ed.s);
        assert_eq!(ed.co.phase(), Phase::Live, "the editor is live after the catch-up");
    }

    /// The entries `ed` proposed in `frames`.
    pub(crate) fn proposals(&self, ed: &Ed, frames: &[String]) -> Vec<Proposed> {
        let client = ed.client.expect("the editor has joined");
        frames
            .iter()
            .filter_map(|frame| match serde_json::from_str::<LiveClientMsg>(frame).expect("client frame is valid") {
                LiveClientMsg::Entry { local, seen, payload, .. } => Some(Proposed { client, participant: ed.participant, local, seen, payload }),
                _ => None,
            })
            .collect()
    }

    /// Puts `proposed` next in the log, stamped `at_ms`.
    pub(crate) fn order(&mut self, proposed: &Proposed, at_ms: i64) -> Ordered {
        match self.last_local.iter_mut().find(|(client, _)| *client == proposed.client) {
            Some((_, last)) => {
                assert!(proposed.local.0 > *last, "the room refuses local {} after {}: out of order", proposed.local.0, last);
                *last = proposed.local.0;
            }
            None => self.last_local.push((proposed.client, proposed.local.0)),
        }
        self.seq += 1;
        let frame = json!({
            "type":"entry",
            "entry":{
                "seq":self.seq,
                "at_ms":at_ms,
                "seed":7,
                "kind":"change",
                "participant":proposed.participant,
                "client":proposed.client,
                "local":proposed.local.0,
                "seen":proposed.seen.0,
                "payload":proposed.payload,
                "cancelled":false
            }
        })
        .to_string();
        let ordered = Ordered { seq: Seq(self.seq), frame };
        self.log.push(ordered.clone());
        ordered
    }

    /// Hands an ordered entry to `ed` without showing it: the session is now behind.
    pub(crate) fn receive_only(&self, ed: &mut Ed, entry: &Ordered, now: u64) {
        ed.co.receive(&entry.frame, now).expect("an ordered entry is accepted");
    }

    /// Hands an ordered entry to `ed`, which shows it.
    pub(crate) fn deliver(&self, ed: &mut Ed, entry: &Ordered, now: u64) {
        let step = ed.co.receive(&entry.frame, now).expect("an ordered entry is accepted");
        ed.sent.extend(step.send);
        ed.co.show(&mut ed.s);
    }

    /// Orders every entry `author` proposed in `frames`, stamped from `at_ms` on, and delivers
    /// each to every editor in `eds`.
    pub(crate) fn share(&mut self, eds: &mut [Ed], author: usize, frames: &[String], at_ms: i64, now: u64) -> usize {
        let proposed = self.proposals(&eds[author], frames);
        for (i, p) in proposed.iter().enumerate() {
            let entry = self.order(p, at_ms + i as i64);
            for ed in eds.iter_mut() {
                self.deliver(ed, &entry, now);
            }
        }
        proposed.len()
    }
}

fn join_client(frames: &[String]) -> ClientId {
    frames
        .iter()
        .find_map(|frame| match serde_json::from_str::<LiveClientMsg>(frame).expect("client frame is valid") {
            LiveClientMsg::LiveJoin { client, .. } => Some(client),
            _ => None,
        })
        .expect("a new editor sends a live join")
}

/// A room of `names.len()` editors on `doc`, all joined.
pub(crate) fn room_on(doc: &Document, names: &[&str]) -> (DeterministicServer, Vec<Ed>) {
    let bytes = file(doc);
    let mut server = DeterministicServer::new();
    let mut eds: Vec<Ed> = names.iter().map(|name| Ed::new(&bytes, name)).collect();
    for (i, ed) in eds.iter_mut().enumerate() {
        server.join(ed, 10 + i as u64);
    }
    (server, eds)
}

pub(crate) fn room(names: &[&str]) -> (DeterministicServer, Vec<Ed>) {
    room_on(&base(), names)
}

/// Sends what is still in drafts, round by round, until nobody has anything to send.
pub(crate) fn settle(server: &mut DeterministicServer, eds: &mut [Ed], at_ms: i64, now: u64) {
    for round in 0..4u64 {
        let mut any = false;
        for author in 0..eds.len() {
            let frames = eds[author].tick(now + round * 1_000);
            any |= server.share(eds, author, &frames, at_ms + (round * 100) as i64, now + round * 1_000) > 0;
        }
        if !any {
            return;
        }
    }
}

/// Every editor has nothing waiting and holds the same shared state, and shows it.
pub(crate) fn agree(eds: &[Ed]) {
    for (i, ed) in eds.iter().enumerate() {
        assert_eq!(ed.co.waiting(), 0, "editor {i} has entries waiting");
        // Pictures added live are shown from the store beside the document (P11).
        let mut shown = ed.s.doc.clone();
        shown.media.retain(|key, _| !key.starts_with("sha256-") || ed.co.shared().media.contains_key(key));
        assert_eq!(&shown, ed.co.shared(), "editor {i} shows something other than the shared document");
    }
    for (i, ed) in eds.iter().enumerate().skip(1) {
        assert!(ed.co.state() == eds[0].co.state(), "editor {i} differs from editor 0");
    }
}

/// Every order of `0..n`.
pub(crate) fn orders(n: usize) -> Vec<Vec<usize>> {
    if n == 0 {
        return vec![Vec::new()];
    }
    let mut out = Vec::new();
    for rest in orders(n - 1) {
        for at in 0..=rest.len() {
            let mut order = rest.clone();
            order.insert(at, n - 1);
            out.push(order);
        }
    }
    out
}

/// Orders the proposals of several editors in `order` (indexes into `batches`), delivering each
/// to every editor.
pub(crate) fn order_batches(
    server: &mut DeterministicServer,
    eds: &mut [Ed],
    batches: &[(usize, Vec<String>)],
    order: &[usize],
    at_ms: i64,
    now: u64,
) {
    for (k, which) in order.iter().enumerate() {
        let (author, frames) = &batches[*which];
        server.share(eds, *author, frames, at_ms + (k as i64) * 10, now);
    }
}
