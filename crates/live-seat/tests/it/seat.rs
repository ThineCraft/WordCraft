//! The live seat between a ShareCraft page and WordCraft: page messages are read and bounded,
//! frames apply in the message handler, the queue holds what arrives while the app has the seat,
//! and what the app shows (notices, others) comes from the room.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use collab_core::ids::Seq;
use serde_json::{Value as Json, json};
use sha2::{Digest, Sha256};
use wordcraft_coauthor::{Entry, MAX_SESSION_DATA_BYTES, TYPING_SEND_MS, WORDCRAFT_LIVE_FORMAT, decode};
use wordcraft_doc::{CharProps, Document, InlineObject, Paragraph, Pos, para_block};
use wordcraft_engine::{Selection, Session};
use wordcraft_live_seat::{
    CRASH_NOTE_PREFIX, CrashNotes, LiveCore, LiveEditorMsg, LiveMsgError, LivePageMsg, LiveSeat, MAX_BASE_BYTES, MAX_DOCUMENT_ID_CHARS,
    MAX_FRAME_BYTES, MAX_MEDIA_BYTES, MAX_NAME_CHARS, MAX_PEOPLE, MAX_QUEUED_BYTES, PageBase, PageBinaries, PagePerson, PageQueue, accepts_message,
    check_base_sizes, is_live_type, link_app, parse_page_msg,
};
use wordcraft_ui_egui::live::{LiveRefusal, ShownNotice, refusal_text};
use wordcraft_ui_egui::{Services, WordApp};

const DOCUMENT: &str = "doc-1";
/// The server's clock for ordered entries.
const T0: i64 = 1_795_219_200_000;

#[derive(Default)]
struct MemoryNotes {
    notes: Mutex<BTreeMap<String, String>>,
    writes: Mutex<Vec<(String, Option<String>)>>,
}

impl CrashNotes for MemoryNotes {
    fn read(&self, key: &str) -> Option<String> {
        self.notes.lock().unwrap().get(key).cloned()
    }

    fn write(&self, key: &str, value: &str) {
        self.notes.lock().unwrap().insert(key.to_string(), value.to_string());
        self.writes.lock().unwrap().push((key.to_string(), Some(value.to_string())));
    }

    fn remove(&self, key: &str) {
        self.notes.lock().unwrap().remove(key);
        self.writes.lock().unwrap().push((key.to_string(), None));
    }
}

fn parse(value: Json) -> Result<Option<LivePageMsg>, LiveMsgError> {
    parse_page_msg(&value, PageBinaries::default())
}

fn base_doc() -> Document {
    let mut doc = Document::new();
    doc.body = ["alpha paragraph", "beta paragraph", "gamma paragraph"]
        .into_iter()
        .map(|text| para_block(Paragraph::with_text(text, CharProps::default())))
        .collect();
    doc
}

fn base_bytes() -> Vec<u8> {
    wordcraft_docx::write(&base_doc()).unwrap()
}

fn text(session: &Session, block: usize) -> String {
    session.doc.body.get(block).and_then(|b| b.as_para()).map(|p| p.plain_text()).unwrap_or_default()
}

fn sends(out: &[LiveEditorMsg]) -> Vec<Json> {
    out.iter()
        .filter_map(|message| match message {
            LiveEditorMsg::Send(frame) => serde_json::from_str(frame).ok(),
            _ => None,
        })
        .collect()
}

/// The entries among the sent frames, decoded.
fn entries(out: &[LiveEditorMsg]) -> Vec<Entry> {
    sends(out).iter().filter(|frame| frame["type"] == "entry").filter_map(|frame| decode(frame["payload"].as_str()?).ok()).collect()
}

fn notices(out: &[LiveEditorMsg]) -> Vec<Json> {
    out.iter()
        .filter_map(|message| match message {
            LiveEditorMsg::Notice(notice) => Some(notice.clone()),
            _ => None,
        })
        .collect()
}

fn start_msg(can_edit: bool) -> LivePageMsg {
    LivePageMsg::Start { document: DOCUMENT.into(), format: WORDCRAFT_LIVE_FORMAT.into(), can_edit }
}

/// A started seat whose socket opened, with its client id from the join frame.
fn opened_as(notes: Arc<MemoryNotes>, can_edit: bool, now: u64) -> (LiveSeat, String) {
    let mut seat = LiveSeat::new(notes);
    let out = seat.handle(start_msg(can_edit), now);
    assert!(sends(&out).is_empty(), "nothing is sent before the socket opens");
    let out = seat.handle(LivePageMsg::Open, now + 1);
    let join = sends(&out).into_iter().find(|frame| frame["type"] == "live_join").expect("the open socket carries a join");
    (seat, join["client"].as_str().unwrap().to_string())
}

fn opened(notes: Arc<MemoryNotes>, now: u64) -> (LiveSeat, String) {
    opened_as(notes, true, now)
}

/// Joins the seat as `participant`, waiting for the base at position 0 of `revision`.
fn awaiting_base(seat: &mut LiveSeat, participant: u32, revision: Option<&str>, now: u64) {
    let joined = json!({
        "type":"live_joined",
        "session":"00000000-0000-0000-0000-00000000005e",
        "participant":participant,
        "place":{"is":"new"},
        "can_edit":true,
        "heartbeat_ms":60_000,
        "people":[]
    });
    seat.handle(LivePageMsg::Frame(joined.to_string()), now);
    let catchup = json!({"type":"catchup","base":0,"revision":revision,"from":0,"head":0});
    let out = seat.handle(LivePageMsg::Frame(catchup.to_string()), now + 1);
    assert!(out.iter().any(|message| matches!(message, LiveEditorMsg::Load { at: 0, .. })), "the editor asks the page for the base: {out:?}");
}

/// Joins the seat as `participant`, loads the stored file as its base and shows it in `session`.
fn join_live(seat: &mut LiveSeat, session: &mut Session, participant: u32, now: u64) {
    awaiting_base(seat, participant, Some("r1"), now);
    let base = PageBase { revision: Some("r1".into()), at: 0, bytes: base_bytes(), session_data: None, stamp: None };
    seat.handle(LivePageMsg::Base(base), now + 2);
    assert_eq!(phase(seat, now + 3), "live");
    seat.after_frame(session, now + 3);
    assert_eq!(text(session, 0), "alpha paragraph", "the room's document is shown");
}

fn phase(seat: &mut LiveSeat, now: u64) -> &'static str {
    seat.handle(LivePageMsg::Tick, now)
        .iter()
        .find_map(|message| match message {
            LiveEditorMsg::State { phase, .. } => Some(*phase),
            _ => None,
        })
        .unwrap()
}

/// The server's ordered entry frames for the entries among `out`, sent by `participant` on
/// `client`, numbered from `first`.
fn ordered(out: &[LiveEditorMsg], participant: u32, client: &str, first: u64) -> Vec<String> {
    sends(out)
        .iter()
        .filter(|frame| frame["type"] == "entry")
        .enumerate()
        .map(|(i, sent)| {
            json!({
                "type":"entry",
                "entry":{
                    "seq":first + i as u64,
                    "at_ms":T0 + (first + i as u64) as i64,
                    "seed":7,
                    "kind":"change",
                    "participant":participant,
                    "client":client,
                    "local":sent["local"],
                    "seen":sent["seen"],
                    "payload":sent["payload"],
                    "cancelled":false
                }
            })
            .to_string()
        })
        .collect()
}

/// Ann (participant 2) types at the start of the second paragraph; the server's ordered entries
/// for it. She still holds the paragraph.
fn anns_typing(now: u64) -> Vec<String> {
    let (mut ann, client) = opened(Arc::default(), now);
    let mut session = Session::new(Document::new());
    join_live(&mut ann, &mut session, 2, now);
    session.sel = Selection::caret(Pos::body(1, 0));
    let (_, mut out) = ann.submit(&mut session, "text.insert", &json!({"text":"Ann "}), now + 10).unwrap();
    out.extend(ann.handle(LivePageMsg::Tick, now + 10 + TYPING_SEND_MS));
    let frames = ordered(&out, 2, &client, 1);
    assert!(!frames.is_empty(), "Ann's typing went out");
    frames
}

fn person(participant: u32, name: &str) -> PagePerson {
    PagePerson { participant, name: name.into(), initials: name[..1].into(), colour: "#336699".into(), connected: true }
}

fn base_fields_are_bounded() {
    let with_bytes = || PageBinaries { bytes: Some(vec![1, 2]), session_data: None };
    let base = parse_page_msg(&json!({"type":"wordcraft:live-base","revision":"r1","at":3}), with_bytes()).unwrap();
    assert!(
        matches!(base, Some(LivePageMsg::Base(PageBase { at: 3, ref revision, ref bytes, session_data: None, stamp: None })) if revision.as_deref() == Some("r1") && bytes == &[1, 2])
    );
    assert!(parse_page_msg(&json!({"type":"wordcraft:live-base","revision":null,"at":-1}), with_bytes()).is_err());
    assert!(parse(json!({"type":"wordcraft:live-base","revision":null,"at":0})).is_err(), "a base carries its file bytes");
    let checkpoint = || PageBinaries { bytes: Some(vec![1]), session_data: Some(vec![2]) };
    assert!(parse_page_msg(&json!({"type":"wordcraft:live-base","revision":"r2","at":4}), checkpoint()).is_err(), "session data needs the stamp");
    let stamped = parse_page_msg(&json!({"type":"wordcraft:live-base","revision":"r2","at":4,"stamp":{"atMs":5,"seed":6}}), checkpoint()).unwrap();
    assert!(matches!(stamped, Some(LivePageMsg::Base(PageBase { stamp: Some((5, 6)), .. }))));
    let lost = parse_page_msg(
        &json!({"type":"wordcraft:live-base","revision":"r3","at":4,"stamp":{"atMs":5,"seed":6}}),
        PageBinaries { bytes: Some(vec![1]), session_data: None },
    );
    assert!(lost.is_err(), "a checkpoint that lost its identity data fails loudly");
    assert!(check_base_sizes(MAX_BASE_BYTES as f64, Some(MAX_SESSION_DATA_BYTES as f64)).is_ok());
    assert!(check_base_sizes(MAX_BASE_BYTES as f64 + 1.0, None).is_err(), "a base file over the limit is refused before it is copied");
    assert!(check_base_sizes(1.0, Some(MAX_SESSION_DATA_BYTES as f64 + 1.0)).is_err());
}

#[test]
fn live_messages_parse_and_bound_their_fields() {
    let start = parse(json!({"type":"wordcraft:live-start","document":"doc-1","format":"wordcraft/1","canEdit":true})).unwrap();
    assert!(matches!(start, Some(LivePageMsg::Start { ref document, ref format, can_edit: true }) if document == "doc-1" && format == "wordcraft/1"));
    let long = "d".repeat(MAX_DOCUMENT_ID_CHARS + 1);
    assert!(parse(json!({"type":"wordcraft:live-start","document":long,"format":"wordcraft/1","canEdit":true})).is_err());
    assert!(parse(json!({"type":"wordcraft:live-start","document":"../x","format":"wordcraft/1","canEdit":true})).is_err());
    assert!(parse(json!({"type":"wordcraft:live-start","document":"doc-1","format":"wordcraft/1","canEdit":"yes"})).is_err());
    assert!(matches!(parse(json!({"type":"wordcraft:live-open"})), Ok(Some(LivePageMsg::Open))));
    assert!(matches!(parse(json!({"type":"wordcraft:live-closed"})), Ok(Some(LivePageMsg::Closed))));
    assert!(matches!(parse(json!({"type":"wordcraft:live-tick"})), Ok(Some(LivePageMsg::Tick))));
    assert!(matches!(parse(json!({"type":"wordcraft:live-stop"})), Ok(Some(LivePageMsg::Stop))));

    base_fields_are_bounded();

    let one = json!({"participant":2,"name":"Ann","initials":"A","colour":"#336699","connected":true});
    let people = parse(json!({"type":"wordcraft:live-people","people":[one]})).unwrap();
    assert!(matches!(people, Some(LivePageMsg::People(ref list)) if list.len() == 1 && list[0].participant == 2 && list[0].connected));
    let long_name = json!({"participant":2,"name":"n".repeat(MAX_NAME_CHARS + 1),"initials":"A","colour":"#336699","connected":true});
    assert!(parse(json!({"type":"wordcraft:live-people","people":[long_name]})).is_err());
    let debug = format!("{people:?}");
    assert!(!debug.contains("Ann"), "a person's name is kept out of Debug: {debug}");

    let sha = "a".repeat(64);
    let stored = parse(json!({"type":"wordcraft:live-media-stored","sha256":sha,"ok":false})).unwrap();
    assert!(matches!(stored, Some(LivePageMsg::MediaStored { ok: false, .. })));
    let failed = parse(json!({"type":"wordcraft:live-media","sha256":sha,"failed":true})).unwrap();
    assert!(matches!(failed, Some(LivePageMsg::Media { bytes: None, .. })), "a picture the page could not fetch");
    assert!(parse(json!({"type":"wordcraft:live-media","sha256":"../x","failed":true})).is_err(), "a hash is 64 hex digits");
    assert!(parse(json!({"type":"wordcraft:live-media","sha256":sha})).is_err(), "a fetched picture carries its bytes");
}

#[test]
fn frames_over_the_clients_limit_are_refused() {
    let big = "x".repeat((1 << 20) + 1);
    assert!(matches!(parse(json!({"type":"wordcraft:live-frame","frame":big})), Ok(Some(LivePageMsg::Frame(_)))), "over 1 MiB is still a frame");
    let at_limit = "x".repeat(MAX_FRAME_BYTES);
    assert!(matches!(parse(json!({"type":"wordcraft:live-frame","frame":at_limit})), Ok(Some(LivePageMsg::Frame(_)))));
    let over = "x".repeat(MAX_FRAME_BYTES + 1);
    assert!(matches!(parse(json!({"type":"wordcraft:live-frame","frame":over})), Err(LiveMsgError::TooLarge(_))));
    assert!(parse(json!({"type":"wordcraft:live-frame","frame":7})).is_err());
}

#[test]
fn unknown_live_messages_are_ignored() {
    assert!(matches!(parse(json!({"type":"wordcraft:live-dance"})), Ok(None)));
    assert!(matches!(parse(json!({"type":"wordcraft:open","name":"a.docx"})), Ok(None)), "the file contract is not a live message");
    assert!(matches!(parse(json!({"type":"gridcraft:live-tick"})), Ok(None)), "another app's live message");
    assert!(matches!(parse(json!({"kind":"wordcraft:live-tick"})), Ok(None)));
    assert!(matches!(parse(json!({"type":7})), Ok(None)));
    assert!(is_live_type("wordcraft:live-tick") && !is_live_type("wordcraft:open"));

    let mut seat = LiveSeat::new(Arc::new(MemoryNotes::default()));
    assert!(seat.handle(LivePageMsg::Frame("{}".into()), 1).is_empty(), "a frame before the start is dropped");
    assert!(seat.handle(LivePageMsg::Open, 2).is_empty());
}

#[test]
fn people_lists_over_256_are_refused() {
    let one = |n: usize| json!({"participant":n,"name":"P","initials":"P","colour":"#000000","connected":false});
    let full: Vec<Json> = (0..MAX_PEOPLE).map(one).collect();
    assert!(
        matches!(parse(json!({"type":"wordcraft:live-people","people":full})), Ok(Some(LivePageMsg::People(ref list))) if list.len() == MAX_PEOPLE)
    );
    let over: Vec<Json> = (0..=MAX_PEOPLE).map(one).collect();
    assert!(matches!(parse(json!({"type":"wordcraft:live-people","people":over})), Err(LiveMsgError::TooLarge(_))));
}

#[test]
fn checkpoint_message_names_ticket_position_and_hash() {
    let (mut seat, _) = opened(Arc::default(), 10);
    join_live(&mut seat, &mut Session::new(Document::new()), 3, 10);
    let expected = seat.coauthor().unwrap().checkpoint(Seq(0)).unwrap();
    let hex: String = expected.sha256.iter().map(|byte| format!("{byte:02x}")).collect();

    let ticket = "00000000-0000-0000-0000-0000000000a1";
    let write = json!({"type":"checkpoint_ticket","ticket":ticket,"purpose":"write","at":0,"base":"r1","major":null});
    let out = seat.handle(LivePageMsg::Frame(write.to_string()), 20);
    let posted = out.iter().find(|message| matches!(message, LiveEditorMsg::Checkpoint { .. })).expect("a write ticket posts the checkpoint");
    let LiveEditorMsg::Checkpoint { bytes, session_data, .. } = posted else { unreachable!() };
    assert_eq!((bytes, session_data), (&expected.bytes, &expected.session_data));
    assert_eq!(posted.kind(), "wordcraft:live-checkpoint");
    assert_eq!(posted.fields(), json!({"ticket":ticket,"at":0,"base":"r1","sha256":hex}), "file content goes apart from the fields");
    let binaries: Vec<&str> = posted.binaries().into_iter().map(|(name, _)| name).collect();
    assert_eq!(binaries, ["bytes", "sessionData"]);

    let verify =
        json!({"type":"checkpoint_ticket","ticket":"00000000-0000-0000-0000-0000000000a2","purpose":"verify","at":0,"base":"r1","major":null});
    let out = seat.handle(LivePageMsg::Frame(verify.to_string()), 30);
    let hash = out.iter().find(|message| matches!(message, LiveEditorMsg::Hash { .. })).expect("a verify ticket posts the hash");
    assert_eq!(hash.kind(), "wordcraft:live-hash");
    assert_eq!(hash.fields()["sha256"], json!(hex));
    assert!(hash.fields()["sessionSha256"].as_str().is_some_and(|h| h.len() == 64), "the identity data's hash goes with the file's");
    assert!(hash.binaries().is_empty(), "a verify answer uploads nothing");

    let wrong = json!({"type":"checkpoint_ticket","ticket":"00000000-0000-0000-0000-0000000000a3","purpose":"write","at":9,"base":"r1","major":null});
    let out = seat.handle(LivePageMsg::Frame(wrong.to_string()), 40);
    assert!(!out.iter().any(|message| matches!(message, LiveEditorMsg::Checkpoint { .. } | LiveEditorMsg::Hash { .. })), "a failure posts nothing");
    assert!(sends(&out).iter().any(|frame| frame["type"] == "checkpoint_failed"));
}

#[test]
fn client_error_asks_the_page_to_reconnect() {
    let (mut seat, _) = opened(Arc::default(), 10);
    let out = seat.handle(LivePageMsg::Frame(r#"{"type":"sentinel-secret-7"}"#.into()), 20);
    assert!(out.iter().any(|message| matches!(message, LiveEditorMsg::Reset { kind: "malformed" })), "{out:?}");
    let shown = format!("{out:?}");
    assert!(!shown.contains("sentinel"), "a reset carries the kind only: {shown}");
    let fields = out.iter().map(LiveEditorMsg::fields).map(|fields| fields.to_string()).collect::<String>();
    assert!(!fields.contains("sentinel"), "nothing from the frame reaches the page: {fields}");
}

#[test]
fn crash_note_round_trips() {
    let key = format!("{CRASH_NOTE_PREFIX}{DOCUMENT}");
    let typing = anns_typing(10);
    let notes = Arc::new(MemoryNotes::default());
    let (mut bob, _) = opened(notes.clone(), 10);
    join_live(&mut bob, &mut Session::new(Document::new()), 3, 10);
    notes.writes.lock().unwrap().clear();
    bob.handle(LivePageMsg::Frame(typing[0].clone()), 50);
    let writes = notes.writes.lock().unwrap().clone();
    assert_eq!(writes, vec![(key.clone(), Some("1".to_string())), (key.clone(), None)], "noted before applying, cleared after");

    let left = Arc::new(MemoryNotes::default());
    left.notes.lock().unwrap().insert(key.clone(), "7".into());
    let (reloaded, _) = opened(left, 60);
    assert_eq!(reloaded.crashed_at(), Some(7), "a note found at start becomes the crash position");

    let garbled = Arc::new(MemoryNotes::default());
    garbled.notes.lock().unwrap().insert(key, "seven".into());
    let (fresh, _) = opened(garbled, 70);
    assert_eq!(fresh.crashed_at(), None, "a note that is not a position is ignored");
}

#[test]
fn every_tick_is_answered_with_state() {
    let mut idle = LiveSeat::new(Arc::new(MemoryNotes::default()));
    let out = idle.handle(LivePageMsg::Tick, 1);
    assert!(matches!(out.as_slice(), [LiveEditorMsg::State { phase: "idle", waiting: 0, can_edit: false }]), "{out:?}");

    let (mut seat, _) = opened(Arc::default(), 10);
    join_live(&mut seat, &mut Session::new(Document::new()), 3, 10);
    for now in [100, 200, 300] {
        let out = seat.handle(LivePageMsg::Tick, now);
        let states = out.iter().filter(|message| matches!(message, LiveEditorMsg::State { phase: "live", can_edit: true, .. })).count();
        assert_eq!(states, 1, "each tick gets one state: {out:?}");
    }
}

#[test]
fn checkpoint_and_empty_bases_load_in_the_seat() {
    let (mut ann, _) = opened(Arc::default(), 10);
    join_live(&mut ann, &mut Session::new(Document::new()), 2, 10);
    let checkpoint = ann.coauthor().unwrap().checkpoint(Seq(0)).unwrap();

    let (mut bob, _) = opened(Arc::default(), 10);
    awaiting_base(&mut bob, 3, Some("r2"), 20);
    let stray = PageBase { revision: Some("r2".into()), at: 5, bytes: checkpoint.bytes.clone(), session_data: None, stamp: None };
    bob.handle(LivePageMsg::Base(stray), 25);
    assert_eq!(phase(&mut bob, 26), "loading_base", "a base that was not asked for is ignored");
    let base = PageBase {
        revision: Some("r2".into()),
        at: 0,
        bytes: checkpoint.bytes.clone(),
        session_data: Some(checkpoint.session_data.clone()),
        stamp: Some((T0, 7)),
    };
    bob.handle(LivePageMsg::Base(base), 30);
    assert_eq!(phase(&mut bob, 31), "live", "a checkpoint base loads with its stamp");
    assert_eq!(bob.coauthor().unwrap().ids(), ann.coauthor().unwrap().ids(), "with the checkpoint's identities");

    let (mut carol, _) = opened(Arc::default(), 10);
    awaiting_base(&mut carol, 4, None, 20);
    let stray_bytes = PageBase { revision: None, at: 0, bytes: base_bytes(), session_data: None, stamp: None };
    carol.handle(LivePageMsg::Base(stray_bytes), 30);
    assert_eq!(phase(&mut carol, 31), "live", "no revision is the empty document, whatever bytes come with it");
    assert!(carol.coauthor().unwrap().shared().body.len() < base_doc().body.len());

    let (mut dave, _) = opened(Arc::default(), 10);
    awaiting_base(&mut dave, 5, Some("r1"), 20);
    let broken = PageBase { revision: Some("r1".into()), at: 0, bytes: b"not a document".to_vec(), session_data: None, stamp: None };
    let out = dave.handle(LivePageMsg::Base(broken), 30);
    assert!(out.iter().any(|message| matches!(message, LiveEditorMsg::Reset { kind: "base" })), "{out:?}");
}

#[test]
fn access_change_posts_a_read_only_notice() {
    let (mut seat, _) = opened(Arc::default(), 10);
    join_live(&mut seat, &mut Session::new(Document::new()), 3, 10);
    let out = seat.handle(LivePageMsg::Frame(json!({"type":"access","can_edit":false}).to_string()), 20);
    assert_eq!(notices(&out), vec![json!({"kind":"read_only","read_only":true})], "{out:?}");
    assert!(seat.take_shown().contains(&ShownNotice::ReadOnly { read_only: true }), "WordCraft says so too");
    assert!(!seat.may_edit());
}

#[test]
fn the_queue_is_bounded_by_bytes_and_overflow_resets() {
    let mut queue = PageQueue::default();
    let frame = || LivePageMsg::Frame("x".repeat(MAX_FRAME_BYTES));
    let mut pushed = 0;
    while queue.push(frame()).is_ok() {
        pushed += 1;
        assert!(pushed <= MAX_QUEUED_BYTES / MAX_FRAME_BYTES, "frames are bounded by their bytes");
    }
    assert_eq!(queue.len(), 0, "an overflow sheds what a reconnect sends again");
    assert!(queue.push(LivePageMsg::Closed).is_ok(), "the socket closes after the reset");
    assert!(matches!(queue.pop(), Some(LivePageMsg::Closed)));
    let base = || LivePageMsg::Base(PageBase { revision: None, at: 0, bytes: vec![0; 16], session_data: None, stamp: None });
    assert!(queue.push(base()).is_ok());
    assert!(queue.push(base()).is_err(), "a second base while one waits is an overflow, not a silent drop");
    assert!(queue.push(LivePageMsg::Stop).is_ok());
    assert_eq!(queue.len(), 1);
    assert!(matches!(queue.pop(), Some(LivePageMsg::Stop)), "a stop is never shed");

    let core = LiveCore::new(Arc::new(MemoryNotes::default()));
    let held = core.seat().borrow_mut();
    let mut out = Vec::new();
    for _ in 0..=(MAX_QUEUED_BYTES / MAX_FRAME_BYTES) {
        out.extend(core.hear(frame(), 10));
    }
    drop(held);
    assert!(out.iter().any(|message| matches!(message, LiveEditorMsg::Reset { kind: "overloaded" })), "the page is told: {out:?}");
}

#[test]
fn only_the_parent_on_this_origin_is_heard() {
    assert!(accepts_message("https://share.example", "https://share.example", true));
    assert!(!accepts_message("https://other.example", "https://share.example", true), "another origin");
    assert!(!accepts_message("https://share.example", "https://share.example", false), "another window on this origin");
    assert!(!accepts_message("null", "https://share.example", true));
}

/// A hidden tab draws no frames: the handler alone applies frames and answers ticks, and the
/// session catches up on the next frame drawn.
#[test]
fn a_hidden_tab_keeps_applying_frames_and_answering_ticks() {
    let typing = anns_typing(10);
    let core = LiveCore::new(Arc::new(MemoryNotes::default()));
    core.hear(start_msg(true), 10);
    core.hear(LivePageMsg::Open, 11);
    let mut shown = Session::new(Document::new());
    join_live(&mut core.seat().borrow_mut(), &mut shown, 3, 12);
    let out = core.hear(LivePageMsg::Tick, 60_100);
    assert!(out.iter().any(|message| matches!(message, LiveEditorMsg::State { phase: "live", .. })), "the tick is answered: {out:?}");
    for frame in &typing {
        core.hear(LivePageMsg::Frame(frame.clone()), 60_200);
    }
    let seat = core.seat().borrow();
    let shared = seat.coauthor().unwrap().shared();
    assert!(shared.body[1].as_para().unwrap().plain_text().starts_with("Ann "), "the frames were applied with no frame drawn");
    drop(seat);
    assert_eq!(text(&shown, 1), "beta paragraph", "the session waits for a frame");
    core.seat().borrow_mut().after_frame(&mut shown, 60_300);
    assert!(text(&shown, 1).starts_with("Ann "), "and shows them on the next one");
}

#[test]
fn a_tick_flushes_the_draft_and_lets_go_when_idle() {
    let (mut seat, client) = opened(Arc::default(), 10);
    let mut session = Session::new(Document::new());
    join_live(&mut seat, &mut session, 3, 10);
    session.sel = Selection::caret(Pos::body(0, 0));
    // The first change claims the paragraph at once; the room stores it.
    let (_, out) = seat.submit(&mut session, "text.insert", &json!({"text":"Bob "}), 100).unwrap();
    let claims = ordered(&out, 3, &client, 1);
    for frame in &claims {
        seat.handle(LivePageMsg::Frame(frame.clone()), 150);
    }
    let (_, out) = seat.submit(&mut session, "text.insert", &json!({"text":"types "}), 200).unwrap();
    assert!(seat.next_wake().is_some(), "typing waiting to go out wakes the app");
    assert!(!entries(&out).iter().any(|entry| matches!(entry, Entry::Blocks(_))), "more typing waits a moment: {out:?}");
    let flushed = seat.handle(LivePageMsg::Tick, 200 + TYPING_SEND_MS);
    assert!(entries(&flushed).iter().any(|entry| matches!(entry, Entry::Blocks(_))), "a tick alone sends the typing: {flushed:?}");
    for frame in ordered(&flushed, 3, &client, 1 + claims.len() as u64) {
        seat.handle(LivePageMsg::Frame(frame), 800);
    }
    // Idle in a hidden tab, Bob lets the paragraph go with no frame drawn.
    let idle = seat.handle(LivePageMsg::Tick, 800 + wordcraft_coauthor::IDLE_RELEASE_MS);
    assert!(entries(&idle).iter().any(|entry| matches!(entry, Entry::Release { .. })), "a tick lets go of an idle hold: {idle:?}");
}

/// While Bob holds a paragraph and keeps typing in it, a tick says he is still there every
/// [`wordcraft_coauthor::KEEP_EVERY_MS`]; typing after the claim does not count as that.
#[test]
fn a_tick_flushes_the_draft_and_sends_keep() {
    let (mut seat, client) = opened(Arc::default(), 10);
    let mut session = Session::new(Document::new());
    join_live(&mut seat, &mut session, 3, 10);
    session.sel = Selection::caret(Pos::body(0, 0));
    let claim_at = 100;
    let (_, out) = seat.submit(&mut session, "text.insert", &json!({"text":"Bob "}), claim_at).unwrap();
    let claims = ordered(&out, 3, &client, 1);
    for frame in &claims {
        seat.handle(LivePageMsg::Frame(frame.clone()), 150);
    }
    // Later typing in the held paragraph goes out without a claim.
    let typed_at = claim_at + wordcraft_coauthor::KEEP_EVERY_MS / 2;
    seat.submit(&mut session, "text.insert", &json!({"text":"types "}), typed_at).unwrap();
    let flushed = seat.handle(LivePageMsg::Tick, typed_at + TYPING_SEND_MS);
    assert!(entries(&flushed).iter().any(|entry| matches!(entry, Entry::Blocks(_))), "a tick sends the typing: {flushed:?}");
    assert!(!entries(&flushed).iter().any(|entry| matches!(entry, Entry::Keep)), "too soon for a keep: {flushed:?}");
    for frame in ordered(&flushed, 3, &client, 1 + claims.len() as u64) {
        seat.handle(LivePageMsg::Frame(frame), typed_at + TYPING_SEND_MS + 1);
    }
    // Past the keep interval since the claim, still well inside the idle time since the typing.
    let kept = seat.handle(LivePageMsg::Tick, claim_at + wordcraft_coauthor::KEEP_EVERY_MS + 100);
    assert!(entries(&kept).iter().any(|entry| matches!(entry, Entry::Keep)), "a tick keeps the hold alive: {kept:?}");
    assert!(!entries(&kept).iter().any(|entry| matches!(entry, Entry::Release { .. })), "and lets nothing go: {kept:?}");
}

#[test]
fn stop_releases_holds_before_leaving() {
    let core = LiveCore::new(Arc::new(MemoryNotes::default()));
    core.hear(start_msg(true), 10);
    let join = core.hear(LivePageMsg::Open, 11);
    let client = sends(&join).into_iter().find(|frame| frame["type"] == "live_join").unwrap()["client"].as_str().unwrap().to_string();
    let mut session = Session::new(Document::new());
    join_live(&mut core.seat().borrow_mut(), &mut session, 3, 12);
    session.sel = Selection::caret(Pos::body(0, 0));
    let (_, mut out) = core.seat().borrow_mut().submit(&mut session, "text.insert", &json!({"text":"Bob "}), 100).unwrap();
    out.extend(core.hear(LivePageMsg::Tick, 100 + TYPING_SEND_MS));
    for frame in ordered(&out, 3, &client, 1) {
        core.hear(LivePageMsg::Frame(frame), 200);
    }
    session.sel = Selection::caret(Pos::body(2, 0));
    core.seat().borrow_mut().submit(&mut session, "text.insert", &json!({"text":"more "}), 300).unwrap();
    let out = core.hear(LivePageMsg::Stop, 301);
    let frames = sends(&out);
    let leave = frames.iter().position(|frame| frame["type"] == "leave").expect("the stop leaves the room");
    let release = entries(&out).iter().position(|entry| matches!(entry, Entry::Release { .. }));
    assert!(release.is_some(), "every hold is let go: {out:?}");
    let last_entry = frames.iter().rposition(|frame| frame["type"] == "entry").unwrap();
    assert!(last_entry < leave, "before the leave frame");
    assert!(frames.iter().take(leave).any(|frame| frame["type"] == "entry" && frames.len() > 1), "the waiting typing goes too");
    assert!(!core.active().get(), "the seat is off as the stop is handled");
    assert!(text(&session, 2).starts_with("more "), "the session keeps showing the document");
}

#[test]
fn others_name_who_holds_what_and_held_paragraphs_refuse_with_their_name() {
    let typing = anns_typing(10);
    let (mut bob, _) = opened(Arc::default(), 10);
    let mut session = Session::new(Document::new());
    join_live(&mut bob, &mut session, 3, 10);
    bob.handle(LivePageMsg::People(vec![person(2, "Ann"), person(3, "Bob")]), 20);
    for frame in &typing {
        bob.handle(LivePageMsg::Frame(frame.clone()), 30);
    }
    bob.after_frame(&mut session, 31);
    let others = bob.others();
    assert_eq!(others.len(), 1, "only Ann, never Bob himself: {others:?}");
    assert_eq!((others[0].name.as_str(), others[0].colour), ("Ann", egui::Color32::from_rgb(0x33, 0x66, 0x99)));
    assert!(others[0].holds.iter().any(|(_, path)| path.0 == [1]), "she holds the second paragraph: {:?}", others[0].holds);

    session.sel = Selection::caret(Pos::body(1, 0));
    let refused = bob.submit(&mut session, "text.insert", &json!({"text":"Bob "}), 40);
    let refused = refused.expect_err("Ann's paragraph is hers");
    assert!(notices(&refused.out).is_empty(), "WordCraft shows the refusal itself; the page's banner is not told");
    assert!(bob.take_shown().contains(&ShownNotice::HeldBy { name: "Ann".into() }), "named as the page names her");
    // The status line says it in the interface language, with no participant number or error dump.
    assert_eq!(refused.refusal(), LiveRefusal::Refused);
    let line = refusal_text(&refused.refusal());
    assert!(!line.contains("HeldBy") && !line.chars().any(|c| c.is_ascii_digit()), "{line}");
    let nothing = bob.undo(&mut session, 41).expect_err("Bob has done nothing");
    assert_eq!(nothing.refusal(), LiveRefusal::NothingToUndo);
    assert!(text(&session, 1).starts_with("Ann "), "nothing changed");
}

/// Ann goes silent holding a paragraph: the app keeps running while her hold could go stale, so
/// Bob, doing nothing, still takes it over once his clock says it has.
#[test]
fn an_idle_app_wakes_while_anothers_hold_could_go_stale() {
    let typing = anns_typing(10);
    let (mut bob, _) = opened(Arc::default(), 10);
    let mut session = Session::new(Document::new());
    join_live(&mut bob, &mut session, 3, 10);
    assert!(bob.next_wake().is_none(), "nothing to wake for while nobody holds anything");
    for frame in &typing {
        bob.handle(LivePageMsg::Frame(frame.clone()), 30);
    }
    bob.after_frame(&mut session, 31);
    assert!(bob.next_wake().is_some(), "Ann's hold has to be watched");
    let out = bob.after_frame(&mut session, 30 + wordcraft_coauthor::STALE_MS as u64);
    assert_eq!(entries(&out), vec![Entry::Keep], "the log's clock is moved on: {out:?}");
}

#[test]
fn a_hold_the_log_shows_as_stale_is_not_listed() {
    let typing = anns_typing(10);
    let (mut bob, client) = opened(Arc::default(), 10);
    let mut session = Session::new(Document::new());
    join_live(&mut bob, &mut session, 3, 10);
    for frame in &typing {
        bob.handle(LivePageMsg::Frame(frame.clone()), 30);
    }
    bob.after_frame(&mut session, 31);
    assert!(!bob.others().is_empty(), "Ann is editing");
    // Bob types elsewhere, long after Ann was last heard from.
    session.sel = Selection::caret(Pos::body(0, 0));
    let (_, out) = bob.submit(&mut session, "text.insert", &json!({"text":"Bob "}), 40).unwrap();
    for frame in ordered(&out, 3, &client, 1 + typing.len() as u64) {
        let mut frame: Json = serde_json::from_str(&frame).unwrap();
        frame["entry"]["at_ms"] = json!(T0 + 2 * wordcraft_coauthor::STALE_MS);
        bob.handle(LivePageMsg::Frame(frame.to_string()), 50);
    }
    assert!(bob.others().is_empty(), "her bar goes: {:?}", bob.others());
}

#[test]
fn a_tab_the_page_may_not_edit_does_not_tick_the_log() {
    let typing = anns_typing(10);
    let (mut seat, _) = opened_as(Arc::default(), false, 10);
    let mut session = Session::new(Document::new());
    join_live(&mut seat, &mut session, 3, 10);
    for frame in &typing {
        seat.handle(LivePageMsg::Frame(frame.clone()), 30);
    }
    let now = 30 + wordcraft_coauthor::STALE_MS as u64;
    let mut out = seat.after_frame(&mut session, now);
    out.extend(seat.handle(LivePageMsg::Tick, now + 1));
    assert!(entries(&out).is_empty(), "{out:?}");
    assert!(seat.next_wake().is_none(), "and nothing to wake for");
}

#[test]
fn a_tab_the_page_may_not_edit_is_refused() {
    let (mut seat, _) = opened_as(Arc::default(), false, 10);
    let mut session = Session::new(Document::new());
    join_live(&mut seat, &mut session, 3, 10);
    session.sel = Selection::caret(Pos::body(0, 0));
    assert!(seat.submit(&mut session, "text.insert", &json!({"text":"x"}), 20).is_err(), "the page said this tab may only view");
    assert_eq!(text(&session, 0), "alpha paragraph", "nothing changed");
    assert!(seat.undo(&mut session, 30).is_err() && seat.redo(&mut session, 31).is_err(), "nor its own Undo or Redo");
    assert!(!seat.may_edit());
}

/// The owner's ruling: a password-protected document stays with one editor at a time. The seat
/// leaves the room and the session goes on unshared.
#[test]
fn a_password_protected_base_stays_single_editor() {
    let encrypted = wordcraft_engine::io::save_bytes_with("locked.docx", &base_doc(), Some("secret"), &Default::default()).unwrap();
    assert!(wordcraft_docx::is_encrypted(&encrypted));
    let (mut seat, _) = opened(Arc::default(), 10);
    awaiting_base(&mut seat, 3, Some("r1"), 20);
    let base = PageBase { revision: Some("r1".into()), at: 0, bytes: encrypted, session_data: None, stamp: None };
    let out = seat.handle(LivePageMsg::Base(base), 30);
    assert!(sends(&out).iter().any(|frame| frame["type"] == "leave"), "the room is left: {out:?}");
    assert!(!out.iter().any(|message| matches!(message, LiveEditorMsg::Reset { .. })), "and not joined again: {out:?}");
    assert!(!seat.is_active(), "the session is the person's own");
    assert!(seat.take_shown().contains(&ShownNotice::Encrypted), "with a clear message");
    assert!(notices(&out).iter().any(|notice| notice["kind"] == "encrypted"), "and the page is told why, to open it on its own: {out:?}");
    assert!(out.iter().any(|message| matches!(message, LiveEditorMsg::State { phase: "idle", .. })), "the page hears the seat stopped");
}

/// A picture is up to 32 MiB: it waits beside a full frame budget, and its bytes are kept only
/// when they match its hash (F12).
#[test]
fn a_32_mib_picture_passes_the_queue_and_is_checked() {
    let picture = vec![7u8; MAX_MEDIA_BYTES];
    let sha: String = Sha256::digest(&picture).iter().map(|byte| format!("{byte:02x}")).collect();
    let message = json!({"type":"wordcraft:live-media","sha256":sha});
    let parsed = parse_page_msg(&message, PageBinaries { bytes: Some(picture.clone()), session_data: None }).unwrap();
    assert!(matches!(parsed, Some(LivePageMsg::Media { bytes: Some(ref b), .. }) if b.len() == MAX_MEDIA_BYTES));
    let over = parse_page_msg(&message, PageBinaries { bytes: Some(vec![0; MAX_MEDIA_BYTES + 1]), session_data: None });
    assert!(matches!(over, Err(LiveMsgError::TooLarge(_))));

    let mut queue = PageQueue::default();
    while queue.len() < MAX_QUEUED_BYTES / MAX_FRAME_BYTES {
        queue.push(LivePageMsg::Frame("x".repeat(MAX_FRAME_BYTES))).unwrap();
    }
    assert!(queue.push(parsed.unwrap()).is_ok(), "a picture is counted apart from frames");

    let (mut seat, _) = opened(Arc::default(), 10);
    join_live(&mut seat, &mut Session::new(Document::new()), 3, 10);
    seat.handle(LivePageMsg::Media { sha256: sha.clone(), bytes: Some(picture) }, 20);
    assert!(!seat.take_shown().contains(&ShownNotice::MediaFailed), "a matching picture is kept");
    seat.handle(LivePageMsg::Media { sha256: sha, bytes: Some(vec![1, 2, 3]) }, 21);
    assert!(seat.take_shown().contains(&ShownNotice::MediaFailed), "bytes that do not match their hash are refused");
}

/// A picture the person adds is uploaded beside the log, with its hash and type (F11).
#[test]
fn a_new_picture_is_uploaded_beside_the_log() {
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR-a-small-picture";
    let (mut seat, _) = opened(Arc::default(), 10);
    let mut session = Session::new(Document::new());
    join_live(&mut seat, &mut session, 3, 10);
    session.doc.media.insert("image9.png".to_owned(), Arc::new(PNG.to_vec()));
    let mut para = Paragraph::with_text("picture", CharProps::default());
    let image = InlineObject::Image {
        media: "image9.png".to_owned(),
        w: 40.0,
        h: 30.0,
        alt: "a dot".to_owned(),
        float: Default::default(),
        crop: [0.0; 4],
        fx: Default::default(),
        ole: None,
    };
    para.insert_object(0, image, &CharProps::default()).unwrap();
    session.doc.body.push(para_block(para));
    let mut out = seat.after_frame(&mut session, 100);
    out.extend(seat.handle(LivePageMsg::Tick, 100 + TYPING_SEND_MS));
    let put = out.iter().find(|message| matches!(message, LiveEditorMsg::MediaPut { .. })).expect("the picture goes up");
    let sha: String = Sha256::digest(PNG).iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(put.kind(), "wordcraft:live-media-put");
    assert_eq!(put.fields(), json!({"sha256":sha,"mime":"image/png"}));
    assert_eq!(put.binaries().first().map(|(_, bytes)| bytes.len()), Some(PNG.len()));
    let again = seat.handle(LivePageMsg::Tick, 200 + TYPING_SEND_MS);
    assert!(!again.iter().any(|message| matches!(message, LiveEditorMsg::MediaPut { .. })), "each picture goes once");
    assert!(!entries(&out).iter().any(|entry| matches!(entry, Entry::Blocks(_))), "the entry waits for the picture");

    let out = seat.handle(LivePageMsg::MediaStored { sha256: sha.clone(), ok: true }, 2_000);
    let frame = sends(&out).into_iter().find(|frame| frame["payload"].as_str().is_some_and(|p| p.contains(&sha))).expect("the entry goes");

    // Another tab is told of the entry: it asks for the picture once, and keeps what matches.
    let (mut other, _) = opened(Arc::default(), 10);
    let mut theirs = Session::new(Document::new());
    join_live(&mut other, &mut theirs, 4, 10);
    let ordered = json!({"type":"entry","entry":{
        "seq":1,"at_ms":T0,"seed":7,"kind":"change","participant":3,"client":"00000000-0000-0000-0000-000000000003",
        "local":1,"seen":0,"payload":frame["payload"],"cancelled":false}});
    let mut out = other.handle(LivePageMsg::Frame(ordered.to_string()), 3_000);
    out.extend(other.after_frame(&mut theirs, 3_001));
    let gets = |out: &[LiveEditorMsg]| out.iter().filter(|m| matches!(m, LiveEditorMsg::MediaGet { .. })).count();
    assert_eq!(gets(&out), 1, "{out:?}");
    assert_eq!(gets(&other.handle(LivePageMsg::Tick, 3_100)), 0, "asked for once");
    other.handle(LivePageMsg::Media { sha256: sha.clone(), bytes: Some(PNG.to_vec()) }, 3_200);
    other.after_frame(&mut theirs, 3_201);
    assert!(theirs.doc.media.values().any(|bytes| bytes.as_slice() == PNG), "the picture is shown");
}

#[test]
fn an_upload_the_room_did_not_keep_is_told() {
    let (mut seat, _) = opened(Arc::default(), 10);
    let mut session = Session::new(Document::new());
    join_live(&mut seat, &mut session, 3, 10);
    session
        .run("insert.picture", &json!({"data": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg=="}))
        .unwrap();
    let out = seat.after_frame(&mut session, 100);
    let Some(LiveEditorMsg::MediaPut { sha256, .. }) = out.iter().find(|m| matches!(m, LiveEditorMsg::MediaPut { .. })) else {
        panic!("the picture goes up: {out:?}")
    };
    seat.handle(LivePageMsg::MediaStored { sha256: sha256.clone(), ok: false }, 200);
    seat.after_frame(&mut session, 201);
    assert!(session.doc.media.is_empty(), "the change is taken back");
    assert!(seat.take_shown().contains(&ShownNotice::MediaNotShared));
}

#[test]
fn a_page_with_another_format_is_told_so() {
    let mut seat = LiveSeat::new(Arc::new(MemoryNotes::default()));
    let out = seat.handle(LivePageMsg::Start { document: DOCUMENT.into(), format: "gridcraft/1".into(), can_edit: true }, 1);
    assert_eq!(notices(&out), vec![json!({"kind":"incompatible"})]);
    assert!(!seat.is_active());
}

#[test]
fn carets_travel_as_presence_and_show_the_others() {
    let (mut ben, _) = opened(Arc::default(), 10);
    let mut session = Session::new(Document::new());
    join_live(&mut ben, &mut session, 3, 10);
    ben.handle(LivePageMsg::People(vec![person(2, "Ann")]), 20);
    session.sel = Selection::caret(Pos::body(2, 4));
    let out = ben.after_frame(&mut session, 200);
    let note = sends(&out).into_iter().find(|frame| frame["type"] == "presence").expect("the caret is sent");
    let note = note["payload"].as_str().unwrap().to_string();
    session.sel = Selection::caret(Pos::body(2, 5));
    let out = ben.after_frame(&mut session, 250);
    assert!(sends(&out).iter().all(|frame| frame["type"] != "presence"), "not within 100 ms");
    assert!(ben.next_wake().is_some_and(|wake| wake.as_millis() <= 100), "the app is asked to run again for it");

    // Ann's caret, as the room relays it: the same note from participant 2.
    let relayed = |payload: Json| LivePageMsg::Frame(json!({"type":"presence","participant":2,"payload":payload}).to_string());
    ben.handle(relayed(json!(note)), 300);
    let others = ben.others();
    assert_eq!(others.len(), 1, "a person with a caret and no paragraph is shown");
    assert_eq!((others[0].name.as_str(), others[0].holds.len()), ("Ann", 0));
    assert_eq!((others[0].caret.clone(), others[0].anchor.clone()), (Some(Pos::body(2, 4)), Some(Pos::body(2, 4))));

    ben.handle(relayed(Json::Null), 400);
    assert!(ben.others().is_empty(), "a cleared note takes the caret away");
    ben.handle(relayed(json!(note)), 500);
    ben.handle(LivePageMsg::Closed, 600);
    assert!(ben.others().is_empty(), "carets are not shown while the connection is down");
}

#[test]
fn a_stopped_room_hands_its_last_notices_to_the_app() {
    let (mut bob, _) = opened(Arc::default(), 10);
    let mut session = Session::new(Document::new());
    join_live(&mut bob, &mut session, 3, 10);
    session.sel = Selection::caret(Pos::body(0, 0));
    bob.submit(&mut session, "text.insert", &json!({"text":"sent "}), 20).unwrap();
    // Typed within the same half second, so it waits to be sent.
    bob.submit(&mut session, "text.insert", &json!({"text":"unsent "}), 21).unwrap();
    bob.handle(LivePageMsg::Closed, 30);
    bob.handle(LivePageMsg::Stop, 40);
    assert!(!bob.is_active());

    let mut app = WordApp::new(Session::new(Document::new()), Services::default());
    link_app(&mut bob, &mut app, || unreachable!("a stopped room gives no link"));
    let unsent = |notice: &ShownNotice| matches!(notice, ShownNotice::NotKept { text } if text.contains("unsent "));
    assert!(app.live.is_none());
    assert!(app.waiting_live_notices().iter().any(unsent), "the app has the lost text: {}", app.waiting_live_notices().len());
}

#[test]
fn an_empty_base_the_log_was_not_made_on_ends_live_editing_without_a_checkpoint() {
    let typing = anns_typing(10);
    let (mut bob, _) = opened(Arc::default(), 10);
    awaiting_base(&mut bob, 3, None, 20);
    let base = PageBase { revision: None, at: 0, bytes: Vec::new(), session_data: None, stamp: None };
    bob.handle(LivePageMsg::Base(base), 22);
    let out: Vec<_> = typing.into_iter().flat_map(|frame| bob.handle(LivePageMsg::Frame(frame), 30)).collect();
    assert!(!bob.is_active(), "live editing is left");
    assert!(sends(&out).iter().any(|frame| frame["type"] == "leave"), "{out:?}");
    assert!(entries(&out).is_empty());
    assert!(notices(&out).iter().any(|notice| notice["kind"] == "cannot_open"), "the page is told: {out:?}");
    assert!(bob.take_shown().contains(&ShownNotice::WrongBase), "and the person");

    let verify =
        json!({"type":"checkpoint_ticket","ticket":"00000000-0000-0000-0000-0000000000a2","purpose":"verify","at":1,"base":null,"major":null});
    let out = bob.handle(LivePageMsg::Frame(verify.to_string()), 40);
    assert!(!out.iter().any(|message| matches!(message, LiveEditorMsg::Checkpoint { .. } | LiveEditorMsg::Hash { .. })), "{out:?}");
}
