//! Two or three WordCraft editors in one live room, through a server the test drives: every
//! editor ends with the same document, identities, holds and session data, whatever the order.

use std::sync::Arc;

use collab_live::client::LocalError;
use protocol::live::{LiveClientMsg, MAX_PAYLOAD_BYTES};
use serde_json::json;
use wordcraft_coauthor::{BlockId, Container, Entry, IDLE_RELEASE_MS, KEEP_EVERY_MS, LiveNotice, Op, STALE_MS, TYPING_SEND_MS, WordLiveError};
use wordcraft_doc::{Block, Document, InlineObject, Table};
use wordcraft_engine::{Selection, Session};

use crate::support::{
    DeterministicServer, Ed, T0, TABLE, agree, base, body, cell, entries, file, order_batches, orders, para, room, room_on, settle, text_of,
};

fn body_id(ed: &Ed, index: u32) -> BlockId {
    ed.co.ids().id_at(&Container::Body, index).expect("the block exists")
}

/// Orders `frames` from `author` and delivers them to `to` only.
fn share_to(server: &mut DeterministicServer, eds: &mut [Ed], author: usize, frames: &[String], to: &[usize], at_ms: i64, now: u64) {
    let proposed = server.proposals(&eds[author], frames);
    for (i, p) in proposed.iter().enumerate() {
        let entry = server.order(p, at_ms + i as i64);
        for k in to {
            server.deliver(&mut eds[*k], &entry, now);
        }
    }
}

fn blocks_entries(frames: &[String]) -> usize {
    entries(frames).iter().filter(|e| matches!(e, Entry::Blocks(_))).count()
}

#[test]
fn two_editors_type_in_different_paragraphs_and_agree() {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    let a = eds[0].type_at(body(0, 0), "Ana ", 100);
    let b = eds[1].type_at(body(2, 0), "Ben ", 100);
    order_batches(&mut server, &mut eds, &[(0, a), (1, b)], &[0, 1], T0, 200);
    let more = eds[1].type_on("again ", 300);
    server.share(&mut eds, 1, &more, T0 + 100, 310);
    settle(&mut server, &mut eds, T0 + 1_000, 1_000);
    agree(&eds);
    assert_eq!(eds[1].text(0), "Ana alpha paragraph");
    assert_eq!(eds[0].text(2), "Ben again gamma paragraph");
}

#[test]
fn own_keystrokes_show_at_once() {
    let (_server, mut eds) = room(&["Ana", "Ben"]);
    let first = eds[0].type_at(body(1, 0), "x", 100);
    assert_eq!(eds[0].text(1), "xbeta paragraph");
    assert_eq!(blocks_entries(&first), 1, "the first edit of a free paragraph goes at once, with its hold");
    let second = eds[0].type_on("y", 150);
    assert!(entries(&second).is_empty(), "a keystroke in a held paragraph waits");
    assert_eq!(eds[0].text(1), "xybeta paragraph", "and shows at once all the same");
    assert_eq!(text_of(eds[0].co.shared(), 1), "xbeta paragraph", "the shared document has only what was sent");
}

#[test]
fn typing_reaches_the_room_at_most_every_500_ms() {
    let (_server, mut eds) = room(&["Ana", "Ben"]);
    assert_eq!(blocks_entries(&eds[0].type_at(body(1, 0), "a", 0)), 1);
    let mut sent = 0;
    for k in 1..10u64 {
        let now = k * 50;
        sent += entries(&eds[0].type_on("b", now)).len();
        sent += entries(&eds[0].tick(now + 1)).len();
    }
    assert_eq!(sent, 0, "nine more keystrokes inside 500 ms send nothing");
    let first_unsent = 50;
    assert!(entries(&eds[0].tick(first_unsent + TYPING_SEND_MS - 1)).is_empty());
    let due = eds[0].tick(first_unsent + TYPING_SEND_MS);
    assert_eq!(entries(&due).len(), 1, "then one entry carries them all");
    let Some(Entry::Blocks(entry)) = entries(&due).pop() else { panic!("the draft goes as a blocks entry") };
    let Op::Replace { block, .. } = &entry.containers[0].ops[0] else { panic!("the draft replaces the paragraph") };
    assert_eq!(block.block.as_para().map(|p| p.plain_text()).as_deref(), Some("abbbbbbbbbbeta paragraph"));
}

#[test]
fn typing_in_someone_elses_paragraph_is_refused_and_changes_nothing() {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    let a = eds[0].type_at(body(1, 0), "Ana ", 100);
    server.share(&mut eds, 0, &a, T0, 110);
    let ana = eds[0].participant;
    eds[1].caret(body(1, 2));
    let (doc, sel) = (eds[1].s.doc.clone(), eds[1].s.sel.clone());
    let refused = eds[1].submit("text.insert", json!({"text": "x"}), 200);
    assert!(matches!(refused, Err(WordLiveError::Refused(LiveNotice::HeldBy { holder })) if holder == ana));
    assert_eq!(eds[1].s.doc, doc, "nothing changed");
    assert_eq!(eds[1].s.sel, sel, "the caret did not move");
    assert_eq!(eds[1].notices(), vec![LiveNotice::HeldBy { holder: ana }]);
    assert!(entries(&eds[1].tick(201)).is_empty(), "nothing is sent");
}

#[test]
fn race_for_a_free_paragraph_one_keeps_it_other_can_copy() {
    for order in orders(2) {
        let (mut server, mut eds) = room(&["Ana", "Ben"]);
        let a = eds[0].type_at(body(1, 0), "A", 100);
        let b = eds[1].type_at(body(1, 0), "B", 100);
        assert!(entries(&eds[0].type_on("D", 150)).is_empty());
        assert!(entries(&eds[1].type_on("C", 150)).is_empty());
        let typed = [eds[0].text(1), eds[1].text(1)];
        let participants = [eds[0].participant, eds[1].participant];
        order_batches(&mut server, &mut eds, &[(0, a), (1, b)], &order, T0, 200);
        let (winner, loser) = (order[0], order[1]);
        settle(&mut server, &mut eds, T0 + 1_000, 1_000);
        agree(&eds);
        let told = eds[loser].notices();
        assert_eq!(
            told,
            vec![LiveNotice::LostRace { winner: Some(participants[winner]), text: typed[loser].clone() }],
            "order {order:?}: the loser is told once, with exactly their text"
        );
        assert!(eds[winner].notices().is_empty(), "order {order:?}: the winner is told nothing");
        assert_eq!(eds[loser].text(1), typed[winner], "order {order:?}: the winner's text stays");
        assert_eq!(eds[loser].co.holder_of(body_id(&eds[loser], 1)), Some(participants[winner]));
    }
}

#[test]
fn enter_mid_paragraph_while_other_types_in_the_next() {
    for order in orders(2) {
        let (mut server, mut eds) = room(&["Ana", "Ben"]);
        eds[0].caret(body(1, 4));
        let a = eds[0].submit("text.newParagraph", json!({}), 100).expect("Enter is shared");
        let b = eds[1].type_at(body(2, 0), "Ben ", 100);
        order_batches(&mut server, &mut eds, &[(0, a), (1, b)], &order, T0, 200);
        settle(&mut server, &mut eds, T0 + 1_000, 1_000);
        agree(&eds);
        // What one person doing both alone gets.
        let mut alone = Session::new(base());
        alone.sel = Selection::caret(body(2, 0));
        alone.run("text.insert", &json!({"text": "Ben "})).expect("typing");
        alone.sel = Selection::caret(body(1, 4));
        alone.run("text.newParagraph", &json!({})).expect("Enter");
        let texts: Vec<String> = (0..5).map(|i| text_of(eds[0].co.shared(), i)).collect();
        let expected: Vec<String> = (0..5).map(|i| text_of(&alone.doc, i)).collect();
        assert_eq!(texts, expected, "order {order:?}");
        assert_eq!(texts[2], " paragraph", "order {order:?}");
        assert_eq!(texts[3], "Ben gamma paragraph", "order {order:?}");
    }
}

#[test]
fn delete_across_three_free_paragraphs_then_across_a_held_one() {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    let b = eds[1].type_at(body(4, 0), "Ben ", 100);
    server.share(&mut eds, 1, &b, T0, 110);
    let ben = eds[1].participant;

    eds[0].select(body(0, 5), body(2, 5));
    let a = eds[0].submit("text.delete", json!({}), 200).expect("the delete is shared");
    server.share(&mut eds, 0, &a, T0 + 100, 210);
    let shared = eds[1].co.shared().clone();
    assert_eq!(shared.body.len(), base().body.len() - 2, "two paragraphs went");
    assert_eq!(text_of(&shared, 0), "alpha paragraph");
    assert_eq!(text_of(&shared, 1), "delta paragraph");
    assert_eq!(text_of(&shared, 2), "Ben epsilon paragraph");

    eds[0].select(body(1, 2), body(2, 6));
    let doc = eds[0].s.doc.clone();
    let refused = eds[0].submit("text.delete", json!({}), 300);
    assert!(matches!(refused, Err(WordLiveError::Refused(LiveNotice::HeldBy { holder })) if holder == ben), "refused whole");
    assert_eq!(eds[0].s.doc, doc, "nothing of it was done");
    settle(&mut server, &mut eds, T0 + 1_000, 1_000);
    agree(&eds);
}

#[test]
fn cells_of_one_table_typed_at_once_row_add_refused_then_allowed() {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    let a = eds[0].type_at(cell(0, 0, 0), "A", 100);
    let b = eds[1].type_at(cell(1, 1, 0), "B", 100);
    order_batches(&mut server, &mut eds, &[(0, a), (1, b)], &[1, 0], T0, 200);
    let table = |ed: &Ed| ed.co.shared().body[TABLE].as_table().cloned().expect("the table is there");
    let cell_text = |ed: &Ed, r: usize, c: usize| table(ed).rows[r].cells[c].blocks[0].as_para().map(|p| p.plain_text()).unwrap_or_default();
    assert_eq!(cell_text(&eds[0], 0, 0), "Acell 00");
    assert_eq!(cell_text(&eds[0], 1, 1), "Bcell 11");

    eds[0].caret(cell(0, 0, 1));
    let refused = eds[0].submit("table.insertRowBelow", json!({}), 300);
    assert!(matches!(refused, Err(WordLiveError::Refused(LiveNotice::TableHeld))));
    assert_eq!(table(&eds[0]).rows.len(), 2);

    // Ben stops typing; his cell is let go.
    let released = eds[1].tick(100 + IDLE_RELEASE_MS);
    assert!(entries(&released).iter().any(|e| matches!(e, Entry::Release { .. })));
    server.share(&mut eds, 1, &released, T0 + 10_000, 10_200);

    eds[0].caret(cell(0, 0, 1));
    let added = eds[0].submit("table.insertRowBelow", json!({}), 10_300).expect("the row is added");
    server.share(&mut eds, 0, &added, T0 + 10_100, 10_310);
    settle(&mut server, &mut eds, T0 + 11_000, 11_000);
    agree(&eds);
    assert_eq!(table(&eds[1]).rows.len(), 3);
    assert_eq!(cell_text(&eds[1], 2, 1), "Bcell 11", "Ben's text moved down with its row");
}

#[test]
fn killed_holder_frees_the_paragraph_after_30_s_of_log_time() {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    let a = eds[0].type_at(body(1, 0), "Ana ", 100);
    server.share(&mut eds, 0, &a, T0, 110);
    let (ana, ben) = (eds[0].participant, eds[1].participant);

    // Ana's browser is killed: she sends nothing more, not even a keep.
    eds[1].caret(body(1, 1));
    let early = eds[1].submit("text.insert", json!({"text": "x"}), 200);
    assert!(matches!(early, Err(WordLiveError::Refused(LiveNotice::HeldBy { holder })) if holder == ana));

    // Ben works elsewhere; the log's clock passes Ana's last sign of life by 30 s.
    let elsewhere = eds[1].type_at(body(3, 0), "Ben ", 31_000);
    server.share(&mut eds, 1, &elsewhere, T0 + STALE_MS + 1_000, 31_010);
    eds[1].caret(body(1, 1));
    let taken = eds[1].submit("text.insert", json!({"text": "x"}), 32_000).expect("the stale paragraph is taken");
    server.share(&mut eds, 1, &taken, T0 + STALE_MS + 2_000, 32_010);
    assert_eq!(eds[1].co.holder_of(body_id(&eds[1], 1)), Some(ben));
    assert_eq!(eds[1].text(1), "Axna beta paragraph");
    agree(&eds);
}

/// Ana holds the second paragraph and goes silent; Ben has seen her hold at `seen` by his clock.
fn silent_holder(seen: u64) -> (DeterministicServer, Vec<Ed>) {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    let a = eds[0].type_at(body(1, 0), "Ana ", 100);
    server.share(&mut eds, 0, &a, T0, seen);
    (server, eds)
}

#[test]
fn a_silent_holders_paragraph_is_freed_without_anyone_else_typing() {
    let (mut server, mut eds) = silent_holder(110);
    let (ana, ben) = (eds[0].participant, eds[1].participant);
    let held = body_id(&eds[1], 1);
    assert!(entries(&eds[1].tick(110 + STALE_MS as u64 - 1)).is_empty(), "not stale yet");

    let now = 110 + STALE_MS as u64;
    let sent = eds[1].tick(now);
    assert_eq!(entries(&sent), vec![Entry::Keep], "one entry carries a fresh stamp");
    assert_eq!(eds[0].co.holder_of(held), Some(ana));
    server.share(&mut eds, 1, &sent, T0 + STALE_MS + 1, now + 10);
    eds[1].caret(body(1, 0));
    let typed = eds[1].submit("text.insert", json!({"text": "Ben "}), now + 20).expect("the paragraph can be typed in");
    server.share(&mut eds, 1, &typed, T0 + STALE_MS + 20, now + 30);
    assert_eq!(eds[1].text(1), "Ben Ana beta paragraph");
    assert_eq!(eds[1].co.holder_of(held), Some(ben));

    // Left alone, Ben lets it go: nobody holds it.
    let idle = eds[1].tick(now + 20 + IDLE_RELEASE_MS);
    server.share(&mut eds, 1, &idle, T0 + STALE_MS + IDLE_RELEASE_MS as i64 + 20, now + 30 + IDLE_RELEASE_MS);
    assert_eq!(eds[0].co.holder_of(held), None);
    agree(&eds);
}

#[test]
fn nothing_is_sent_while_no_hold_is_stale() {
    // Nobody holds anything, however long it is.
    let (_server, mut eds) = room(&["Ana", "Ben"]);
    for k in 1..60u64 {
        assert!(entries(&eds[1].tick(k * KEEP_EVERY_MS)).is_empty());
    }

    // Ana holds a paragraph and keeps saying so.
    let (mut server, mut eds) = silent_holder(110);
    for k in 1..12u64 {
        let now = 110 + k * KEEP_EVERY_MS;
        // She goes on typing, so she does not let go for being idle.
        let mut kept = eds[0].type_on("a", now);
        kept.extend(eds[0].tick(now));
        assert!(entries(&kept).iter().any(|e| matches!(e, Entry::Keep | Entry::Blocks(_))), "Ana is there");
        server.share(&mut eds, 0, &kept, T0 + (k * KEEP_EVERY_MS) as i64, now + 10);
        assert!(entries(&eds[1].tick(now + KEEP_EVERY_MS - 1)).is_empty(), "Ben adds nothing to the log");
    }
}

#[test]
fn a_stale_hold_that_stays_is_asked_about_once_per_keep_interval() {
    let (mut server, mut eds) = silent_holder(110);
    let first_at = 110 + STALE_MS as u64;
    let first = eds[1].tick(first_at);
    assert_eq!(entries(&first).len(), 1);
    // The room's clock says the hold is not stale yet, so it stays.
    server.share(&mut eds, 1, &first, T0 + STALE_MS - 1, first_at + 1);
    assert_eq!(eds[1].co.holder_of(body_id(&eds[1], 1)), Some(eds[0].participant));

    for k in 1..20u64 {
        assert!(entries(&eds[1].tick(first_at + k * KEEP_EVERY_MS / 20)).is_empty(), "not again yet");
    }
    assert_eq!(entries(&eds[1].tick(first_at + KEEP_EVERY_MS)).len(), 1, "and again after the interval");
}

#[test]
fn a_holder_who_comes_back_after_an_idle_editor_ticked_keeps_the_unsent_typing() {
    let (mut server, mut eds) = silent_holder(110);
    eds[0].co.disconnected(200);
    assert!(entries(&eds[0].type_on("more ", 300)).is_empty());

    let now = 110 + STALE_MS as u64;
    for (at, stamp) in [(now, T0 + STALE_MS + 1), (now + 600, T0 + STALE_MS + 600)] {
        let sent = eds[1].tick(at);
        share_to(&mut server, &mut eds, 1, &sent, &[1], stamp, at + 10);
    }

    server.rejoin(&mut eds[0], now + 1_000);
    let back = eds[0].tick(now + 2_000);
    server.share(&mut eds, 0, &back, T0 + STALE_MS + 2_000, now + 2_010);
    settle(&mut server, &mut eds, T0 + STALE_MS + 3_000, now + 3_000);
    assert_eq!(eds[0].notices(), vec![]);
    assert_eq!(eds[1].text(1), "Ana more beta paragraph");
    agree(&eds);
}

#[test]
fn two_waiting_editors_both_tick_and_neither_takes_the_paragraph() {
    let (mut server, mut eds) = room(&["Ana", "Ben", "Cy"]);
    let a = eds[0].type_at(body(1, 0), "Ana ", 100);
    server.share(&mut eds, 0, &a, T0, 110);
    let held = body_id(&eds[1], 1);
    let now = 110 + STALE_MS as u64;
    let ben = eds[1].tick(now);
    let cy = eds[2].tick(now);
    assert_eq!((entries(&ben), entries(&cy)), (vec![Entry::Keep], vec![Entry::Keep]));
    order_batches(&mut server, &mut eds, &[(1, ben), (2, cy)], &[0, 1], T0 + STALE_MS + 1, now + 10);
    settle(&mut server, &mut eds, T0 + STALE_MS + 1_000, now + 1_000);
    for waiter in [eds[1].participant, eds[2].participant] {
        assert_ne!(eds[0].co.holder_of(held), Some(waiter));
    }
    agree(&eds);
    eds[2].caret(body(1, 0));
    eds[2].submit("text.insert", json!({"text": "Cy "}), now + 2_000).expect("the paragraph can be typed in");
}

#[test]
fn an_editor_waiting_in_the_stale_paragraph_does_not_come_to_hold_it() {
    let (mut server, mut eds) = silent_holder(110);
    let held = body_id(&eds[1], 1);
    eds[1].caret(body(1, 1));
    assert!(eds[1].submit("text.insert", json!({"text": "x"}), 200).is_err(), "Ana holds it");
    let now = 110 + STALE_MS as u64;
    let sent = eds[1].tick(now);
    server.share(&mut eds, 1, &sent, T0 + STALE_MS + 1, now + 10);
    assert_ne!(eds[1].co.holder_of(held), Some(eds[1].participant), "it is taken on the first edit only");
    agree(&eds);
}

/// Every stamped entry moves the log's clock, so someone who goes on making paragraphs has to
/// go on counting as there.
#[test]
fn a_holder_who_goes_on_pressing_enter_keeps_the_paragraph() {
    let (mut server, mut eds) = silent_holder(110);
    // At the end of her paragraph, each Enter makes the one she then holds.
    eds[0].caret(body(1, "Ana beta paragraph".len()));
    for k in 1..=10u64 {
        let now = 110 + k * 5_000;
        let mut sent = eds[0].submit("text.newParagraph", json!({}), now).expect("Enter is shared");
        sent.extend(eds[0].tick(now));
        server.share(&mut eds, 0, &sent, T0 + (k * 5_000) as i64, now + 10);
    }
    let hers = eds[0].s.sel.focus.clone();
    eds[1].caret(hers);
    let refused = eds[1].submit("text.insert", json!({"text": "x"}), 51_000);
    assert!(matches!(refused, Err(WordLiveError::Refused(LiveNotice::HeldBy { .. }))), "{refused:?}");
}

#[test]
fn disconnected_typist_rejoins_and_draft_goes_through_or_is_reported() {
    // Nobody touched the paragraph: the typing goes through.
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    let a = eds[0].type_at(body(1, 0), "Ana ", 100);
    server.share(&mut eds, 0, &a, T0, 110);
    eds[0].co.disconnected(200);
    assert!(entries(&eds[0].type_on("more ", 300)).is_empty());
    assert!(entries(&eds[0].tick(20_000)).is_empty(), "nothing goes while offline");
    server.rejoin(&mut eds[0], 20_300);
    let back = eds[0].tick(20_400);
    assert_eq!(blocks_entries(&back), 1, "the draft goes once live again");
    server.share(&mut eds, 0, &back, T0 + 20_000, 20_500);
    settle(&mut server, &mut eds, T0 + 21_000, 21_000);
    agree(&eds);
    assert_eq!(eds[1].text(1), "Ana more beta paragraph");
    assert!(eds[0].notices().is_empty());

    // Ben took the paragraph after 30 s of log time: Ana is told, with her text.
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    let a = eds[0].type_at(body(1, 0), "Ana ", 100);
    server.share(&mut eds, 0, &a, T0, 110);
    eds[0].co.disconnected(200);
    assert!(entries(&eds[0].type_on("more ", 300)).is_empty());
    let unsent = eds[0].text(1);
    let elsewhere = eds[1].type_at(body(3, 0), "Ben ", 31_000);
    share_to(&mut server, &mut eds, 1, &elsewhere, &[1], T0 + STALE_MS + 1_000, 31_010);
    eds[1].caret(body(1, 0));
    let taken = eds[1].submit("text.insert", json!({"text": "Ben "}), 32_000).expect("the stale paragraph is taken");
    share_to(&mut server, &mut eds, 1, &taken, &[1], T0 + STALE_MS + 2_000, 32_010);
    server.rejoin(&mut eds[0], 40_000);
    assert_eq!(eds[0].notices(), vec![LiveNotice::NotKept { text: unsent }]);
    assert_eq!(eds[0].text(1), "Ben Ana beta paragraph");
    settle(&mut server, &mut eds, T0 + 41_000, 41_000);
    agree(&eds);
}

#[test]
fn late_stale_entry_has_no_effect_and_is_reported() {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    let a = eds[0].type_at(body(1, 0), "Ana ", 100);
    server.share(&mut eds, 0, &a, T0, 110);
    assert!(entries(&eds[0].type_on("more ", 200)).is_empty());
    let unsent = eds[0].text(1);
    // Ana's typing leaves her browser but reaches the server late.
    let late = eds[0].tick(200 + TYPING_SEND_MS);
    let late = server.proposals(&eds[0], &late);
    assert_eq!(late.len(), 1);

    let elsewhere = eds[1].type_at(body(3, 0), "Ben ", 31_000);
    server.share(&mut eds, 1, &elsewhere, T0 + STALE_MS + 1_000, 31_010);
    eds[1].caret(body(1, 0));
    let taken = eds[1].submit("text.insert", json!({"text": "Ben "}), 32_000).expect("the stale paragraph is taken");
    server.share(&mut eds, 1, &taken, T0 + STALE_MS + 2_000, 32_010);

    let entry = server.order(&late[0], T0 + STALE_MS + 3_000);
    for ed in eds.iter_mut() {
        server.deliver(ed, &entry, 33_000);
    }
    assert_eq!(eds[0].notices(), vec![LiveNotice::NotKept { text: unsent }]);
    assert_eq!(text_of(eds[0].co.shared(), 1), "Ben Ana beta paragraph", "the late entry did nothing");
    settle(&mut server, &mut eds, T0 + 34_000, 34_000);
    agree(&eds);
}

#[test]
fn three_editors_agree_in_every_log_order() {
    for order in orders(3) {
        let (mut server, mut eds) = room(&["Ana", "Ben", "Cy"]);
        eds[0].caret(body(1, 4));
        let a = eds[0].submit("text.newParagraph", json!({}), 100).expect("Enter is shared");
        let b = eds[1].type_at(body(3, 0), "Ben ", 100);
        let c = eds[2].type_at(cell(0, 1, 0), "Cy ", 100);
        order_batches(&mut server, &mut eds, &[(0, a), (1, b), (2, c)], &order, T0, 200);
        settle(&mut server, &mut eds, T0 + 1_000, 1_000);
        agree(&eds);
        let shared = eds[2].co.shared();
        assert_eq!(text_of(shared, 2), " paragraph", "order {order:?}");
        assert_eq!(text_of(shared, 4), "Ben delta paragraph", "order {order:?}");
        let table = shared.body[TABLE + 1].as_table().expect("the table moved down one");
        assert_eq!(table.rows[0].cells[1].blocks[0].as_para().map(|p| p.plain_text()).as_deref(), Some("Cy cell 01"), "order {order:?}");
    }
}

#[test]
fn commands_that_replace_the_document_are_refused() {
    let (_server, mut eds) = room(&["Ana", "Ben"]);
    let doc = eds[0].s.doc.clone();
    let refused = eds[0].submit("review.compare", json!({"path": "other.docx"}), 100);
    assert!(matches!(refused, Err(WordLiveError::Refused(LiveNotice::Unshared { ref command })) if command == "review.compare"));
    assert_eq!(eds[0].s.doc, doc);
    assert!(entries(&eds[0].tick(200)).is_empty());
}

#[test]
fn caret_stays_in_its_block_when_others_insert_above() {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    eds[1].caret(body(3, 3));
    eds[0].caret(body(0, 0));
    let a = eds[0].submit("text.newParagraph", json!({}), 100).expect("Enter is shared");
    server.share(&mut eds, 0, &a, T0, 110);
    assert_eq!(eds[1].s.sel, Selection::caret(body(4, 3)), "Ben's caret followed its paragraph down");
    assert_eq!(eds[1].text(4), "delta paragraph");
}

#[test]
fn leaving_releases_holds_before_leave() {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    let a = eds[0].type_at(body(1, 0), "Ana ", 100);
    server.share(&mut eds, 0, &a, T0, 110);
    let held = body_id(&eds[0], 1);
    assert!(entries(&eds[0].type_on("more ", 200)).is_empty());
    let frames = eds[0].co.leave(300);
    let kinds: Vec<&'static str> = frames
        .iter()
        .map(|frame| match serde_json::from_str::<LiveClientMsg>(frame).expect("frame is valid") {
            LiveClientMsg::Entry { payload, .. } => match wordcraft_coauthor::decode(&payload).expect("payload decodes") {
                Entry::Blocks(_) => "blocks",
                Entry::Release { blocks } if blocks.contains(&held) => "release",
                _ => "other",
            },
            LiveClientMsg::Leave => "leave",
            _ => "other",
        })
        .filter(|kind| *kind != "other")
        .collect();
    assert_eq!(kinds, ["blocks", "release", "leave"], "the draft, then the release, then leave");
}

#[test]
fn hidden_tab_flushes_draft_on_tick() {
    let (_server, mut eds) = room(&["Ana", "Ben"]);
    assert_eq!(blocks_entries(&eds[0].type_at(body(1, 0), "a", 0)), 1);
    assert!(entries(&eds[0].type_on("b", 50)).is_empty());
    // No more frames are drawn and nothing is submitted: only the timer ticks.
    assert!(entries(&eds[0].tick(50 + TYPING_SEND_MS - 1)).is_empty());
    assert_eq!(blocks_entries(&eds[0].tick(50 + TYPING_SEND_MS)), 1);
}

#[test]
fn update_all_fields_refused_whole_when_one_paragraph_held() {
    let mut s = Session::new(base());
    for block in 0..4 {
        s.sel = Selection::caret(body(block, 0));
        s.run("insert.field", &json!({"instr": "SEQ Item", "result": "9"})).expect("a field goes in");
    }
    // The first numbered paragraph goes; the other three keep numbers that updating changes.
    s.sel = Selection { anchor: body(0, 0), focus: body(1, 0) };
    s.run("text.delete", &json!({})).expect("the first paragraph goes");
    let (mut server, mut eds) = room_on(&s.doc, &["Ana", "Ben"]);
    // Updating every field changes each of the three paragraphs.
    let mut check = Session::new(eds[0].co.shared().clone());
    check.sel = Selection::caret(body(4, 0));
    check.run("references.updateFields", &json!({"all": true})).expect("fields update");
    for block in 0..3 {
        assert_ne!(text_of(&check.doc, block), text_of(eds[0].co.shared(), block), "block {block} changes on update");
    }

    let b = eds[1].type_at(body(1, 0), "x", 100);
    server.share(&mut eds, 1, &b, T0, 110);
    let ben = eds[1].participant;
    eds[0].caret(body(4, 0));
    let doc = eds[0].s.doc.clone();
    let refused = eds[0].submit("references.updateFields", json!({"all": true}), 200);
    assert!(matches!(refused, Err(WordLiveError::Refused(LiveNotice::HeldBy { holder })) if holder == ben));
    assert_eq!(eds[0].s.doc, doc, "no field was updated");
    assert!(entries(&eds[0].tick(201)).is_empty());
}

#[test]
fn oversized_paste_is_taken_back_with_a_notice() {
    let (_server, mut eds) = room(&["Ana", "Ben"]);
    eds[0].caret(body(1, 0));
    let (doc, sel) = (eds[0].s.doc.clone(), eds[0].s.sel.clone());
    let big = "x".repeat(MAX_PAYLOAD_BYTES + 1_000);
    let refused = eds[0].submit("text.insert", json!({"text": big}), 100);
    assert!(matches!(refused, Err(WordLiveError::Refused(LiveNotice::TooLarge))));
    assert_eq!(eds[0].s.doc, doc, "the paste was taken back");
    assert_eq!(eds[0].s.sel, sel);
    assert_eq!(eds[0].notices(), vec![LiveNotice::TooLarge]);
    assert!(entries(&eds[0].tick(200)).is_empty(), "nothing went");
}

#[test]
fn changes_outside_run_are_shared() {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    eds[0].s.doc.body[4] = para("changed outside");
    let ed = &mut eds[0];
    let frames = ed.co.sync_outside(&mut ed.s, 100).expect("the direct edit is shared").send;
    assert_eq!(blocks_entries(&frames), 1);
    server.share(&mut eds, 0, &frames, T0, 110);
    settle(&mut server, &mut eds, T0 + 1_000, 1_000);
    agree(&eds);
    assert_eq!(eds[1].text(4), "changed outside");
}

/// The notes a paragraph refers to.
fn notes_in(block: &Arc<Block>) -> Vec<u32> {
    block
        .as_para()
        .map(|p| p.objects.iter().filter_map(|o| if let InlineObject::NoteRef { id, .. } = o { Some(*id) } else { None }).collect())
        .unwrap_or_default()
}

fn note_text(doc: &Document, id: u32) -> String {
    doc.parts.get(&id).map(|part| part.blocks.iter().filter_map(|b| b.as_para()).map(|p| p.plain_text()).collect()).unwrap_or_default()
}

#[test]
fn typing_after_an_own_footnote_names_it_once_renumbered() {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    eds[0].caret(body(1, 4));
    let a = eds[0].submit("references.footnote", json!({"text": "Ana's note"}), 100).expect("Ana's footnote");
    eds[1].caret(body(3, 5));
    let b = eds[1].submit("references.footnote", json!({"text": "Ben's note"}), 100).expect("Ben's footnote");
    // Ana goes on typing in the paragraph that holds her note's reference.
    eds[0].caret(body(1, 0));
    assert!(entries(&eds[0].type_on("Ana ", 200)).is_empty(), "the typing waits in the draft");
    // Ben's note, with the same number, lands first.
    order_batches(&mut server, &mut eds, &[(1, b), (0, a)], &[0, 1], T0, 300);

    let flushed = eds[0].tick(1_000);
    let sent = entries(&flushed);
    let named: Vec<u32> = sent
        .iter()
        .filter_map(|e| if let Entry::Blocks(b) = e { Some(b) } else { None })
        .flat_map(|b| b.containers.iter().flat_map(|c| &c.ops))
        .filter_map(|op| if let Op::Replace { block, .. } = op { Some(notes_in(&Arc::new(block.block.clone()))) } else { None })
        .flatten()
        .collect();
    assert_eq!(named.len(), 1, "the draft goes once Ana's note is agreed");
    assert_eq!(note_text(eds[0].co.shared(), named[0]).trim(), "Ana's note", "and names Ana's note, renumbered");
    server.share(&mut eds, 0, &flushed, T0 + 1_000, 1_010);
    settle(&mut server, &mut eds, T0 + 2_000, 2_000);
    agree(&eds);
    let shared = eds[1].co.shared();
    assert_eq!(text_of(shared, 1).split_whitespace().next(), Some("Ana"));
    let (ana_notes, ben_notes) = (notes_in(&shared.body[1]), notes_in(&shared.body[3]));
    assert_eq!(note_text(shared, ana_notes[0]).trim(), "Ana's note");
    assert_eq!(note_text(shared, ben_notes[0]).trim(), "Ben's note");
}

#[test]
fn oversized_paste_after_typing_keeps_the_typing() {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    let a = eds[0].type_at(body(1, 0), "a", 100);
    server.share(&mut eds, 0, &a, T0, 110);
    assert!(entries(&eds[0].type_on("b", 150)).is_empty(), "the second keystroke waits in the draft");
    let typed = eds[0].text(1);
    let big = "x".repeat(MAX_PAYLOAD_BYTES + 1_000);
    let refused = eds[0].submit("text.insert", json!({"text": big}), 200);
    assert!(matches!(refused, Err(WordLiveError::Refused(LiveNotice::TooLarge))));
    assert_eq!(eds[0].text(1), typed, "the paste was taken back, the typing kept");
    settle(&mut server, &mut eds, T0 + 1_000, 1_000);
    agree(&eds);
    assert_eq!(eds[1].text(1), typed, "the typing before the paste reached the room");
}

#[test]
fn leaving_offline_tells_what_was_not_sent() {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    let a = eds[0].type_at(body(1, 0), "Ana ", 100);
    server.share(&mut eds, 0, &a, T0, 110);
    assert!(entries(&eds[0].type_on("more ", 200)).is_empty());
    let unsent = eds[0].text(1);
    eds[0].co.disconnected(300);
    let _ = eds[0].co.leave(400);
    assert_eq!(eds[0].notices(), vec![LiveNotice::NotKept { text: unsent }]);
}

#[test]
fn macros_and_repeat_that_undo_are_refused() {
    let (_server, mut eds) = room(&["Ana", "Ben"]);
    let a = eds[0].type_at(body(1, 0), "Ana ", 100);
    assert_eq!(blocks_entries(&a), 1);
    eds[0].s.macros.insert("back".to_owned(), vec![("edit.undo".to_owned(), json!({}))]);
    let doc = eds[0].s.doc.clone();
    let ran = eds[0].submit("tools.macros", json!({"run": "back"}), 200);
    assert!(matches!(ran, Err(WordLiveError::Refused(LiveNotice::Unshared { ref command })) if command == "tools.macros"));
    assert_eq!(eds[0].s.doc, doc, "the macro did not run");

    eds[0].s.last_command = Some(("edit.undo".to_owned(), json!({})));
    let repeated = eds[0].submit("edit.repeat", json!({}), 300);
    assert!(matches!(repeated, Err(WordLiveError::Refused(LiveNotice::Unshared { ref command })) if command == "edit.repeat"));
    assert_eq!(eds[0].s.doc, doc, "Repeat did not undo");
    assert!(blocks_entries(&eds[0].tick(400)) == 0, "nothing was shared");
}

#[test]
fn read_only_person_cannot_change_the_document() {
    let bytes = file(&base());
    let mut server = DeterministicServer::new();
    let mut ed = Ed::new(&bytes, "Cy");
    server.join_as(&mut ed, 10, false);
    ed.caret(body(1, 0));
    let doc = ed.s.doc.clone();
    let refused = ed.submit("text.insert", json!({"text": "x"}), 100);
    assert!(matches!(refused, Err(WordLiveError::Local(LocalError::ReadOnly))));
    assert_eq!(ed.s.doc, doc);
    assert!(entries(&ed.tick(200)).is_empty());
}

#[test]
fn direct_edit_overtaken_by_the_room_is_reported() {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    let b = eds[1].type_at(body(3, 0), "Ben ", 100);
    // Ana changes her document outside a command, and Ben's entry arrives before she shares it.
    eds[0].s.doc.body[1] = para("changed outside");
    let proposed = server.proposals(&eds[1], &b);
    for p in &proposed {
        let entry = server.order(p, T0);
        server.receive_only(&mut eds[0], &entry, 200);
        server.deliver(&mut eds[1], &entry, 200);
    }
    let ed = &mut eds[0];
    let step = ed.co.sync_outside(&mut ed.s, 300).expect("syncing works");
    assert!(entries(&step.send).is_empty(), "the edit made on an older document is not sent");
    assert_eq!(eds[0].notices(), vec![LiveNotice::NotKept { text: "changed outside".to_owned() }]);
    assert_eq!(eds[0].text(1), "beta paragraph");
    assert_eq!(eds[0].text(3), "Ben delta paragraph");
    settle(&mut server, &mut eds, T0 + 1_000, 1_000);
    agree(&eds);
}

#[test]
fn kept_draft_frame_leaves_before_later_entries() {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    let a = eds[0].type_at(body(1, 0), "a", 100);
    server.share(&mut eds, 0, &a, T0, 110);
    assert!(entries(&eds[0].type_on("b", 150)).is_empty(), "the second keystroke waits in the draft");
    let typed = eds[0].text(1);
    let big = "x".repeat(MAX_PAYLOAD_BYTES + 1_000);
    let refused = eds[0].submit("text.insert", json!({"text": big}), 200);
    assert!(matches!(refused, Err(WordLiveError::Refused(LiveNotice::TooLarge))));
    // No tick: the next command's frames go straight to the room.
    let later = eds[0].type_at(body(3, 0), "c", 250);
    server.share(&mut eds, 0, &later, T0 + 10, 260);
    settle(&mut server, &mut eds, T0 + 1_000, 1_000);
    agree(&eds);
    assert_eq!(eds[1].text(1), typed, "the kept typing reached the room");
    assert_eq!(eds[1].text(3), "cdelta paragraph");
}
#[test]
fn dropped_direct_edit_that_only_removed_text_tells_nothing_empty() {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    let b = eds[1].type_at(body(3, 0), "Ben ", 100);
    eds[0].s.doc.body.remove(1);
    let proposed = server.proposals(&eds[1], &b);
    for p in &proposed {
        let entry = server.order(p, T0);
        server.receive_only(&mut eds[0], &entry, 200);
        server.deliver(&mut eds[1], &entry, 200);
    }
    let ed = &mut eds[0];
    ed.co.sync_outside(&mut ed.s, 300).expect("syncing works");
    let empty: Vec<LiveNotice> = eds[0].notices().into_iter().filter(|n| matches!(n, LiveNotice::NotKept { text } if text.is_empty())).collect();
    assert!(empty.is_empty(), "no notice without text to copy");
    settle(&mut server, &mut eds, T0 + 1_000, 1_000);
    agree(&eds);
}

#[test]
fn a_log_that_was_not_made_on_the_empty_base_is_not_followed() {
    let (mut server, mut eds) = room(&["Ana"]);
    let typed = eds[0].type_at(body(1, 0), "Ana ", 100);
    server.share(&mut eds, 0, &typed, T0, 110);
    let mut late = Ed::on_nothing("Ben");
    server.join(&mut late, 200);
    assert!(late.notices().contains(&LiveNotice::WrongBase));
    assert!(late.co.checkpoint(server.head()).is_err(), "no copy of the wrong document is written");
    assert!(late.tick(60_000).iter().all(|frame| !frame.contains("\"type\":\"entry\"")), "nothing is said about it either");
}

#[test]
fn a_log_made_on_the_empty_base_is_followed() {
    let mut server = DeterministicServer::new();
    let mut eds = vec![Ed::on_nothing("Ana")];
    server.join(&mut eds[0], 10);
    let mut frames = eds[0].type_at(body(0, 0), "first", 100);
    frames.extend(eds[0].submit("text.newParagraph", json!({}), 200).expect("Enter"));
    frames.extend(eds[0].type_on("second", 300));
    frames.extend(eds[0].tick(2_000));
    server.share(&mut eds, 0, &frames, T0, 2_100);
    let mut late = Ed::on_nothing("Ben");
    server.join(&mut late, 3_000);
    assert!(late.notices().is_empty());
    assert_eq!(late.text(1), "second");
    assert!(late.co.checkpoint(server.head()).is_ok());
}

/// A two by two table with `text` in its first cell.
fn table_with(cell: Arc<Block>) -> Arc<Block> {
    let mut table = Table::new(2, 2, 300.0);
    table.rows[0].cells[0].blocks = vec![cell];
    Arc::new(Block::Table(table))
}

/// Puts `block` into the session as a paste does, at body position `at`, and shares it.
fn paste_block(ed: &mut Ed, at: usize, block: Arc<Block>, now: u64) -> Vec<String> {
    ed.s.doc.body.insert(at, block);
    ed.co.sync_outside(&mut ed.s, now).expect("the paste is taken").send
}

/// Every text the person is offered to copy.
fn offered(notices: &[LiveNotice]) -> String {
    notices
        .iter()
        .filter_map(|n| match n {
            LiveNotice::LostRace { text, .. } | LiveNotice::NotKept { text } | LiveNotice::RemovedWithText { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn a_pasted_table_that_loses_a_race_offers_its_cell_text() {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    let ben = eds[1].type_at(body(1, 0), "Ben ", 100);
    eds[0].s.doc.body.remove(1);
    let ana = paste_block(&mut eds[0], 1, table_with(para("words in a cell")), 100);
    server.share(&mut eds, 1, &ben, T0, 110);
    server.share(&mut eds, 0, &ana, T0 + 10, 120);
    let notices = eds[0].notices();
    assert!(offered(&notices).contains("words in a cell"), "{notices:?}");
}

#[test]
fn a_pasted_table_whose_list_was_removed_first_offers_its_text() {
    let (mut server, mut eds) = room(&["Ana", "Ben"]);
    eds[0].caret(body(1, 0));
    let made = eds[0].submit("para.bullets", json!({}), 100).expect("the list is shared");
    server.share(&mut eds, 0, &made, T0, 110);
    let listed = eds[1].s.doc.body[1].clone();
    eds[0].caret(body(0, 0));
    let _ = eds[0].tick(200);
    settle(&mut server, &mut eds, T0 + 200, 300);

    let undone = eds[0].submit("edit.undo", json!({}), 400).expect("Ana's undo");
    let pasted = paste_block(&mut eds[1], 4, table_with(listed), 400);
    eds[1].notices();
    server.share(&mut eds, 0, &undone, T0 + 400, 410);
    server.share(&mut eds, 1, &pasted, T0 + 401, 420);
    let notices = eds[1].notices();
    assert!(!notices.contains(&LiveNotice::RemovedFirst), "text was lost, so it isn't said otherwise: {notices:?}");
    assert!(notices.iter().any(|n| matches!(n, LiveNotice::RemovedWithText { text } if text.contains("beta paragraph"))), "{notices:?}");
}
#[test]
fn leaving_on_a_wrong_base_sends_no_draft_and_offers_it() {
    let (mut server, mut eds) = room(&["Ana"]);
    let mut late = Ed::on_nothing("Ben");
    server.join(&mut late, 20);
    eds.push(late);
    let first = eds[1].type_at(body(0, 0), "my ", 100);
    server.share(&mut eds, 1, &first, T0, 110);
    let _ = eds[1].type_on("words", 120);
    let typed = eds[0].type_at(body(1, 0), "Ana ", 130);
    server.share(&mut eds, 0, &typed, T0 + 10, 140);
    assert!(eds[1].co.wrong_base());
    eds[1].notices();
    let frames = eds[1].co.leave(200);
    assert!(entries(&frames).is_empty(), "nothing made on the wrong document reaches the room");
    let notices = eds[1].notices();
    assert!(offered(&notices).contains("my words"), "{notices:?}");
}
