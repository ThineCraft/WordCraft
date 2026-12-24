//! Runs the engine's commands and checks that the change finder misses nothing: the document
//! before, plus the reported change, is the document after.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::sync::Arc;

use serde_json::{Value, json};
use wordcraft_coauthor::{BlockId, BlockOp, Change, Container, DocIds, DocPartKind, find_changes, unshareable};
use wordcraft_doc::{Block, Blocks, CharProps, Document, Paragraph, PartKind, Path, Pos, Revision, StoryRef, Table, para_block};
use wordcraft_engine::sample::{letter, report, resume, sample_document};
use wordcraft_engine::{Selection, Session};

/// Commands run with parameters, each after the commands that give it something to work on.
type Scripted = (&'static [(&'static str, &'static str)], &'static str, &'static str);

const TRACKED: &[(&str, &str)] = &[("review.trackChanges", "{}"), ("text.insert", r#"{"text": "tracked "}"#)];
const COMMENTED: &[(&str, &str)] = &[("review.newComment", r#"{"text": "a comment"}"#)];
const CONTENTS: &[(&str, &str)] = &[("references.toc", "{}")];
const TABLE: &[(&str, &str)] = &[("insert.table", r#"{"rows": 3, "cols": 3}"#)];
const ROW: &[(&str, &str)] = &[("insert.table", r#"{"rows": 3, "cols": 3}"#), ("table.selectRow", "{}")];
const STALE_CONTENTS: &[(&str, &str)] = &[("references.toc", "{}"), ("para.style", r#"{"style": "Heading1"}"#)];

const TRACKED_SPLIT: &[(&str, &str)] = &[("review.trackChanges", "{}"), ("text.newParagraph", "{}")];
const TRACKED_REMOVAL: &[(&str, &str)] = &[("review.trackChanges", "{}"), ("select.paragraph", "{}"), ("text.delete", "{}")];

const SCRIPTED: &[Scripted] = &[
    (TRACKED_SPLIT, "review.rejectAll", "{}"),
    (TRACKED_REMOVAL, "review.acceptAll", "{}"),
    (&[], "text.insert", r#"{"text": "typed"}"#),
    (&[], "text.insert", r#"{"text": "one\ntwo\nthree", "paragraphs": true}"#),
    (&[], "text.newParagraph", "{}"),
    (&[], "text.backspace", "{}"),
    (&[], "text.delete", "{}"),
    (&[], "format.bold", "{}"),
    (&[], "format.size", r#"{"size": 17}"#),
    (&[], "format.color", r#"{"color": "C00000"}"#),
    (&[], "format.font", r#"{"name": "Courier New"}"#),
    (&[], "format.set", r#"{"props": {"italic": true}}"#),
    (&[], "format.changeCase", r#"{"mode": "upper"}"#),
    (&[], "para.alignCenter", "{}"),
    (&[], "para.style", r#"{"style": "Heading2"}"#),
    (&[], "para.bullets", "{}"),
    (&[], "para.numbering", "{}"),
    (&[], "para.lineSpacing", r#"{"value": 1.5}"#),
    (&[], "para.indent", "{}"),
    (&[], "para.sort", "{}"),
    (&[], "insert.table", r#"{"rows": 2, "cols": 2}"#),
    (&[], "insert.symbol", r#"{"char": "§"}"#),
    (&[], "insert.bookmark", r#"{"name": "mark"}"#),
    (&[], "insert.link", r#"{"url": "https://example.com"}"#),
    (&[], "insert.textBox", "{}"),
    (&[], "insert.header", r#"{"text": "Head"}"#),
    (&[], "insert.footer", r#"{"text": "Foot"}"#),
    (&[], "insert.pageBreak", "{}"),
    (&[], "insert.field", r#"{"instr": "PAGE", "result": "1"}"#),
    (&[], "review.newComment", r#"{"text": "why?"}"#),
    (&[], "references.footnote", "{}"),
    (&[], "references.endnote", "{}"),
    (&[], "references.caption", "{}"),
    (&[], "references.toc", "{}"),
    (&[], "layout.margins", r#"{"preset": "narrow"}"#),
    (&[], "layout.orientation", "{}"),
    (&[], "layout.columns", r#"{"count": 2}"#),
    (&[], "design.theme", r#"{"name": "Studio"}"#),
    (&[], "design.pageColor", r#"{"color": "EEEEEE"}"#),
    (&[], "design.watermark", r#"{"text": "DRAFT"}"#),
    (&[], "edit.replaceAll", r#"{"text": "a", "with": "aa"}"#),
    (TABLE, "table.insertRowBelow", "{}"),
    (TABLE, "table.insertColumnRight", "{}"),
    (TABLE, "table.deleteRow", "{}"),
    (TABLE, "table.deleteTable", "{}"),
    (ROW, "table.merge", "{}"),
    (TABLE, "table.shading", r#"{"color": "FFEE00"}"#),
    (TRACKED, "review.acceptAll", "{}"),
    (TRACKED, "review.rejectAll", "{}"),
    (TRACKED, "review.accept", "{}"),
    (TRACKED, "text.backspace", "{}"),
    (COMMENTED, "review.resolveComment", "{}"),
    (COMMENTED, "review.deleteComment", "{}"),
    (COMMENTED, "review.reply", r#"{"id": 0, "text": "because"}"#),
    (STALE_CONTENTS, "references.updateToc", "{}"),
    (CONTENTS, "references.removeToc", "{}"),
];

/// Every block list of `doc`, with its identity.
fn for_each_list(doc: &mut Document, ids: &DocIds, visit: &mut dyn FnMut(Container, &mut Blocks)) {
    fn walk(container: Container, blocks: &mut Blocks, ids: &DocIds, visit: &mut dyn FnMut(Container, &mut Blocks)) {
        // Nested cells first: their tables are found by position, which `visit` changes.
        for (i, block) in (0u32..).zip(blocks.iter_mut()) {
            let (Some(table), Block::Table(_)) = (ids.id_at(&container, i), &**block) else { continue };
            let Block::Table(t) = Arc::make_mut(block) else { continue };
            for (row, r) in (0u32..).zip(&mut t.rows) {
                for (cell, c) in (0u32..).zip(&mut r.cells) {
                    walk(Container::Cell { table, row, cell }, &mut c.blocks, ids, visit);
                }
            }
        }
        visit(container, blocks);
    }
    walk(Container::Body, &mut doc.body, ids, visit);
    for (part, p) in &mut doc.parts {
        walk(Container::Part(*part), &mut p.blocks, ids, visit);
    }
}

/// `block` with its tracked changes numbered as in `after`, which may have dropped records of
/// `before`; a live editor does this for itself (P9).
fn renumbered(block: &Block, before: &[Revision], after: &[Revision]) -> Block {
    fn rewrite(v: &mut Value, map: &[u64]) {
        match v {
            Value::Object(o) => {
                for (key, v) in o {
                    match v.as_u64().filter(|_| matches!(key.as_str(), "ins" | "del" | "rev")).and_then(|i| map.get(i as usize)) {
                        Some(new) => *v = json!(new),
                        None => rewrite(v, map),
                    }
                }
            }
            Value::Array(a) => a.iter_mut().for_each(|v| rewrite(v, map)),
            _ => {}
        }
    }
    let mut next = 0;
    let map: Vec<u64> = before
        .iter()
        .map(|r| {
            let found = after.iter().skip(next).position(|a| a == r);
            found.map_or(u64::from(u32::MAX), |n| {
                next += n + 1;
                (next - 1) as u64
            })
        })
        .collect();
    let mut value = serde_json::to_value(block).unwrap();
    rewrite(&mut value, &map);
    serde_json::from_value(value).unwrap()
}

/// `before` with `change` made to it, taking new content from `after`.
fn rebuild(before: &Document, after: &Document, ids: &DocIds, change: &Change) -> Document {
    let mut doc = before.clone();
    let mut ops: BTreeMap<Container, &[BlockOp]> = change.containers.iter().map(|c| (c.container, c.ops.as_slice())).collect();
    for_each_list(&mut doc, ids, &mut |container, blocks| {
        let at = |id: BlockId, list: &[(Option<BlockId>, Arc<Block>)]| list.iter().position(|(i, _)| *i == Some(id)).unwrap();
        let mut list: Vec<(Option<BlockId>, Arc<Block>)> = (0u32..)
            .zip(blocks.iter())
            .map(|(i, b)| {
                let b = if change.revisions_changed { Arc::new(renumbered(b, &before.revisions, &after.revisions)) } else { b.clone() };
                (ids.id_at(&container, i), b)
            })
            .collect();
        for op in ops.remove(&container).unwrap_or_default() {
            match op {
                BlockOp::Replace { id, block, .. } => {
                    let i = at(*id, &list);
                    list[i].1 = block.clone();
                }
                BlockOp::Remove { id } => {
                    list.remove(at(*id, &list));
                }
                BlockOp::Insert { after, blocks } => {
                    let i = after.map_or(0, |id| at(id, &list) + 1);
                    list.splice(i..i, blocks.iter().map(|b| (None, b.clone())));
                }
            }
        }
        *blocks = list.into_iter().map(|(_, b)| b).collect();
    });
    // A container can only be missing if it was empty, and so was never visited.
    for (container, list) in ops {
        let Container::Part(part) = container else { panic!("operations for a container that isn't there: {container:?}") };
        let blocks = &mut doc.parts.get_mut(&part).unwrap().blocks;
        for op in list {
            let BlockOp::Insert { blocks: added, .. } = op else { panic!("{op:?} in an empty part") };
            blocks.extend(added.iter().cloned());
        }
    }
    for id in &change.parts_removed {
        doc.parts.remove(id);
    }
    for id in &change.parts_created {
        doc.parts.insert(*id, after.parts[id].clone());
    }
    for id in &change.parts_changed {
        let part = doc.parts.get_mut(id).unwrap();
        (part.kind, part.body) = (after.parts[id].kind, after.parts[id].body);
    }
    for id in &change.comments_removed {
        doc.comments.remove(id);
    }
    for id in &change.comments_changed {
        doc.comments.insert(*id, after.comments[id].clone());
    }
    for kind in &change.doc_parts {
        match kind {
            DocPartKind::Styles => doc.styles = after.styles.clone(),
            DocPartKind::Numbering => doc.numbering = after.numbering.clone(),
            DocPartKind::Settings => doc.settings = after.settings.clone(),
            DocPartKind::LastSection => doc.last_section = after.last_section.clone(),
            DocPartKind::Core => doc.core = after.core.clone(),
            DocPartKind::Sources => doc.sources = after.sources.clone(),
            DocPartKind::CustomProps => doc.custom_props = after.custom_props.clone(),
            DocPartKind::FootnoteSeparators => doc.footnote_separators = after.footnote_separators.clone(),
            DocPartKind::EndnoteSeparators => doc.endnote_separators = after.endnote_separators.clone(),
            DocPartKind::Glossary => doc.glossary = after.glossary.clone(),
        }
    }
    if change.revisions_changed {
        doc.revisions = after.revisions.clone();
    }
    for key in &change.media_added {
        doc.media.insert(key.clone(), after.media[key].clone());
    }
    doc
}

/// Panics, naming the fields, unless the two documents are equal in everything a change carries.
fn assert_same(rebuilt: &Document, after: &Document, what: &str) {
    let mut rebuilt = rebuilt.clone();
    // Refused in live rooms instead (see `unshareable`).
    rebuilt.fit_state = after.fit_state.clone();
    rebuilt.passthrough = after.passthrough.clone();
    if rebuilt == *after {
        return;
    }
    let (a, b) = (serde_json::to_value(&rebuilt).unwrap(), serde_json::to_value(after).unwrap());
    let keys: BTreeSet<&String> = a.as_object().unwrap().keys().chain(b.as_object().unwrap().keys()).collect();
    let differ: Vec<_> = keys.into_iter().filter(|k| a.get(k.as_str()) != b.get(k.as_str())).collect();
    panic!("{what}: rebuilt differs in {differ:?}");
}

/// `doc` with a table and a header, so that every starting caret exists.
fn furnished(mut doc: Document) -> Document {
    let para = |text: &str| para_block(Paragraph::with_text(text, CharProps::default()));
    let mut table = Table::new(2, 2, 400.0);
    table.rows[0].cells[0].blocks = vec![para("a cell to stand in")];
    doc.body.push(Arc::new(Block::Table(table)));
    doc.body.push(para("after the table"));
    if doc.last_section.headers.default.is_none() {
        let header = doc.add_part(PartKind::Header, vec![para("header text")]);
        doc.last_section.headers.default = Some(header);
    }
    doc
}

/// Where the commands start: a paragraph start, mid-paragraph, a table cell, a header and a
/// selection across paragraphs.
fn starts(doc: &Document) -> Vec<(&'static str, Selection)> {
    // Paragraphs of the body itself with some text.
    let long: Vec<usize> = (0..doc.body.len()).filter(|i| doc.body[*i].as_para().is_some_and(|p| p.text.len() > 8)).collect();
    let table = doc.body.len() - 2;
    let header = doc.last_section.headers.default.unwrap();
    let mid = *long.get(1).unwrap_or(&long[0]);
    let off = |i: usize, at: usize| doc.body[i].as_para().unwrap().text.floor_char_boundary(at);
    let caret = Selection::caret;
    vec![
        ("paragraph start", caret(Pos::body(mid, 0))),
        ("mid-paragraph", caret(Pos::body(mid, off(mid, 5)))),
        ("table cell", caret(Pos::new(StoryRef::Body, Path(vec![table as u32, 0, 0, 0]), 2))),
        ("header", caret(Pos::new(StoryRef::Part(header), Path(vec![0]), 2))),
        ("selection", Selection { anchor: Pos::body(long[0], off(long[0], 2)), focus: Pos::body(mid, off(mid, 4)) }),
    ]
}

#[derive(Default)]
struct Audit {
    /// Runs that changed the document, by command.
    changed: BTreeMap<String, usize>,
    /// Commands that compared more blocks than they changed, by the largest excess.
    rebuilding: BTreeMap<String, usize>,
    unshareable: BTreeSet<String>,
}

impl Audit {
    /// Runs one command and checks its change. Returns whether it changed the document.
    fn check(&mut self, s: &mut Session, command: &str, params: &Value, what: &str) -> bool {
        let before = s.doc.clone();
        let document = s.document_id();
        // A command that opens another document is refused in a live room (P14).
        if s.run(command, params).is_err() || s.document_id() != document {
            return false;
        }
        let ids = DocIds::number_base(&before);
        let (change, stats) = find_changes(&before, &s.doc, &ids);
        if unshareable(&before, &s.doc) {
            self.unshareable.insert(command.to_string());
        }
        assert_same(&rebuild(&before, &s.doc, &ids, &change), &s.doc, what);
        let mut ops = 0;
        for c in &change.containers {
            for op in &c.ops {
                ops += 1;
                if let BlockOp::Replace { id, block, .. } = op {
                    let (at, index) = ids.locate(*id).unwrap();
                    assert_eq!(at, c.container, "{what}");
                    let mut list = before.clone();
                    let mut old = None;
                    for_each_list(&mut list, &ids, &mut |container, blocks| {
                        if container == at {
                            old = blocks.get(index as usize).cloned();
                        }
                    });
                    let old = renumbered(&old.unwrap(), &before.revisions, &s.doc.revisions);
                    assert!(old != **block, "{what}: a block is replaced by itself");
                    // Nor by what a neighbour that also goes held: identities that slid along.
                    for near in [index.checked_sub(1), index.checked_add(1)].into_iter().flatten() {
                        let goes = ids.id_at(&at, near).is_some_and(|id| {
                            c.ops.iter().any(|o| matches!(o, BlockOp::Replace { id: n, .. } | BlockOp::Remove { id: n } if *n == id))
                        });
                        if !goes {
                            continue;
                        }
                        let mut list = before.clone();
                        let mut neighbour = None;
                        for_each_list(&mut list, &ids, &mut |container, blocks| {
                            if container == at {
                                neighbour = blocks.get(near as usize).cloned();
                            }
                        });
                        let neighbour = renumbered(&neighbour.unwrap(), &before.revisions, &s.doc.revisions);
                        assert!(neighbour != **block, "{what}: a block takes the content of its neighbour");
                    }
                }
            }
        }
        if stats.value_compares > ops + 2 {
            let excess = self.rebuilding.entry(command.to_string()).or_default();
            *excess = (*excess).max(stats.value_compares - ops);
        }
        if !change.is_empty() {
            *self.changed.entry(command.to_string()).or_default() += 1;
        }
        !change.is_empty()
    }

    /// Every mutating command without parameters, then every scripted one, from every start.
    /// Returns the scripted commands that never changed anything.
    fn document(&mut self, name: &str, doc: &Document) -> Vec<String> {
        let registry = wordcraft_engine::cmd::registry();
        let mutating: Vec<&str> = registry.all().iter().filter(|c| c.mutates).map(|c| c.id).collect();
        let mut worked = vec![false; SCRIPTED.len()];
        for (start, sel) in starts(doc) {
            let session = || {
                let mut s = Session::new(doc.clone());
                s.sel = sel.clone();
                s
            };
            for command in &mutating {
                // Reads and writes the folder the test runs in.
                if !command.starts_with("file.") {
                    self.check(&mut session(), command, &json!({}), &format!("{command} at {start} of {name}"));
                }
            }
            for (worked, (setup, command, params)) in worked.iter_mut().zip(SCRIPTED) {
                let mut s = session();
                for (first, params) in *setup {
                    self.check(&mut s, first, &serde_json::from_str(params).unwrap(), &format!("setup {first} at {start} of {name}"));
                }
                let params = serde_json::from_str(params).unwrap();
                *worked |= self.check(&mut s, command, &params, &format!("{command} {params} at {start} of {name}"));
            }
        }
        SCRIPTED.iter().zip(worked).filter(|(_, worked)| !worked).map(|((_, command, params), _)| format!("{command} {params}")).collect()
    }

    fn print(&self) {
        println!("commands that changed a document: {}", self.changed.len());
        println!("commands that rebuild untouched blocks (largest excess of compares over changes):");
        for (command, excess) in &self.rebuilding {
            println!("  {command}: {excess}");
        }
        println!("commands a live room must refuse: {:?}", self.unshareable);
    }
}

#[test]
fn every_command_reports_exactly_what_changed() {
    let mut audit = Audit::default();
    let mut idle: Option<BTreeSet<String>> = None;
    for (name, doc) in [("sample", sample_document()), ("letter", letter()), ("resume", resume()), ("report", report())] {
        let here: BTreeSet<String> = audit.document(name, &furnished(doc)).into_iter().collect();
        idle = Some(idle.map_or_else(|| here.clone(), |all| all.intersection(&here).cloned().collect()));
    }
    audit.print();
    assert_eq!(idle.unwrap_or_default(), BTreeSet::new(), "scripted commands that changed nothing anywhere");
    // Far below what runs today, so that the audit cannot quietly stop checking anything.
    assert!(audit.changed.len() >= 100, "only {} commands changed a document", audit.changed.len());
}

#[test]
fn audit_over_local_corpus() {
    let Some(dir) = std::env::var_os("WORDCRAFT_LIVE_CORPUS") else {
        // Written directly, so that a passing run still says it.
        let _ = writeln!(std::io::stderr(), "audit_over_local_corpus: NOT RUN (WORDCRAFT_LIVE_CORPUS is unset)");
        return;
    };
    let mut audit = Audit::default();
    let mut files = 0;
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("docx")) {
            let doc = wordcraft_docx::read(&std::fs::read(&path).unwrap()).unwrap();
            audit.document(&path.display().to_string(), &furnished(doc));
            files += 1;
        }
    }
    audit.print();
    assert!(files > 0, "no .docx files in WORDCRAFT_LIVE_CORPUS");
}
