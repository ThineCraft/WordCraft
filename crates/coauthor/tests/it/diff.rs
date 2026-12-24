use std::sync::Arc;

use serde_json::{Value, json};
use wordcraft_coauthor::{BlockId, BlockOp, Change, Container, DiffStats, DocIds, DocPartKind, find_changes, unshareable};
use wordcraft_doc::{Block, CharProps, Document, Paragraph, PartKind, Path, Pos, StoryRef, Table, para_block};
use wordcraft_engine::{Selection, Session};

fn para(text: &str) -> Arc<Block> {
    para_block(Paragraph::with_text(text, CharProps::default()))
}

/// Three paragraphs, a two by two table, a last paragraph. Identities are 0, 1, 2 for the
/// paragraphs, 3 for the table, then the cells, then the last paragraph.
fn base() -> Document {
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

fn id(ids: &DocIds, index: u32) -> BlockId {
    ids.id_at(&Container::Body, index).unwrap()
}

fn run(s: &mut Session, command: &str, params: Value) {
    s.run(command, &params).unwrap_or_else(|e| panic!("{command}: {e}"));
}

fn caret(s: &mut Session, block: usize, off: usize) {
    s.sel = Selection::caret(Pos::body(block, off));
}

fn select(s: &mut Session, from: Pos, to: Pos) {
    s.sel = Selection { anchor: from, focus: to };
}

/// What `commands` did to `s`, with the identities of the document before them.
fn changes(s: &mut Session, commands: impl FnOnce(&mut Session)) -> (Change, DiffStats, DocIds) {
    let before = s.doc.clone();
    let ids = DocIds::number_base(&before);
    commands(s);
    let (change, stats) = find_changes(&before, &s.doc, &ids);
    (change, stats, ids)
}

fn body_ops(change: &Change) -> &[BlockOp] {
    assert_eq!(change.containers.len(), 1, "{change:?}");
    assert_eq!(change.containers[0].container, Container::Body);
    &change.containers[0].ops
}

fn replaced(op: &BlockOp) -> BlockId {
    match op {
        BlockOp::Replace { id, .. } => *id,
        other => panic!("not a replace: {other:?}"),
    }
}

#[test]
fn typing_touches_one_paragraph() {
    let mut s = Session::new(base());
    caret(&mut s, 1, 4);
    let (change, stats, ids) = changes(&mut s, |s| run(s, "text.insert", json!({"text": "x"})));
    assert_eq!(change.touched().into_iter().collect::<Vec<_>>(), [id(&ids, 1)]);
    assert_eq!(replaced(&body_ops(&change)[0]), id(&ids, 1));
    assert!(!change.touches_table_structure() && change.parts_created.is_empty() && !change.revisions_changed);
    assert_eq!(stats.value_compares, 1);
}

#[test]
fn enter_mid_paragraph_is_replace_plus_insert() {
    let mut s = Session::new(base());
    caret(&mut s, 1, 4);
    let (change, _, ids) = changes(&mut s, |s| run(s, "text.newParagraph", json!({})));
    match body_ops(&change) {
        [BlockOp::Replace { id: first, .. }, BlockOp::Insert { after, blocks }] => {
            assert_eq!(*first, id(&ids, 1));
            assert_eq!(*after, Some(id(&ids, 1)));
            assert_eq!(blocks.len(), 1);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn backspace_at_start_is_replace_plus_remove() {
    let mut s = Session::new(base());
    caret(&mut s, 1, 0);
    let (change, _, ids) = changes(&mut s, |s| run(s, "text.backspace", json!({})));
    assert_eq!(body_ops(&change).len(), 2);
    assert_eq!(replaced(&body_ops(&change)[0]), id(&ids, 0));
    assert_eq!(body_ops(&change)[1], BlockOp::Remove { id: id(&ids, 1) });
}

#[test]
fn delete_across_three_paragraphs_touches_three() {
    let mut s = Session::new(base());
    select(&mut s, Pos::body(0, 2), Pos::body(2, 3));
    let (change, _, ids) = changes(&mut s, |s| run(s, "text.delete", json!({})));
    assert_eq!(change.touched().into_iter().collect::<Vec<_>>(), [id(&ids, 0), id(&ids, 1), id(&ids, 2)]);
}

#[test]
fn deleting_one_paragraph_and_editing_a_later_one_keeps_identities() {
    let mut s = Session::new(base());
    let (change, _, ids) = changes(&mut s, |s| {
        s.doc.body.remove(1);
        caret(s, 3, 0);
        run(s, "text.insert", json!({"text": "x"}));
    });
    // Gamma and the table, which moved up between the two, are not mentioned.
    assert_eq!(change.touched().into_iter().collect::<Vec<_>>(), [id(&ids, 1), id(&ids, 4)], "{change:?}");
    assert!(body_ops(&change).contains(&BlockOp::Remove { id: id(&ids, 1) }));
}
#[test]
fn a_moved_block_does_not_unanchor_the_others() {
    let before = base();
    let ids = DocIds::number_base(&before);
    let mut after = before.clone();
    let first = after.body.remove(0);
    after.body.push(first);
    let (change, _) = find_changes(&before, &after, &ids);
    match body_ops(&change) {
        [BlockOp::Remove { id: gone }, BlockOp::Insert { blocks, .. }] => {
            assert_eq!(*gone, id(&ids, 0));
            assert_eq!(blocks.len(), 1);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn typing_in_a_cell_is_a_cell_change_not_a_table_change() {
    let mut s = Session::new(base());
    s.sel = Selection::caret(Pos::new(StoryRef::Body, Path(vec![3, 1, 0, 0]), 2));
    let (change, stats, ids) = changes(&mut s, |s| run(s, "text.insert", json!({"text": "x"})));
    assert_eq!(change.containers.len(), 1);
    let cell = Container::Cell { table: id(&ids, 3), row: 1, cell: 0 };
    assert_eq!(change.containers[0].container, cell);
    assert_eq!(replaced(&change.containers[0].ops[0]), ids.id_at(&cell, 0).unwrap());
    assert!(!change.touches_table_structure());
    assert_eq!(stats.value_compares, 1);
}

#[test]
fn adding_a_row_is_a_table_structure_replace() {
    let mut s = Session::new(base());
    s.sel = Selection::caret(Pos::new(StoryRef::Body, Path(vec![3, 0, 0, 0]), 0));
    let (change, _, ids) = changes(&mut s, |s| run(s, "table.insertRowBelow", json!({})));
    assert!(change.touches_table_structure());
    assert!(matches!(body_ops(&change), [BlockOp::Replace { id: table, table_structure: true, .. }] if *table == id(&ids, 3)));
}

#[test]
fn inserting_a_footnote_creates_a_part_and_touches_its_anchor() {
    let mut s = Session::new(base());
    caret(&mut s, 1, 4);
    let (change, _, ids) = changes(&mut s, |s| run(s, "references.footnote", json!({})));
    assert_eq!(change.parts_created.len(), 1);
    assert_eq!(s.doc.parts[&change.parts_created[0]].kind, PartKind::Footnote);
    assert!(change.touched().contains(&id(&ids, 1)));
}

#[test]
fn a_comment_and_a_style_change_are_named() {
    let mut s = Session::new(base());
    select(&mut s, Pos::body(1, 0), Pos::body(1, 4));
    let (change, _, _) = changes(&mut s, |s| run(s, "review.newComment", json!({"text": "why?"})));
    assert_eq!(change.comments_changed.len(), 1);
    let (change, _, _) = changes(&mut s, |s| run(s, "review.deleteComment", json!({})));
    assert_eq!(change.comments_removed.len(), 1);
    assert_eq!(change.parts_removed.len(), 1);

    let before = s.doc.clone();
    let mut after = before.clone();
    Arc::make_mut(&mut after.styles).default_para_present = !after.styles.default_para_present;
    let (change, _) = find_changes(&before, &after, &DocIds::number_base(&before));
    assert_eq!(change.doc_parts, [DocPartKind::Styles]);
}

#[test]
fn what_no_change_carries_is_flagged() {
    let before = base();
    let mut after = before.clone();
    assert!(!unshareable(&before, &after));
    after.passthrough.insert("custom".into(), Arc::new(vec![1]));
    assert!(unshareable(&before, &after));
}

#[test]
fn accept_all_reports_no_index_only_changes() {
    let mut s = Session::new(base());
    run(&mut s, "review.trackChanges", json!({}));
    s.author = "Ann".into();
    caret(&mut s, 0, 0);
    run(&mut s, "text.insert", json!({"text": "from Ann "}));
    s.author = "Ben".into();
    caret(&mut s, 2, 0);
    run(&mut s, "text.insert", json!({"text": "from Ben "}));
    assert_eq!(s.doc.revisions.len(), 2);

    // Another editor accepts Ann's change and drops its record, which renumbers Ben's text in
    // their copy. Ben's paragraph is not reported.
    let mut one = Session::new(s.doc.clone());
    caret(&mut one, 0, 2);
    run(&mut one, "review.accept", json!({}));
    let mut after = one.doc.clone();
    after.revisions.remove(0);
    let Block::Para(ben) = Arc::make_mut(&mut after.body[2]) else { panic!("not a paragraph") };
    for r in ben.runs.iter_mut().filter(|r| r.props.ins == Some(1)) {
        r.props.ins = Some(0);
    }
    let ids = DocIds::number_base(&s.doc);
    let (change, _) = find_changes(&s.doc, &after, &ids);
    assert!(change.revisions_changed);
    assert_eq!(change.touched().into_iter().collect::<Vec<_>>(), [id(&ids, 0)], "{change:?}");

    let (change, _, ids) = changes(&mut s, |s| run(s, "review.acceptAll", json!({})));
    assert!(s.doc.revisions.is_empty());
    assert_eq!(change.touched().into_iter().collect::<Vec<_>>(), [id(&ids, 0), id(&ids, 2)], "{change:?}");
}
#[test]
fn caret_and_view_commands_change_nothing() {
    let mut s = Session::new(base());
    caret(&mut s, 1, 4);
    let (change, stats, _) = changes(&mut s, |s| {
        for command in ["caret.right", "caret.down", "select.all", "select.word", "view.readMode", "view.printLayout"] {
            // A view command this build doesn't have would make the test prove less.
            run(s, command, json!({}));
        }
    });
    assert!(change.is_empty(), "{change:?}");
    assert_eq!(stats.value_compares, 0);
}

/// A document of about `pages` pages: ten paragraphs a page, with tables and footnotes.
fn long(pages: usize) -> Document {
    let mut d = Document::new();
    d.body.clear();
    for n in 0..pages * 10 {
        if n % 50 == 49 {
            let mut table = Table::new(2, 2, 300.0);
            table.rows[0].cells[0].blocks = vec![para("cell")];
            d.body.push(Arc::new(Block::Table(table)));
        }
        let mut p =
            Paragraph::with_text(&format!("Paragraph {n} of a long document, with words enough to fill most of a line."), CharProps::default());
        if n % 100 == 7 {
            let note = d.add_part(PartKind::Footnote, vec![para("a note")]);
            p.objects.push(wordcraft_doc::InlineObject::NoteRef { kind: wordcraft_doc::para::NoteKind::Footnote, id: note, custom: String::new() });
            p.text.push(wordcraft_doc::para::OBJ);
            p.runs[0].len += wordcraft_doc::para::OBJ.len_utf8();
        }
        d.body.push(para_block(p));
    }
    d
}

#[test]
fn keystroke_cost_does_not_grow_with_document_length() {
    let compares: Vec<usize> = [30, 300]
        .into_iter()
        .map(|pages| {
            let mut s = Session::new(long(pages));
            caret(&mut s, pages * 5, 3);
            let (change, stats, _) = changes(&mut s, |s| run(s, "text.insert", json!({"text": "x"})));
            assert_eq!(change.touched().len(), 1);
            stats.value_compares
        })
        .collect();
    assert_eq!(compares[0], compares[1]);
    assert!(compares[1] <= 2, "{compares:?}");
}

/// Eight paragraphs, then Track Changes on and `edit` made in the second one.
fn tracked(edit: impl FnOnce(&mut Session)) -> Session {
    let mut d = Document::new();
    d.body = (0..8).map(|n| para(&format!("paragraph number {n}"))).collect();
    let mut s = Session::new(d);
    run(&mut s, "review.trackChanges", json!({}));
    edit(&mut s);
    s
}

#[test]
fn reject_all_after_a_tracked_split_names_only_the_split_paragraph() {
    let mut s = tracked(|s| {
        caret(s, 1, 4);
        run(s, "text.newParagraph", json!({}));
    });
    let (change, _, ids) = changes(&mut s, |s| run(s, "review.rejectAll", json!({})));
    assert_eq!(s.doc.body.len(), 8);
    assert_eq!(change.touched().into_iter().collect::<Vec<_>>(), [id(&ids, 1), id(&ids, 2)], "{change:?}");
    assert_eq!(body_ops(&change)[1], BlockOp::Remove { id: id(&ids, 2) });
}

#[test]
fn accept_all_after_a_tracked_deletion_is_one_removal() {
    let mut s = tracked(|s| {
        select(s, Pos::body(1, 0), Pos::body(2, 0));
        run(s, "text.delete", json!({}));
    });
    let (change, _, ids) = changes(&mut s, |s| run(s, "review.acceptAll", json!({})));
    assert_eq!(s.doc.body.len(), 7);
    assert_eq!(body_ops(&change), [BlockOp::Remove { id: id(&ids, 1) }]);
}

/// Every block identity of `ids` in a container `wanted` accepts.
fn blocks_in(ids: &DocIds, wanted: impl Fn(Container) -> bool) -> Vec<BlockId> {
    ids.blocks().filter(|(_, c)| wanted(*c)).map(|(id, _)| id).collect()
}

#[test]
fn deleting_a_table_touches_its_cells() {
    let mut s = Session::new(base());
    s.sel = Selection::caret(Pos::new(StoryRef::Body, Path(vec![3, 0, 0, 0]), 0));
    let (change, _, ids) = changes(&mut s, |s| run(s, "table.deleteTable", json!({})));
    let cells = blocks_in(&ids, |c| matches!(c, Container::Cell { .. }));
    assert_eq!(cells.len(), 4);
    let touched = change.touched();
    assert!(touched.contains(&id(&ids, 3)) && cells.iter().all(|c| touched.contains(c)), "{change:?}");
    assert!(change.touches_table_structure());
}

#[test]
fn removing_a_footnote_touches_its_paragraphs() {
    let mut s = Session::new(base());
    caret(&mut s, 1, 4);
    run(&mut s, "references.footnote", json!({}));
    let note = *s.doc.parts.keys().next().unwrap();
    // The engine keeps the story of a deleted note mark, so the part is taken out directly.
    let (change, _, ids) = changes(&mut s, |s| {
        s.doc.parts.remove(&note);
    });
    assert_eq!(change.parts_removed, [note]);
    let inside = blocks_in(&ids, |c| c == Container::Part(note));
    assert!(!inside.is_empty());
    assert_eq!(change.touched().into_iter().collect::<Vec<_>>(), inside, "{change:?}");
    assert!(!change.touches_table_structure());
}
