use std::sync::Arc;

use serde_json::{Value, json};
use wordcraft_coauthor::{
    BlockId, BlocksEntry, ChangedPart, CoauthorError, Container, ContainerOps, DocPart, Entry, MediaRef, NewPart, NumberingOp, Op, StyleOp,
    WireBlock, decode, encode,
};
use wordcraft_doc::numbering::{AbstractNum, Num};
use wordcraft_doc::{
    Block, CharProps, Comment, CoreProps, NoteSeparators, Paragraph, PartKind, Revision, RevisionKind, SectionProps, Style, Table, TextBody,
    para_block,
};

fn para(text: &str) -> Block {
    Block::Para(Paragraph::with_text(text, CharProps::default()))
}

fn table() -> Block {
    let mut t = Table::new(1, 2, 200.0);
    t.rows[0].cells[0].blocks = vec![para_block(Paragraph::with_text("cell", CharProps::default()))];
    Block::Table(t)
}

fn wire(block: Block) -> WireBlock {
    WireBlock { block, nested: Vec::new() }
}

/// A `blocks` entry with something in every field.
fn full_blocks() -> BlocksEntry {
    let id = |n| BlockId(1, n);
    BlocksEntry {
        author: "Ana".into(),
        holds: vec![id(1), id(2)],
        containers: vec![
            ContainerOps {
                container: Container::Body,
                first: None,
                ops: vec![
                    Op::Replace { id: BlockId(0, 1), base_version: 3, block: Box::new(wire(para("replaced"))) },
                    Op::Insert { after: Some(BlockId(0, 1)), blocks: vec![(id(2), WireBlock { block: table(), nested: vec![(id(3), 0)] })] },
                    Op::Remove { id: BlockId(0, 2), base_version: 0 },
                ],
            },
            ContainerOps {
                container: Container::Cell { table: BlockId(0, 4), row: 1, cell: 0 },
                first: Some(BlockId(0, 9)),
                ops: vec![Op::Insert { after: None, blocks: vec![(id(4), wire(para("in a cell")))] }],
            },
        ],
        parts_created: vec![NewPart { id: 7, kind: PartKind::Footnote, body: TextBody::default(), blocks: vec![(id(5), wire(para("note")))] }],
        parts_removed: vec![3],
        parts_changed: vec![ChangedPart { id: 4, kind: PartKind::TextBox, body: TextBody { auto_fit: true, ..TextBody::default() } }],
        comments: vec![(2, Comment { author: "Ana".into(), resolved: true, ..Comment::default() })],
        comments_removed: vec![1],
        rev_table: vec![BlockId(0, 0), id(6)],
        revisions_added: vec![(id(6), Revision::new(RevisionKind::Insert, "Ana", "2026-12-23T10:00:00Z"))],
        revisions_removed: vec![BlockId(0, 1)],
        styles: vec![StyleOp::Set(Box::new(Style { id: "Quote".into(), name: "Quote".into(), ..Style::default() })), StyleOp::Remove("Old".into())],
        numbering: vec![
            NumberingOp::AddNum(Num { id: 6, abstract_id: 3, ..Num::default() }),
            NumberingOp::AddAbstract(AbstractNum { id: 3, ..AbstractNum::default() }),
            NumberingOp::SetNum(Num { id: 5, abstract_id: 2, ..Num::default() }),
            NumberingOp::RemoveNum(4),
            NumberingOp::SetAbstract(AbstractNum { id: 2, ..AbstractNum::default() }),
            NumberingOp::RemoveAbstract(1),
        ],
        doc_parts: vec![DocPart::StyleDefaults {
            chr: Box::default(),
            para: Box::default(),
            default_para_present: true,
            latent_styles: Some("<w:latentStyles/>".into()),
        }],
        media: vec![media()],
    }
}

fn media() -> MediaRef {
    MediaRef { sha256: "ab".repeat(32), mime: "image/png".into(), size: 1234 }
}

#[test]
fn every_entry_kind_round_trips() {
    let entries = [
        Entry::Hold { blocks: vec![BlockId(0, 1), BlockId(2, 0)] },
        Entry::Release { blocks: vec![BlockId(0, 1)] },
        Entry::Keep,
        Entry::Blocks(Box::new(full_blocks())),
        Entry::Blocks(Box::new(BlocksEntry { author: "Ben".into(), ..BlocksEntry::default() })),
        Entry::Blocks(Box::new(BlocksEntry {
            author: "Cai".into(),
            doc_parts: vec![
                DocPart::Settings(Box::default()),
                DocPart::LastSection(SectionProps::default()),
                DocPart::Core(CoreProps::default()),
                DocPart::Sources(Vec::new()),
                DocPart::CustomProps(Vec::new()),
                DocPart::FootnoteSeparators(NoteSeparators::default()),
                DocPart::EndnoteSeparators(NoteSeparators { separator: Some(vec![Arc::new(para("—"))]), ..NoteSeparators::default() }),
                DocPart::Glossary(Vec::new()),
            ],
            ..BlocksEntry::default()
        })),
    ];
    for entry in entries {
        let payload = encode(&entry).unwrap();
        let back = decode(&payload).unwrap();
        assert_eq!(back, entry, "{payload}");
        assert_eq!(serde_json::from_str::<Value>(&payload).unwrap()["v"], json!(1));
    }
}

fn payload() -> Value {
    serde_json::from_str(&encode(&Entry::Blocks(Box::new(full_blocks()))).unwrap()).unwrap()
}

fn decode_value(v: &Value) -> Result<Entry, CoauthorError> {
    decode(&serde_json::to_string(v).unwrap())
}

#[test]
fn unknown_fields_are_refused() {
    let good = payload();
    assert!(decode_value(&good).is_ok());
    for place in ["", "/entry/blocks", "/entry/blocks/containers/0", "/entry/blocks/containers/0/ops/0/replace", "/entry/blocks/media/0"] {
        let mut bad = good.clone();
        bad.pointer_mut(place).unwrap_or_else(|| panic!("{place}"))["extra"] = json!(1);
        assert!(matches!(decode_value(&bad), Err(CoauthorError::Malformed(_))), "{place}");
    }
    let mut unknown_kind = good.clone();
    unknown_kind["entry"] = json!({"unheardOf": {}});
    assert!(matches!(decode_value(&unknown_kind), Err(CoauthorError::Malformed(_))));
}

#[test]
fn duplicate_keys_are_refused() {
    let text = encode(&Entry::Blocks(Box::new(full_blocks()))).unwrap();
    for (once, twice) in [
        ("\"v\":1", "\"v\":1,\"v\":1"),
        ("\"author\":\"Ana\"", "\"author\":\"Ana\",\"author\":\"Ben\""),
        ("\"baseVersion\":3", "\"baseVersion\":3,\"baseVersion\":4"),
    ] {
        assert!(text.contains(once), "{once}");
        let repeated = text.replacen(once, twice, 1);
        assert!(decode(&repeated).is_err(), "{twice}");
    }
}

#[test]
fn other_versions_are_refused() {
    let good = payload();
    for v in [0, 2] {
        let mut other = good.clone();
        other["v"] = json!(v);
        // A newer version may carry fields this one does not know.
        other["entry"] = json!({"somethingNew": {}});
        assert!(matches!(decode_value(&other), Err(CoauthorError::UnsupportedVersion(n)) if n == v));
    }
}

#[test]
fn entry_over_256_kib_is_not_encoded() {
    const LIMIT: usize = 262_144;
    let sized = |len: usize| Entry::Blocks(Box::new(BlocksEntry { author: "a".repeat(len), ..BlocksEntry::default() }));
    let overhead = encode(&sized(0)).unwrap().len();
    let fits = encode(&sized(LIMIT - overhead)).unwrap();
    assert_eq!(fits.len(), LIMIT);
    assert!(decode(&fits).is_ok());
    assert!(matches!(encode(&sized(LIMIT - overhead + 1)), Err(CoauthorError::OversizedPayload { .. })));
    let too_long = format!("{fits} ");
    assert!(matches!(decode(&too_long), Err(CoauthorError::OversizedPayload { .. })));
}
