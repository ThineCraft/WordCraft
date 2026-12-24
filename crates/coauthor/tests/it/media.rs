//! Pictures in a live room (D481): keyed by their SHA-256, uploaded before the entry that shows
//! them goes, fetched by the others, and carried into checkpoints.

use std::sync::Arc;

use collab_live::client::Event;
use protocol::live::LiveClientMsg;
use serde_json::json;
use sha2::{Digest, Sha256};
use wordcraft_coauthor::{Entry, IDLE_RELEASE_MS, LiveNotice, MAX_MEDIA_BYTES, TicketAnswer, WordCheckpoint, WordLiveError, media_key};
use wordcraft_doc::edit::block_refs;
use wordcraft_doc::{Block, CharProps, Document, InlineObject, Paragraph, para_block};

use crate::support::{DeterministicServer, Ed, T0, agree, base, body, entries, para, room, room_on, settle, text_of, uploaded};

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR-a-pasted-picture";

fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn picture_para(text: &str, media: &str) -> Arc<Block> {
    let mut p = Paragraph::with_text(text, CharProps::default());
    let picture = InlineObject::Image {
        media: media.to_owned(),
        w: 40.0,
        h: 30.0,
        alt: "a dot".to_owned(),
        float: Default::default(),
        crop: [0.0; 4],
        fx: Default::default(),
        ole: None,
    };
    p.insert_object(0, picture, &CharProps::default()).expect("the start of a paragraph");
    para_block(p)
}

/// The picture keys of body block `block`.
fn keys(doc: &Document, block: usize) -> Vec<String> {
    doc.body.get(block).map(|b| block_refs(b).media).unwrap_or_default()
}

/// Pastes a picture into body paragraph `block` of editor `ed`, as a paste does: its bytes under
/// a document key and an object in the text. Returns the frames sent.
fn paste(ed: &mut Ed, block: usize, text: &str, key: &str, bytes: &[u8], now: u64) -> Vec<String> {
    ed.s.doc.media.insert(key.to_owned(), Arc::new(bytes.to_vec()));
    ed.s.doc.body[block] = picture_para(text, key);
    ed.co.sync_outside(&mut ed.s, now).expect("the paste is taken").send
}

fn content_entries(frames: &[String]) -> usize {
    entries(frames).iter().filter(|e| matches!(e, Entry::Blocks(_))).count()
}

/// A paste by Ana, uploaded and shared with the whole room.
fn pasted_room() -> (DeterministicServer, Vec<Ed>, String) {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    let mut frames = paste(&mut eds[0], 1, "beta paragraph", "image9.png", PNG, 1_000);
    frames.extend(uploaded(&mut eds[0], 1_100));
    server.share(&mut eds, 0, &frames, T0, 1_200);
    (server, eds, media_key(&sha(PNG), "image/png"))
}

#[test]
fn pasted_picture_is_keyed_by_its_sha256() {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    let mut frames = paste(&mut eds[0], 1, "beta paragraph", "image9.png", PNG, 1_000);
    let key = media_key(&sha(PNG), "image/png");
    assert_eq!(key, format!("sha256-{}.png", sha(PNG)));
    // The paste shows at once, under its new key, with its bytes.
    assert_eq!(keys(&eds[0].s.doc, 1), std::slice::from_ref(&key));
    assert_eq!(eds[0].s.doc.media.get(&key).map(|b| b.as_slice()), Some(PNG));
    let uploads = eds[0].co.pending_uploads();
    assert_eq!(uploads.len(), 1);
    assert_eq!((uploads[0].0.as_str(), uploads[0].1.as_str(), uploads[0].2.as_slice()), (sha(PNG).as_str(), "image/png", PNG));
    frames.extend(eds[0].co.media_stored(&sha(PNG), true, 1_100).expect("stored").send);
    let sent = entries(&frames);
    let Some(Entry::Blocks(entry)) = sent.iter().find(|e| matches!(e, Entry::Blocks(_))) else { panic!("the paste goes") };
    assert_eq!(entry.media.iter().map(|m| (m.key(), m.size)).collect::<Vec<_>>(), [(key.clone(), PNG.len() as u64)]);
    server.share(&mut eds, 0, &frames, T0, 1_200);
    settle(&mut server, &mut eds, T0 + 100, 2_000);
    assert_eq!(keys(eds[1].co.shared(), 1), [key]);
}

#[test]
fn entry_waits_until_the_picture_is_stored() {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    let mut frames = paste(&mut eds[0], 1, "beta paragraph", "image9.png", PNG, 1_000);
    // Later changes show at once and wait behind the paste.
    frames.extend(eds[0].type_at(body(1, 0), "typed ", 1_100));
    eds[0].caret(body(2, 0));
    frames.extend(eds[0].submit("text.insert", json!({"text": "later "}), 1_200).expect("typing"));
    frames.extend(eds[0].tick(2_000));
    assert_eq!(content_entries(&frames), 0, "nothing that shows the picture goes before it is stored");
    assert!(eds[0].text(1).contains("typed "), "{}", eds[0].text(1));
    assert!(eds[0].text(2).starts_with("later "));
    // The paragraph is held meanwhile.
    server.share(&mut eds, 0, &frames, T0, 2_000);
    eds[1].caret(body(1, 0));
    assert!(matches!(eds[1].submit("text.insert", json!({"text": "x"}), 2_100), Err(WordLiveError::Refused(LiveNotice::HeldBy { .. }))));
    let stored = uploaded(&mut eds[0], 2_200);
    let first = entries(&stored).into_iter().find(|e| matches!(e, Entry::Blocks(_)));
    let Some(Entry::Blocks(first)) = first else { panic!("the paste goes") };
    assert_eq!(first.media.len(), 1, "the paste goes first");
    server.share(&mut eds, 0, &stored, T0 + 100, 2_300);
    settle(&mut server, &mut eds, T0 + 1_000, 3_000);
    assert_eq!(eds[0].co.waiting(), 0);
    assert_eq!(eds[0].co.state().doc, eds[1].co.state().doc);
    assert!(eds[1].text(1).contains("typed "));
    assert!(eds[1].text(2).starts_with("later "));
}

#[test]
fn failed_upload_takes_back_the_change_with_a_notice() {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    let mut frames = paste(&mut eds[0], 1, "beta paragraph", "image9.png", PNG, 1_000);
    frames.extend(eds[0].type_at(body(1, 0), "typed ", 1_100));
    eds[0].co.pending_uploads();
    eds[0].notices();
    frames.extend(eds[0].co.media_stored(&sha(PNG), false, 1_200).expect("answered").send);
    {
        let e = &mut eds[0];
        e.co.show(&mut e.s)
    };
    assert_eq!(eds[0].text(1), "beta paragraph");
    assert!(keys(&eds[0].s.doc, 1).is_empty());
    let notices = eds[0].notices();
    assert!(notices.contains(&LiveNotice::MediaNotShared), "{notices:?}");
    assert!(notices.iter().any(|n| matches!(n, LiveNotice::NotKept { text } if text.contains("typed "))), "{notices:?}");
    assert!(eds[0].co.undo_labels().is_empty(), "what was taken back cannot be undone");
    frames.extend(eds[0].tick(5_000));
    assert_eq!(content_entries(&frames), 0);
    server.share(&mut eds, 0, &frames, T0, 5_000);
    settle(&mut server, &mut eds, T0 + 1_000, 6_000);
    agree(&eds);
}

#[test]
fn other_editor_shows_a_placeholder_then_the_picture() {
    let (_server, mut eds, key) = pasted_room();
    assert_eq!(keys(&eds[1].s.doc, 1), std::slice::from_ref(&key), "the object is there, with its size");
    assert!(!eds[1].s.doc.media.contains_key(&key), "no bytes yet: a grey box is drawn");
    assert_eq!(eds[1].co.wanted_media(), [sha(PNG)]);
    assert!(eds[1].co.wanted_media().is_empty(), "asked for once");
    eds[1].co.media_arrived(&sha(PNG), PNG.to_vec());
    {
        let e = &mut eds[1];
        e.co.show(&mut e.s)
    };
    assert_eq!(eds[1].s.doc.media.get(&key).map(|b| b.as_slice()), Some(PNG));
    assert!(eds[1].co.wanted_media().is_empty());
}

#[test]
fn bytes_with_the_wrong_hash_are_dropped() {
    let (_server, mut eds, key) = pasted_room();
    eds[1].co.wanted_media();
    eds[1].notices();
    eds[1].co.media_arrived(&sha(PNG), b"\x89PNG something else".to_vec());
    {
        let e = &mut eds[1];
        e.co.show(&mut e.s)
    };
    assert!(!eds[1].s.doc.media.contains_key(&key));
    assert_eq!(eds[1].notices(), [LiveNotice::MediaFailed { sha256: sha(PNG) }]);
}

fn ticket(ed: &mut Ed, at: u64) -> Event {
    let frame = json!({"type": "checkpoint_ticket", "ticket": "00000000-0000-0000-0000-000000000007", "purpose": "write", "at": at, "base": "r1", "major": null});
    ed.co.receive(&frame.to_string(), 3_000).expect("a ticket").events.remove(0)
}

fn written(ed: &mut Ed, at: u64) -> WordCheckpoint {
    let event = ticket(ed, at);
    match ed.co.answer_ticket(&event) {
        Some(TicketAnswer::Write { checkpoint, .. }) => checkpoint,
        other => panic!("a write answer, not {other:?}"),
    }
}

#[test]
fn checkpoint_ticket_with_a_missing_picture_fails_and_asks_for_it() {
    let (server, mut eds, _) = pasted_room();
    assert_eq!(eds[1].co.wanted_media(), [sha(PNG)], "asked on receiving the entry");
    let event = ticket(&mut eds[1], server.head().0);
    let Some(TicketAnswer::Failed { send: Some(send) }) = eds[1].co.answer_ticket(&event) else { panic!("a failure") };
    assert!(matches!(serde_json::from_str::<LiveClientMsg>(&send), Ok(LiveClientMsg::CheckpointFailed { .. })));
    assert_eq!(eds[1].co.wanted_media(), [sha(PNG)], "asked for again");
}

/// A checkpoint carries the pasted picture's bytes: identical from the person who pasted it, the
/// one who fetched it and the one who joined from it, and the file reads it under the same key.
#[test]
fn checkpoints_with_a_pasted_picture_are_identical() {
    let (mut server, mut eds, key) = pasted_room();
    eds[1].co.media_arrived(&sha(PNG), PNG.to_vec());
    let at = server.head().0;
    let (a, b) = (written(&mut eds[0], at), written(&mut eds[1], at));
    assert_eq!(a.bytes, b.bytes);
    assert_eq!(a.session_data, b.session_data);
    assert_eq!(a.entered, b.entered);
    let read = wordcraft_docx::read(&a.bytes).expect("the checkpoint opens");
    assert_eq!(read.media.get(&key).map(|bytes| bytes.as_slice()), Some(PNG), "keys {:?}", read.media.keys().collect::<Vec<_>>());
    assert_eq!(content_type_of(&a.bytes, &key).as_deref(), Some("image/png"));
    let mut joiner = Ed::from_checkpoint(&a, "Cy");
    server.join_at(&mut joiner, at, 4_000);
    let c = written(&mut joiner, at);
    assert_eq!(a.bytes, c.bytes);
    assert_eq!(a.session_data, c.session_data);
}

/// A base picture cut before a checkpoint and brought back: someone who joined from the
/// checkpoint does not have it, so it travels by its hash and is fetched.
#[test]
fn a_cut_base_picture_brought_back_reaches_a_joiner() {
    let mut doc = base();
    doc.media.insert("image1.png".to_owned(), Arc::new(PNG.to_vec()));
    doc.body[4] = picture_para("epsilon paragraph", "image1.png");
    let (mut server, mut eds) = room_on(&doc, &["Ana", "Ben"]);
    eds[0].s.doc.body[4] = para("epsilon paragraph");
    let cut = {
        let e = &mut eds[0];
        e.co.sync_outside(&mut e.s, 1_000)
    }
    .expect("the cut")
    .send;
    server.share(&mut eds, 0, &cut, T0, 1_000);
    settle(&mut server, &mut eds, T0 + 100, 1_000 + IDLE_RELEASE_MS);
    let at = server.head().0;
    let checkpoint = written(&mut eds[0], at);
    let mut joiner = Ed::from_checkpoint(&checkpoint, "Cy");
    server.join_at(&mut joiner, at, 20_000);
    eds.push(joiner);

    let step = {
        let e = &mut eds[0];
        e.co.undo(&mut e.s, 21_000)
    }
    .expect("the undo");
    let mut frames = step.send;
    frames.extend(uploaded(&mut eds[0], 21_100));
    server.share(&mut eds, 0, &frames, T0 + 20_000, 21_200);
    let key = media_key(&sha(PNG), "image/png");
    assert_eq!(keys(eds[2].co.shared(), 4), [key]);
    assert_eq!(eds[2].co.wanted_media(), [sha(PNG)]);
    let at = server.head().0;
    let event = ticket(&mut eds[2], at);
    assert!(matches!(eds[2].co.answer_ticket(&event), Some(TicketAnswer::Failed { .. })));
    eds[2].co.media_arrived(&sha(PNG), PNG.to_vec());
    let (veteran, joiner) = (written(&mut eds[0], at), written(&mut eds[2], at));
    assert_eq!(veteran.bytes, joiner.bytes);
    assert_eq!(veteran.entered, joiner.entered);
}

#[test]
fn picture_over_32_mib_is_refused_before_upload() {
    let (_server, mut eds) = room(&["Ana"]);
    let mut huge = vec![0u8; MAX_MEDIA_BYTES as usize + 1];
    huge[..PNG.len()].copy_from_slice(PNG);
    eds[0].s.doc.media.insert("image9.png".to_owned(), Arc::new(huge));
    eds[0].s.doc.body[1] = picture_para("beta paragraph", "image9.png");
    let refused = {
        let e = &mut eds[0];
        e.co.sync_outside(&mut e.s, 1_000)
    };
    assert!(matches!(refused, Err(WordLiveError::Refused(LiveNotice::PictureTooLarge))), "{:?}", refused.map(|s| s.send.len()));
    assert!(keys(&eds[0].s.doc, 1).is_empty(), "the change is taken back");
    assert!(eds[0].co.pending_uploads().is_empty());
}

#[test]
fn same_picture_twice_is_uploaded_once() {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    let mut frames = paste(&mut eds[0], 1, "beta paragraph", "image8.png", PNG, 1_000);
    frames.extend(paste(&mut eds[0], 2, "gamma paragraph", "image9.png", PNG, 1_100));
    assert_eq!(eds[0].co.pending_uploads().len(), 1);
    frames.extend(eds[0].co.media_stored(&sha(PNG), true, 1_200).expect("stored").send);
    assert_eq!(content_entries(&frames), 2);
    server.share(&mut eds, 0, &frames, T0, 1_300);
    let _ = paste(&mut eds[0], 3, "delta paragraph", "image10.png", PNG, 1_400);
    assert!(eds[0].co.pending_uploads().is_empty(), "the room has it");
}

#[test]
fn a_new_connection_asks_for_the_upload_again() {
    let (mut server, mut eds) = room(&["Ana"]);
    let _ = paste(&mut eds[0], 1, "beta paragraph", "image9.png", PNG, 1_000);
    assert_eq!(eds[0].co.pending_uploads().len(), 1);
    eds[0].co.disconnected(2_000);
    server.rejoin(&mut eds[0], 3_000);
    assert_eq!(eds[0].co.pending_uploads().len(), 1, "the answer may have been lost");
    assert_eq!(keys(&eds[0].s.doc, 1).len(), 1);
}

#[test]
fn leaving_before_the_upload_finishes_offers_the_text() {
    let (_server, mut eds) = room(&["Ana"]);
    let _ = paste(&mut eds[0], 1, "beta paragraph", "image9.png", PNG, 1_000);
    eds[0].notices();
    let frames = eds[0].co.leave(2_000);
    assert_eq!(content_entries(&frames), 0);
    assert!(eds[0].notices().iter().any(|n| matches!(n, LiveNotice::NotKept { text } if text.contains("beta paragraph"))));
}

#[test]
fn rewind_keeps_fetched_pictures() {
    let (mut server, mut eds, key) = pasted_room();
    eds[1].co.media_arrived(&sha(PNG), PNG.to_vec());
    {
        let e = &mut eds[1];
        e.co.show(&mut e.s)
    };
    settle(&mut server, &mut eds, T0 + 100, 1_200 + IDLE_RELEASE_MS);
    // Ben's typing waits while Ana's arrives first: Ben's editor goes back and runs it again.
    let ben = eds[1].type_at(body(2, 0), "Ben ", 20_000);
    let ana = eds[0].type_at(body(3, 0), "Ana ", 20_000);
    server.share(&mut eds, 0, &ana, T0 + 20_000, 20_100);
    assert_eq!(eds[1].s.doc.media.get(&key).map(|b| b.as_slice()), Some(PNG));
    server.share(&mut eds, 1, &ben, T0 + 20_200, 20_300);
    assert_eq!(eds[1].s.doc.media.get(&key).map(|b| b.as_slice()), Some(PNG));
    assert!(eds[1].co.wanted_media().is_empty(), "not fetched again");
    assert_eq!(text_of(&eds[1].s.doc, 2), "Ben gamma paragraph");
}

/// The text of every "not kept" notice, joined.
fn not_kept(notices: &[LiveNotice]) -> String {
    notices.iter().filter_map(|n| if let LiveNotice::NotKept { text } = n { Some(text.as_str()) } else { None }).collect::<Vec<_>>().join("\n")
}

fn refuse_upload(ed: &mut Ed, now: u64) {
    ed.co.pending_uploads();
    ed.notices();
    let _ = ed.co.media_stored(&sha(PNG), false, now).expect("answered");
}

/// The command takes the typed sentence out of the draft into an entry that shows the picture,
/// so taking that entry back must offer the sentence.
#[test]
fn a_failed_upload_offers_the_text_a_command_took_from_the_draft() {
    let (_server, mut eds) = room(&["Ana"]);
    let _ = paste(&mut eds[0], 1, "beta paragraph", "image9.png", PNG, 1_000);
    let _ = eds[0].type_at(body(1, 0), "typed sentence ", 1_100);
    eds[0].submit("text.newParagraph", json!({}), 1_200).expect("Enter");
    refuse_upload(&mut eds[0], 1_300);
    let offered = not_kept(&eds[0].notices());
    assert!(offered.contains("typed sentence"), "{offered}");
}

#[test]
fn a_failed_upload_offers_the_text_pasted_with_the_picture() {
    let (_server, mut eds) = room(&["Ana"]);
    eds[0].s.doc.body.insert(2, para("second pasted line"));
    let _ = paste(&mut eds[0], 1, "first pasted line", "image9.png", PNG, 1_000);
    refuse_upload(&mut eds[0], 1_300);
    let offered = not_kept(&eds[0].notices());
    assert!(offered.contains("first pasted line") && offered.contains("second pasted line"), "{offered}");
}

/// An entry the editor cannot take when its turn comes: it and those behind it are given back
/// as text, and Undo forgets them.
#[test]
fn a_waiting_entry_that_cannot_be_sent_offers_its_text() {
    let (_server, mut eds) = room(&["Ana"]);
    ed_paste_unsendable(&mut eds[0]);
    eds[0].caret(body(2, 0));
    eds[0].submit("text.insert", json!({"text": "later words "}), 1_100).expect("typing");
    let _ = eds[0].tick(3_000);
    eds[0].notices();
    let frames = uploaded(&mut eds[0], 4_000);
    assert_eq!(content_entries(&frames), 0);
    let notices = eds[0].notices();
    let offered = not_kept(&notices);
    assert!(offered.contains("beta paragraph"), "the failed entry itself: {offered}");
    assert!(!notices.contains(&LiveNotice::TooLarge), "it was not the size: {notices:?}");
    assert!(eds[0].co.undo_labels().is_empty(), "{:?}", eds[0].co.undo_labels());
    assert_eq!(content_entries(&eds[0].tick(5_000)), 0, "nothing still waits to go");
}

/// A picture of no finite width: the entry is built, but its payload cannot be read back.
fn ed_paste_unsendable(ed: &mut Ed) {
    ed.s.doc.media.insert("image9.png".to_owned(), Arc::new(PNG.to_vec()));
    let mut block = (*picture_para("beta paragraph", "image9.png")).clone();
    if let Block::Para(p) = &mut block
        && let Some(InlineObject::Image { w, .. }) = p.objects.first_mut()
    {
        *w = f32::INFINITY;
    }
    ed.s.doc.body[1] = Arc::new(block);
    let _ = ed.co.sync_outside(&mut ed.s, 1_000).expect("the paste is taken");
}

#[test]
fn leaving_with_a_waiting_paste_forgets_it_for_undo() {
    let (_server, mut eds) = room(&["Ana"]);
    let _ = paste(&mut eds[0], 1, "beta paragraph", "image9.png", PNG, 1_000);
    assert!(!eds[0].co.undo_labels().is_empty());
    let _ = eds[0].co.leave(2_000);
    assert!(eds[0].co.undo_labels().is_empty(), "{:?}", eds[0].co.undo_labels());
}

/// A picture of a type nothing knows is written as `.bin`, and the checkpoint still opens with it.
#[test]
fn a_checkpoint_with_a_picture_of_unknown_type_opens() {
    const UNKNOWN: &[u8] = b"no picture format starts like this";
    let (mut server, mut eds) = room(&["Ana"]);
    let mut frames = paste(&mut eds[0], 1, "beta paragraph", "image9.dat", UNKNOWN, 1_000);
    frames.extend(uploaded(&mut eds[0], 1_100));
    server.share(&mut eds, 0, &frames, T0, 1_200);
    let checkpoint = written(&mut eds[0], server.head().0);
    let read = wordcraft_docx::read(&checkpoint.bytes).expect("the checkpoint opens");
    let shown = keys(&read, 1);
    assert_eq!(shown.len(), 1);
    assert!(shown[0].ends_with(".bin"), "{shown:?}");
    assert_eq!(read.media.get(&shown[0]).map(|b| b.as_slice()), Some(UNKNOWN));
}

/// Every type the room keeps reads back from a checkpoint under the key it went in by, so those
/// who join from it name the picture as the others do.
#[test]
fn a_checkpoint_keeps_the_key_of_every_picture_type() {
    const PICTURES: [(&[u8], &str); 9] = [
        (PNG, "image/png"),
        (b"\xff\xd8\xff\xe0 jpeg", "image/jpeg"),
        (b"GIF89a gif", "image/gif"),
        (b"BM bmp", "image/bmp"),
        (b"II*\0 tiff", "image/tiff"),
        (b"RIFF\x04\0\0\0WEBP webp", "image/webp"),
        (b"\x01\0\0\0 emf", "image/x-emf"),
        (b"\xd7\xcd\xc6\x9a wmf", "image/x-wmf"),
        (b"<svg xmlns='http://www.w3.org/2000/svg'/>", "image/svg+xml"),
    ];
    for (bytes, mime) in PICTURES {
        let (mut server, mut eds) = room(&["Ana"]);
        let mut frames = paste(&mut eds[0], 1, "beta paragraph", "image9.dat", bytes, 1_000);
        frames.extend(uploaded(&mut eds[0], 1_100));
        server.share(&mut eds, 0, &frames, T0, 1_200);
        let checkpoint = written(&mut eds[0], server.head().0);
        let read = wordcraft_docx::read(&checkpoint.bytes).expect("the checkpoint opens");
        let key = media_key(&sha(bytes), mime);
        assert_eq!(keys(&read, 1), std::slice::from_ref(&key), "{mime}");
        assert_eq!(content_type_of(&checkpoint.bytes, &key).as_deref(), Some(mime), "{mime}");
    }
}
/// The type `[Content_Types].xml` gives the part for the picture `key`.
fn content_type_of(file: &[u8], key: &str) -> Option<String> {
    let limits = craft_zip::Limits { max_entries: 1_000, max_total_bytes: 16 << 20 };
    let mut zip = craft_zip::Archive::open(file, limits).ok()?;
    let part = zip.names().find(|name| name.ends_with(key))?.into_owned();
    let types = String::from_utf8(zip.read("[Content_Types].xml", 1 << 20).ok()??).ok()?;
    let attribute = |element: &str, name: &str| element.split_once(&format!("{name}=\""))?.1.split('"').next().map(str::to_owned);
    let extension = part.rsplit_once('.')?.1;
    let element = types.split('<').find(|e| {
        attribute(e, "PartName").is_some_and(|p| p.trim_start_matches('/') == part)
            || attribute(e, "Extension").is_some_and(|x| x.eq_ignore_ascii_case(extension))
    })?;
    attribute(element, "ContentType")
}

/// Entries waiting behind a picture are offered back when they cannot be sent: also their text
/// in a table, and in a part they made.
#[test]
fn an_unsent_table_and_footnote_are_offered_back() {
    let (_server, mut eds) = room(&["Ana"]);
    let _ = paste(&mut eds[0], 1, "beta paragraph", "image9.png", PNG, 1_000);
    let mut table = wordcraft_doc::Table::new(1, 1, 300.0);
    table.rows[0].cells[0].blocks = vec![para("words in a cell")];
    eds[0].s.doc.body.insert(3, Arc::new(Block::Table(table)));
    let e = &mut eds[0];
    e.co.sync_outside(&mut e.s, 1_100).expect("the table waits behind the picture");
    eds[0].caret(body(0, 0));
    eds[0].submit("references.footnote", json!({"text": "words in a note"}), 1_200).expect("the footnote waits too");
    eds[0].notices();
    let _ = eds[0].co.leave(2_000);
    let offered = not_kept(&eds[0].notices());
    assert!(offered.contains("words in a cell"), "{offered}");
    assert!(offered.contains("words in a note"), "{offered}");
}
