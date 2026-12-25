use std::sync::Arc;

use serde_json::{Value, json};
use wordcraft_coauthor::{BlockId, CoauthorError, Container, DocIds, Holds, MAX_SESSION_DATA_BYTES, SessionData};
use wordcraft_doc::{Block, Blocks, CharProps, Document, Paragraph, PartKind, Pos, Revision, RevisionKind, StoryRef, Table, para_block};
use wordcraft_engine::sample::report;

fn para(text: &str) -> Arc<Block> {
    para_block(Paragraph::with_text(text, CharProps::default()))
}

/// A table whose first cell holds a paragraph, another table and a paragraph.
fn nested_table() -> Arc<Block> {
    let mut inner = Table::new(1, 2, 100.0);
    inner.rows[0].cells[1].blocks = vec![para("inner")];
    let mut outer = Table::new(2, 2, 300.0);
    outer.rows[0].cells[0].blocks = vec![para("before"), Arc::new(Block::Table(inner)), para("after")];
    outer.rows[1].cells[1].blocks = vec![para("corner")];
    Arc::new(Block::Table(outer))
}

/// The report sample with tables and every kind of part.
fn rich() -> Document {
    let mut d = report();
    d.body.push(nested_table());
    d.body.push(para("tail"));
    let header = d.add_part(PartKind::Header, vec![nested_table(), para("header")]);
    d.last_section.headers.default = Some(header);
    let footer = d.add_part(PartKind::Footer, vec![para("footer")]);
    d.last_section.footers.default = Some(footer);
    for kind in [PartKind::Footnote, PartKind::Endnote, PartKind::Comment, PartKind::TextBox] {
        d.add_part(kind, vec![para("note"), para("more")]);
    }
    d
}

fn count(blocks: &Blocks) -> usize {
    blocks.iter().map(|b| 1 + b.as_table().map_or(0, |t| t.rows.iter().flat_map(|r| &r.cells).map(|c| count(&c.blocks)).sum::<usize>())).sum()
}

fn block_count(d: &Document) -> usize {
    count(&d.body) + d.parts.values().map(|p| count(&p.blocks)).sum::<usize>()
}

#[test]
fn base_numbering_is_the_same_on_every_editor() {
    let built = rich();
    let bytes = wordcraft_docx::write(&built).unwrap();
    for doc in [built, wordcraft_docx::read(&bytes).unwrap()] {
        let (a, b) = (DocIds::number_base(&doc), DocIds::number_base(&doc.clone()));
        assert_eq!(a, b);
        assert!(a.blocks().all(|(id, _)| id.0 == 0));
        assert_eq!(a.blocks().count(), block_count(&doc));
        a.check_against(&doc).unwrap();
    }
    let (one, two) = (wordcraft_docx::read(&bytes).unwrap(), wordcraft_docx::read(&bytes).unwrap());
    assert_eq!(DocIds::number_base(&one), DocIds::number_base(&two));
}

/// The base numbering is part of the shared format: the body in order, a table's cells row by
/// row and depth first right after the table, then the parts by id.
#[test]
fn base_numbering_order_is_pinned() {
    let mut inner = Table::new(1, 2, 100.0);
    inner.rows[0].cells[0].blocks = vec![para("inner a")];
    inner.rows[0].cells[1].blocks = vec![para("inner b")];
    let mut outer = Table::new(1, 2, 300.0);
    outer.rows[0].cells[0].blocks = vec![para("before"), Arc::new(Block::Table(inner)), para("after")];
    outer.rows[0].cells[1].blocks = vec![para("right")];
    let mut doc = Document::new();
    doc.body = vec![para("zero"), Arc::new(Block::Table(outer)), para("last")];
    let header = doc.add_part(PartKind::Header, vec![para("header")]);
    let note = doc.add_part(PartKind::Footnote, vec![para("note"), para("more")]);
    let ids = DocIds::number_base(&doc);
    let base = |n| BlockId(0, n);
    assert_eq!(ids.ids_in(&Container::Body), [base(0), base(1), base(8)]);
    let cell = |table, cell| Container::Cell { table: base(table), row: 0, cell };
    assert_eq!(ids.ids_in(&cell(1, 0)), [base(2), base(3), base(6)]);
    assert_eq!(ids.ids_in(&cell(3, 0)), [base(4)]);
    assert_eq!(ids.ids_in(&cell(3, 1)), [base(5)]);
    assert_eq!(ids.ids_in(&cell(1, 1)), [base(7)]);
    assert!(header < note);
    assert_eq!(ids.ids_in(&Container::Part(header)), [base(9)]);
    assert_eq!(ids.ids_in(&Container::Part(note)), [base(10), base(11)]);
}

#[test]
fn every_story_and_cell_paragraph_has_an_identity() {
    let doc = rich();
    let ids = DocIds::number_base(&doc);
    let stories = std::iter::once(StoryRef::Body).chain(doc.parts.keys().map(|k| StoryRef::Part(*k)));
    let mut seen = std::collections::BTreeSet::new();
    let mut deepest = 0;
    for story in stories {
        for path in doc.para_paths(story) {
            deepest = deepest.max(path.depth());
            let len = doc.para(story, &path).unwrap().len();
            for off in [0, len] {
                let pos = Pos::new(story, path.clone(), off);
                let (id, at) = ids.pos_to_block(&doc, &pos).unwrap();
                assert_eq!(ids.block_to_pos(&doc, id, at), Some(pos));
                seen.insert(id);
            }
        }
    }
    assert_eq!(deepest, 2, "the nested table is reached");
    assert_eq!(seen.len(), ids.blocks().filter(|(id, _)| ids.block_to_pos(&doc, *id, 0).is_some()).count());
}

/// A session in which participant 3 added a paragraph and two people hold blocks.
fn session() -> (Document, SessionData) {
    let mut doc = rich();
    doc.revisions.push(Revision::new(RevisionKind::Insert, "Ana", "2026-01-02T03:04:05Z"));
    let mut ids = DocIds::number_base(&doc);
    let added = BlockId(3, 0);
    doc.body.insert(1, para("added"));
    ids.insert(&Container::Body, 1, added, 1).unwrap();
    ids.bump(added);
    ids.bump(added);
    let first = ids.id_at(&Container::Body, 0).unwrap();
    ids.bump(first);
    let mut holds = Holds::default();
    holds.by_block.insert(added, 3);
    holds.by_block.insert(first, 5);
    holds.alive_ms.insert(3, 1_000);
    holds.alive_ms.insert(5, 2_000);
    (doc, SessionData { ids, holds, last_author: "Ana".into(), last_stamp_ms: 2_000, modified_stamp_ms: 1_500 })
}

#[test]
fn session_data_round_trips() {
    let (doc, data) = session();
    let back = SessionData::decode(&doc, &data.encode().unwrap()).unwrap();
    assert_eq!(back, data);
    assert_eq!(back.ids.version(BlockId(3, 0)), 2);
    assert_eq!(back.ids.locate(BlockId(3, 0)), Some((Container::Body, 1)));
    let revision = back.ids.revision_id(0).unwrap();
    assert_eq!(back.ids.revision_index(revision), Some(0));
}

#[test]
fn session_data_without_a_modified_stamp_takes_the_log_clock() {
    let (doc, data) = session();
    let mut wire: serde_json::Value = serde_json::from_slice(&data.encode().unwrap()).unwrap();
    assert!(wire.as_object_mut().unwrap().remove("modifiedStampMs").is_some());
    let back = SessionData::decode(&doc, &serde_json::to_vec(&wire).unwrap()).unwrap();
    assert_eq!(back.modified_stamp_ms, back.last_stamp_ms);
}

#[test]
fn session_data_refuses_a_different_document() {
    let (mut doc, data) = session();
    let bytes = data.encode().unwrap();
    doc.body.push(para("one more"));
    assert!(SessionData::decode(&doc, &bytes).is_err());
}

#[test]
fn session_data_over_8_mib_is_refused() {
    let (doc, mut data) = session();
    data.last_author = "a".repeat(MAX_SESSION_DATA_BYTES);
    assert!(matches!(data.encode(), Err(CoauthorError::OversizedSessionData { .. })));
    let huge = vec![b' '; MAX_SESSION_DATA_BYTES + 1];
    assert!(matches!(SessionData::decode(&doc, &huge), Err(CoauthorError::OversizedSessionData { .. })));
}

#[test]
fn session_data_refuses_unknown_fields_and_versions() {
    let (doc, data) = session();
    let bytes = data.encode().unwrap();
    let good: Value = serde_json::from_slice(&bytes).unwrap();
    let decode = |v: &Value| SessionData::decode(&doc, &serde_json::to_vec(v).unwrap());
    assert!(decode(&good).is_ok());
    for place in ["", "/ids", "/ids/containers/0", "/holds", "/holds/held/0"] {
        let mut bad = good.clone();
        bad.pointer_mut(place).unwrap()["extra"] = json!(1);
        assert!(matches!(decode(&bad), Err(CoauthorError::Malformed(_))), "{place}");
    }
    let mut newer = good.clone();
    newer["v"] = json!(3);
    newer["extra"] = json!(1);
    assert!(matches!(decode(&newer), Err(CoauthorError::UnsupportedVersion(3))));
    let mut twice = good.clone();
    let held = twice.pointer_mut("/holds/held").unwrap().as_array_mut().unwrap();
    held.push(held[0].clone());
    assert!(decode(&twice).is_err());
    let repeated = String::from_utf8(bytes).unwrap().replacen("\"v\":2", "\"v\":2,\"v\":2", 1);
    assert!(SessionData::decode(&doc, repeated.as_bytes()).is_err());
}
