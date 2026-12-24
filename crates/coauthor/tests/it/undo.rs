//! Personal Undo (D484): each person takes back only their own actions, never someone else's
//! work, and never a paragraph someone else holds. Every undo travels as an ordinary entry, so
//! every editor ends alike.

use serde_json::{Value, json};
use wordcraft_coauthor::{BlockId, Container, Entry, HistoryError, LiveBase, LiveNotice, Op, PERSONAL_HISTORY_ACTIONS, WordLiveError};
use wordcraft_doc::edit::block_refs;
use wordcraft_doc::{Document, Pos};

use crate::support::{DeterministicServer, Ed, T0, agree, base, body, entries, file, room, settle, text_of};

fn body_id(ed: &Ed, index: u32) -> BlockId {
    ed.co.ids().id_at(&Container::Body, index).expect("the block exists")
}

fn blocks_entries(frames: &[String]) -> usize {
    entries(frames).iter().filter(|e| matches!(e, Entry::Blocks(_))).count()
}

fn undo(ed: &mut Ed, now: u64) -> Result<Vec<String>, WordLiveError> {
    ed.co.undo(&mut ed.s, now).map(|step| step.send)
}

fn redo(ed: &mut Ed, now: u64) -> Result<Vec<String>, WordLiveError> {
    ed.co.redo(&mut ed.s, now).map(|step| step.send)
}

/// The caret goes to `at` and the editor notices, so it lets go of what it left.
fn move_caret(server: &mut DeterministicServer, eds: &mut [Ed], who: usize, at: Pos, at_ms: i64, now: u64) {
    eds[who].caret(at);
    let ed = &mut eds[who];
    let step = ed.co.sync_outside(&mut ed.s, now).expect("moving the caret is fine");
    let mut frames = step.send;
    frames.extend(eds[who].tick(now + 1));
    server.share(eds, who, &frames, at_ms, now + 2);
}

fn body_texts(ed: &Ed) -> Vec<String> {
    body_texts_of(ed.co.shared())
}

fn body_texts_of(doc: &Document) -> Vec<String> {
    (0..doc.body.len()).map(|i| text_of(doc, i)).collect()
}

#[test]
fn undo_takes_back_only_my_typing() {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    let a = eds[0].type_at(body(1, 0), "Ana ", 100);
    server.share(&mut eds, 0, &a, T0, 110);
    let b = eds[1].type_at(body(3, 0), "Ben ", 120);
    server.share(&mut eds, 1, &b, T0 + 10, 130);
    settle(&mut server, &mut eds, T0 + 100, 1_000);

    let undone = undo(&mut eds[0], 2_000).expect("Ana's undo goes");
    assert_eq!(blocks_entries(&undone), 1, "the undo travels as an ordinary entry");
    server.share(&mut eds, 0, &undone, T0 + 2_000, 2_010);
    settle(&mut server, &mut eds, T0 + 3_000, 3_000);
    agree(&eds);
    for ed in &eds {
        assert_eq!(ed.text(1), "beta paragraph", "Ana's typing is gone");
        assert_eq!(ed.text(3), "Ben delta paragraph", "Ben's typing stays");
    }
    assert!(eds[0].notices().is_empty(), "nothing was left alone");
}

#[test]
fn undo_leaves_blocks_others_changed_and_says_how_many() {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    let was = [eds[0].co.shared().body[1].clone(), eds[0].co.shared().body[2].clone()];
    eds[0].select(body(1, 0), body(2, 5));
    let bold = eds[0].submit("format.bold", json!({}), 100).expect("bold is shared");
    server.share(&mut eds, 0, &bold, T0, 110);
    move_caret(&mut server, &mut eds, 0, body(4, 0), T0 + 100, 200);
    assert_eq!(eds[1].co.holder_of(body_id(&eds[1], 2)), None, "Ana let go of what she made bold");

    let b = eds[1].type_at(body(2, 0), "Ben ", 300);
    server.share(&mut eds, 1, &b, T0 + 300, 310);
    settle(&mut server, &mut eds, T0 + 1_000, 1_000);

    let undone = undo(&mut eds[0], 2_000).expect("the paragraph Ben left alone is undone");
    assert_eq!(eds[0].notices(), vec![LiveNotice::UndoLeft { blocks: 1 }], "Ana is told one paragraph was left");
    server.share(&mut eds, 0, &undone, T0 + 2_000, 2_010);
    settle(&mut server, &mut eds, T0 + 3_000, 3_000);
    agree(&eds);
    for ed in &eds {
        assert_eq!(ed.co.shared().body[1], was[0], "Ana's own paragraph is as it was");
        assert_ne!(ed.co.shared().body[2], was[1], "Ben's paragraph keeps his change");
        assert!(ed.text(2).starts_with("Ben "), "and his text");
    }
}

#[test]
fn undo_is_refused_on_blocks_held_by_others() {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    eds[0].caret(body(1, 4));
    let enter = eds[0].submit("text.newParagraph", json!({}), 100).expect("Enter is shared");
    server.share(&mut eds, 0, &enter, T0, 110);
    let made = body_id(&eds[0], 2);
    move_caret(&mut server, &mut eds, 0, body(5, 0), T0 + 100, 200);

    // Ben starts editing the paragraph Ana's Enter made.
    let b = eds[1].type_at(body(2, 0), "Ben", 300);
    server.share(&mut eds, 1, &b, T0 + 300, 310);
    let ben = eds[1].participant;
    assert_eq!(eds[0].co.holder_of(made), Some(ben));

    let undone = undo(&mut eds[0], 400).expect("what Ana alone still has is undone");
    assert_eq!(eds[0].notices(), vec![LiveNotice::UndoLeft { blocks: 1 }], "the paragraph Ben holds is counted");
    let removes_his = entries(&undone).iter().any(|e| match e {
        Entry::Blocks(b) => b.containers.iter().flat_map(|c| &c.ops).any(|op| matches!(op, Op::Remove { id, .. } if *id == made)),
        _ => false,
    });
    assert!(!removes_his, "the undo never names the paragraph Ben holds");
    server.share(&mut eds, 0, &undone, T0 + 400, 410);
    settle(&mut server, &mut eds, T0 + 1_000, 1_000);
    agree(&eds);
    for ed in &eds {
        assert_eq!(ed.co.holder_of(made), Some(ben), "Ben still holds it");
        assert!(ed.co.ids().locate(made).is_some(), "it is still there");
        assert!(ed.text(2).starts_with("Ben"), "with Ben's text");
        assert_eq!(ed.text(1), "beta paragraph", "Ana's own paragraph is as it was");
    }
}

#[test]
fn undo_restores_a_removed_paragraph_after_its_anchor() {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    let start = body_texts(&eds[0]);
    // Ana types in a paragraph, then removes it whole; undo twice brings back her text, then
    // the paragraph as it first was (F3: the paragraph comes back with a new identity).
    let a = eds[0].type_at(body(2, 0), "Ana ", 100);
    server.share(&mut eds, 0, &a, T0, 110);
    let typed = eds[0].text(2);
    eds[0].select(body(2, 0), body(3, 0));
    let cut = eds[0].submit("text.delete", json!({}), 200).expect("the deletion is shared");
    server.share(&mut eds, 0, &cut, T0 + 100, 210);
    assert_eq!(eds[1].co.shared().body.len(), start.len() - 1, "the paragraph is gone");
    let b = eds[1].type_at(body(0, 0), "Ben ", 300);
    server.share(&mut eds, 1, &b, T0 + 200, 310);

    let first = undo(&mut eds[0], 400).expect("the deletion is undone");
    server.share(&mut eds, 0, &first, T0 + 300, 410);
    settle(&mut server, &mut eds, T0 + 1_000, 1_000);
    agree(&eds);
    for ed in &eds {
        assert_eq!(ed.text(1), start[1], "the paragraph before it");
        assert_eq!(ed.text(2), typed, "the removed paragraph is back after it, with Ana's text");
        assert_eq!(ed.text(3), start[3]);
        assert_eq!(ed.text(0), format!("Ben {}", start[0]), "Ben's typing stays");
    }

    let second = undo(&mut eds[0], 2_000).expect("the typing in the paragraph brought back is undone");
    server.share(&mut eds, 0, &second, T0 + 2_000, 2_010);
    settle(&mut server, &mut eds, T0 + 3_000, 3_000);
    agree(&eds);
    for ed in &eds {
        assert_eq!(body_texts(ed)[1..], start[1..], "everything Ana did is undone");
    }
    assert!(eds[0].notices().is_empty(), "nothing was left alone");
}

#[test]
fn undo_entry_is_checked_again_when_applied() {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    let a = eds[0].type_at(body(1, 0), "Ana ", 100);
    server.share(&mut eds, 0, &a, T0, 110);
    move_caret(&mut server, &mut eds, 0, body(4, 0), T0 + 100, 200);

    // Ben edits the paragraph Ana let go, and Ana undoes before his entry reaches her.
    let b = eds[1].type_at(body(1, 0), "Ben ", 300);
    let undone = undo(&mut eds[0], 310).expect("Ana's undo is made on what she sees");
    assert_eq!(blocks_entries(&undone), 1);
    server.share(&mut eds, 1, &b, T0 + 300, 320);
    server.share(&mut eds, 0, &undone, T0 + 301, 330);
    settle(&mut server, &mut eds, T0 + 1_000, 1_000);
    agree(&eds);
    for ed in &eds {
        assert_eq!(ed.text(1), "Ben Ana beta paragraph", "the undo had no effect: Ben's change came first");
    }
}

#[test]
fn typing_run_in_one_paragraph_is_one_action() {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    let first = eds[0].type_at(body(1, 0), "a", 100);
    server.share(&mut eds, 0, &first, T0, 110);
    for (k, text) in ["b", "c"].iter().enumerate() {
        let now = 200 + k as u64 * 1_000;
        assert!(entries(&eds[0].type_on(text, now)).is_empty(), "typing waits in the draft");
        let flushed = eds[0].tick(now + 600);
        assert_eq!(blocks_entries(&flushed), 1, "then goes in its own entry");
        server.share(&mut eds, 0, &flushed, T0 + now as i64, now + 610);
    }
    assert_eq!(eds[0].co.undo_labels().len(), 1, "three sends of typing in one paragraph are one action");
    let undone = undo(&mut eds[0], 5_000).expect("the typing is undone");
    server.share(&mut eds, 0, &undone, T0 + 5_000, 5_010);
    settle(&mut server, &mut eds, T0 + 6_000, 6_000);
    agree(&eds);
    assert_eq!(eds[1].text(1), "beta paragraph", "all of it at once");

    // Typing elsewhere, then back, is another action.
    let mut eds_one = eds;
    let x = eds_one[0].type_at(body(3, 0), "x", 7_000);
    server.share(&mut eds_one, 0, &x, T0 + 7_000, 7_010);
    let y = eds_one[0].type_at(body(4, 0), "y", 7_100);
    server.share(&mut eds_one, 0, &y, T0 + 7_100, 7_110);
    assert_eq!(eds_one[0].co.undo_labels().len(), 2);
}

#[test]
fn history_keeps_100_actions() {
    let (mut server, mut eds) = room(&["Ana"]);
    let start = eds[0].co.shared().body.len();
    let extra = 5;
    for k in 0..(PERSONAL_HISTORY_ACTIONS + extra) as u64 {
        eds[0].caret(body(0, 0));
        // Slower than the client's pace of 20 entries a second.
        let now = 100 + k * 100;
        let enter = eds[0].submit("text.newParagraph", json!({}), now).expect("Enter is shared");
        server.share(&mut eds, 0, &enter, T0 + now as i64, now + 5);
    }
    assert_eq!(eds[0].co.undo_labels().len(), PERSONAL_HISTORY_ACTIONS, "the oldest actions fall out");

    // edit.undoTo takes back as many as asked (F37).
    let count = PERSONAL_HISTORY_ACTIONS as u64;
    let sent = eds[0].submit("edit.undoTo", json!({ "count": count }), 20_000).expect("undo to the oldest");
    assert!(blocks_entries(&sent) > 0, "the undos go as entries");
    assert!(eds[0].co.undo_labels().is_empty(), "all of them are taken back");
    assert_eq!(eds[0].co.redo_labels().len(), PERSONAL_HISTORY_ACTIONS, "each one on its own");
    let mut frames = sent;
    // The client sends 20 a second; the rest follow on later ticks.
    for round in 1..=10u64 {
        let now = 20_000 + round * 1_000;
        server.share(&mut eds, 0, &frames, T0 + now as i64, now);
        frames = std::mem::take(&mut eds[0].sent);
        frames.extend(eds[0].tick(now + 500));
    }
    settle(&mut server, &mut eds, T0 + 40_000, 40_000);
    agree(&eds);
    assert_eq!(eds[0].co.shared().body.len(), start + extra, "the actions that fell out stay done");
    assert!(matches!(undo(&mut eds[0], 50_000), Err(WordLiveError::History(HistoryError::NothingToUndo))));
}

#[test]
fn history_clears_on_resync() {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    let a = eds[0].type_at(body(1, 0), "Ana ", 100);
    server.share(&mut eds, 0, &a, T0, 110);
    assert_eq!(eds[0].co.undo_labels().len(), 1);
    let bytes = file(&base());
    eds[0].co.load_base(LiveBase::File { bytes: &bytes }).expect("the base loads");
    assert!(eds[0].co.undo_labels().is_empty(), "the history named blocks of the state left behind");
}

#[test]
fn redo_after_undo_round_trips() {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    eds[0].caret(body(1, 4));
    let enter = eds[0].submit("text.newParagraph", json!({}), 100).expect("Enter is shared");
    server.share(&mut eds, 0, &enter, T0, 110);
    let a = eds[0].type_at(body(2, 0), "Ana", 200);
    server.share(&mut eds, 0, &a, T0 + 100, 210);
    settle(&mut server, &mut eds, T0 + 1_000, 1_000);
    let done = eds[0].co.shared().clone();

    for k in 0..2u64 {
        let now = 2_000 + k * 1_000;
        let undone = undo(&mut eds[0], now).expect("undo");
        server.share(&mut eds, 0, &undone, T0 + now as i64, now + 10);
    }
    settle(&mut server, &mut eds, T0 + 5_000, 5_000);
    agree(&eds);
    assert_eq!(body_texts(&eds[1]), body_texts_of(&base()), "both actions are undone");
    assert_eq!(eds[0].co.redo_labels().len(), 2);

    for k in 0..2u64 {
        let now = 6_000 + k * 1_000;
        let redone = redo(&mut eds[0], now).expect("redo");
        server.share(&mut eds, 0, &redone, T0 + now as i64, now + 10);
    }
    settle(&mut server, &mut eds, T0 + 9_000, 9_000);
    agree(&eds);
    assert_eq!(body_texts(&eds[1]), body_texts_of(&done), "redo brings back exactly what was undone");
    assert_eq!(eds[0].co.undo_labels().len(), 2, "and it can be undone again");
}

#[test]
fn alone_undo_uses_the_same_path() {
    let (mut server, mut eds) = room(&["Ana"]);
    let a = eds[0].type_at(body(1, 0), "Ana ", 100);
    server.share(&mut eds, 0, &a, T0, 110);
    let undone = undo(&mut eds[0], 200).expect("undo alone");
    assert_eq!(blocks_entries(&undone), 1, "alone, the undo is an entry too");
    assert_eq!(eds[0].text(1), "beta paragraph", "and shows at once");
    assert!(!eds[0].s.can_undo(), "the session's own history is not used");
    server.share(&mut eds, 0, &undone, T0 + 100, 210);
    agree(&eds);
}

/// Every note, comment and list reference in the body.
fn named(doc: &Document) -> (Vec<u32>, Vec<u32>, Vec<u32>) {
    let mut out = (Vec::new(), Vec::new(), Vec::new());
    for block in &doc.body {
        let refs = block_refs(block);
        out.0.extend(refs.notes);
        out.1.extend(refs.comments);
        out.2.extend(refs.nums);
    }
    out
}

/// Ana runs `command` at `at`, it is shared, she undoes it: the document is as it started on
/// every editor, with nothing left over.
fn undo_leaves_no_orphans(command: &str, params: Value, select: (Pos, Pos)) {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    let start = eds[0].co.shared().clone();
    eds[0].select(select.0, select.1);
    let made = eds[0].submit(command, params, 100).expect("the command is shared");
    server.share(&mut eds, 0, &made, T0, 110);
    assert_ne!(eds[1].co.shared(), &start, "{command} changed the document");
    let b = eds[1].type_at(body(4, 0), "Ben ", 200);
    server.share(&mut eds, 1, &b, T0 + 100, 210);

    let undone = undo(&mut eds[0], 300).expect("the command is undone");
    assert_eq!(blocks_entries(&undone), 1, "{command}: one entry takes it all back");
    server.share(&mut eds, 0, &undone, T0 + 300, 310);
    settle(&mut server, &mut eds, T0 + 1_000, 1_000);
    agree(&eds);
    let shared = eds[1].co.shared();
    assert_eq!(shared.parts, start.parts, "{command}: no part is left");
    assert_eq!(shared.comments, start.comments, "{command}: no comment is left");
    assert_eq!(shared.numbering, start.numbering, "{command}: no list is left");
    assert_eq!(named(shared), named(&start), "{command}: nothing names what is gone");
    assert_eq!(shared.body[1], start.body[1], "{command}: Ana's paragraph is as it was");
    assert!(text_of(shared, 4).starts_with("Ben "), "{command}: Ben's typing stays");
    assert!(eds[0].notices().is_empty(), "{command}: nothing was left alone");
}

#[test]
fn undo_footnote_comment_and_list_leave_no_orphans() {
    undo_leaves_no_orphans("references.footnote", json!({"text": "a note"}), (body(1, 4), body(1, 4)));
    undo_leaves_no_orphans("review.newComment", json!({"text": "why?"}), (body(1, 0), body(1, 4)));
    undo_leaves_no_orphans("para.bullets", json!({}), (body(1, 0), body(1, 0)));
}
