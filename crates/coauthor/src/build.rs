//! Entries from changes: what a command did, as the `wordcraft/1` entry every editor applies.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use collab_live::ids::{IdError, LiveId};
use wordcraft_doc::edit::{Renumber, block_refs, renumber_block};
use wordcraft_doc::{Block, Blocks, Document, NoteSeparators, PARA_WALK_DEPTH, Table};

use crate::apply::{block_at, count_nested};
use crate::entry::{BlocksEntry, ChangedPart, ContainerOps, DocPart, Entry, MediaRef, NewPart, NumberingOp, Op, StyleOp, WireBlock, map_revisions};
use crate::media::{MAX_MEDIA_BYTES, media_key, mime_of_key, recorded_hash, sha256_hex, sniff};
use crate::{BlockId, BlockOp, Change, CoauthorError, Container, DocIds, DocPartKind, Participant, SharedState};

/// A picture an entry brings in: its reference, and its bytes when they are here.
pub(crate) type Picture = (MediaRef, Option<Arc<Vec<u8>>>);

/// The entry for `change`, which a command made to `state.doc`, giving `after`. Always a
/// `blocks` entry, so author, styles and numbering travel with the command (D490).
///
/// Identities come from `new_ids`: first for added tracked-change records, then for new blocks
/// in document order, each new block followed by those nested in it (P10).
pub fn build_entry(
    state: &SharedState,
    after: &Document,
    change: &Change,
    author: &str,
    me: Participant,
    new_ids: &mut dyn FnMut(u32) -> Result<LiveId, IdError>,
) -> Result<Entry, CoauthorError> {
    let mut entry = build_blocks(state, after, change, author, me, new_ids)?;
    name_pictures(state, &mut entry, &|key| after.media.get(key).cloned())?;
    Ok(Entry::Blocks(Box::new(entry)))
}

/// [`build_entry`] before the pictures are named: the blocks still have the keys of `after`.
pub(crate) fn build_blocks(
    state: &SharedState,
    after: &Document,
    change: &Change,
    author: &str,
    me: Participant,
    new_ids: &mut dyn FnMut(u32) -> Result<LiveId, IdError>,
) -> Result<BlocksEntry, CoauthorError> {
    let mut entry = BlocksEntry { author: author.to_owned(), ..BlocksEntry::default() };
    let local = revisions(state, after, change, &mut entry, new_ids)?;
    let mut builder = Builder { state, after, me, new_ids, local, rev_table: Vec::new(), entry };

    let mut containers: Vec<_> = change.containers.iter().collect();
    containers.sort_by_cached_key(|c| order_key(&state.ids, &c.container));
    for c in containers {
        let depth = state.ids.depth(&c.container).ok_or_else(|| unknown(&c.container))?;
        let mut ops = Vec::with_capacity(c.ops.len());
        for op in &c.ops {
            ops.push(builder.op(op, depth)?);
        }
        let at_start = c.ops.iter().any(|op| matches!(op, BlockOp::Insert { after: None, .. }));
        let first = (at_start && c.container != Container::Body).then(|| state.ids.id_at(&c.container, 0)).flatten();
        builder.entry.containers.push(ContainerOps { container: c.container, first, ops });
    }
    for id in &change.parts_created {
        let part = after.parts.get(id).ok_or_else(|| unknown(id))?;
        let mut blocks = Vec::with_capacity(part.blocks.len());
        for block in &part.blocks {
            blocks.push(builder.new_block(block, 0)?);
        }
        builder.entry.parts_created.push(NewPart { id: *id, kind: part.kind, body: part.body, blocks });
    }
    let Builder { mut entry, rev_table, .. } = builder;
    entry.rev_table = rev_table;
    entry.parts_removed.clone_from(&change.parts_removed);
    for id in &change.parts_changed {
        let part = after.parts.get(id).ok_or_else(|| unknown(id))?;
        entry.parts_changed.push(ChangedPart { id: *id, kind: part.kind, body: part.body });
    }
    for id in &change.comments_changed {
        let comment = after.comments.get(id).ok_or_else(|| unknown(id))?;
        entry.comments.push((*id, comment.clone()));
    }
    entry.comments_removed.clone_from(&change.comments_removed);
    doc_parts(&state.doc, after, change, &mut entry);
    Ok(entry)
}

/// Every block `entry` sends.
fn sent_blocks(entry: &mut BlocksEntry) -> Vec<&mut Block> {
    let mut out: Vec<&mut Block> = Vec::new();
    for op in entry.containers.iter_mut().flat_map(|c| &mut c.ops) {
        match op {
            Op::Replace { block, .. } => out.push(&mut block.block),
            Op::Insert { blocks, .. } => out.extend(blocks.iter_mut().map(|(_, b)| &mut b.block)),
            Op::Remove { .. } => {}
        }
    }
    out.extend(entry.parts_created.iter_mut().flat_map(|p| p.blocks.iter_mut().map(|(_, b)| &mut b.block)));
    for part in &mut entry.doc_parts {
        match part {
            DocPart::FootnoteSeparators(s) | DocPart::EndnoteSeparators(s) => {
                let lists = [&mut s.separator, &mut s.continuation_separator, &mut s.continuation_notice];
                out.extend(lists.into_iter().flatten().flatten().map(Arc::make_mut));
            }
            DocPart::Glossary(entries) => out.extend(entries.iter_mut().flat_map(|e| &mut e.blocks).map(Arc::make_mut)),
            _ => {}
        }
    }
    out
}

/// The picture keys of what `entry` replaces or removes: those the document shows there now.
fn replaced_keys(state: &SharedState, entry: &BlocksEntry) -> BTreeSet<String> {
    let doc = &state.doc;
    let mut old: Vec<&Arc<Block>> = Vec::new();
    for op in entry.containers.iter().flat_map(|c| &c.ops) {
        if let Op::Replace { id, .. } | Op::Remove { id, .. } = op {
            old.extend(block_at(doc, &state.ids, *id));
        }
    }
    old.extend(entry.parts_removed.iter().filter_map(|id| doc.parts.get(id)).flat_map(|p| &p.blocks));
    let separators = |s: &'_ NoteSeparators| -> Vec<Blocks> {
        [&s.separator, &s.continuation_separator, &s.continuation_notice].into_iter().flatten().cloned().collect()
    };
    let notes: Vec<Blocks> = [&doc.footnote_separators, &doc.endnote_separators].into_iter().flat_map(separators).collect();
    let mut keys = BTreeSet::new();
    if !entry.doc_parts.is_empty() {
        old.extend(notes.iter().flatten());
        old.extend(doc.glossary.iter().flat_map(|e| &e.blocks));
        keys.extend(doc.settings.page_picture.iter().map(|p| p.media.clone()));
    }
    keys.extend(old.into_iter().flat_map(|b| block_refs(b).media));
    keys
}

/// Gives each picture `entry` brings in its `sha256-` key (P11) and lists it in the entry. A
/// picture the replaced content showed keeps its key, as everyone has it; any other, one cut
/// earlier and brought back included, travels by its hash. `bytes` finds a picture by key.
pub(crate) fn name_pictures(
    state: &SharedState,
    entry: &mut BlocksEntry,
    bytes: &dyn Fn(&str) -> Option<Arc<Vec<u8>>>,
) -> Result<Vec<Picture>, CoauthorError> {
    let mut named: BTreeSet<String> = sent_blocks(entry).iter().flat_map(|b| block_refs(b).media).collect();
    for part in &entry.doc_parts {
        if let DocPart::Settings(settings) = part {
            named.extend(settings.page_picture.iter().map(|p| p.media.clone()));
        }
    }
    named.retain(|key| !key.is_empty());
    if named.is_empty() {
        return Ok(Vec::new());
    }
    let shown = replaced_keys(state, entry);
    let mut renamed = Renumber::default();
    let mut pictures: BTreeMap<String, Picture> = BTreeMap::new();
    for key in named.difference(&shown) {
        let (media, found) = match bytes(key) {
            Some(found) => {
                if found.len() as u64 > MAX_MEDIA_BYTES {
                    return Err(CoauthorError::OversizedPicture);
                }
                let media = MediaRef { sha256: sha256_hex(&found), mime: sniff(&found).to_owned(), size: found.len() as u64 };
                let now = media_key(&media.sha256, &media.mime);
                if *key != now {
                    renamed.media.insert(key.clone(), now);
                }
                (media, Some(found))
            }
            None => {
                let Some(sha256) = recorded_hash(key) else { continue };
                (MediaRef { sha256: sha256.to_owned(), mime: mime_of_key(key).to_owned(), size: 0 }, None)
            }
        };
        pictures.entry(media.key()).or_insert((media, found));
    }
    if !renamed.is_empty() {
        for block in sent_blocks(entry) {
            renumber_block(block, &renamed);
        }
        for part in &mut entry.doc_parts {
            if let DocPart::Settings(settings) = part
                && let Some(picture) = &mut settings.page_picture
                && let Some(now) = renamed.media.get(&picture.media)
            {
                picture.media.clone_from(now);
            }
        }
    }
    entry.media = pictures.values().map(|(media, _)| media.clone()).collect();
    Ok(pictures.into_values().collect())
}

fn unknown(what: &impl std::fmt::Debug) -> CoauthorError {
    CoauthorError::UnknownIdentity(format!("{what:?}"))
}

/// The identity of each tracked-change record of `after`, by its index there; fills in the
/// records the change added and removed.
fn revisions(
    state: &SharedState,
    after: &Document,
    change: &Change,
    entry: &mut BlocksEntry,
    new_ids: &mut dyn FnMut(u32) -> Result<LiveId, IdError>,
) -> Result<Vec<BlockId>, CoauthorError> {
    let ids = &state.ids;
    let before = &state.doc.revisions;
    let missing = || CoauthorError::Malformed("identities do not match the document's tracked changes".into());
    if !change.revisions_changed {
        return (0u32..).take(after.revisions.len()).map(|i| ids.revision_id(i).ok_or_else(missing)).collect();
    }
    // Records kept keep their order and come first, as `find_changes` reads them.
    let mut local = Vec::with_capacity(after.revisions.len());
    for (i, record) in (0u32..).zip(before) {
        let id = ids.revision_id(i).ok_or_else(missing)?;
        if after.revisions.get(local.len()) == Some(record) {
            local.push(id);
        } else {
            entry.revisions_removed.push(id);
        }
    }
    let added = after.revisions.get(local.len()..).unwrap_or_default();
    if !added.is_empty() {
        let count = u32::try_from(added.len()).map_err(|_| IdError::Exhausted)?;
        let first = new_ids(count)?;
        for (k, record) in (0u32..).zip(added) {
            let id = LiveId(first.0, first.1.checked_add(k).ok_or(IdError::Exhausted)?);
            local.push(id);
            entry.revisions_added.push((id, record.clone()));
        }
    }
    Ok(local)
}

/// Sorts containers into document order: the body, then the parts by id; a cell after the
/// container of its table.
fn order_key(ids: &DocIds, container: &Container) -> Vec<u32> {
    let mut key = Vec::new();
    let mut c = *container;
    for _ in 0..=PARA_WALK_DEPTH + 1 {
        match c {
            Container::Body => {
                key.push(0);
                break;
            }
            Container::Part(part) => {
                key.extend([part, 1]);
                break;
            }
            Container::Cell { table, row, cell } => {
                let Some((outer, at)) = ids.locate(table) else { break };
                key.extend([cell, row, at]);
                c = outer;
            }
        }
    }
    key.reverse();
    key
}

struct Builder<'a> {
    state: &'a SharedState,
    after: &'a Document,
    me: Participant,
    new_ids: &'a mut dyn FnMut(u32) -> Result<LiveId, IdError>,
    /// The identity of each tracked-change record of `after`.
    local: Vec<BlockId>,
    rev_table: Vec<BlockId>,
    entry: BlocksEntry,
}

impl Builder<'_> {
    fn op(&mut self, op: &BlockOp, depth: usize) -> Result<Op, CoauthorError> {
        let state = self.state;
        let ids = &state.ids;
        Ok(match op {
            BlockOp::Replace { id, block, .. } => {
                let nested = match &**block {
                    Block::Table(table) => {
                        let old = block_at(&state.doc, ids, *id).ok_or_else(|| unknown(id))?;
                        self.kept_nested(*id, old, table, depth)?
                    }
                    Block::Para(_) => Vec::new(),
                };
                if block.as_para().is_some() && state.holds.holder(*id) != Some(self.me) {
                    self.entry.holds.push(*id);
                }
                Op::Replace { id: *id, base_version: ids.version(*id), block: Box::new(WireBlock { block: self.wire(block)?, nested }) }
            }
            BlockOp::Insert { after, blocks } => {
                let mut out = Vec::with_capacity(blocks.len());
                for block in blocks {
                    out.push(self.new_block(block, depth)?);
                }
                Op::Insert { after: *after, blocks: out }
            }
            BlockOp::Remove { id } => Op::Remove { id: *id, base_version: ids.version(*id) },
        })
    }

    /// A new block of a container `depth` tables deep, with new identities for it and the
    /// blocks nested in it. A new paragraph is held by its maker.
    fn new_block(&mut self, block: &Arc<Block>, depth: usize) -> Result<(BlockId, WireBlock), CoauthorError> {
        let count = 1 + count_nested(block, depth);
        let count = u32::try_from(count).map_err(|_| IdError::Exhausted)?;
        let first = (self.new_ids)(count)?;
        let mut nested = Vec::with_capacity(count as usize - 1);
        for k in 1..count {
            nested.push((LiveId(first.0, first.1.checked_add(k).ok_or(IdError::Exhausted)?), 0));
        }
        if block.as_para().is_some() {
            self.entry.holds.push(first);
        }
        Ok((first, WireBlock { block: self.wire(block)?, nested }))
    }

    /// The identities of the blocks nested in `table`, which replaces `old` (block `id`): a
    /// nested block left as it was keeps its identity, others get new ones.
    fn kept_nested(&mut self, id: BlockId, old: &Arc<Block>, table: &Table, depth: usize) -> Result<Vec<(BlockId, u64)>, CoauthorError> {
        let mut was = HashMap::new();
        if let Block::Table(old) = &**old {
            old_nested(&self.state.ids, id, old, depth, &mut was);
        }
        let mut out = Vec::new();
        self.new_nested(table, depth, &mut was, &mut out)?;
        Ok(out)
    }

    fn new_nested(
        &mut self,
        table: &Table,
        depth: usize,
        was: &mut HashMap<*const Block, BlockId>,
        out: &mut Vec<(BlockId, u64)>,
    ) -> Result<(), CoauthorError> {
        if depth + 1 > PARA_WALK_DEPTH {
            return Ok(());
        }
        for block in table.rows.iter().flat_map(|r| &r.cells).flat_map(|c| &c.blocks) {
            match was.remove(&Arc::as_ptr(block)) {
                Some(id) => out.push((id, self.state.ids.version(id))),
                None => out.push(((self.new_ids)(1)?, 0)),
            }
            if let Block::Table(inner) = &**block {
                self.new_nested(inner, depth + 1, was, out)?;
            }
        }
        Ok(())
    }

    /// The block as sent: its tracked-change numbers point into the entry's `rev_table`.
    fn wire(&mut self, block: &Block) -> Result<Block, CoauthorError> {
        if self.after.revisions.is_empty() {
            return Ok(block.clone());
        }
        let (local, table) = (&self.local, &mut self.rev_table);
        let mut map = |n: u32| {
            let id = *local.get(n as usize)?;
            let at = table.iter().position(|t| *t == id).unwrap_or_else(|| {
                table.push(id);
                table.len() - 1
            });
            u32::try_from(at).ok()
        };
        map_revisions(block, &mut map).ok_or_else(|| CoauthorError::Malformed("a block names a tracked change the document does not have".into()))
    }
}

/// The blocks nested in `table` (block `id`), by allocation.
fn old_nested(ids: &DocIds, id: BlockId, table: &Table, depth: usize, out: &mut HashMap<*const Block, BlockId>) {
    if depth + 1 > PARA_WALK_DEPTH {
        return;
    }
    for (row, r) in (0u32..).zip(&table.rows) {
        for (cell, c) in (0u32..).zip(&r.cells) {
            let container = Container::Cell { table: id, row, cell };
            for (at, block) in (0u32..).zip(&c.blocks) {
                let Some(nested) = ids.id_at(&container, at) else { continue };
                out.insert(Arc::as_ptr(block), nested);
                if let Block::Table(inner) = &**block {
                    old_nested(ids, nested, inner, depth + 1, out);
                }
            }
        }
    }
}

/// Styles and list definitions by id (P7); the other document-level parts whole.
fn doc_parts(before: &Document, after: &Document, change: &Change, entry: &mut BlocksEntry) {
    for kind in &change.doc_parts {
        match kind {
            DocPartKind::Styles => {
                let (old, new) = (&before.styles, &after.styles);
                let was: BTreeMap<&str, _> = old.styles.iter().map(|s| (s.id.as_str(), s)).collect();
                let now: BTreeMap<&str, _> = new.styles.iter().map(|s| (s.id.as_str(), s)).collect();
                for style in &new.styles {
                    if was.get(style.id.as_str()) != Some(&style) {
                        entry.styles.push(StyleOp::Set(Box::new(style.clone())));
                    }
                }
                for style in &old.styles {
                    if !now.contains_key(style.id.as_str()) {
                        entry.styles.push(StyleOp::Remove(style.id.clone()));
                    }
                }
                if old.default_chr != new.default_chr
                    || old.default_para != new.default_para
                    || old.default_para_present != new.default_para_present
                    || old.latent_styles != new.latent_styles
                {
                    entry.doc_parts.push(DocPart::StyleDefaults {
                        chr: Box::new(new.default_chr.clone()),
                        para: Box::new(new.default_para.clone()),
                        default_para_present: new.default_para_present,
                        latent_styles: new.latent_styles.clone(),
                    });
                }
            }
            DocPartKind::Numbering => {
                let (old, new) = (&before.numbering, &after.numbering);
                let was: BTreeMap<u32, _> = old.nums.iter().map(|n| (n.id, n)).collect();
                let now: BTreeMap<u32, _> = new.nums.iter().map(|n| (n.id, n)).collect();
                entry.numbering.extend(new.nums.iter().filter_map(|n| match was.get(&n.id) {
                    None => Some(NumberingOp::AddNum(n.clone())),
                    Some(old) => (*old != n).then(|| NumberingOp::SetNum(n.clone())),
                }));
                entry.numbering.extend(old.nums.iter().filter(|n| !now.contains_key(&n.id)).map(|n| NumberingOp::RemoveNum(n.id)));
                let was: BTreeMap<u32, _> = old.abstracts.iter().map(|a| (a.id, a)).collect();
                let now: BTreeMap<u32, _> = new.abstracts.iter().map(|a| (a.id, a)).collect();
                entry.numbering.extend(new.abstracts.iter().filter_map(|a| match was.get(&a.id) {
                    None => Some(NumberingOp::AddAbstract(a.clone())),
                    Some(old) => (*old != a).then(|| NumberingOp::SetAbstract(a.clone())),
                }));
                entry.numbering.extend(old.abstracts.iter().filter(|a| !now.contains_key(&a.id)).map(|a| NumberingOp::RemoveAbstract(a.id)));
            }
            DocPartKind::Settings => entry.doc_parts.push(DocPart::Settings(Box::new(after.settings.clone()))),
            DocPartKind::LastSection => entry.doc_parts.push(DocPart::LastSection(after.last_section.clone())),
            DocPartKind::Core => entry.doc_parts.push(DocPart::Core(after.core.clone())),
            DocPartKind::Sources => entry.doc_parts.push(DocPart::Sources(after.sources.clone())),
            DocPartKind::CustomProps => entry.doc_parts.push(DocPart::CustomProps(after.custom_props.clone())),
            DocPartKind::FootnoteSeparators => entry.doc_parts.push(DocPart::FootnoteSeparators(after.footnote_separators.clone())),
            DocPartKind::EndnoteSeparators => entry.doc_parts.push(DocPart::EndnoteSeparators(after.endnote_separators.clone())),
            DocPartKind::Glossary => entry.doc_parts.push(DocPart::Glossary(after.glossary.clone())),
        }
    }
}
