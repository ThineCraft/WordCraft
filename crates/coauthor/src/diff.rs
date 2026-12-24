//! What one command did to the document, found by comparing the document before and after it.
//!
//! Blocks are shared (`Arc`), so a block a command left alone is usually the same allocation
//! and costs one pointer check; only the rest are compared by value.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use serde_json::Value;
use wordcraft_doc::{Block, Blocks, Document, PARA_WALK_DEPTH, Revision, Table};

use crate::{BlockId, Container, DocIds};

/// Everything that differs between two documents. Block identities are those of the earlier one.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Change {
    pub containers: Vec<ContainerChange>,
    pub parts_created: Vec<u32>,
    pub parts_removed: Vec<u32>,
    /// Parts present in both whose kind or text box settings differ. Their blocks are in
    /// [`Self::containers`] like any other.
    pub parts_changed: Vec<u32>,
    /// Added or modified.
    pub comments_changed: Vec<u32>,
    pub comments_removed: Vec<u32>,
    pub doc_parts: Vec<DocPartKind>,
    pub revisions_changed: bool,
    pub media_added: Vec<String>,
    /// Blocks that go with something else: those nested in a replaced or removed table, and
    /// those of a removed part.
    pub enclosed: BTreeSet<BlockId>,
    /// Whether a removed block or a removed part held a table.
    pub table_removed: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ContainerChange {
    pub container: Container,
    pub ops: Vec<BlockOp>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum BlockOp {
    Replace {
        id: BlockId,
        block: Arc<Block>,
        /// The old or the new block is a table, so the blocks nested in it change too.
        table_structure: bool,
    },
    /// New blocks, after the block `after` (`None`: at the start of the container).
    Insert {
        after: Option<BlockId>,
        blocks: Vec<Arc<Block>>,
    },
    Remove {
        id: BlockId,
    },
}

/// A part of the document that is not a list of blocks with identities.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocPartKind {
    Styles,
    Numbering,
    Settings,
    LastSection,
    Core,
    Sources,
    CustomProps,
    FootnoteSeparators,
    EndnoteSeparators,
    Glossary,
}

/// The work [`find_changes`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiffStats {
    pub pointer_checks: usize,
    pub value_compares: usize,
}

impl Change {
    pub fn is_empty(&self) -> bool {
        *self == Change::default()
    }

    /// The existing blocks the change replaces or removes, with those nested in them and those
    /// of removed parts.
    pub fn touched(&self) -> BTreeSet<BlockId> {
        self.ops()
            .filter_map(|op| match op {
                BlockOp::Replace { id, .. } | BlockOp::Remove { id } => Some(*id),
                BlockOp::Insert { .. } => None,
            })
            .chain(self.enclosed.iter().copied())
            .collect()
    }

    /// Whether a table is replaced whole (rows, cells or their properties changed) or removed.
    pub fn touches_table_structure(&self) -> bool {
        self.table_removed || self.ops().any(|op| matches!(op, BlockOp::Replace { table_structure: true, .. }))
    }

    fn ops(&self) -> impl Iterator<Item = &BlockOp> {
        self.containers.iter().flat_map(|c| &c.ops)
    }
}

/// Whether the two differ in something no [`Change`] carries, so a live room must refuse the
/// command that did it.
pub fn unshareable(before: &Document, after: &Document) -> bool {
    before.fit_state != after.fit_state || before.passthrough != after.passthrough
}

/// What differs between `before`, whose identities are `ids`, and `after`.
///
/// A block that differs only in the index of a tracked change, because another record was
/// removed, is not reported: every editor renumbers those itself.
pub fn find_changes(before: &Document, after: &Document, ids: &DocIds) -> (Change, DiffStats) {
    let mut finder = Finder {
        ids,
        renumbered: renumbering(&before.revisions, &after.revisions),
        change: Change { revisions_changed: before.revisions != after.revisions, ..Change::default() },
        stats: DiffStats::default(),
    };
    finder.container(Container::Body, &before.body, &after.body, 0);
    for (id, new) in &after.parts {
        match before.parts.get(id) {
            Some(old) => {
                if old.kind != new.kind || old.body != new.body {
                    finder.change.parts_changed.push(*id);
                }
                finder.container(Container::Part(*id), &old.blocks, &new.blocks, 0);
            }
            None => finder.change.parts_created.push(*id),
        }
    }
    for (id, old) in before.parts.iter().filter(|(id, _)| !after.parts.contains_key(id)) {
        finder.change.parts_removed.push(*id);
        finder.enclose(Container::Part(*id), &old.blocks, 0);
    }
    let mut change = finder.change;
    change.comments_changed = after.comments.iter().filter(|(id, c)| before.comments.get(id) != Some(c)).map(|(id, _)| *id).collect();
    change.comments_removed = before.comments.keys().filter(|id| !after.comments.contains_key(id)).copied().collect();
    change.media_added = after.media.keys().filter(|key| !before.media.contains_key(*key)).cloned().collect();
    change.doc_parts = doc_parts_differing(before, after);
    (change, finder.stats)
}

/// The document-level parts that differ between two documents.
pub(crate) fn doc_parts_differing(before: &Document, after: &Document) -> Vec<DocPartKind> {
    use DocPartKind as Kind;
    [
        (Kind::Styles, !Arc::ptr_eq(&before.styles, &after.styles) && before.styles != after.styles),
        (Kind::Numbering, !Arc::ptr_eq(&before.numbering, &after.numbering) && before.numbering != after.numbering),
        (Kind::Settings, before.settings != after.settings),
        (Kind::LastSection, before.last_section != after.last_section),
        (Kind::Core, before.core != after.core),
        (Kind::Sources, before.sources != after.sources),
        (Kind::CustomProps, before.custom_props != after.custom_props),
        (Kind::FootnoteSeparators, before.footnote_separators != after.footnote_separators),
        (Kind::EndnoteSeparators, before.endnote_separators != after.endnote_separators),
        (Kind::Glossary, before.glossary != after.glossary),
    ]
    .into_iter()
    .filter_map(|(kind, differs)| differs.then_some(kind))
    .collect()
}

/// For each tracked-change index of `after`, the index the same record has in `before` (past the
/// end of `before` for a new one). `None` when no block can be affected: records were at most
/// appended.
fn renumbering(before: &[Revision], after: &[Revision]) -> Option<Vec<u32>> {
    let mut map = Vec::with_capacity(after.len());
    // Removing records keeps the order of the rest.
    for (i, record) in (0u32..).zip(before) {
        if after.get(map.len()) == Some(record) {
            map.push(i);
        }
    }
    let end = u32::try_from(before.len()).unwrap_or(u32::MAX);
    for j in (0u32..).take(after.len()).skip(map.len()) {
        map.push(end.saturating_add(j));
    }
    let stable = (0u32..).zip(&map).all(|(j, i)| *i == j || (j >= end && *i >= end));
    (!stable).then_some(map)
}

/// Rewrites the tracked-change indexes in a serialised block: `ins` and `del` of characters and
/// `rev` of formatting and cell merge changes.
fn renumber(value: &mut Value, map: &[u32]) {
    match value {
        Value::Object(fields) => {
            for (key, v) in fields.iter_mut() {
                let index = matches!(key.as_str(), "ins" | "del" | "rev").then(|| v.as_u64()).flatten();
                match index.and_then(|i| map.get(usize::try_from(i).ok()?)) {
                    Some(new) => *v = Value::from(*new),
                    None => renumber(v, map),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|v| renumber(v, map)),
        _ => {}
    }
}

/// A block's content as a key, with its tracked changes numbered by `map`.
fn content(block: &Block, map: Option<&[u32]>) -> Option<String> {
    let mut value = serde_json::to_value(block).ok()?;
    if let Some(map) = map {
        renumber(&mut value, map);
    }
    Some(value.to_string())
}

/// A table without the blocks in its cells.
fn shell(table: &Table) -> Block {
    let mut table = table.clone();
    for cell in table.rows.iter_mut().flat_map(|r| &mut r.cells) {
        cell.blocks.clear();
    }
    Block::Table(table)
}

/// Pairs `(i, j)` with `old[i]` and `new[j]` the same allocation, as many as keep both in order.
fn anchors(old: &[Arc<Block>], new: &[Arc<Block>]) -> Vec<(usize, usize)> {
    let at: HashMap<*const Block, usize> = new.iter().enumerate().map(|(j, b)| (Arc::as_ptr(b), j)).collect();
    longest_run(&old.iter().enumerate().filter_map(|(i, b)| Some((i, *at.get(&Arc::as_ptr(b))?))).collect::<Vec<_>>())
}

/// The most places of equal content one block is tried against, so that a run of identical
/// blocks (empty paragraphs) costs a multiple of its length, not its square.
const MAX_EQUAL_PLACES: usize = 8;

/// The longest run of `found` with rising `i` and `j`, so that one moved block doesn't unanchor
/// the blocks it moved past. `found` is in rising `i`, and falling `j` among equal `i`.
fn longest_run(found: &[(usize, usize)]) -> Vec<(usize, usize)> {
    // `tails[n]` ends the best run of length n + 1.
    let mut tails: Vec<usize> = Vec::new();
    let mut back: Vec<Option<usize>> = Vec::with_capacity(found.len());
    for (k, &(_, j)) in found.iter().enumerate() {
        let n = tails.partition_point(|&t| found.get(t).is_some_and(|f| f.1 < j));
        back.push(n.checked_sub(1).and_then(|p| tails.get(p).copied()));
        match tails.get_mut(n) {
            Some(tail) => *tail = k,
            None => tails.push(k),
        }
    }
    let mut run = Vec::with_capacity(tails.len());
    let mut next = tails.last().copied();
    while let Some(k) = next {
        run.extend(found.get(k).copied());
        next = back.get(k).copied().flatten();
    }
    run.reverse();
    run
}

struct Finder<'a> {
    ids: &'a DocIds,
    renumbered: Option<Vec<u32>>,
    change: Change,
    stats: DiffStats,
}

impl Finder<'_> {
    fn same_block(&mut self, a: &Arc<Block>, b: &Arc<Block>) -> bool {
        self.stats.pointer_checks += 1;
        Arc::ptr_eq(a, b)
    }

    /// Value equality, with the tracked changes of `new` numbered as in the earlier document.
    fn equal(&self, old: &Block, new: &Block) -> bool {
        let Some(map) = &self.renumbered else { return old == new };
        let (Ok(old), Ok(mut new)) = (serde_json::to_value(old), serde_json::to_value(new)) else { return false };
        renumber(&mut new, map);
        old == new
    }

    /// Whether only the blocks in the cells of two tables can differ.
    fn same_shape(&self, a: &Table, b: &Table) -> bool {
        let cells = |t: &Table| t.rows.iter().map(|r| r.cells.len()).collect::<Vec<_>>();
        if cells(a) != cells(b) {
            return false;
        }
        if self.renumbered.is_some() {
            return self.equal(&shell(a), &shell(b));
        }
        a.props == b.props
            && a.grid == b.grid
            && a.controls == b.controls
            && a.rows.iter().zip(&b.rows).all(|(r, s)| {
                r.props == s.props
                    && r.controls == s.controls
                    && r.cells.iter().zip(&s.cells).all(|(c, d)| c.props == d.props && c.controls == d.controls)
            })
    }

    /// Adds the blocks of a list that goes as a whole, and everything nested in them.
    fn enclose(&mut self, container: Container, blocks: &Blocks, depth: usize) {
        for (i, block) in (0u32..).zip(blocks) {
            let Some(id) = self.ids.id_at(&container, i) else { continue };
            self.change.enclosed.insert(id);
            if let Block::Table(table) = &**block {
                self.change.table_removed = true;
                self.enclose_cells(id, table, depth);
            }
        }
    }

    fn enclose_cells(&mut self, id: BlockId, table: &Table, depth: usize) {
        if depth >= PARA_WALK_DEPTH {
            return;
        }
        for (row, r) in (0u32..).zip(&table.rows) {
            for (cell, c) in (0u32..).zip(&r.cells) {
                // Not `enclose`: a table nested in a replaced one is not a removed table.
                let container = Container::Cell { table: id, row, cell };
                for (i, block) in (0u32..).zip(&c.blocks) {
                    let Some(inner) = self.ids.id_at(&container, i) else { continue };
                    self.change.enclosed.insert(inner);
                    if let Block::Table(table) = &**block {
                        self.enclose_cells(inner, table, depth + 1);
                    }
                }
            }
        }
    }

    /// Within a gap between shared blocks, the pairs of equal content: a command that rebuilds
    /// every block (Accept All) leaves most of them as they were.
    fn equal_anchors(&mut self, old: &[Arc<Block>], new: &[Arc<Block>]) -> Vec<(usize, usize)> {
        // One block against one, the usual keystroke, has nothing to choose between.
        if old.is_empty() || new.is_empty() || (old.len() == 1 && new.len() == 1) {
            return Vec::new();
        }
        let mut places: HashMap<String, Vec<usize>> = HashMap::new();
        for (j, block) in new.iter().enumerate() {
            if let Some(key) = content(block, self.renumbered.as_deref()) {
                places.entry(key).or_default().push(j);
            }
        }
        let mut found = Vec::new();
        for (i, block) in old.iter().enumerate() {
            let Some(at) = content(block, None).and_then(|key| places.get(&key)) else { continue };
            // Where this block would be if blocks were only added, or only removed, before it.
            let lowest = (i + new.len()).saturating_sub(old.len()).min(i);
            let from = at.partition_point(|&j| j < lowest).min(at.len().saturating_sub(MAX_EQUAL_PLACES));
            found.extend(at.iter().skip(from).take(MAX_EQUAL_PLACES).rev().map(|&j| (i, j)));
        }
        let run = longest_run(&found);
        // Each is a block found to be as it was; the rest are compared in pairs.
        self.stats.value_compares += run.len();
        run
    }

    fn container(&mut self, container: Container, before: &Blocks, after: &Blocks, depth: usize) {
        let prefix = before.iter().zip(after).take_while(|(a, b)| self.same_block(a, b)).count();
        let (old, new) = (before.get(prefix..).unwrap_or_default(), after.get(prefix..).unwrap_or_default());
        let suffix = old.iter().rev().zip(new.iter().rev()).take_while(|(a, b)| self.same_block(a, b)).count();
        let old = old.get(..old.len() - suffix).unwrap_or_default();
        let new = new.get(..new.len() - suffix).unwrap_or_default();
        if old.is_empty() && new.is_empty() {
            return;
        }
        let ids = self.ids;
        let id_at = |index: usize| {
            let id = u32::try_from(index).ok().and_then(|i| ids.id_at(&container, i));
            if id.is_none() {
                log::warn!("no identity for block {index} of {container:?}");
            }
            id
        };
        self.stats.pointer_checks += old.len();
        let mut anchors = anchors(old, new);
        anchors.push((old.len(), new.len()));
        let (mut i, mut j) = (0, 0);
        let mut by_content = Vec::new();
        for &(i_end, j_end) in &anchors {
            let found = self.equal_anchors(old.get(i..i_end).unwrap_or_default(), new.get(j..j_end).unwrap_or_default());
            by_content.extend(found.into_iter().map(|(a, b)| (i + a, j + b)));
            (i, j) = (i_end + 1, j_end + 1);
        }
        anchors.extend(by_content);
        anchors.sort_unstable();
        let mut ops = Vec::new();
        let mut previous = prefix.checked_sub(1).and_then(id_at);
        let (mut i, mut j) = (0, 0);
        // Between two unchanged blocks, pair by position.
        for (i_end, j_end) in anchors {
            let paired = (i_end - i).min(j_end - j);
            for (k, (a, b)) in old.iter().skip(i).zip(new.iter().skip(j)).take(paired).enumerate() {
                let Some(id) = id_at(prefix + i + k) else { continue };
                self.pair(id, a, b, depth, &mut ops);
                previous = Some(id);
            }
            let added: Vec<_> = new.iter().take(j_end).skip(j + paired).cloned().collect();
            if !added.is_empty() {
                ops.push(BlockOp::Insert { after: previous, blocks: added });
            }
            for (k, block) in old.iter().enumerate().take(i_end).skip(i + paired) {
                let Some(id) = id_at(prefix + k) else { continue };
                if let Block::Table(table) = &**block {
                    self.change.table_removed = true;
                    self.enclose_cells(id, table, depth);
                }
                ops.push(BlockOp::Remove { id });
            }
            if i_end < old.len() {
                previous = id_at(prefix + i_end);
            }
            (i, j) = (i_end + 1, j_end + 1);
        }
        if !ops.is_empty() {
            self.change.containers.push(ContainerChange { container, ops });
        }
    }

    fn pair(&mut self, id: BlockId, old: &Arc<Block>, new: &Arc<Block>, depth: usize, ops: &mut Vec<BlockOp>) {
        if let (Block::Table(a), Block::Table(b)) = (&**old, &**new)
            && depth < PARA_WALK_DEPTH
            && self.same_shape(a, b)
        {
            for (row, (r, s)) in (0u32..).zip(a.rows.iter().zip(&b.rows)) {
                for (cell, (c, d)) in (0u32..).zip(r.cells.iter().zip(&s.cells)) {
                    self.container(Container::Cell { table: id, row, cell }, &c.blocks, &d.blocks, depth + 1);
                }
            }
            return;
        }
        self.stats.value_compares += 1;
        if !self.equal(old, new) {
            let table_structure = old.as_table().is_some() || new.as_table().is_some();
            if let Block::Table(table) = &**old {
                self.enclose_cells(id, table, depth);
            }
            ops.push(BlockOp::Replace { id, block: new.clone(), table_structure });
        }
    }
}
