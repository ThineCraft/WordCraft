//! Two editors start from one base and apply the same entries in log order.

use std::collections::BTreeMap;
use std::sync::Arc;

use collab_live::ids::IdMaker;
use protocol::live::ParticipantNo;
use serde_json::{Value, json};
use wordcraft_coauthor::{
    Applied, Applying, BlockId, BlocksEntry, Container, ContainerOps, Entry, NewPart, NoEffect, Op, Participant, SharedState, WireBlock, apply,
    build_entry, decode, encode, find_changes,
};
use wordcraft_doc::{Block, CharProps, Document, Paragraph, PartKind, Path, Pos, StoryRef, Table, TextBody, para_block};
use wordcraft_engine::{Selection, Session};

pub(crate) const ANA: Participant = 1;
pub(crate) const BEN: Participant = 2;

pub(crate) fn para(text: &str) -> Arc<Block> {
    para_block(Paragraph::with_text(text, CharProps::default()))
}

/// Three paragraphs, a two by two table, a last paragraph.
pub(crate) fn base() -> Document {
    let mut d = Document::new();
    let mut table = Table::new(2, 2, 300.0);
    for (r, row) in table.rows.iter_mut().enumerate() {
        for (c, cell) in row.cells.iter_mut().enumerate() {
            cell.blocks = vec![para(&format!("cell {r}{c}"))];
        }
    }
    d.body = vec![para("alpha paragraph"), para("beta paragraph"), para("gamma paragraph"), Arc::new(Block::Table(table)), para("delta paragraph")];
    d
}

/// Two editors of one room, and each participant's identity maker.
pub(crate) struct Room {
    pub(crate) one: SharedState,
    pub(crate) two: SharedState,
    pub(crate) makers: BTreeMap<Participant, IdMaker>,
}

impl Room {
    pub(crate) fn new() -> Room {
        let one = SharedState::from_base(base()).unwrap();
        Room { two: one.clone(), one, makers: BTreeMap::new() }
    }

    /// The entry `who` makes by running `edit` on what is shown on the first editor.
    pub(crate) fn edit(&mut self, who: Participant, edit: impl FnOnce(&mut Session)) -> (Entry, Document) {
        let mut s = Session::new(self.one.doc.clone());
        edit(&mut s);
        let (change, _) = find_changes(&self.one.doc, &s.doc, &self.one.ids);
        let maker = self.makers.entry(who).or_insert_with(|| IdMaker::new(ParticipantNo(who)));
        let entry = build_entry(&self.one, &s.doc, &change, &format!("person {who}"), who, &mut |n| maker.take(n)).unwrap();
        (entry, s.doc)
    }

    /// Sends `entry` through the log, stamped `stamp`, to both editors; they must agree.
    pub(crate) fn send(&mut self, who: Participant, stamp: i64, entry: &Entry) -> Applied {
        let entry = decode(&encode(entry).unwrap()).unwrap();
        let applying = Applying { participant: who, stamp_ms: Some(stamp) };
        let one = apply(&mut self.one, &entry, applying);
        let two = apply(&mut self.two, &entry, applying);
        assert_eq!(one, two);
        assert_eq!(self.one, self.two);
        one
    }

    pub(crate) fn body(&self, index: u32) -> BlockId {
        self.one.ids.id_at(&Container::Body, index).unwrap()
    }

    fn holder(&self, id: BlockId) -> Option<Participant> {
        self.one.holds.holder(id)
    }
}

/// `before` with the log's clock at `stamp`: all that an entry with no effect changes.
pub(crate) fn with_clock(before: SharedState, stamp: i64) -> SharedState {
    SharedState { last_stamp_ms: stamp, ..before }
}

pub(crate) fn run(s: &mut Session, command: &str, params: Value) {
    s.run(command, &params).unwrap_or_else(|e| panic!("{command}: {e}"));
}

pub(crate) fn caret(s: &mut Session, block: usize, off: usize) {
    s.sel = Selection::caret(Pos::body(block, off));
}

fn hold(ids: &[BlockId]) -> Entry {
    Entry::Hold { blocks: ids.to_vec() }
}

fn type_in(block: usize, text: &'static str) -> impl FnOnce(&mut Session) {
    move |s| {
        caret(s, block, 0);
        run(s, "text.insert", json!({ "text": text }));
    }
}

#[test]
fn first_hold_in_log_order_wins() {
    let mut room = Room::new();
    let x = room.body(1);
    assert!(room.send(ANA, 0, &hold(&[x])).effect.is_ok());
    let second = room.send(BEN, 10, &hold(&[x]));
    assert_eq!(second.effect, Err(NoEffect::HeldByOther { block: x, holder: ANA }));
    assert!(second.read_stamp);
    assert_eq!(room.holder(x), Some(ANA));
}

#[test]
fn hold_is_refused_while_fresh_and_taken_after_30_s_of_log_time() {
    let mut room = Room::new();
    let x = room.body(1);
    room.send(ANA, 0, &hold(&[x]));
    assert!(room.send(BEN, 29_999, &hold(&[x])).effect.is_err());
    assert_eq!(room.holder(x), Some(ANA));
    assert!(room.send(BEN, 30_000, &hold(&[x])).effect.is_ok());
    assert_eq!(room.holder(x), Some(BEN));
}

#[test]
fn keep_extends_the_hold() {
    let mut room = Room::new();
    let x = room.body(1);
    room.send(ANA, 0, &hold(&[x]));
    assert!(room.send(ANA, 20_000, &Entry::Keep).effect.is_ok());
    assert!(room.send(BEN, 30_000, &hold(&[x])).effect.is_err());
    assert!(room.send(BEN, 50_000, &hold(&[x])).effect.is_ok());
    // A keep from someone who holds nothing does nothing.
    assert_eq!(room.send(ANA, 50_001, &Entry::Keep).effect, Err(NoEffect::NotHolder));
}

#[test]
fn release_by_another_does_nothing() {
    let mut room = Room::new();
    let x = room.body(1);
    room.send(ANA, 0, &hold(&[x]));
    let release = Entry::Release { blocks: vec![x] };
    assert_eq!(room.send(BEN, 1, &release).effect, Err(NoEffect::NotHolder));
    assert_eq!(room.holder(x), Some(ANA));
    assert!(room.send(ANA, 2, &release).effect.is_ok());
    assert_eq!(room.holder(x), None);
}

#[test]
fn blocks_entry_is_all_or_nothing() {
    let mut room = Room::new();
    let (first, middle, last) = (room.body(0), room.body(1), room.body(2));
    room.send(BEN, 0, &hold(&[middle]));
    let (entry, _) = room.edit(ANA, |s| {
        for (i, text) in ["one", "two", "three"].into_iter().enumerate() {
            s.doc.body[i] = para(text);
        }
    });
    let Entry::Blocks(blocks) = &entry else { panic!("not a blocks entry") };
    assert_eq!(blocks.containers[0].ops.len(), 3);
    let before = room.one.clone();
    let applied = room.send(ANA, 1_000, &entry);
    assert_eq!(applied.effect, Err(NoEffect::HeldByOther { block: middle, holder: BEN }));
    assert_eq!(room.one, with_clock(before, 1_000));
    assert!([first, middle, last].iter().all(|id| room.one.ids.version(*id) == 0));
}

#[test]
fn stale_version_has_no_effect() {
    let mut room = Room::new();
    let x = room.body(0);
    // A makes a change and goes offline; B's change to the same paragraph lands first.
    let (late, _) = room.edit(ANA, type_in(0, "Ana "));
    let (early, _) = room.edit(BEN, type_in(0, "Ben "));
    assert!(room.send(BEN, 0, &early).effect.is_ok());
    assert_eq!(room.one.ids.version(x), 1);
    let before = room.one.clone();
    // Long after, when B's hold is stale.
    let applied = room.send(ANA, 40_000, &late);
    assert_eq!(applied.effect, Err(NoEffect::VersionChanged { block: x }));
    assert_eq!(room.one, with_clock(before, 40_000));
    assert!(room.one.doc.body[0].as_para().unwrap().text.starts_with("Ben "));
}

#[test]
fn insert_after_a_removed_anchor_has_no_effect() {
    let mut room = Room::new();
    let anchor = room.body(2);
    let (insert, _) = room.edit(ANA, |s| s.doc.body.insert(3, para("new after gamma")));
    let (remove, _) = room.edit(BEN, |s| {
        s.doc.body.remove(2);
    });
    let Entry::Blocks(blocks) = &insert else { panic!("not a blocks entry") };
    assert!(matches!(blocks.containers[0].ops[..], [Op::Insert { after: Some(a), .. }] if a == anchor));
    assert!(room.send(BEN, 0, &remove).effect.is_ok());
    let before = room.one.clone();
    assert_eq!(room.send(ANA, 1, &insert).effect, Err(NoEffect::MissingAnchor { block: anchor }));
    assert_eq!(room.one, with_clock(before, 1));
}

#[test]
fn table_structure_needs_every_cell_paragraph_free_or_own() {
    let mut room = Room::new();
    let table = room.body(3);
    let corner = room.one.ids.id_at(&Container::Cell { table, row: 0, cell: 0 }, 0).unwrap();
    room.send(BEN, 0, &hold(&[corner]));
    let add_row = |s: &mut Session| {
        s.sel = Selection::caret(Pos::new(StoryRef::Body, Path(vec![3, 1, 1, 0]), 0));
        run(s, "table.insertRowBelow", json!({}));
    };
    let (entry, _) = room.edit(ANA, add_row);
    let before = room.one.clone();
    let refused = room.send(ANA, 1_000, &entry);
    assert_eq!(refused.effect, Err(NoEffect::HeldByOther { block: corner, holder: BEN }));
    assert!(refused.read_stamp);
    assert_eq!(room.one, with_clock(before, 1_000));

    room.send(BEN, 2_000, &Entry::Release { blocks: vec![corner] });
    let (entry, shown) = room.edit(ANA, add_row);
    assert!(room.send(ANA, 3_000, &entry).effect.is_ok());
    assert_eq!(room.one.doc, shown);
    assert_eq!(room.one.ids.version(table), 1);
    // The cell paragraphs keep their identities; the new row's are Ana's.
    assert_eq!(room.one.ids.id_at(&Container::Cell { table, row: 0, cell: 0 }, 0), Some(corner));
    let new_row = room.one.ids.id_at(&Container::Cell { table, row: 2, cell: 0 }, 0).unwrap();
    assert_eq!(new_row.0, ANA);
    room.one.ids.check_against(&room.one.doc).unwrap();
}

#[test]
fn typing_in_a_held_paragraph_moves_the_log_clock_and_no_sign_of_life() {
    let mut room = Room::new();
    let (first, _) = room.edit(ANA, type_in(1, "a"));
    let taking = room.send(ANA, 0, &first);
    assert!(taking.effect.is_ok() && taking.read_stamp, "the first edit takes the hold");
    assert_eq!(room.holder(room.body(1)), Some(ANA));

    let (more, _) = room.edit(ANA, type_in(1, "b"));
    let more = decode(&encode(&more).unwrap()).unwrap();
    // The author applies it while it waits, then again with its stamp; the others only then.
    let mut waiting = room.one.clone();
    let shown = apply(&mut waiting, &more, Applying { participant: ANA, stamp_ms: None });
    assert!(shown.effect.is_ok() && shown.read_stamp, "so the author applies it again");
    let alive = room.one.holds.alive_ms.clone();
    let sent = room.send(ANA, 5_000, &more);
    assert!(sent.effect.is_ok());
    assert_eq!((room.one.last_stamp_ms, room.one.modified_stamp_ms), (5_000, 5_000));
    assert_eq!(room.one.holds.alive_ms, alive);
    // Apart from the stamps, what the author showed while it waited is what everyone has.
    assert_eq!(SharedState { last_stamp_ms: 5_000, modified_stamp_ms: 5_000, ..waiting }, room.one);
}
#[test]
fn split_and_join_give_the_same_document_on_both_editors() {
    let mut room = Room::new();
    let length = room.one.doc.body.len();
    let (split, shown) = room.edit(ANA, |s| {
        caret(s, 1, 4);
        run(s, "text.newParagraph", json!({}));
    });
    assert!(room.send(ANA, 0, &split).effect.is_ok());
    assert_eq!(room.one.doc, shown);
    assert_eq!(room.one.doc.body.len(), length + 1);

    let (join, shown) = room.edit(ANA, |s| {
        caret(s, 2, 0);
        run(s, "text.backspace", json!({}));
    });
    assert!(room.send(ANA, 1, &join).effect.is_ok());
    assert_eq!(room.one.doc, shown);
    assert_eq!(room.one.doc.body.len(), length);
    room.one.ids.check_against(&room.one.doc).unwrap();
}

#[test]
fn new_paragraph_is_held_by_its_maker() {
    let mut room = Room::new();
    let (split, _) = room.edit(ANA, |s| {
        caret(s, 1, 4);
        run(s, "text.newParagraph", json!({}));
    });
    room.send(ANA, 0, &split);
    let made = room.body(2);
    assert_eq!(made.0, ANA);
    assert_eq!(room.holder(made), Some(ANA));
    assert_eq!(room.two.holds.holder(made), Some(ANA));
    // So someone else cannot type in it.
    let (theirs, _) = room.edit(BEN, type_in(2, "x"));
    assert_eq!(room.send(BEN, 1, &theirs).effect, Err(NoEffect::HeldByOther { block: made, holder: ANA }));
}

#[test]
fn a_removed_identity_is_never_used_again() {
    let mut room = Room::new();
    let (split, _) = room.edit(ANA, |s| {
        caret(s, 1, 4);
        run(s, "text.newParagraph", json!({}));
    });
    room.send(ANA, 0, &split);
    let made = room.body(2);
    let (remove, _) = room.edit(ANA, |s| {
        s.doc.body.remove(2);
    });
    assert!(room.send(ANA, 1, &remove).effect.is_ok());
    // Putting the same identity back, here or in a table cell, is refused.
    let table = room.body(3);
    for container in [Container::Body, Container::Cell { table, row: 0, cell: 0 }] {
        let again = Entry::Blocks(Box::new(BlocksEntry {
            author: "person 1".into(),
            containers: vec![ContainerOps {
                container,
                first: None,
                ops: vec![Op::Insert { after: None, blocks: vec![(made, WireBlock { block: (*para("back")).clone(), nested: Vec::new() })] }],
            }],
            ..BlocksEntry::default()
        }));
        assert!(matches!(room.send(ANA, 2, &again).effect, Err(NoEffect::Invalid(_))), "{container:?}");
    }
}

fn wire_para(text: &str) -> WireBlock {
    WireBlock { block: (*para(text)).clone(), nested: Vec::new() }
}

fn by_hand(containers: Vec<ContainerOps>, parts_created: Vec<NewPart>, holds: Vec<BlockId>) -> Entry {
    Entry::Blocks(Box::new(BlocksEntry { author: "person 1".into(), holds, containers, parts_created, ..BlocksEntry::default() }))
}

fn body_ops(ops: Vec<Op>) -> Vec<ContainerOps> {
    vec![ContainerOps { container: Container::Body, first: None, ops }]
}

#[test]
fn a_new_part_and_an_inserted_paragraph_apply_whatever_their_identity_order() {
    let mut room = Room::new();
    // A real edit that both inserts a paragraph and makes a footnote: the body's new paragraph
    // gets the lower identity, but parts are made first.
    let (entry, shown) = room.edit(ANA, |s| {
        caret(s, 0, 5);
        run(s, "text.newParagraph", json!({}));
        run(s, "references.footnote", json!({}));
    });
    let Entry::Blocks(blocks) = &entry else { panic!("not a blocks entry") };
    assert!(!blocks.parts_created.is_empty() && blocks.containers[0].ops.iter().any(|op| matches!(op, Op::Insert { .. })), "{blocks:?}");
    assert!(room.send(ANA, 0, &entry).effect.is_ok());
    assert_eq!(room.one.doc, shown);
    room.one.ids.check_against(&room.one.doc).unwrap();

    // The same by hand.
    let anchor = room.body(1);
    let (low, high) = (BlockId(ANA, 1_000), BlockId(ANA, 1_001));
    let insert = Op::Insert { after: Some(anchor), blocks: vec![(low, wire_para("inserted"))] };
    let part = NewPart { id: 900, kind: PartKind::Footnote, body: TextBody::default(), blocks: vec![(high, wire_para("note"))] };
    assert!(room.send(ANA, 1, &by_hand(body_ops(vec![insert]), vec![part], Vec::new())).effect.is_ok());
    assert_eq!(room.one.ids.locate(low), Some((Container::Body, 2)));
    assert_eq!(room.one.ids.locate(high), Some((Container::Part(900), 0)));
}
#[test]
fn every_paragraph_an_entry_changes_needs_its_hold_whatever_holds_names() {
    let mut room = Room::new();
    let (theirs, free) = (room.body(1), room.body(2));
    room.send(BEN, 0, &hold(&[theirs]));
    let replace = |id| Op::Replace { id, base_version: 0, block: Box::new(wire_para("changed")) };
    let before = room.one.clone();
    let refused = room.send(ANA, 1_000, &by_hand(body_ops(vec![replace(theirs)]), Vec::new(), Vec::new()));
    assert_eq!(refused.effect, Err(NoEffect::HeldByOther { block: theirs, holder: BEN }));
    assert_eq!(room.one, with_clock(before, 1_000));
    // `holds` may name only paragraphs the entry changes.
    let naming_another = by_hand(body_ops(vec![replace(free)]), Vec::new(), vec![room.body(0)]);
    assert!(matches!(room.send(ANA, 1_500, &naming_another).effect, Err(NoEffect::Invalid(_))));
    let naming_a_table = by_hand(body_ops(vec![replace(free)]), Vec::new(), vec![room.body(3)]);
    assert!(matches!(room.send(ANA, 1_600, &naming_a_table).effect, Err(NoEffect::Invalid(_))));
    // A free paragraph the entry changes becomes the sender's though `holds` leaves it out.
    let taking = room.send(ANA, 2_000, &by_hand(body_ops(vec![replace(free)]), Vec::new(), Vec::new()));
    assert!(taking.effect.is_ok() && taking.read_stamp);
    assert_eq!(room.holder(free), Some(ANA));
}

#[test]
fn an_insert_may_follow_a_block_the_same_entry_made() {
    let mut room = Room::new();
    let (pasted, shown) = room.edit(ANA, |s| {
        caret(s, 1, 4);
        run(s, "edit.pasteText", json!({ "text": "first pasted\nsecond pasted\nthird" }));
    });
    assert!(room.send(ANA, 0, &pasted).effect.is_ok());
    assert_eq!(room.one.doc, shown);

    let anchor = room.body(0);
    let (first, second) = (BlockId(ANA, 100), BlockId(ANA, 101));
    let chained = by_hand(
        body_ops(vec![
            Op::Insert { after: Some(anchor), blocks: vec![(first, wire_para("one"))] },
            Op::Insert { after: Some(first), blocks: vec![(second, wire_para("two"))] },
        ]),
        Vec::new(),
        Vec::new(),
    );
    assert!(room.send(ANA, 1, &chained).effect.is_ok());
    assert_eq!((room.body(1), room.body(2)), (first, second));
}

#[test]
fn style_sheet_flags_travel() {
    let mut room = Room::new();
    let present = !room.one.doc.styles.default_para_present;
    let (entry, shown) = room.edit(ANA, |s| {
        let sheet = Arc::make_mut(&mut s.doc.styles);
        sheet.default_para_present = present;
        sheet.latent_styles = Some("<w:latentStyles w:count=\"1\"/>".into());
    });
    assert!(room.send(ANA, 0, &entry).effect.is_ok());
    assert_eq!(room.one.doc.styles.default_para_present, present);
    assert_eq!(room.one.doc, shown);
}
