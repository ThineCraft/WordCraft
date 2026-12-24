//! Applying `wordcraft/1` entries in log order (design 3.2-3.4).
//!
//! Applying reads only the entry, its stamp and its sender's participant number, so every
//! editor that applies the same entries in the same order holds the same document, identities
//! and holds. The stamp is read only where [`Applied::read_stamp`] says so: an entry whose
//! outcome did not depend on it changes nothing stamp-related either (`alive_ms`,
//! `last_stamp_ms`), because its author does not apply it again once it has one.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use wordcraft_doc::{Block, Blocks, Document, PARA_WALK_DEPTH, Part, Table};

use crate::entry::{BlocksEntry, DocPart, Entry, MediaRef, NumberingOp, Op, StyleOp, WireBlock, map_revisions};
use crate::renumber::{self, remove_revisions};
use crate::{BlockId, CoauthorError, Container, DocIds, Holds, Participant};

/// What every editor of a live room holds alike: the document and what goes beside it.
#[derive(Clone, Debug, PartialEq)]
pub struct SharedState {
    pub doc: Document,
    pub ids: Arc<DocIds>,
    pub holds: Arc<Holds>,
    /// The display name of the author of the last content entry (D483).
    pub last_author: String,
    /// The newest stamp a hold, keep or hold-taking entry was applied with.
    pub last_stamp_ms: i64,
    /// Pictures named by an entry whose bytes this editor does not have yet, by key.
    pub missing_media: BTreeMap<String, MediaRef>,
}

impl SharedState {
    /// The state of a base file opened live with no session data: every block numbered in
    /// document order for participant 0, nothing held.
    pub fn from_base(doc: Document) -> Result<SharedState, CoauthorError> {
        let ids = DocIds::number_base(&doc);
        ids.check_against(&doc)?;
        Ok(SharedState {
            doc,
            ids: Arc::new(ids),
            holds: Arc::default(),
            last_author: String::new(),
            last_stamp_ms: 0,
            missing_media: BTreeMap::new(),
        })
    }
}

/// Who sent the entry being applied, and the server's stamp on it (`None` while it waits).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Applying {
    pub participant: Participant,
    pub stamp_ms: Option<i64>,
}

/// Why an entry had no effect, alike on every editor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NoEffect {
    /// Someone else holds a block the entry needs, and their hold is not stale.
    HeldByOther { block: BlockId, holder: Participant },
    /// The block changed since the entry was made (D489).
    VersionChanged { block: BlockId },
    /// A block the entry names, or inserts after, is gone.
    MissingAnchor { block: BlockId },
    /// A release or keep from someone who holds none of the blocks.
    NotHolder,
    /// The entry does not fit the document.
    Invalid(String),
    /// The entry removes something still named, or names something removed first: it would
    /// leave a name with nothing behind it (see `named`).
    Unnamed(String),
}

impl std::fmt::Display for NoEffect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NoEffect::HeldByOther { block, holder } => write!(f, "block {block:?} is held by participant {holder}"),
            NoEffect::VersionChanged { block } => write!(f, "block {block:?} changed since the entry was made"),
            NoEffect::MissingAnchor { block } => write!(f, "block {block:?} is gone"),
            NoEffect::NotHolder => f.write_str("the sender holds none of the blocks"),
            NoEffect::Invalid(why) => write!(f, "invalid entry: {why}"),
            NoEffect::Unnamed(why) => write!(f, "{why}"),
        }
    }
}

/// What applying an entry did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Applied {
    pub effect: Result<(), NoEffect>,
    /// Whether the outcome depended on the stamp, so a waiting entry must be applied again
    /// with its stamp (P5).
    pub read_stamp: bool,
}

/// Applies one entry; an entry that has no effect changes nothing.
pub fn apply(state: &mut SharedState, entry: &Entry, applying: Applying) -> Applied {
    match entry {
        Entry::Hold { blocks } => hold(state, blocks, applying),
        Entry::Release { blocks } => release(state, blocks, applying.participant),
        Entry::Keep => keep(state, applying),
        Entry::Blocks(blocks) => apply_blocks(state, blocks, applying),
    }
}

fn invalid(why: impl Into<String>) -> NoEffect {
    NoEffect::Invalid(why.into())
}

fn note_stamp(state: &mut SharedState, stamp_ms: Option<i64>) {
    if let Some(stamp) = stamp_ms {
        state.last_stamp_ms = state.last_stamp_ms.max(stamp);
    }
}

fn note_media(doc: &Document, missing: &mut BTreeMap<String, MediaRef>, media: &MediaRef) {
    let key = media.key();
    if !doc.media.contains_key(&key) {
        missing.insert(key, media.clone());
    }
}

fn has_repeats(ids: &[BlockId]) -> bool {
    ids.iter().collect::<BTreeSet<_>>().len() != ids.len()
}

/// A hold takes all its blocks or none, and always reads its stamp.
fn hold(state: &mut SharedState, blocks: &[BlockId], applying: Applying) -> Applied {
    let effect = check_hold(state, blocks, applying);
    if effect.is_ok() {
        Arc::make_mut(&mut state.holds).take(blocks, applying.participant, applying.stamp_ms);
        note_stamp(state, applying.stamp_ms);
    }
    Applied { effect, read_stamp: true }
}

fn check_hold(state: &SharedState, blocks: &[BlockId], applying: Applying) -> Result<(), NoEffect> {
    if blocks.is_empty() || has_repeats(blocks) {
        return Err(invalid("a hold names no block, or one block twice"));
    }
    if let Some(block) = blocks.iter().find(|id| state.ids.locate(**id).is_none()) {
        return Err(NoEffect::MissingAnchor { block: *block });
    }
    for block in blocks {
        if !state.holds.may_take(*block, applying.participant, applying.stamp_ms) {
            let holder = state.holds.holder(*block).unwrap_or_default();
            return Err(NoEffect::HeldByOther { block: *block, holder });
        }
    }
    Ok(())
}

/// A release frees only the sender's holds.
fn release(state: &mut SharedState, blocks: &[BlockId], who: Participant) -> Applied {
    let mine: Vec<BlockId> = blocks.iter().copied().filter(|id| state.holds.holder(*id) == Some(who)).collect();
    let effect = if mine.is_empty() {
        Err(NoEffect::NotHolder)
    } else {
        Arc::make_mut(&mut state.holds).release(&mine, who);
        Ok(())
    };
    Applied { effect, read_stamp: false }
}

/// A keep marks the sender alive at its stamp.
fn keep(state: &mut SharedState, applying: Applying) -> Applied {
    let who = applying.participant;
    let effect = if !state.holds.holds_any(who) {
        Err(NoEffect::NotHolder)
    } else {
        if let Some(stamp) = applying.stamp_ms {
            Arc::make_mut(&mut state.holds).keep(who, stamp);
            note_stamp(state, applying.stamp_ms);
        }
        Ok(())
    };
    Applied { effect, read_stamp: true }
}

/// A `blocks` entry applies whole or not at all. First everything that does not depend on the
/// stamp is checked (blocks exist, versions, anchors, identities); then the holds, which may.
fn apply_blocks(state: &mut SharedState, entry: &BlocksEntry, applying: Applying) -> Applied {
    let who = applying.participant;
    // Numbers someone else took since the entry was made are changed first, alike everywhere.
    let entry = match renumber::prepare(state, entry) {
        Ok(entry) => entry,
        Err(no) => return Applied { effect: Err(no), read_stamp: false },
    };
    let entry = &*entry;
    let Checked { touched, take } = match check_blocks(state, entry, who) {
        Ok(checked) => checked,
        Err(no) => return Applied { effect: Err(no), read_stamp: false },
    };
    let mut read_stamp = false;
    let mut taken_from_others = Vec::new();
    for id in &touched {
        let Some(holder) = state.holds.holder(*id) else { continue };
        if holder == who {
            continue;
        }
        read_stamp = true;
        if !state.holds.may_take(*id, who, applying.stamp_ms) {
            return Applied { effect: Err(NoEffect::HeldByOther { block: *id, holder }), read_stamp };
        }
        taken_from_others.push(*id);
    }
    // A hold that changes hands from nobody reads the stamp too (P5), as does the first hold of
    // someone who held nothing.
    let takes_free = take.iter().any(|id| state.ids.locate(*id).is_some() && state.holds.holder(*id).is_none());
    let first_hold = !take.is_empty() && !state.holds.holds_any(who);
    read_stamp |= takes_free || first_hold;

    let mut work = Work { doc: state.doc.clone(), ids: (*state.ids).clone(), gone: Vec::new(), rev_map: Vec::new() };
    if let Err(why) = work.run(entry) {
        return Applied { effect: Err(NoEffect::Invalid(why)), read_stamp };
    }
    if let Some(why) = crate::named::left_unnamed(&state.doc, &work.doc, entry) {
        return Applied { effect: Err(NoEffect::Unnamed(why)), read_stamp };
    }
    let mut missing = state.missing_media.clone();
    for media in &entry.media {
        note_media(&work.doc, &mut missing, media);
    }
    let mut holds = (*state.holds).clone();
    holds.forget(&work.gone);
    holds.forget(&taken_from_others);
    if !take.is_empty() {
        holds.take(&take, who, if read_stamp { applying.stamp_ms } else { None });
    }
    state.doc = work.doc;
    state.ids = Arc::new(work.ids);
    state.holds = Arc::new(holds);
    state.missing_media = missing;
    state.last_author.clone_from(&entry.author);
    if read_stamp {
        note_stamp(state, applying.stamp_ms);
    }
    Applied { effect: Ok(()), read_stamp }
}

/// What a `blocks` entry needs from the holds.
struct Checked {
    /// The existing blocks whose holds the entry needs, in entry order: those it replaces or
    /// removes, everything nested in a table it replaces or removes (D478), and the blocks of
    /// parts it removes. Each must be free, the sender's, or stale.
    touched: Vec<BlockId>,
    /// The paragraphs the sender holds once the entry applies: every paragraph it replaces or
    /// makes (D474), whether or not its `holds` names them.
    take: Vec<BlockId>,
}

fn check_blocks(state: &SharedState, entry: &BlocksEntry, who: Participant) -> Result<Checked, NoEffect> {
    let mut check =
        Check { state, who, touched: Vec::new(), named: BTreeSet::new(), new: BTreeSet::new(), new_depth: BTreeMap::new(), paragraphs: Vec::new() };
    let (doc, ids) = (&state.doc, &*state.ids);
    if has_repeats_u32(&entry.parts_removed) {
        return Err(invalid("a part is removed twice"));
    }
    for part in &entry.parts_removed {
        if !doc.parts.contains_key(part) {
            return Err(invalid(format!("part {part} is gone")));
        }
        for id in ids.ids_in(&Container::Part(*part)) {
            check.touched.push(id);
            check.touched.extend(ids.nested_in(id));
        }
    }
    let mut removed = BTreeSet::new();
    if let Some(id) = entry.revisions_removed.iter().find(|id| ids.revision_index(**id).is_none() || !removed.insert(**id)) {
        return Err(invalid(format!("tracked change {id:?} cannot be removed")));
    }
    for (id, _) in &entry.revisions_added {
        check.fresh(*id)?;
    }
    for id in &entry.rev_table {
        if ids.revision_index(*id).is_none() && !entry.revisions_added.iter().any(|(added, _)| added == id) {
            return Err(invalid(format!("tracked change {id:?} is unknown")));
        }
    }

    if has_repeats_u32(&entry.parts_created.iter().map(|p| p.id).collect::<Vec<_>>()) {
        return Err(invalid("a part is made twice"));
    }
    for part in &entry.parts_created {
        for (id, block) in &part.blocks {
            check.new_block(*id, block, 0)?;
        }
    }
    for part in &entry.parts_changed {
        if !doc.parts.contains_key(&part.id) {
            return Err(invalid(format!("part {} is gone", part.id)));
        }
    }
    for ops in &entry.containers {
        for op in &ops.ops {
            check.op(&ops.container, op)?;
        }
    }
    // `holds` repeats what the entry's changes take; it may name nothing else.
    if let Some(id) = entry.holds.iter().find(|id| !check.paragraphs.contains(id)) {
        return Err(invalid(format!("the entry holds {id:?}, which is not a paragraph it changes")));
    }
    if entry.media.iter().any(|m| !m.is_well_formed()) {
        return Err(invalid("a picture hash is not 64 hex digits"));
    }
    let mut seen = BTreeSet::new();
    Ok(Checked { touched: check.touched.into_iter().filter(|id| seen.insert(*id)).collect(), take: check.paragraphs })
}

fn has_repeats_u32(ids: &[u32]) -> bool {
    ids.iter().collect::<BTreeSet<_>>().len() != ids.len()
}

struct Check<'a> {
    state: &'a SharedState,
    who: Participant,
    touched: Vec<BlockId>,
    /// Existing blocks the entry replaces or removes.
    named: BTreeSet<BlockId>,
    /// Identities the entry gives out.
    new: BTreeSet<BlockId>,
    /// How many tables deep the container of each new top-level block is, so that a later
    /// insert of the same entry may follow it.
    new_depth: BTreeMap<BlockId, usize>,
    /// The paragraphs the entry replaces or makes, in entry order.
    paragraphs: Vec<BlockId>,
}

impl Check<'_> {
    fn fresh(&mut self, id: BlockId) -> Result<(), NoEffect> {
        if id.0 != self.who || !self.state.ids.is_fresh(id) || !self.new.insert(id) {
            return Err(invalid(format!("{id:?} is not a new identity of the sender")));
        }
        Ok(())
    }

    /// An existing block the entry changes: it exists and is at the version the entry was made
    /// from.
    fn existing(&mut self, id: BlockId, base_version: u64) -> Result<(Container, Arc<Block>), NoEffect> {
        if !self.named.insert(id) {
            return Err(invalid(format!("{id:?} is changed twice")));
        }
        let (container, _) = self.state.ids.locate(id).ok_or(NoEffect::MissingAnchor { block: id })?;
        let block = block_at(&self.state.doc, &self.state.ids, id).ok_or(NoEffect::MissingAnchor { block: id })?;
        if self.state.ids.version(id) != base_version {
            return Err(NoEffect::VersionChanged { block: id });
        }
        self.touched.push(id);
        Ok((container, block.clone()))
    }

    fn depth(&self, container: &Container) -> Result<usize, NoEffect> {
        self.state.ids.depth(container).ok_or_else(|| invalid("a container is too deep"))
    }

    fn op(&mut self, container: &Container, op: &Op) -> Result<(), NoEffect> {
        match op {
            Op::Replace { id, base_version, block } => {
                let (home, old) = self.existing(*id, *base_version)?;
                if block.block.as_para().is_some() {
                    self.paragraphs.push(*id);
                }
                // The blocks nested in a table replaced whole are all checked for holds, and the
                // ones it keeps for their versions; the ones it drops are not: delete wins (D478).
                let old_nested = match &*old {
                    Block::Table(_) => self.state.ids.nested_in(*id),
                    Block::Para(_) => Vec::new(),
                };
                self.touched.extend(&old_nested);
                let depth = self.depth(&home)?;
                self.nested(block, depth, &old_nested.into_iter().collect())
            }
            Op::Insert { after, blocks } => {
                let depth = match after {
                    // An anchor may be a block an earlier insert of this entry made.
                    Some(anchor) => match self.new_depth.get(anchor) {
                        Some(depth) => *depth,
                        None => {
                            let (home, _) = self.state.ids.locate(*anchor).ok_or(NoEffect::MissingAnchor { block: *anchor })?;
                            self.depth(&home)?
                        }
                    },
                    None => {
                        if let Container::Cell { table, .. } = container
                            && self.state.ids.locate(*table).is_none()
                        {
                            return Err(NoEffect::MissingAnchor { block: *table });
                        }
                        if blocks_of(&self.state.doc, &self.state.ids, container, 0).is_none() {
                            return Err(invalid(format!("{container:?} is gone")));
                        }
                        self.depth(container)?
                    }
                };
                for (id, block) in blocks {
                    self.new_block(*id, block, depth)?;
                }
                Ok(())
            }
            Op::Remove { id, base_version } => {
                let (_, old) = self.existing(*id, *base_version)?;
                if old.as_table().is_some() {
                    self.touched.extend(self.state.ids.nested_in(*id));
                }
                Ok(())
            }
        }
    }

    fn new_block(&mut self, id: BlockId, block: &WireBlock, depth: usize) -> Result<(), NoEffect> {
        self.fresh(id)?;
        self.new_depth.insert(id, depth);
        if block.block.as_para().is_some() {
            self.paragraphs.push(id);
        }
        self.nested(block, depth, &BTreeSet::new())
    }

    /// The blocks nested in a sent block: one identity for each, either one that was nested in
    /// the block it replaces, at its version, or a new one at version 0.
    fn nested(&mut self, block: &WireBlock, depth: usize, old: &BTreeSet<BlockId>) -> Result<(), NoEffect> {
        if block.nested.len() != count_nested(&block.block, depth) {
            return Err(invalid("a table lists the wrong number of nested blocks"));
        }
        for (id, version) in &block.nested {
            if old.contains(id) {
                if !self.named.insert(*id) {
                    return Err(invalid(format!("{id:?} is changed twice")));
                }
                if self.state.ids.version(*id) != *version {
                    return Err(NoEffect::VersionChanged { block: *id });
                }
            } else {
                self.fresh(*id)?;
                if *version != 0 {
                    return Err(invalid(format!("new block {id:?} has a version")));
                }
            }
        }
        Ok(())
    }
}

/// How many blocks are nested in `block`, a block of a container `depth` tables deep, as
/// [`DocIds::number_base`] counts them.
pub(crate) fn count_nested(block: &Block, depth: usize) -> usize {
    let Block::Table(table) = block else { return 0 };
    if depth + 1 > PARA_WALK_DEPTH {
        return 0;
    }
    table.rows.iter().flat_map(|r| &r.cells).flat_map(|c| &c.blocks).map(|b| 1 + count_nested(b, depth + 1)).sum()
}

/// The block `id`, wherever it is.
pub(crate) fn block_at<'d>(doc: &'d Document, ids: &DocIds, id: BlockId) -> Option<&'d Arc<Block>> {
    let (container, index) = ids.locate(id)?;
    blocks_of(doc, ids, &container, 0)?.get(index as usize)
}

/// The list of blocks a container is.
pub(crate) fn blocks_of<'d>(doc: &'d Document, ids: &DocIds, container: &Container, depth: usize) -> Option<&'d Blocks> {
    match container {
        Container::Body => Some(&doc.body),
        Container::Part(part) => doc.parts.get(part).map(|p| &p.blocks),
        Container::Cell { table, row, cell } => {
            if depth > PARA_WALK_DEPTH {
                return None;
            }
            let (outer, index) = ids.locate(*table)?;
            let table = blocks_of(doc, ids, &outer, depth + 1)?.get(index as usize)?.as_table()?;
            Some(&table.rows.get(*row as usize)?.cells.get(*cell as usize)?.blocks)
        }
    }
}

pub(crate) fn blocks_mut<'d>(doc: &'d mut Document, ids: &DocIds, container: &Container, depth: usize) -> Option<&'d mut Blocks> {
    match container {
        Container::Body => Some(&mut doc.body),
        Container::Part(part) => doc.parts.get_mut(part).map(|p| &mut p.blocks),
        Container::Cell { table, row, cell } => {
            if depth > PARA_WALK_DEPTH {
                return None;
            }
            let (outer, index) = ids.locate(*table)?;
            let block = blocks_mut(doc, ids, &outer, depth + 1)?.get_mut(index as usize)?;
            let Block::Table(table) = Arc::make_mut(block) else { return None };
            Some(&mut table.rows.get_mut(*row as usize)?.cells.get_mut(*cell as usize)?.blocks)
        }
    }
}

/// An entry being applied to copies, so that a failure part way leaves the state as it was.
struct Work {
    doc: Document,
    ids: DocIds,
    /// Blocks that are gone, with everything nested in them.
    gone: Vec<BlockId>,
    /// For each position of the entry's `rev_table`, the local tracked-change index.
    rev_map: Vec<u32>,
}

type Fallible = Result<(), String>;

impl Work {
    fn run(&mut self, entry: &BlocksEntry) -> Fallible {
        for part in &entry.parts_removed {
            self.doc.parts.remove(part);
            let gone = self.ids.drop_container(&Container::Part(*part));
            self.gone.extend(gone);
        }
        for (id, revision) in &entry.revisions_added {
            self.ids.push_revision(*id).map_err(|e| e.to_string())?;
            self.doc.revisions.push(revision.clone());
        }
        self.rev_map = entry
            .rev_table
            .iter()
            .map(|id| self.ids.revision_index(*id).ok_or_else(|| format!("tracked change {id:?} is unknown")))
            .collect::<Result<_, _>>()?;
        for part in &entry.parts_created {
            if self.doc.parts.contains_key(&part.id) {
                return Err(format!("part {} is taken", part.id));
            }
            self.doc.parts.insert(part.id, Part { kind: part.kind, blocks: Vec::new(), body: part.body });
            let container = Container::Part(part.id);
            for (at, (id, block)) in (0u32..).zip(&part.blocks) {
                self.insert_block(&container, at, *id, block)?;
            }
        }
        for changed in &entry.parts_changed {
            let part = self.doc.parts.get_mut(&changed.id).ok_or_else(|| format!("part {} is gone", changed.id))?;
            part.kind = changed.kind;
            part.body = changed.body;
        }
        for ops in &entry.containers {
            for op in &ops.ops {
                match op {
                    Op::Replace { id, block, .. } => self.replace(*id, block)?,
                    Op::Insert { after, blocks } => {
                        let (container, mut at) = match after {
                            Some(anchor) => {
                                let (container, index) = self.ids.locate(*anchor).ok_or_else(|| format!("{anchor:?} is gone"))?;
                                (container, index.saturating_add(1))
                            }
                            None => (ops.container, 0),
                        };
                        for (id, block) in blocks {
                            self.insert_block(&container, at, *id, block)?;
                            at = at.saturating_add(1);
                        }
                    }
                    Op::Remove { id, .. } => self.remove(*id)?,
                }
            }
        }
        if !entry.styles.is_empty() {
            let sheet = Arc::make_mut(&mut self.doc.styles);
            for op in &entry.styles {
                match op {
                    StyleOp::Set(style) => sheet.upsert((**style).clone()),
                    StyleOp::Remove(id) => {
                        sheet.remove(id);
                    }
                }
            }
        }
        if !entry.numbering.is_empty() {
            let numbering = Arc::make_mut(&mut self.doc.numbering);
            for op in &entry.numbering {
                match op {
                    NumberingOp::AddNum(num) => {
                        if numbering.nums.iter().any(|n| n.id == num.id) {
                            return Err(format!("list {} is taken", num.id));
                        }
                        numbering.nums.push(num.clone());
                    }
                    NumberingOp::AddAbstract(a) => {
                        if numbering.abstracts.iter().any(|n| n.id == a.id) {
                            return Err(format!("abstract list {} is taken", a.id));
                        }
                        numbering.abstracts.push(a.clone());
                    }
                    NumberingOp::SetNum(num) => match numbering.nums.iter_mut().find(|n| n.id == num.id) {
                        Some(n) => *n = num.clone(),
                        None => numbering.nums.push(num.clone()),
                    },
                    NumberingOp::RemoveNum(id) => numbering.nums.retain(|n| n.id != *id),
                    NumberingOp::SetAbstract(a) => match numbering.abstracts.iter_mut().find(|n| n.id == a.id) {
                        Some(n) => *n = a.clone(),
                        None => numbering.abstracts.push(a.clone()),
                    },
                    NumberingOp::RemoveAbstract(id) => numbering.abstracts.retain(|n| n.id != *id),
                }
            }
        }
        for part in &entry.doc_parts {
            set_doc_part(&mut self.doc, part);
        }
        for (id, comment) in &entry.comments {
            self.doc.comments.insert(*id, comment.clone());
        }
        for id in &entry.comments_removed {
            self.doc.comments.remove(id);
        }
        // Last, so that the blocks just placed are renumbered with the rest.
        remove_revisions(&mut self.doc, &mut self.ids, &entry.revisions_removed);
        Ok(())
    }

    /// The sent block with its tracked-change numbers made local.
    fn block(&self, sent: &WireBlock) -> Result<Block, String> {
        if self.rev_map.is_empty() {
            return Ok(sent.block.clone());
        }
        map_revisions(&sent.block, &mut |n| self.rev_map.get(n as usize).copied())
            .ok_or_else(|| "a block names a tracked change the entry does not".into())
    }

    fn list(&mut self, container: &Container) -> Result<&mut Blocks, String> {
        blocks_mut(&mut self.doc, &self.ids, container, 0).ok_or_else(|| format!("{container:?} is gone"))
    }

    fn insert_block(&mut self, container: &Container, at: u32, id: BlockId, sent: &WireBlock) -> Fallible {
        let block = Arc::new(self.block(sent)?);
        let list = self.list(container)?;
        if at as usize > list.len() {
            return Err(format!("{container:?} has no place {at}"));
        }
        list.insert(at as usize, block.clone());
        self.ids.place_new(container, at, id).map_err(|e| e.to_string())?;
        if let Block::Table(table) = &*block {
            let depth = self.ids.depth(container).ok_or("a container is too deep")?;
            self.place_cells(id, table, depth, &mut sent.nested.iter(), &BTreeMap::new())?;
        }
        Ok(())
    }

    fn replace(&mut self, id: BlockId, sent: &WireBlock) -> Fallible {
        let (container, index) = self.ids.locate(id).ok_or_else(|| format!("{id:?} is gone"))?;
        let block = Arc::new(self.block(sent)?);
        let slot = self.list(&container)?.get_mut(index as usize).ok_or_else(|| format!("{id:?} is gone"))?;
        let old = std::mem::replace(slot, block.clone());
        if old.as_table().is_some() || block.as_table().is_some() {
            let depth = self.ids.depth(&container).ok_or("a container is too deep")?;
            let mut was = BTreeMap::new();
            if let Block::Table(table) = &*old {
                self.collect_nested(id, table, depth, &mut was);
            }
            let dropped = self.ids.drop_cells(id);
            if let Block::Table(table) = &*block {
                self.place_cells(id, table, depth, &mut sent.nested.iter(), &was)?;
            }
            self.gone.extend(dropped.into_iter().filter(|nested| self.ids.locate(*nested).is_none()));
        }
        self.ids.bump(id);
        Ok(())
    }

    fn remove(&mut self, id: BlockId) -> Fallible {
        let (container, index) = self.ids.locate(id).ok_or_else(|| format!("{id:?} is gone"))?;
        let list = self.list(&container)?;
        if index as usize >= list.len() {
            return Err(format!("{id:?} is gone"));
        }
        list.remove(index as usize);
        self.ids.remove(id).map_err(|e| e.to_string())?;
        self.gone.push(id);
        let nested = self.ids.drop_cells(id);
        self.gone.extend(nested);
        Ok(())
    }

    /// The identity, version and content of every block nested in `table`.
    fn collect_nested(&self, id: BlockId, table: &Table, depth: usize, out: &mut BTreeMap<BlockId, (u64, Arc<Block>)>) {
        if depth + 1 > PARA_WALK_DEPTH {
            return;
        }
        for (row, r) in (0u32..).zip(&table.rows) {
            for (cell, c) in (0u32..).zip(&r.cells) {
                let container = Container::Cell { table: id, row, cell };
                for (at, block) in (0u32..).zip(&c.blocks) {
                    let Some(nested) = self.ids.id_at(&container, at) else { continue };
                    out.insert(nested, (self.ids.version(nested), block.clone()));
                    if let Block::Table(inner) = &**block {
                        self.collect_nested(nested, inner, depth + 1, out);
                    }
                }
            }
        }
    }

    /// Gives the blocks nested in `table` the identities `listed`, in document order. One that
    /// was nested in the table it replaces keeps its version, plus one if its content changed.
    fn place_cells<'e>(
        &mut self,
        id: BlockId,
        table: &Table,
        depth: usize,
        listed: &mut impl Iterator<Item = &'e (BlockId, u64)>,
        was: &BTreeMap<BlockId, (u64, Arc<Block>)>,
    ) -> Fallible {
        if depth + 1 > PARA_WALK_DEPTH {
            return Ok(());
        }
        for (row, r) in (0u32..).zip(&table.rows) {
            for (cell, c) in (0u32..).zip(&r.cells) {
                let container = Container::Cell { table: id, row, cell };
                for (at, block) in (0u32..).zip(&c.blocks) {
                    let (nested, _) = listed.next().ok_or("a table lists too few nested blocks")?;
                    match was.get(nested) {
                        Some((version, old)) => {
                            self.ids.put_back(&container, at, *nested).map_err(|e| e.to_string())?;
                            self.ids.set_version(*nested, if **old == **block { *version } else { version.saturating_add(1) });
                        }
                        None => self.ids.place_new(&container, at, *nested).map_err(|e| e.to_string())?,
                    }
                    if let Block::Table(inner) = &**block {
                        self.place_cells(*nested, inner, depth + 1, listed, was)?;
                    }
                }
            }
        }
        Ok(())
    }
}

pub(crate) fn set_doc_part(doc: &mut Document, part: &DocPart) {
    match part {
        DocPart::Settings(settings) => doc.settings = (**settings).clone(),
        DocPart::LastSection(section) => doc.last_section = section.clone(),
        DocPart::Core(core) => doc.core = core.clone(),
        DocPart::Sources(sources) => doc.sources = sources.clone(),
        DocPart::CustomProps(props) => doc.custom_props = props.clone(),
        DocPart::FootnoteSeparators(separators) => doc.footnote_separators = separators.clone(),
        DocPart::EndnoteSeparators(separators) => doc.endnote_separators = separators.clone(),
        DocPart::Glossary(glossary) => doc.glossary = glossary.clone(),
        DocPart::StyleDefaults { chr, para, default_para_present, latent_styles } => {
            let sheet = Arc::make_mut(&mut doc.styles);
            sheet.default_chr = (**chr).clone();
            sheet.default_para = (**para).clone();
            sheet.default_para_present = *default_para_present;
            sheet.latent_styles.clone_from(latent_styles);
        }
    }
}
