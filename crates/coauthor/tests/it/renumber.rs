//! Numbers two people chose alike are told apart at apply (D480), and removing a tracked-change
//! record renumbers every editor's runs alike (P9).

use collab_live::ids::IdMaker;
use protocol::live::ParticipantNo;
use serde_json::json;
use wordcraft_coauthor::{Applying, BlockId, BlocksEntry, Container, Entry, Participant, SharedState, apply, build_entry, find_changes};
use wordcraft_doc::{Block, Document, InlineObject, Paragraph, PartKind, Path, Pos, RevisionKind, StoryRef};
use wordcraft_engine::{Selection, Session};

use crate::apply::{ANA, BEN, Room, caret, run, with_clock};

/// Sends `entry` to both editors, which must agree, and checks that its author, applying it
/// again without a stamp on the same agreed state, gets the same document and identities.
fn send(room: &mut Room, who: Participant, stamp: i64, entry: &Entry) {
    let mut author = room.one.clone();
    let waiting = apply(&mut author, entry, Applying { participant: who, stamp_ms: None });
    let applied = room.send(who, stamp, entry);
    assert_eq!(applied.effect, Ok(()));
    assert_eq!(waiting.effect, Ok(()));
    assert_eq!(author.doc, room.one.doc);
    assert_eq!(author.ids, room.one.ids);
    room.one.ids.check_against(&room.one.doc).unwrap();
}

/// Ana's and Ben's entries, both made before either was sent, applied in both orders.
fn either_order(ana: impl Fn(&mut Session), ben: impl Fn(&mut Session), check: impl Fn(&Room, [Participant; 2])) {
    for order in [[ANA, BEN], [BEN, ANA]] {
        let mut room = Room::new();
        let (a, _) = room.edit(ANA, &ana);
        let (b, _) = room.edit(BEN, &ben);
        for (stamp, who) in (0i64..).zip(order) {
            send(&mut room, who, stamp, if who == ANA { &a } else { &b });
        }
        check(&room, order);
    }
}

fn blocks_of(entry: &Entry) -> &BlocksEntry {
    let Entry::Blocks(blocks) = entry else { panic!("not a blocks entry") };
    blocks
}

fn para_at(doc: &Document, index: usize) -> &Paragraph {
    doc.body[index].as_para().unwrap()
}

fn part_text(doc: &Document, part: u32) -> String {
    doc.parts[&part].blocks.iter().filter_map(|b| b.as_para()).map(|p| p.text.replace('\u{fffc}', "")).collect::<Vec<_>>().join("\n")
}

fn parts_of(doc: &Document, kind: PartKind) -> Vec<u32> {
    doc.parts.iter().filter(|(_, p)| p.kind == kind).map(|(id, _)| *id).collect()
}

fn note_ref(p: &Paragraph) -> u32 {
    p.objects.iter().find_map(|o| if let InlineObject::NoteRef { id, .. } = o { Some(*id) } else { None }).unwrap()
}

fn box_story(p: &Paragraph) -> u32 {
    p.objects.iter().find_map(|o| if let InlineObject::Shape { story, .. } = o { *story } else { None }).unwrap()
}

fn comment_anchor(p: &Paragraph) -> u32 {
    p.objects.iter().find_map(|o| if let InlineObject::CommentStart { id } = o { Some(*id) } else { None }).unwrap()
}

fn footnote(at: usize, text: &'static str) -> impl Fn(&mut Session) {
    move |s| {
        caret(s, at, 5);
        run(s, "references.footnote", json!({ "text": text }));
    }
}

#[test]
fn two_people_add_footnotes_at_once_both_survive() {
    // Both choose the same part id.
    let mut room = Room::new();
    let (a, _) = room.edit(ANA, footnote(0, "from Ana"));
    let (b, _) = room.edit(BEN, footnote(1, "from Ben"));
    assert_eq!(blocks_of(&a).parts_created[0].id, blocks_of(&b).parts_created[0].id);

    either_order(footnote(0, "from Ana"), footnote(1, "from Ben"), |room, _| {
        let doc = &room.one.doc;
        assert_eq!(parts_of(doc, PartKind::Footnote).len(), 2);
        let (ana, ben) = (note_ref(para_at(doc, 0)), note_ref(para_at(doc, 1)));
        assert_ne!(ana, ben);
        assert!(part_text(doc, ana).contains("from Ana"), "{}", part_text(doc, ana));
        assert!(part_text(doc, ben).contains("from Ben"), "{}", part_text(doc, ben));
    });
}

fn commented(at: usize, text: &'static str, reply: &'static str) -> impl Fn(&mut Session) {
    move |s| {
        caret(s, at, 1);
        let made = run_for(s, "review.newComment", json!({ "text": text }));
        run(s, "review.reply", json!({ "id": made, "text": reply }));
    }
}

fn run_for(s: &mut Session, command: &str, params: serde_json::Value) -> u64 {
    s.run(command, &params).unwrap()["id"].as_u64().unwrap()
}

#[test]
fn two_comments_with_the_same_id_are_renumbered_with_their_replies() {
    either_order(commented(0, "Ana asks", "Ana adds"), commented(1, "Ben asks", "Ben adds"), |room, _| {
        let doc = &room.one.doc;
        assert_eq!(doc.comments.len(), 4);
        for (at, text, reply) in [(0, "Ana asks", "Ana adds"), (1, "Ben asks", "Ben adds")] {
            let id = comment_anchor(para_at(doc, at));
            assert_eq!(part_text(doc, doc.comments[&id].part), text);
            let replies: Vec<_> = doc.comments.values().filter(|c| c.parent == Some(id)).map(|c| part_text(doc, c.part)).collect();
            assert_eq!(replies, [reply]);
        }
    });
}

fn numbered(at: usize) -> impl Fn(&mut Session) {
    move |s| {
        caret(s, at, 0);
        run(s, "para.numbering", json!({}));
    }
}

#[test]
fn new_list_numbering_ids_do_not_clash() {
    let mut room = Room::new();
    let (a, _) = room.edit(ANA, numbered(0));
    let (b, _) = room.edit(BEN, numbered(1));
    assert!(!blocks_of(&a).numbering.is_empty());
    assert_eq!(blocks_of(&a).numbering, blocks_of(&b).numbering);

    let before = Room::new().one.doc.numbering;
    either_order(numbered(0), numbered(1), |room, _| {
        let numbering = &room.one.doc.numbering;
        assert_eq!(numbering.nums.len(), before.nums.len() + 2);
        assert_eq!(numbering.abstracts.len(), before.abstracts.len() + 2);
        let used: Vec<_> = [0, 1].into_iter().map(|at| para_at(&room.one.doc, at).props.numbering.unwrap().num).collect();
        assert_ne!(used[0], used[1]);
        let abstracts: Vec<_> = used.iter().map(|n| numbering.nums.iter().find(|m| m.id == *n).unwrap().abstract_id).collect();
        assert_ne!(abstracts[0], abstracts[1]);
        assert!(abstracts.iter().all(|a| numbering.abstracts.iter().filter(|b| b.id == *a).count() == 1));
    });
}

fn tracked(at: usize, author: &'static str, text: &'static str) -> impl Fn(&mut Session) {
    move |s| {
        s.author = author.into();
        s.doc.settings.track_changes = true;
        caret(s, at, 0);
        run(s, "text.insert", json!({ "text": text }));
    }
}

/// The author of the tracked insertion at the start of body paragraph `at`.
fn inserted_by(doc: &Document, at: usize) -> Option<&str> {
    let revision = para_at(doc, at).runs.first()?.props.ins?;
    let record = &doc.revisions[revision as usize];
    assert_eq!(record.kind, RevisionKind::Insert);
    Some(&record.author)
}

#[test]
fn tracked_insertions_by_two_people_keep_both_authors() {
    either_order(tracked(0, "Ana", "one "), tracked(1, "Ben", "two "), |room, _| {
        assert_eq!(room.one.doc.revisions.len(), 2);
        assert_eq!(inserted_by(&room.one.doc, 0), Some("Ana"));
        assert_eq!(inserted_by(&room.one.doc, 1), Some("Ben"));
    });
}

#[test]
fn accepting_one_change_renumbers_locally_and_identically() {
    let mut room = Room::new();
    let (x, _) = room.edit(ANA, tracked(0, "Ana", "one "));
    send(&mut room, ANA, 0, &x);
    let (y, _) = room.edit(BEN, tracked(1, "Ben", "two "));
    send(&mut room, BEN, 1, &y);
    let (ana, ben) = (room.one.ids.revision_id(0).unwrap(), room.one.ids.revision_id(1).unwrap());
    assert_eq!((ana.0, ben.0), (ANA, BEN));
    let theirs = room.body(1);

    // Ana accepts their own change and drops its record, as Accept All does. The record's number
    // shifts down in Ben's paragraph, which is not Ana's to send.
    let (accept, shown) = room.edit(ANA, |s| {
        caret(s, 0, 2);
        run(s, "review.accept", json!({}));
        s.doc.revisions.remove(0);
        let Block::Para(p) = std::sync::Arc::make_mut(&mut s.doc.body[1]) else { panic!("no paragraph") };
        p.runs[0].props.ins = Some(0);
        p.touch();
    });
    let entry = blocks_of(&accept);
    assert_eq!(entry.revisions_removed, [ana]);
    let named: Vec<BlockId> = entry
        .containers
        .iter()
        .flat_map(|c| &c.ops)
        .filter_map(|op| match op {
            wordcraft_coauthor::Op::Replace { id, .. } | wordcraft_coauthor::Op::Remove { id, .. } => Some(*id),
            wordcraft_coauthor::Op::Insert { .. } => None,
        })
        .collect();
    assert_eq!(named, [room.body(0)]);
    assert!(!named.contains(&theirs));
    send(&mut room, ANA, 2, &accept);
    assert_eq!(room.one.doc, shown);
    assert_eq!(room.one.doc.revisions.len(), 1);
    assert_eq!(room.one.ids.revision_id(0), Some(ben));
    assert_eq!(para_at(&room.one.doc, 1).runs[0].props.ins, Some(0));
    assert_eq!(inserted_by(&room.one.doc, 1), Some("Ben"));
    assert_eq!(room.one.holds.holder(theirs), Some(BEN));
}

#[test]
fn a_record_another_block_still_names_is_kept() {
    let mut room = Room::new();
    let (x, _) = room.edit(ANA, tracked(0, "Ana", "one "));
    send(&mut room, ANA, 0, &x);
    // A removal that leaves the run naming the record where it was.
    let ana = room.one.ids.revision_id(0).unwrap();
    let removal = Entry::Blocks(Box::new(BlocksEntry { author: "Ben".into(), revisions_removed: vec![ana], ..BlocksEntry::default() }));
    let before = room.one.clone();
    send(&mut room, BEN, 1, &removal);
    assert_eq!(room.one.doc, before.doc);
    assert_eq!(room.one.ids, before.ids);
}

#[test]
fn a_lost_race_leaves_no_orphan_footnote() {
    let mut room = Room::new();
    let (a, _) = room.edit(ANA, footnote(0, "from Ana"));
    let (b, _) = room.edit(BEN, footnote(0, "from Ben"));
    send(&mut room, ANA, 0, &a);
    let before = room.one.clone();
    assert!(room.send(BEN, 40_000, &b).effect.is_err());
    assert_eq!(room.one, with_clock(before, 40_000));
    assert_eq!(parts_of(&room.one.doc, PartKind::Footnote).len(), 1);
}

fn header(text: &'static str) -> impl Fn(&mut Session) {
    move |s| run(s, "insert.header", json!({ "text": text }))
}

#[test]
fn two_headers_made_at_once_are_two_parts() {
    either_order(header("Ana's header"), header("Ben's header"), |room, order| {
        let doc = &room.one.doc;
        let mut texts: Vec<_> = parts_of(doc, PartKind::Header).into_iter().map(|id| part_text(doc, id)).collect();
        texts.sort();
        assert_eq!(texts, ["Ana's header", "Ben's header"]);
        // The section's reference follows the later entry's part.
        let later = if order[1] == ANA { "Ana's header" } else { "Ben's header" };
        assert_eq!(part_text(doc, doc.last_section.headers.default.unwrap()), later);
    });
}

fn text_box(at: usize, text: &'static str) -> impl Fn(&mut Session) {
    move |s| {
        caret(s, at, 0);
        run(s, "insert.textBox", json!({ "text": text }));
    }
}

#[test]
fn two_text_boxes_made_at_once_keep_their_own_stories() {
    either_order(text_box(0, "Ana's box"), text_box(1, "Ben's box"), |room, _| {
        let doc = &room.one.doc;
        assert_eq!(parts_of(doc, PartKind::TextBox).len(), 2);
        assert_eq!(part_text(doc, box_story(para_at(doc, 0))), "Ana's box");
        assert_eq!(part_text(doc, box_story(para_at(doc, 1))), "Ben's box");
    });
}

/// An entry Ana makes on `state`, which may be ahead of the room by entries not yet sent.
fn made_on(room: &mut Room, state: &SharedState, edit: impl FnOnce(&mut Session)) -> Entry {
    let mut s = Session::new(state.doc.clone());
    edit(&mut s);
    let (change, _) = find_changes(&state.doc, &s.doc, &state.ids);
    let maker = room.makers.entry(ANA).or_insert_with(|| IdMaker::new(ParticipantNo(ANA)));
    build_entry(state, &s.doc, &change, "person 1", ANA, &mut |n| maker.take(n)).unwrap()
}

#[test]
fn an_insert_at_the_start_of_a_renumbered_part_follows_it() {
    let mut room = Room::new();
    let (first, _) = room.edit(ANA, header("Ana's header"));
    let mut ahead = room.one.clone();
    assert!(apply(&mut ahead, &first, Applying { participant: ANA, stamp_ms: None }).effect.is_ok());
    let part = blocks_of(&first).parts_created[0].id;
    let second = made_on(&mut room, &ahead, |s| {
        s.doc.parts.get_mut(&part).unwrap().blocks.insert(0, wordcraft_doc::para_block(Paragraph::with_text("above", Default::default())));
    });

    let (bens, _) = room.edit(BEN, header("Ben's header"));
    send(&mut room, BEN, 0, &bens);
    send(&mut room, ANA, 1, &first);
    send(&mut room, ANA, 2, &second);
    let mut texts: Vec<_> = parts_of(&room.one.doc, PartKind::Header).into_iter().map(|id| part_text(&room.one.doc, id)).collect();
    texts.sort();
    assert_eq!(texts, ["Ben's header", "above\nAna's header"]);
}

#[test]
fn an_insert_at_the_start_of_a_cell_follows_its_row() {
    let mut room = Room::new();
    let table = room.body(3);
    let cell = |row| Container::Cell { table, row, cell: 0 };
    let witness = room.one.ids.id_at(&cell(1), 0).unwrap();
    let (insert, _) = room.edit(ANA, |s| {
        let Block::Table(t) = std::sync::Arc::make_mut(&mut s.doc.body[3]) else { panic!("no table") };
        t.rows[1].cells[0].blocks.insert(0, wordcraft_doc::para_block(Paragraph::with_text("above", Default::default())));
    });
    let (row, _) = room.edit(BEN, |s| {
        s.sel = Selection::caret(Pos::new(StoryRef::Body, Path(vec![3, 0, 0, 0]), 0));
        run(s, "table.insertRowBelow", json!({}));
    });
    send(&mut room, BEN, 0, &row);
    send(&mut room, ANA, 1, &insert);
    assert_eq!(room.one.ids.locate(witness), Some((cell(2), 1)));
    let above = room.one.ids.id_at(&cell(2), 0).unwrap();
    assert_eq!(above.0, ANA);
}
