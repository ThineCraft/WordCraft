//! Checkpoints: every editor writes the same bytes from the same log position (D483), and the
//! fingerprint editors compare (D481) says the same of the same document.
//!
//! The digest fixture pins the exact bytes, so a change to the writer (a craft-libs pin move,
//! say) changes it. Regenerate it natively, then run the wasm test against it:
//! `cargo test -p wordcraft-coauthor --test it write_checkpoint_digests -- --ignored`

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use collab_core::ids::Seq;
use collab_live::client::Event;
use protocol::live::LiveClientMsg;
use serde_json::json;
use sha2::{Digest, Sha256};
use wordcraft_coauthor::{
    CheckpointFailure, Entry, IDLE_RELEASE_MS, LiveNotice, MediaHashes, SaveStamp, SharedState, TicketAnswer, WordCheckpoint, checkpoint_bytes,
    fingerprint, media_key, save_stamp,
};
use wordcraft_doc::{Block, CharProps, Comment, Document, InlineObject, Paragraph, Part, PartKind, Revision, RevisionKind, para_block};

use crate::support::{DeterministicServer, Ed, T0, agree, base, body, entries, para, room_on, settle, text_of, uploaded};
use wordcraft_engine::{Selection, Session};

/// A PNG's signature and a few more bytes: enough to be carried as a picture.
const PICTURE: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR-a-small-picture";

fn picture_object(media: &str) -> InlineObject {
    InlineObject::Image {
        media: media.to_owned(),
        w: 40.0,
        h: 30.0,
        alt: "a dot".to_owned(),
        float: Default::default(),
        crop: [0.0; 4],
        fx: Default::default(),
        ole: None,
    }
}

fn picture_para(text: &str, media: &str) -> Arc<Block> {
    let mut p = Paragraph::with_text(text, CharProps::default());
    p.insert_object(0, picture_object(media), &CharProps::default()).expect("the start of a paragraph");
    para_block(p)
}

/// [`base`] with a picture in its fifth paragraph.
fn base_with_picture() -> Document {
    let mut d = base();
    d.media.insert("image1.png".to_owned(), Arc::new(PICTURE.to_vec()));
    d.body[4] = picture_para("epsilon paragraph", "image1.png");
    d
}

/// Runs `command` for editor `who` with the caret at `at` and shares it.
fn run(server: &mut DeterministicServer, eds: &mut [Ed], who: usize, at: wordcraft_doc::Pos, command: &str, params: serde_json::Value, step: u64) {
    eds[who].caret(at);
    let frames = eds[who].submit(command, params, step).unwrap_or_else(|e| panic!("{command}: {e}"));
    server.share(eds, who, &frames, T0 + step as i64, step);
    settle(server, eds, T0 + step as i64 + 1, step);
    // Everyone lets go of what they were editing, so the next person may.
    settle(server, eds, T0 + step as i64 + 500, step + IDLE_RELEASE_MS);
    agree(eds);
}

/// A room that has typed, commented, footnoted, tracked, listed, headed and accepted.
fn busy_room(names: &[&str]) -> (DeterministicServer, Vec<Ed>) {
    let (mut server, mut eds) = room_on(&base_with_picture(), names);
    let last = eds.len() - 1;
    run(&mut server, &mut eds, 0, body(0, 0), "text.insert", json!({"text": "Typed. "}), 1_000);
    // A note before any comment: the file numbers comments first.
    run(&mut server, &mut eds, 0, body(4, 3), "references.footnote", json!({"text": "first"}), 10_000);
    run(&mut server, &mut eds, last, body(1, 0), "review.newComment", json!({"text": "why?"}), 20_000);
    run(&mut server, &mut eds, 0, body(1, 3), "review.newComment", json!({"text": "because"}), 30_000);
    run(&mut server, &mut eds, 0, body(2, 0), "references.footnote", json!({"text": "a note"}), 40_000);
    run(&mut server, &mut eds, last, body(3, 0), "insert.header", json!({"text": "Head"}), 50_000);
    run(&mut server, &mut eds, 0, body(3, 0), "para.bullets", json!({}), 60_000);
    run(&mut server, &mut eds, last, body(0, 0), "review.trackChanges", json!({}), 70_000);
    run(&mut server, &mut eds, last, body(6, 0), "text.insert", json!({"text": "tracked "}), 80_000);
    run(&mut server, &mut eds, 0, body(3, 0), "text.insert", json!({"text": "more "}), 100_000);
    run(&mut server, &mut eds, 0, body(3, 0), "review.accept", json!({}), 120_000);
    (server, eds)
}

fn checkpoints(eds: &[Ed], at: Seq) -> Vec<WordCheckpoint> {
    eds.iter().map(|ed| ed.co.checkpoint(at).expect("a live editor writes a checkpoint")).collect()
}

fn assert_same(a: &WordCheckpoint, b: &WordCheckpoint) {
    assert_eq!(a.sha256, b.sha256, "the files differ");
    assert_eq!(a.bytes, b.bytes);
    assert_eq!(a.session_data, b.session_data, "the session data differs");
    assert_eq!(a.entered, b.entered, "the fingerprints differ");
}

fn read(bytes: &[u8]) -> Document {
    wordcraft_docx::read(bytes).expect("a checkpoint opens")
}

fn print_of(doc: &Document) -> [u8; 32] {
    fingerprint(doc, &MediaHashes::default())
}

#[test]
fn two_editors_write_identical_checkpoint_bytes() {
    let (server, mut eds) = busy_room(&["Ana", "Ben"]);
    // The viewer's zoom is not the document's.
    eds[1].s.view.zoom = 2.0;
    let cps = checkpoints(&eds, server.head());
    assert_same(&cps[0], &cps[1]);
    let written = read(&cps[0].bytes);
    assert!(written.comments.len() == 2 && !written.revisions.is_empty() && !written.media.is_empty());
    assert_eq!(cps[0].sha256, <[u8; 32]>::from(Sha256::digest(&cps[0].bytes)));
}

#[test]
fn checkpoint_stamps_come_from_the_log() {
    let (mut server, mut eds) = room_on(&base(), &["Ana", "Ben"]);
    eds[0].s.view.zoom = 0.5;
    eds[1].s.view.zoom = 2.0;
    run(&mut server, &mut eds, 0, body(0, 0), "text.insert", json!({"text": "Ana "}), 1_000);
    run(&mut server, &mut eds, 1, body(2, 0), "text.insert", json!({"text": "Ben "}), 20_000);
    let at = server.head();
    let cps = checkpoints(&eds, at);
    assert_same(&cps[0], &cps[1]);
    let core = read(&cps[0].bytes).core;
    let stamp = save_stamp(eds[0].co.state(), at);
    assert_eq!(core.modified, stamp.modified);
    assert_eq!(
        core.modified,
        chrono::DateTime::from_timestamp_millis(eds[0].co.state().modified_stamp_ms).expect("a time").format("%Y-%m-%dT%H:%M:%SZ").to_string()
    );
    assert!(core.modified.starts_with("20"), "not from the log: {}", core.modified);
    assert_eq!(core.last_modified_by, "Ben");
    assert_eq!(u64::from(core.revision), at.0);
    assert_eq!(core.created, "", "nothing is invented");
    assert_eq!(read(&cps[0].bytes).settings.zoom, eds[0].co.shared().settings.zoom);
}

/// The log's clock moves with every entry; the date saved in the file only with content.
#[test]
fn keeps_releases_and_ticks_leave_the_modified_date_alone() {
    let (mut server, mut eds) = room_on(&base(), &["Ana", "Ben"]);
    let typed = eds[0].type_at(body(1, 0), "Ana ", 100);
    server.share(&mut eds, 0, &typed, T0, 110);
    // She types on, so the keep falls due before she is idle.
    let mut more = eds[0].type_on("on ", 5_000);
    more.extend(eds[0].tick(5_500));
    server.share(&mut eds, 0, &more, T0 + 5_000, 5_510);
    let modified = |ed: &Ed, at: Seq| read(&ed.co.checkpoint(at).expect("a checkpoint").bytes).core.modified;
    let first = modified(&eds[0], server.head());

    // Ana says she is still there, and much later lets go.
    let kept = eds[0].tick(10_100);
    assert_eq!(entries(&kept), vec![Entry::Keep]);
    server.share(&mut eds, 0, &kept, T0 + 3_600_000, 10_110);
    let released = eds[0].tick(5_000 + IDLE_RELEASE_MS);
    assert!(matches!(entries(&released)[..], [Entry::Release { .. }]), "{released:?}");
    server.share(&mut eds, 0, &released, T0 + 7_200_000, 15_010);
    let cps = checkpoints(&eds, server.head());
    assert_same(&cps[0], &cps[1]);
    assert_eq!(read(&cps[0].bytes).core.modified, first);

    // Someone joining from that checkpoint writes the same date.
    let mut joiner = Ed::from_checkpoint(&cps[0], "Cy");
    server.join_at(&mut joiner, server.head().0, 30_010);
    assert_eq!(modified(&joiner, server.head()), first);

    let more = eds[1].type_at(body(3, 0), "Ben ", 40_000);
    server.share(&mut eds, 1, &more, T0 + 10_800_000, 40_010);
    assert!(modified(&eds[0], server.head()) > first, "content moves it");
}

#[test]
fn a_checkpoint_with_no_stamped_entry_keeps_the_documents_own_values() {
    let mut doc = base();
    doc.core.modified = "2024-02-03T04:05:06Z".to_owned();
    doc.core.last_modified_by = "Cy".to_owned();
    let (mut server, mut eds) = room_on(&doc, &["Ana", "Ben"]);
    let first = checkpoints(&eds, server.head());
    assert_same(&first[0], &first[1]);
    let core = read(&first[0].bytes).core;
    assert_eq!((core.modified.as_str(), core.last_modified_by.as_str(), core.created.as_str()), ("2024-02-03T04:05:06Z", "Cy", ""));

    // A second checkpoint: someone who loaded the first writes what a veteran writes.
    let mut joiner = Ed::from_checkpoint(&first[0], "Dee");
    server.join_at(&mut joiner, server.head().0, 500);
    eds.push(joiner);
    run(&mut server, &mut eds, 0, body(0, 0), "text.insert", json!({"text": "x"}), 1_000);
    let second = checkpoints(&eds, server.head());
    assert_same(&second[0], &second[2]);
}

#[test]
fn joiner_from_checkpoint_writes_identical_bytes() {
    let (mut server, mut eds) = busy_room(&["Ana", "Ben"]);
    let first = eds[0].co.checkpoint(server.head()).expect("a checkpoint");
    let mut joiner = Ed::from_checkpoint(&first, "Cy");
    server.join_at(&mut joiner, server.head().0, 200_000);
    eds.push(joiner);
    agree_on_identity(&eds[0], &eds[2]);
    let at = server.head();
    assert_same(&eds[0].co.checkpoint(at).expect("veteran"), &eds[2].co.checkpoint(at).expect("joiner"));

    // Changes after the checkpoint, by veterans and by the joiner, keep them alike: the first
    // comment goes (so the writer's comment numbering is tried), a second footnote and another
    // tracked change arrive.
    let first_comment = *eds[0].co.shared().comments.keys().next().expect("a comment");
    run(&mut server, &mut eds, 0, body(1, 0), "review.deleteComment", json!({"id": first_comment}), 220_000);
    run(&mut server, &mut eds, 2, body(2, 3), "references.footnote", json!({"text": "Cy's note"}), 240_000);
    run(&mut server, &mut eds, 2, body(6, 0), "text.insert", json!({"text": "Cy "}), 260_000);
    run(&mut server, &mut eds, 1, body(4, 0), "text.insert", json!({"text": "!"}), 280_000);
    run(&mut server, &mut eds, 1, body(1, 0), "review.newComment", json!({"text": "again"}), 300_000);
    agree_on_identity(&eds[0], &eds[2]);
    let cps = checkpoints(&eds, server.head());
    assert_same(&cps[0], &cps[1]);
    assert_same(&cps[0], &cps[2]);
}

/// The ids a reload could number differently are the same for both.
fn agree_on_identity(veteran: &Ed, joiner: &Ed) {
    let (v, j) = (veteran.co.state(), joiner.co.state());
    let keys = |d: &Document| (d.parts.keys().copied().collect::<Vec<_>>(), d.comments.keys().copied().collect::<Vec<_>>());
    assert_eq!(keys(&v.doc), keys(&j.doc), "part and comment ids");
    assert_eq!(v.doc.comments.values().map(|c| c.part).collect::<Vec<_>>(), j.doc.comments.values().map(|c| c.part).collect::<Vec<_>>());
    assert_eq!(v.doc.numbering.nums.iter().map(|n| n.id).collect::<Vec<_>>(), j.doc.numbering.nums.iter().map(|n| n.id).collect::<Vec<_>>());
    assert_eq!(v.doc.revisions, j.doc.revisions, "the tracked changes, in order");
    // A picture added live is beside the log: a veteran lists it as missing from the document,
    // someone who loaded a checkpoint holds it.
    let media = |s: &SharedState| s.doc.media.keys().chain(s.missing_media.keys()).cloned().collect::<BTreeSet<_>>();
    assert_eq!(media(v), media(j), "media keys");
    assert_eq!(v.ids, j.ids, "block identities");
    assert_eq!(v.holds, j.holds);
    assert_eq!(print_of(&v.doc), print_of(&j.doc), "fingerprints");
}

#[test]
fn checkpoint_reads_back_as_the_same_content() {
    let (server, eds) = busy_room(&["Ana", "Ben"]);
    let cp = eds[0].co.checkpoint(server.head()).expect("a checkpoint");
    // As an editor loads it: the file, with what the session data puts back.
    let loaded = Ed::from_checkpoint(&cp, "Cy");
    let back = loaded.co.shared();
    let shared = eds[0].co.shared();
    assert_eq!(print_of(back), cp.entered);
    assert_eq!(cp.entered, print_of(shared));
    // The file alone shows the same text.
    let file = read(&cp.bytes);
    assert_eq!(file.body.len(), shared.body.len());
    for i in 0..shared.body.len() {
        assert_eq!(text_of(&file, i), text_of(shared, i), "paragraph {i}");
        assert_eq!(text_of(back, i), text_of(shared, i), "loaded paragraph {i}");
    }
}

#[test]
fn fingerprint_covers_media_hashes_not_bytes() {
    let hash: String = Sha256::digest(PICTURE).iter().map(|b| format!("{b:02x}")).collect();
    let key = format!("sha256-{hash}");
    let with = |key: &str, bytes: Option<&[u8]>| {
        let mut d = base();
        d.body[4] = picture_para("epsilon", key);
        if let Some(bytes) = bytes {
            d.media.insert(key.to_owned(), Arc::new(bytes.to_vec()));
        }
        d
    };
    // A picture whose bytes have not arrived yet counts as the same picture.
    assert_eq!(print_of(&with(&key, Some(PICTURE))), print_of(&with(&key, None)));
    // A different picture does not.
    let other = format!("sha256-{}", "0".repeat(64));
    assert_ne!(print_of(&with(&key, None)), print_of(&with(&other, None)));
    // A base picture's hash is that of its bytes.
    assert_ne!(print_of(&with("image1.png", Some(PICTURE))), print_of(&with("image1.png", Some(b"\x89PNG other"))));
    // A picture nothing shows does not count.
    let mut unused = with(&key, Some(PICTURE));
    unused.media.insert("image9.png".to_owned(), Arc::new(b"left over".to_vec()));
    assert_eq!(print_of(&unused), print_of(&with(&key, Some(PICTURE))));
    // Nor do the values a save writes from the log.
    let mut stamped = with(&key, None);
    stamped.core.modified = "2026-01-02T03:04:05Z".to_owned();
    stamped.core.last_modified_by = "Ana".to_owned();
    stamped.core.revision = 9;
    assert_eq!(print_of(&stamped), print_of(&with(&key, None)));
    stamped.core.title = "Another".to_owned();
    assert_ne!(print_of(&stamped), print_of(&with(&key, None)));
}

#[test]
fn a_checkpoint_waits_for_the_pictures_it_shows() {
    let mut doc = base();
    doc.body[4] = picture_para("epsilon", "image1.png");
    let stamp = SaveStamp { modified: String::new(), last_modified_by: String::new(), revision: 1 };
    assert!(checkpoint_bytes(&doc, &stamp).is_err(), "a picture without bytes would be lost");
    doc.media.insert("image1.png".to_owned(), Arc::new(PICTURE.to_vec()));
    assert!(!read(&checkpoint_bytes(&doc, &stamp).expect("complete")).media.is_empty());
}

#[test]
fn fingerprints_are_exchanged_every_64_entries_and_agree() {
    let (mut server, mut eds) = room_on(&base(), &["Ana", "Ben"]);
    let mut now = 0;
    while server.head().0 < 140 {
        now += 1_000;
        let who = usize::from(now % 2_000 == 0);
        eds[who].caret(body(who * 2, 0));
        let frames = eds[who].submit("text.insert", json!({"text": "a"}), now).expect("typing");
        server.share(&mut eds, who, &frames, T0 + now as i64, now);
        settle(&mut server, &mut eds, T0 + now as i64 + 1, now);
    }
    let reports: Vec<Vec<(u64, String)>> = eds
        .iter()
        .map(|ed| {
            ed.sent
                .iter()
                .filter_map(|frame| match serde_json::from_str::<LiveClientMsg>(frame).expect("a client frame") {
                    LiveClientMsg::Fingerprint { at, entered } => Some((at.0, entered)),
                    _ => None,
                })
                .collect()
        })
        .collect();
    assert_eq!(reports[0].iter().map(|r| r.0).collect::<Vec<_>>(), [64, 128]);
    assert_eq!(reports[0], reports[1]);
}

#[test]
fn a_ticket_is_answered_from_the_agreed_state() {
    let (mut server, mut eds) = room_on(&base(), &["Ana", "Ben"]);
    run(&mut server, &mut eds, 0, body(0, 0), "text.insert", json!({"text": "x"}), 1_000);
    let at = server.head();
    let ticket = |ed: &mut Ed, purpose: &str, at: Seq| -> Event {
        let frame = json!({"type": "checkpoint_ticket", "ticket": "00000000-0000-0000-0000-000000000007", "purpose": purpose, "at": at.0, "base": "r1", "major": null})
            .to_string();
        ed.co.receive(&frame, 2_000).expect("a ticket").events.remove(0)
    };
    // Typing the room has not put in order is not part of the agreed state.
    eds[0].caret(body(0, 1));
    eds[0].submit("text.insert", json!({"text": "y"}), 2_000).expect("typing");
    let write = ticket(&mut eds[0], "write", at);
    let Some(TicketAnswer::Write { ticket: t, at: a, base: b, checkpoint }) = eds[0].co.answer_ticket(&write) else { panic!("a write answer") };
    assert_eq!((t.as_str(), a, b.as_deref()), ("00000000-0000-0000-0000-000000000007", at, Some("r1")));
    assert_eq!(text_of(&read(&checkpoint.bytes), 0), "xalpha paragraph");
    let verify = ticket(&mut eds[1], "verify", at);
    let Some(TicketAnswer::Verify { sha256, session_sha256, .. }) = eds[1].co.answer_ticket(&verify) else { panic!("a verify answer") };
    assert_eq!(sha256, checkpoint.sha256);
    assert_eq!(session_sha256, <[u8; 32]>::from(Sha256::digest(&checkpoint.session_data)));
    let behind = ticket(&mut eds[1], "write", Seq(at.0 + 1));
    let Some(TicketAnswer::Failed { send: Some(send) }) = eds[1].co.answer_ticket(&behind) else { panic!("a failure") };
    assert!(matches!(serde_json::from_str::<LiveClientMsg>(&send), Ok(LiveClientMsg::CheckpointFailed { .. })));
    assert!(eds[1].co.answer_ticket(&Event::ChangesResumed).is_none());
}

/// A document with fixed dates and ids, so the same bytes come out wherever it is written.
fn fixed_document() -> (Document, SaveStamp) {
    let mut doc = base_with_picture();
    let note = Paragraph::with_text("a comment", CharProps::default());
    doc.parts.insert(1, Part { kind: PartKind::Comment, blocks: vec![para_block(note)], body: Default::default() });
    doc.comments.insert(
        0,
        Comment {
            author: "Ana".to_owned(),
            initials: "A".to_owned(),
            date: "2026-01-02T03:04:05Z".to_owned(),
            date_utc: Some("2026-01-02T03:04:05Z".to_owned()),
            part: 1,
            ..Default::default()
        },
    );
    doc.revisions.push(Revision::made_at(RevisionKind::Insert, "Ben", "2026-01-02T03:04:05Z", "2026-01-02T03:04:05Z"));
    doc.core.created = "2026-01-01T00:00:00Z".to_owned();
    doc.core.title = "Digest".to_owned();
    let stamp = SaveStamp { modified: "2026-01-02T03:04:06Z".to_owned(), last_modified_by: "Ben".to_owned(), revision: 3 };
    (doc, stamp)
}

fn digests() -> serde_json::Value {
    let hex = |bytes: [u8; 32]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let (doc, stamp) = fixed_document();
    let bytes = checkpoint_bytes(&doc, &stamp).expect("the fixed document saves");
    json!({ "checkpoint": hex(Sha256::digest(&bytes).into()), "fingerprint": hex(print_of(&doc)) })
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn checkpoint_digests_match_fixture() {
    let want: serde_json::Value = serde_json::from_str(include_str!("fixtures/checkpoint-digests.json")).expect("the fixture is JSON");
    assert_eq!(digests(), want);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
#[ignore = "writes the fixture"]
fn write_checkpoint_digests() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/it/fixtures/checkpoint-digests.json");
    let text = serde_json::to_string_pretty(&digests()).expect("JSON") + "\n";
    std::fs::write(path, text).expect("the fixture is written");
}

#[test]
fn the_revision_saturates() {
    let (doc, _) = fixed_document();
    let mut state = SharedState::from_base(doc).expect("a state");
    state.modified_stamp_ms = 0;
    assert_eq!(save_stamp(&state, Seq(u64::MAX)).revision, u32::MAX);
}

/// A file this writer did not make gains parts when written (a font table), which an editor
/// joining from the checkpoint must not keep.
#[test]
fn a_joiner_of_a_file_from_elsewhere_holds_what_a_veteran_holds() {
    let file = include_bytes!("../../../validate/corpus/calibration/00-control.docx");
    let mut server = DeterministicServer::new();
    let mut eds = vec![Ed::new(file, "Ana")];
    server.join(&mut eds[0], 10);
    let first = eds[0].co.checkpoint(server.head()).expect("a checkpoint");
    let mut joiner = Ed::from_checkpoint(&first, "Cy");
    server.join_at(&mut joiner, server.head().0, 20);
    eds.push(joiner);
    agree(&eds);
    run(&mut server, &mut eds, 1, body(0, 0), "text.insert", json!({"text": "q"}), 1_000);
    let cps = checkpoints(&eds, server.head());
    assert_same(&cps[0], &cps[1]);
}

/// A picture added live travels beside the log: its bytes are supplied when a checkpoint is
/// written, and someone loading the checkpoint has it under the same key.
#[test]
fn a_live_picture_is_supplied_to_the_checkpoint_and_keeps_its_key() {
    let hash: String = Sha256::digest(PICTURE).iter().map(|b| format!("{b:02x}")).collect();
    let key = media_key(&hash, "image/png");
    let (mut server, mut eds) = room_on(&base(), &["Ana", "Ben"]);
    eds[0].s.doc.media.insert(key.clone(), Arc::new(PICTURE.to_vec()));
    eds[0].s.doc.body[1] = picture_para("beta paragraph", &key);
    let ana = &mut eds[0];
    let mut step = ana.co.sync_outside(&mut ana.s, 1_000).expect("a direct edit is shared");
    step.send.extend(uploaded(ana, 1_000));
    server.share(&mut eds, 0, &step.send, T0, 1_000);
    let at = server.head();
    assert!(eds[1].co.checkpoint(at).is_err(), "the bytes have not arrived");
    for ed in &mut eds {
        ed.co.set_media_source(Box::new(BTreeMap::from([(key.clone(), Arc::new(PICTURE.to_vec()))])));
    }
    let cps = checkpoints(&eds, at);
    assert_same(&cps[0], &cps[1]);
    let joiner = Ed::from_checkpoint(&cps[0], "Cy");
    let doc = joiner.co.shared();
    assert_eq!(doc.media.get(&key).map(|b| b.as_slice()), Some(PICTURE));
    assert_eq!(print_of(doc), cps[0].entered);
    let mut joiner = joiner;
    server.join_at(&mut joiner, at.0, 2_000);
    agree_on_identity(&eds[0], &joiner);
    assert_same(&cps[0], &joiner.co.checkpoint(at).expect("the joiner writes it"));
}

/// The writer names pictures from every one it is given, so a picture nothing shows, or a key
/// that cleans to another picture's name, must not move anyone's names or keys.
#[test]
fn a_cut_picture_and_a_key_that_cleans_to_another_leave_the_room_alike() {
    const SECOND: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR-a-second-picture";
    const CUT: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR-a-cut-picture";
    let mut doc = base();
    doc.media.insert("ab.png".to_owned(), Arc::new(PICTURE.to_vec()));
    doc.media.insert("cut.png".to_owned(), Arc::new(CUT.to_vec()));
    doc.body[1] = picture_para("beta paragraph", "ab.png");
    doc.body[2] = picture_para("gamma paragraph", "cut.png");
    let (mut server, mut eds) = room_on(&doc, &["Ana", "Ben"]);
    // Ana cuts one picture and adds another whose key cleans to the name `ab.png`; added live, it
    // goes under its hash.
    let second_key = || media_key(&Sha256::digest(SECOND).iter().map(|b| format!("{b:02x}")).collect::<String>(), "image/png");
    eds[0].s.doc.body[2] = para("gamma paragraph");
    eds[0].s.doc.media.insert("a~b.png".to_owned(), Arc::new(SECOND.to_vec()));
    eds[0].s.doc.body[3] = picture_para("delta paragraph", "a~b.png");
    let ana = &mut eds[0];
    let mut step = ana.co.sync_outside(&mut ana.s, 1_000).expect("a direct edit is shared");
    step.send.extend(uploaded(ana, 1_000));
    server.share(&mut eds, 0, &step.send, T0, 1_000);
    for ed in &mut eds {
        ed.co.set_media_source(Box::new(BTreeMap::from([(second_key(), Arc::new(SECOND.to_vec()))])));
    }
    let at = server.head();
    assert!(eds[0].co.shared().media.contains_key("cut.png"), "the veteran still has the cut picture");
    let cps = checkpoints(&eds, at);
    assert_same(&cps[0], &cps[1]);
    let mut joiner = Ed::from_checkpoint(&cps[0], "Cy");
    server.join_at(&mut joiner, at.0, 2_000);
    let keys = |ed: &Ed| ed.co.shared().media.keys().cloned().collect::<Vec<_>>();
    assert_eq!(keys(&joiner), ["ab.png".to_owned(), second_key()]);
    assert_eq!(joiner.co.shared().media[&second_key()].as_slice(), SECOND);
    assert_eq!(joiner.co.shared().media["ab.png"].as_slice(), PICTURE);
    assert_eq!(joiner.co.shared().body, eds[0].co.shared().body);
    assert_same(&cps[0], &joiner.co.checkpoint(at).expect("the joiner writes it"));
}

/// Fifty comments, fifty footnotes and fifty tracked changes over three hundred long
/// paragraphs, made by one person before the room opens.
fn large_document() -> Document {
    let mut d = Document::new();
    d.body = (0..300).map(|i| para(&format!("Paragraph {i}. {}", "words that fill the line ".repeat(100)))).collect();
    let mut s = Session::new(d);
    let at = |s: &mut Session, i: usize| s.sel = Selection::caret(body(i, 12));
    for i in 0..50 {
        at(&mut s, i);
        s.run("review.newComment", &json!({"text": format!("comment {i}")})).expect("a comment");
        at(&mut s, 50 + i);
        s.run("references.footnote", &json!({"text": format!("note {i}")})).expect("a note");
    }
    at(&mut s, 0);
    s.run("review.trackChanges", &json!({})).expect("tracking on");
    for i in 0..50 {
        // Authors differ, so every change has its own record.
        s.author = format!("Author {i}");
        at(&mut s, 100 + i);
        s.run("text.insert", &json!({"text": "new "})).expect("a tracked insert");
    }
    s.run("review.trackChanges", &json!({})).expect("tracking off");
    assert_eq!((s.doc.comments.len(), s.doc.revisions.len()), (50, 50));
    s.doc
}

#[test]
fn renumbering_a_large_document_costs_maps_not_blocks() {
    let (mut server, mut eds) = room_on(&large_document(), &["Ana", "Ben"]);
    let first_comment = *eds[0].co.shared().comments.keys().next().expect("a comment");
    run(&mut server, &mut eds, 0, body(0, 0), "review.deleteComment", json!({"id": first_comment}), 1_000);
    run(&mut server, &mut eds, 1, body(100, 13), "review.accept", json!({}), 20_000);
    let at = server.head();
    let cps = checkpoints(&eds, at);
    assert_same(&cps[0], &cps[1]);
    assert!(cps[0].session_data.len() < 256 * 1024, "{} bytes of session data", cps[0].session_data.len());
    let mut joiner = Ed::from_checkpoint(&cps[0], "Cy");
    server.join_at(&mut joiner, at.0, 40_000);
    agree_on_identity(&eds[0], &joiner);
    assert_same(&cps[0], &joiner.co.checkpoint(at).expect("the joiner writes it"));
}

#[test]
fn a_checkpoint_that_fails_tells_the_person_once() {
    let hash: String = Sha256::digest(PICTURE).iter().map(|b| format!("{b:02x}")).collect();
    let key = format!("sha256-{hash}");
    let (mut server, mut eds) = room_on(&base(), &["Ana", "Ben"]);
    eds[0].s.doc.media.insert(key.clone(), Arc::new(PICTURE.to_vec()));
    eds[0].s.doc.body[1] = picture_para("beta paragraph", &key);
    let ana = &mut eds[0];
    let mut step = ana.co.sync_outside(&mut ana.s, 1_000).expect("a direct edit is shared");
    step.send.extend(uploaded(ana, 1_000));
    server.share(&mut eds, 0, &step.send, T0, 1_000);
    let at = server.head();
    eds[1].notices();
    assert!(eds[1].co.checkpoint(at).is_err());
    assert!(eds[1].co.checkpoint(at).is_err());
    assert_eq!(eds[1].notices(), [LiveNotice::CheckpointFailed { reason: CheckpointFailure::MissingPicture }]);
    assert!(eds[1].co.checkpoint(at).is_err());
    assert_eq!(eds[1].notices(), []);
}

/// Someone who loaded a checkpoint holds kept markup for blocks a veteran made live; later
/// changes before such a block must not make the two write it differently.
#[test]
fn a_block_made_live_is_written_alike_after_changes_before_it() {
    let (mut server, mut eds) = room_on(&base(), &["Ana", "Ben"]);
    run(&mut server, &mut eds, 0, body(3, 2), "insert.shape", json!({"kind": "ellipse"}), 1_000);
    run(&mut server, &mut eds, 0, body(3, 0), "review.newComment", json!({"text": "on the drawing"}), 20_000);
    let at = server.head();
    let first = checkpoints(&eds, at);
    assert_same(&first[0], &first[1]);
    let mut joiner = Ed::from_checkpoint(&first[0], "Cy");
    server.join_at(&mut joiner, at.0, 40_000);
    eds.push(joiner);

    eds[0].s.doc.media.insert("early.png".to_owned(), Arc::new(PICTURE.to_vec()));
    eds[0].s.doc.body[0] = picture_para("alpha paragraph", "early.png");
    let ana = &mut eds[0];
    let mut step = ana.co.sync_outside(&mut ana.s, 60_000).expect("a direct edit is shared");
    step.send.extend(uploaded(ana, 60_000));
    server.share(&mut eds, 0, &step.send, T0 + 60_000, 60_000);
    run(&mut server, &mut eds, 1, body(1, 0), "review.trackChanges", json!({}), 80_000);
    run(&mut server, &mut eds, 1, body(1, 0), "text.insert", json!({"text": "tracked "}), 100_000);
    run(&mut server, &mut eds, 1, body(2, 0), "review.newComment", json!({"text": "before the drawing"}), 120_000);
    for ed in &mut eds {
        ed.co.set_media_source(Box::new(BTreeMap::from([(
            media_key(&Sha256::digest(PICTURE).iter().map(|b| format!("{b:02x}")).collect::<String>(), "image/png"),
            Arc::new(PICTURE.to_vec()),
        )])));
    }
    let shared = eds[0].co.shared();
    assert_eq!(shared.comments.len(), 2, "comments");
    assert!(!shared.revisions.is_empty(), "a tracked change");
    assert!(shared.body[0].as_para().is_some_and(|p| !p.objects.is_empty()), "a picture");
    assert!(
        shared.body[3]
            .as_para()
            .is_some_and(|p| p.objects.iter().any(|o| !matches!(o, InlineObject::CommentStart { .. } | InlineObject::CommentEnd { .. }))),
        "a drawing: {:?}",
        shared.body[3].as_para().map(|p| &p.objects)
    );
    let cps = checkpoints(&eds, server.head());
    assert_same(&cps[0], &cps[1]);
    assert_same(&cps[0], &cps[2]);
}

#[test]
fn session_data_with_restore_is_version_two() {
    let (server, eds) = room_on(&base(), &["Ana"]);
    let cp = eds[0].co.checkpoint(server.head()).expect("a checkpoint");
    let value: serde_json::Value = serde_json::from_slice(&cp.session_data).expect("json");
    assert_eq!(value["v"], 2);
}
