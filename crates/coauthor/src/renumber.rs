//! What a `wordcraft/1` entry needs before it applies on top of other people's: numbers two
//! people chose alike are told apart (D480), inserts at the start of a part or cell follow it,
//! and tracked-change records it removes go (P9).
//!
//! All of it reads only the state and the entry, so every editor does the same.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use wordcraft_doc::edit::{Renumber, renumber_block};
use wordcraft_doc::{Block, Blocks, Document, PartKind, SectionProps, free_id};
use wordcraft_engine::cmd::review::remove_revision_records;

use crate::entry::{BlocksEntry, DocPart, NumberingOp, Op, StyleOp, WireBlock};
use crate::{BlockId, DocIds, NoEffect, SharedState};

/// `entry` as it applies to `state`.
pub(crate) fn prepare<'e>(state: &SharedState, entry: &'e BlocksEntry) -> Result<Cow<'e, BlocksEntry>, NoEffect> {
    let map = settle_numbers(state, entry);
    let moved = entry.containers.iter().any(|c| c.first.is_some());
    if map.is_empty() && !moved {
        return Ok(Cow::Borrowed(entry));
    }
    let mut entry = entry.clone();
    for ops in &mut entry.containers {
        let Some(first) = ops.first else { continue };
        let (now, _) = state.ids.locate(first).ok_or(NoEffect::MissingAnchor { block: first })?;
        if std::mem::discriminant(&now) != std::mem::discriminant(&ops.container) {
            return Err(NoEffect::Invalid(format!("{first:?} is not in {:?}", ops.container)));
        }
        ops.container = now;
    }
    if !map.is_empty() {
        renumber_entry(&mut entry, &map);
    }
    Ok(Cow::Owned(entry))
}

/// New numbers for the parts, comments, lists and abstract lists `entry` makes whose numbers
/// are taken here, each the next free one, in entry order. A number with none free left stays,
/// and the entry then has no effect.
pub(crate) fn settle_numbers(state: &SharedState, entry: &BlocksEntry) -> Renumber {
    let doc = &state.doc;
    let mut map = Renumber::default();

    let removed: BTreeSet<u32> = entry.parts_removed.iter().copied().collect();
    let taken = |id: u32| doc.parts.contains_key(&id) && !removed.contains(&id);
    let mut parts = Numbers::new(doc.parts.keys().copied(), entry.parts_created.iter().map(|p| p.id), 1);
    for part in &entry.parts_created {
        if taken(part.id)
            && let Some(new) = parts.take()
        {
            let of_kind = if matches!(part.kind, PartKind::Footnote | PartKind::Endnote) { &mut map.notes } else { &mut map.parts };
            of_kind.insert(part.id, new);
        }
    }

    // A comment is new when the entry makes its story too.
    let stories: BTreeSet<u32> = entry.parts_created.iter().map(|p| p.id).collect();
    let new_comments: Vec<u32> = entry.comments.iter().filter(|(_, c)| stories.contains(&c.part)).map(|(id, _)| *id).collect();
    let mut comments = Numbers::new(doc.comments.keys().copied(), new_comments.iter().copied(), 0);
    for id in new_comments {
        if doc.comments.contains_key(&id)
            && !entry.comments_removed.contains(&id)
            && let Some(new) = comments.take()
        {
            map.comments.insert(id, new);
        }
    }

    let made_nums = entry.numbering.iter().filter_map(|op| if let NumberingOp::AddNum(n) = op { Some(n.id) } else { None });
    let made_abstracts = entry.numbering.iter().filter_map(|op| if let NumberingOp::AddAbstract(a) = op { Some(a.id) } else { None });
    let have_nums: BTreeSet<u32> = doc.numbering.nums.iter().map(|n| n.id).collect();
    let have_abstracts: BTreeSet<u32> = doc.numbering.abstracts.iter().map(|a| a.id).collect();
    let mut nums = Numbers::new(have_nums.iter().copied(), made_nums.clone(), 1);
    let mut abstracts = Numbers::new(have_abstracts.iter().copied(), made_abstracts.clone(), 0);
    for id in made_nums {
        if have_nums.contains(&id)
            && let Some(new) = nums.take()
        {
            map.nums.insert(id, new);
        }
    }
    for id in made_abstracts {
        if have_abstracts.contains(&id)
            && let Some(new) = abstracts.take()
        {
            map.abstracts.insert(id, new);
        }
    }
    map
}

/// Numbers in use, here or by the entry, so that a new one clashes with neither.
struct Numbers {
    used: BTreeSet<u32>,
    min: u32,
}

impl Numbers {
    fn new(here: impl Iterator<Item = u32>, made: impl Iterator<Item = u32>, min: u32) -> Numbers {
        Numbers { used: here.chain(made).collect(), min }
    }

    fn take(&mut self) -> Option<u32> {
        let id = free_id(self.used.last().copied(), self.used.iter().copied(), self.min)?;
        self.used.insert(id);
        Some(id)
    }
}

fn set(map: &BTreeMap<u32, u32>, id: &mut u32) {
    if let Some(new) = map.get(id) {
        *id = *new;
    }
}

/// Rewrites every number of `map` wherever the entry names it. What the entry removes or only
/// changes existed before it was made, so never has a number the entry chose.
fn renumber_entry(entry: &mut BlocksEntry, map: &Renumber) {
    let wire = |sent: &mut WireBlock| renumber_block(&mut sent.block, map);
    for op in entry.containers.iter_mut().flat_map(|c| &mut c.ops) {
        match op {
            Op::Replace { block, .. } => wire(block),
            Op::Insert { blocks, .. } => blocks.iter_mut().for_each(|(_, b)| wire(b)),
            Op::Remove { .. } => {}
        }
    }
    for part in &mut entry.parts_created {
        set(&map.notes, &mut part.id);
        set(&map.parts, &mut part.id);
        if let Some(next) = &mut part.body.next {
            set(&map.parts, next);
        }
        part.blocks.iter_mut().for_each(|(_, b)| wire(b));
    }
    for part in &mut entry.parts_changed {
        if let Some(next) = &mut part.body.next {
            set(&map.parts, next);
        }
    }
    for (id, comment) in &mut entry.comments {
        set(&map.comments, id);
        set(&map.parts, &mut comment.part);
        if let Some(parent) = &mut comment.parent {
            set(&map.comments, parent);
        }
    }
    for op in &mut entry.numbering {
        match op {
            NumberingOp::AddNum(num) | NumberingOp::SetNum(num) => {
                set(&map.nums, &mut num.id);
                set(&map.abstracts, &mut num.abstract_id);
            }
            NumberingOp::AddAbstract(a) | NumberingOp::SetAbstract(a) => set(&map.abstracts, &mut a.id),
            NumberingOp::RemoveNum(_) | NumberingOp::RemoveAbstract(_) => {}
        }
    }
    for op in &mut entry.styles {
        let StyleOp::Set(style) = op else { continue };
        let para_change = style.para_change.as_mut().map(|c| &mut c.old);
        for props in std::iter::once(&mut style.para).chain(para_change) {
            let old = props.fmt_change.as_mut().and_then(|c| c.old.numbering.as_mut());
            for numbering in props.numbering.iter_mut().chain(old) {
                set(&map.nums, &mut numbering.num);
            }
        }
    }
    for part in &mut entry.doc_parts {
        match part {
            DocPart::LastSection(section) => renumber_section(section, map),
            DocPart::FootnoteSeparators(s) | DocPart::EndnoteSeparators(s) => {
                for blocks in [&mut s.separator, &mut s.continuation_separator, &mut s.continuation_notice].into_iter().flatten() {
                    renumber_blocks(blocks, map);
                }
            }
            DocPart::StyleDefaults { para, .. } => {
                if let Some(numbering) = &mut para.numbering {
                    set(&map.nums, &mut numbering.num);
                }
            }
            _ => {}
        }
    }
}

fn renumber_blocks(blocks: &mut Blocks, map: &Renumber) {
    for block in blocks {
        renumber_block(Arc::<Block>::make_mut(block), map);
    }
}

/// The header and footer stories of a section, and of its earlier formatting.
fn renumber_section(mut section: &mut SectionProps, map: &Renumber) {
    loop {
        for refs in [&mut section.headers, &mut section.footers] {
            for id in [&mut refs.default, &mut refs.first, &mut refs.even].into_iter().flatten() {
                set(&map.parts, id);
            }
        }
        let Some(change) = section.fmt_change.as_deref_mut() else { break };
        section = &mut change.old;
    }
}

/// Removes the records `gone`, and renumbers every run that names a later one. A record
/// something here still names, which the remover had not seen, stays.
pub(crate) fn remove_revisions(doc: &mut Document, ids: &mut DocIds, gone: &[BlockId]) {
    let indexes: BTreeSet<u32> = gone.iter().filter_map(|id| ids.revision_index(*id)).collect();
    if indexes.is_empty() {
        return;
    }
    let removed = remove_revision_records(doc, &indexes);
    ids.drop_revisions(&removed);
}
