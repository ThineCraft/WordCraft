//! Personal Undo and Redo in a live room (D484).
//!
//! Each person keeps a history of their own actions, up to [`PERSONAL_HISTORY_ACTIONS`]. An
//! action records the blocks and parts it changed, before and after. Undo puts back "before"
//! only where the person's "after" is still there, at the version it had, and where nobody else
//! holds the block; what others changed since is left alone and counted. The undo travels as an
//! ordinary `blocks` entry that carries those versions, so every editor checks them again when
//! it applies (D489), and a hold someone takes meanwhile refuses it there too: an undo is never
//! forced. Redo is the same in reverse, and a person alone in a file goes the same way.
//!
//! An action that made or removed a part, a comment, a list or a tracked-change record is undone
//! whole or not at all, so nothing is left half there (F9).
//!
//! Blocks keep their tracked-change numbers as positions in the action's own list of record
//! identities ([`UndoAction::revisions`]), so a record someone else accepts meanwhile does not
//! shift what they name.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use collab_live::ids::{IdError, LiveId};
use wordcraft_doc::edit::{Renumber, block_refs, renumber_block};
use wordcraft_doc::numbering::{AbstractNum, Num};
use wordcraft_doc::{Block, Comment, Document, Part, PartKind, Revision, Style, TextBody};

use crate::apply::{block_at, blocks_of, set_doc_part};
use crate::build::build_blocks;
use crate::diff::doc_parts_differing;
use crate::entry::{BlocksEntry, DocPart, Entry, Op, WireBlock, map_revisions};
use crate::{BlockId, BlockOp, Change, Container, ContainerChange, DocIds, DocPartKind, HistoryError, Participant, STALE_MS, SharedState};

/// How many of a person's own actions Undo can take back (D484).
pub const PERSONAL_HISTORY_ACTIONS: usize = 100;

/// The label of typing, as the session's own history names it: a run of typing in one
/// paragraph is one action.
pub(crate) const TYPING_LABEL: &str = "Typing";

/// One block an action changed. `before` is `None` for a block the action made, `after` for one
/// it removed. Undo puts `before` back only while the block is at `after_version` with `after`
/// as its content; a removed block comes back after `anchor` (`None`: at the start of
/// `container`), with new identities for it and for the blocks `nested` in it (F3).
#[derive(Clone, Debug, PartialEq)]
pub struct GuardedBlock {
    pub container: Container,
    pub id: BlockId,
    pub anchor: Option<BlockId>,
    pub before: Option<Arc<Block>>,
    pub after: Option<Arc<Block>>,
    pub after_version: u64,
    /// For a table removed or replaced, the identities the blocks in its cells had before, at any
    /// depth, in document order: the rest of the history names them, and follows them when undo
    /// puts the table back.
    pub nested: Vec<BlockId>,
}

/// One document-level thing an action changed, before and after (`None`: not there).
#[derive(Clone, Debug, PartialEq)]
pub enum GuardedDocPart {
    Style {
        id: String,
        before: Option<Box<Style>>,
        after: Option<Box<Style>>,
    },
    /// A document-level part that travels whole; both are of the same kind.
    Part {
        before: Box<DocPart>,
        after: Box<DocPart>,
    },
    Num {
        id: u32,
        before: Option<Num>,
        after: Option<Num>,
    },
    Abstract {
        id: u32,
        before: Option<AbstractNum>,
        after: Option<AbstractNum>,
    },
    Comment {
        id: u32,
        before: Option<Comment>,
        after: Option<Comment>,
    },
    /// A header, footer, note, comment or text box part made, removed or reshaped; its blocks
    /// are among the action's blocks, in container `Part(id)`.
    Story {
        id: u32,
        before: Option<StoryShape>,
        after: Option<StoryShape>,
    },
    /// A tracked-change record made or removed.
    Revision {
        id: BlockId,
        before: Option<Revision>,
        after: Option<Revision>,
    },
}

/// What a part is, apart from its blocks.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StoryShape {
    pub kind: PartKind,
    pub body: TextBody,
}

/// One of the person's own actions.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UndoAction {
    /// The command's name, as the session's history labels it (English, a translation key).
    pub label: String,
    pub blocks: Vec<GuardedBlock>,
    pub doc_parts: Vec<GuardedDocPart>,
    /// The tracked-change record each number in [`Self::blocks`] names: number `n` is the
    /// record `revisions[n]`.
    pub revisions: Vec<BlockId>,
}

impl UndoAction {
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty() && self.doc_parts.is_empty()
    }

    /// Whether the action made or removed something blocks or other parts refer to by number.
    fn structural(&self) -> bool {
        self.doc_parts.iter().any(|part| {
            matches!(
                part,
                GuardedDocPart::Story { .. }
                    | GuardedDocPart::Comment { .. }
                    | GuardedDocPart::Num { .. }
                    | GuardedDocPart::Abstract { .. }
                    | GuardedDocPart::Revision { .. }
            )
        })
    }

    /// The one paragraph the action changed in place, when that is all it did.
    fn single_paragraph(&self) -> Option<&GuardedBlock> {
        let [block] = self.blocks.as_slice() else { return None };
        let paragraph = block.before.is_some() && block.after.as_ref().is_some_and(|b| b.as_para().is_some());
        (self.doc_parts.is_empty() && paragraph).then_some(block)
    }
}

/// What an undo or redo left alone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UndoReport {
    /// Blocks others changed or hold since the action.
    pub left: usize,
    /// Document-level parts (a style, the page setup, a list, a comment, a part) others changed
    /// since the action.
    pub parts: usize,
}

/// An undo or redo handed out, waiting for its entry to be applied.
#[derive(Clone, Debug)]
struct Pending {
    redo: bool,
    label: String,
}

/// One person's own actions, newest last. Local: never in session data, emptied on a resync.
#[derive(Clone, Debug, Default)]
pub struct PersonalHistory {
    undo: VecDeque<UndoAction>,
    redo: VecDeque<UndoAction>,
    /// The paragraph a run of typing is open in.
    typing: Option<BlockId>,
    pending: Option<Pending>,
}

impl PersonalHistory {
    /// Adds a new action of the person's; a redo is no longer possible. Typing that goes on in
    /// the paragraph the last action typed in joins it.
    pub fn record(&mut self, action: UndoAction) {
        self.pending = None;
        if action.is_empty() {
            return;
        }
        self.redo.clear();
        let typing = if action.label == TYPING_LABEL { action.single_paragraph().map(|b| b.id) } else { None };
        let action = match (typing, self.undo.back_mut()) {
            (Some(id), Some(top)) if self.typing == Some(id) => match join_typing(top, action) {
                Ok(()) => return,
                Err(action) => action,
            },
            _ => action,
        };
        self.typing = typing;
        push_capped(&mut self.undo, action);
    }

    /// The caret is in `block` now: typing elsewhere is a new action.
    pub fn caret_in(&mut self, block: Option<BlockId>) {
        if block != self.typing {
            self.typing = None;
        }
    }

    /// The labels of the actions Undo would take back, newest first.
    pub fn undo_labels(&self) -> Vec<String> {
        self.undo.iter().rev().map(|a| a.label.clone()).collect()
    }

    /// The labels of the actions Redo would bring back, newest first.
    pub fn redo_labels(&self) -> Vec<String> {
        self.redo.iter().rev().map(|a| a.label.clone()).collect()
    }

    pub fn clear(&mut self) {
        *self = PersonalHistory::default();
    }

    /// The entry that takes back the newest action, built on `state`; new identities (blocks
    /// brought back, F3) come from `new_ids`. Call [`Self::finish`] once the entry is applied.
    ///
    /// When nothing of the action can be taken back, says how many blocks were left; the action
    /// stays only if some of them are held by others, who may let go.
    pub fn prepare_undo(
        &mut self,
        state: &SharedState,
        me: Participant,
        author: &str,
        new_ids: &mut dyn FnMut(u32) -> Result<LiveId, IdError>,
    ) -> Result<(Entry, UndoReport), HistoryError> {
        self.prepare(false, state, me, author, new_ids)
    }

    /// The entry that brings back the newest action undone; as [`Self::prepare_undo`].
    pub fn prepare_redo(
        &mut self,
        state: &SharedState,
        me: Participant,
        author: &str,
        new_ids: &mut dyn FnMut(u32) -> Result<LiveId, IdError>,
    ) -> Result<(Entry, UndoReport), HistoryError> {
        self.prepare(true, state, me, author, new_ids)
    }

    /// The undo or redo `entry` was applied, turning `before` into `after`: what it did can be
    /// taken back in turn.
    pub fn finish(&mut self, entry: &Entry, before: &SharedState, after: &SharedState) {
        let Some(Pending { redo, label }) = self.pending.take() else { return };
        if let Entry::Blocks(sent) = entry {
            self.rebase(sent, after);
        }
        let inverse = action_from_applied(&label, entry, before, after);
        if !inverse.is_empty() {
            push_capped(if redo { &mut self.undo } else { &mut self.redo }, inverse);
        }
    }

    /// Own entries' numbers changed (D480): the history names the new ones.
    pub fn renumber(&mut self, map: &Renumber) {
        if map.is_empty() {
            return;
        }
        let part = |id: &mut u32| {
            if let Some(new) = map.notes.get(id).or_else(|| map.parts.get(id)) {
                *id = *new;
            }
        };
        let set = |m: &BTreeMap<u32, u32>, id: &mut u32| {
            if let Some(new) = m.get(id) {
                *id = *new;
            }
        };
        for action in self.undo.iter_mut().chain(self.redo.iter_mut()) {
            for block in &mut action.blocks {
                for content in [&mut block.before, &mut block.after].into_iter().flatten() {
                    renumber_block(Arc::make_mut(content), map);
                }
                if let Container::Part(id) = &mut block.container {
                    part(id);
                }
            }
            for guarded in &mut action.doc_parts {
                match guarded {
                    GuardedDocPart::Story { id, .. } => part(id),
                    GuardedDocPart::Comment { id, before, after } => {
                        set(&map.comments, id);
                        for comment in [before, after].into_iter().flatten() {
                            part(&mut comment.part);
                            if let Some(parent) = &mut comment.parent {
                                set(&map.comments, parent);
                            }
                        }
                    }
                    GuardedDocPart::Num { id, before, after } => {
                        set(&map.nums, id);
                        for num in [before, after].into_iter().flatten() {
                            set(&map.nums, &mut num.id);
                            set(&map.abstracts, &mut num.abstract_id);
                        }
                    }
                    GuardedDocPart::Abstract { id, before, after } => {
                        set(&map.abstracts, id);
                        for a in [before, after].into_iter().flatten() {
                            set(&map.abstracts, &mut a.id);
                        }
                    }
                    GuardedDocPart::Style { .. } | GuardedDocPart::Part { .. } | GuardedDocPart::Revision { .. } => {}
                }
            }
        }
    }

    fn prepare(
        &mut self,
        redo: bool,
        state: &SharedState,
        me: Participant,
        author: &str,
        new_ids: &mut dyn FnMut(u32) -> Result<LiveId, IdError>,
    ) -> Result<(Entry, UndoReport), HistoryError> {
        self.pending = None;
        self.typing = None;
        let stack = if redo { &mut self.redo } else { &mut self.undo };
        let Some(action) = stack.back() else {
            return Err(if redo { HistoryError::NothingToRedo } else { HistoryError::NothingToUndo });
        };
        let plan = plan(action, state, me);
        if plan.change.is_empty() {
            if plan.held == 0 {
                stack.pop_back();
            }
            return Err(HistoryError::Left { blocks: plan.left, parts: plan.parts_left });
        }
        // The pictures are named by whoever sends the entry, which keeps and uploads their bytes.
        let entry = build_blocks(state, &plan.target, &plan.change, author, me, new_ids).map_err(|e| HistoryError::Failed(e.to_string()))?;
        let entry = Entry::Blocks(Box::new(entry));
        let label = stack.pop_back().map(|a| a.label).unwrap_or_default();
        let (blocks, revisions) = plan.renamed(&entry);
        self.rename(&blocks, &revisions);
        self.pending = Some(Pending { redo, label });
        Ok((entry, UndoReport { left: plan.left, parts: plan.parts_left }))
    }

    /// The person's own undo or redo is not someone else's change: an earlier action whose
    /// "after" a block it put back says again is at the version the block has now, so it can be
    /// taken back in turn.
    fn rebase(&mut self, sent: &BlocksEntry, after: &SharedState) {
        let mut ids: Vec<BlockId> = Vec::new();
        for op in sent.containers.iter().flat_map(|c| &c.ops) {
            match op {
                Op::Replace { id, .. } => ids.push(*id),
                Op::Insert { blocks, .. } => ids.extend(blocks.iter().map(|(id, _)| *id)),
                Op::Remove { .. } => {}
            }
        }
        ids.extend(sent.parts_created.iter().flat_map(|p| p.blocks.iter().map(|(id, _)| *id)));
        let index_of = |id: BlockId| after.ids.revision_index(id);
        for id in ids {
            let Some(now) = block_at(&after.doc, &after.ids, id) else { continue };
            let version = after.ids.version(id);
            for UndoAction { blocks, revisions, .. } in self.undo.iter_mut().chain(self.redo.iter_mut()) {
                for block in blocks.iter_mut().filter(|b| b.id == id) {
                    if block.after.as_ref().and_then(|a| localize(a, revisions, &index_of)).is_some_and(|a| a == *now) {
                        block.after_version = version;
                    }
                }
            }
        }
    }

    /// Blocks and tracked-change records brought back have new identities (F3): the rest of
    /// the history names them by those. A block brought back is new, at version 0.
    fn rename(&mut self, blocks: &BTreeMap<BlockId, BlockId>, revisions: &BTreeMap<BlockId, BlockId>) {
        if blocks.is_empty() && revisions.is_empty() {
            return;
        }
        for action in self.undo.iter_mut().chain(self.redo.iter_mut()) {
            for block in &mut action.blocks {
                if let Some(new) = blocks.get(&block.id) {
                    block.id = *new;
                    block.after_version = 0;
                }
                if let Some(new) = block.anchor.and_then(|a| blocks.get(&a)) {
                    block.anchor = Some(*new);
                }
                if let Container::Cell { table, .. } = &mut block.container
                    && let Some(new) = blocks.get(table)
                {
                    *table = *new;
                }
                for id in &mut block.nested {
                    if let Some(new) = blocks.get(id) {
                        *id = *new;
                    }
                }
            }
            for id in &mut action.revisions {
                if let Some(new) = revisions.get(id) {
                    *id = *new;
                }
            }
            for part in &mut action.doc_parts {
                if let GuardedDocPart::Revision { id, .. } = part
                    && let Some(new) = revisions.get(id)
                {
                    *id = *new;
                }
            }
        }
    }
}

fn push_capped(stack: &mut VecDeque<UndoAction>, action: UndoAction) {
    stack.push_back(action);
    while stack.len() > PERSONAL_HISTORY_ACTIONS {
        stack.pop_front();
    }
}

/// Joins more typing in the paragraph `top` typed in to it; gives `next` back when it does not
/// follow on from `top`.
fn join_typing(top: &mut UndoAction, next: UndoAction) -> Result<(), UndoAction> {
    let (Some(was), Some(now)) = (top.single_paragraph(), next.single_paragraph()) else { return Err(next) };
    let (Some(was_after), Some(now_before), Some(now_after)) = (was.after.clone(), now.before.as_ref(), now.after.as_ref()) else {
        return Err(next);
    };
    if top.label != TYPING_LABEL || was.id != now.id || !same_content(&was_after, &top.revisions, now_before, &next.revisions) {
        return Err(next);
    }
    let Some(after) = retable(now_after, &next.revisions, &mut top.revisions) else { return Err(next) };
    let version = now.after_version;
    if let Some(block) = top.blocks.first_mut() {
        block.after = Some(after);
        block.after_version = version;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Recording

/// What applying `entry` did, turning `before` into `after`, as an action of the person's: the
/// blocks it names, the parts made and removed, and the document-level changes.
pub(crate) fn action_from_applied(label: &str, entry: &Entry, before: &SharedState, after: &SharedState) -> UndoAction {
    let mut action = UndoAction { label: label.to_owned(), ..UndoAction::default() };
    let Entry::Blocks(entry) = entry else { return action };
    let was_revs = revision_ids(&before.ids);
    let now_revs = revision_ids(&after.ids);
    let mut recorder = Recorder { before, after, was_revs: &was_revs, now_revs: &now_revs, action: &mut action };

    for ops in &entry.containers {
        for op in &ops.ops {
            match op {
                Op::Replace { id, .. } => {
                    if after.ids.version(*id) == before.ids.version(*id) {
                        continue;
                    }
                    let (Some(old), Some(new), Some((container, _))) =
                        (block_at(&before.doc, &before.ids, *id), block_at(&after.doc, &after.ids, *id), after.ids.locate(*id))
                    else {
                        continue;
                    };
                    recorder.block(container, *id, None, Some(old), Some(new));
                }
                Op::Insert { after: anchor, blocks } => {
                    let mut anchor = *anchor;
                    for (id, _) in blocks {
                        let (Some(new), Some((container, _))) = (block_at(&after.doc, &after.ids, *id), after.ids.locate(*id)) else { break };
                        recorder.block(container, *id, anchor, None, Some(new));
                        anchor = Some(*id);
                    }
                }
                Op::Remove { id, .. } => {
                    if after.ids.locate(*id).is_some() {
                        continue;
                    }
                    let (Some(old), Some((container, index))) = (block_at(&before.doc, &before.ids, *id), before.ids.locate(*id)) else {
                        continue;
                    };
                    let anchor = index.checked_sub(1).and_then(|i| before.ids.id_at(&container, i));
                    recorder.block(container, *id, anchor, Some(old), None);
                }
            }
        }
    }
    recorder.stories();
    recorder.revisions();
    recorder.comments();
    recorder.doc_parts();
    action
}

struct Recorder<'a> {
    before: &'a SharedState,
    after: &'a SharedState,
    was_revs: &'a [BlockId],
    now_revs: &'a [BlockId],
    action: &'a mut UndoAction,
}

impl Recorder<'_> {
    fn block(&mut self, container: Container, id: BlockId, anchor: Option<BlockId>, old: Option<&Arc<Block>>, new: Option<&Arc<Block>>) {
        let table = &mut self.action.revisions;
        let before = old.map(|b| retable(b, self.was_revs, table).unwrap_or_else(|| b.clone()));
        let after = new.map(|b| retable(b, self.now_revs, table).unwrap_or_else(|| b.clone()));
        let after_version = if new.is_some() { self.after.ids.version(id) } else { 0 };
        // The blocks in the cells of a table as it was: when undo puts it back, removed or
        // replaced, they come back with new identities, which the rest of the history follows.
        let nested = if old.is_some_and(|b| b.as_table().is_some()) { self.before.ids.nested_in(id) } else { Vec::new() };
        self.action.blocks.push(GuardedBlock { container, id, anchor, before, after, after_version, nested });
    }

    /// Parts made or removed, with their blocks, and parts reshaped.
    fn stories(&mut self) {
        let (before, after) = (self.before, self.after);
        for (id, part) in &after.doc.parts {
            let now = StoryShape { kind: part.kind, body: part.body };
            match before.doc.parts.get(id) {
                None => {
                    self.action.doc_parts.push(GuardedDocPart::Story { id: *id, before: None, after: Some(now) });
                    let container = Container::Part(*id);
                    let mut anchor = None;
                    for block in after.ids.ids_in(&container) {
                        self.block(container, block, anchor, None, block_at(&after.doc, &after.ids, block));
                        anchor = Some(block);
                    }
                }
                Some(old) => {
                    let was = StoryShape { kind: old.kind, body: old.body };
                    if was != now {
                        self.action.doc_parts.push(GuardedDocPart::Story { id: *id, before: Some(was), after: Some(now) });
                    }
                }
            }
        }
        for (id, part) in before.doc.parts.iter().filter(|(id, _)| !after.doc.parts.contains_key(id)) {
            let was = StoryShape { kind: part.kind, body: part.body };
            self.action.doc_parts.push(GuardedDocPart::Story { id: *id, before: Some(was), after: None });
            let container = Container::Part(*id);
            let mut anchor = None;
            for block in before.ids.ids_in(&container) {
                self.block(container, block, anchor, block_at(&before.doc, &before.ids, block), None);
                anchor = Some(block);
            }
        }
    }

    fn revisions(&mut self) {
        let (before, after) = (self.before, self.after);
        for (i, id) in self.was_revs.iter().enumerate() {
            if !self.now_revs.contains(id) {
                let record = before.doc.revisions.get(i).cloned();
                self.action.doc_parts.push(GuardedDocPart::Revision { id: *id, before: record, after: None });
            }
        }
        for (i, id) in self.now_revs.iter().enumerate() {
            if !self.was_revs.contains(id) {
                let record = after.doc.revisions.get(i).cloned();
                self.action.doc_parts.push(GuardedDocPart::Revision { id: *id, before: None, after: record });
            }
        }
    }

    fn comments(&mut self) {
        let (was, now) = (&self.before.doc.comments, &self.after.doc.comments);
        let ids: BTreeSet<u32> = was.keys().chain(now.keys()).copied().collect();
        for id in ids {
            let (before, after) = (was.get(&id), now.get(&id));
            if before != after {
                self.action.doc_parts.push(GuardedDocPart::Comment { id, before: before.cloned(), after: after.cloned() });
            }
        }
    }

    fn doc_parts(&mut self) {
        let (was, now) = (&self.before.doc, &self.after.doc);
        for kind in doc_parts_differing(was, now) {
            match kind {
                DocPartKind::Styles => {
                    let ids: BTreeSet<&str> = was.styles.styles.iter().chain(&now.styles.styles).map(|s| s.id.as_str()).collect();
                    for id in ids {
                        let (before, after) = (was.styles.get(id), now.styles.get(id));
                        if before != after {
                            self.action.doc_parts.push(GuardedDocPart::Style {
                                id: id.to_owned(),
                                before: before.cloned().map(Box::new),
                                after: after.cloned().map(Box::new),
                            });
                        }
                    }
                    let (before, after) = (doc_part(was, kind), doc_part(now, kind));
                    if before != after
                        && let (Some(before), Some(after)) = (before, after)
                    {
                        self.action.doc_parts.push(GuardedDocPart::Part { before: Box::new(before), after: Box::new(after) });
                    }
                }
                DocPartKind::Numbering => {
                    let (a, b) = (&was.numbering, &now.numbering);
                    let ids: BTreeSet<u32> = a.nums.iter().chain(&b.nums).map(|n| n.id).collect();
                    for id in ids {
                        let (before, after) = (a.nums.iter().find(|n| n.id == id), b.nums.iter().find(|n| n.id == id));
                        if before != after {
                            self.action.doc_parts.push(GuardedDocPart::Num { id, before: before.cloned(), after: after.cloned() });
                        }
                    }
                    let ids: BTreeSet<u32> = a.abstracts.iter().chain(&b.abstracts).map(|n| n.id).collect();
                    for id in ids {
                        let (before, after) = (a.abstracts.iter().find(|n| n.id == id), b.abstracts.iter().find(|n| n.id == id));
                        if before != after {
                            self.action.doc_parts.push(GuardedDocPart::Abstract { id, before: before.cloned(), after: after.cloned() });
                        }
                    }
                }
                _ => {
                    if let (Some(before), Some(after)) = (doc_part(was, kind), doc_part(now, kind)) {
                        self.action.doc_parts.push(GuardedDocPart::Part { before: Box::new(before), after: Box::new(after) });
                    }
                }
            }
        }
    }
}

/// The document-level part of `kind` that travels whole; for styles, the sheet's own fields.
fn doc_part(doc: &Document, kind: DocPartKind) -> Option<DocPart> {
    Some(match kind {
        DocPartKind::Styles => DocPart::StyleDefaults {
            chr: Box::new(doc.styles.default_chr.clone()),
            para: Box::new(doc.styles.default_para.clone()),
            default_para_present: doc.styles.default_para_present,
            latent_styles: doc.styles.latent_styles.clone(),
        },
        DocPartKind::Numbering => return None,
        DocPartKind::Settings => DocPart::Settings(Box::new(doc.settings.clone())),
        DocPartKind::LastSection => DocPart::LastSection(doc.last_section.clone()),
        DocPartKind::Core => DocPart::Core(doc.core.clone()),
        DocPartKind::Sources => DocPart::Sources(doc.sources.clone()),
        DocPartKind::CustomProps => DocPart::CustomProps(doc.custom_props.clone()),
        DocPartKind::FootnoteSeparators => DocPart::FootnoteSeparators(doc.footnote_separators.clone()),
        DocPartKind::EndnoteSeparators => DocPart::EndnoteSeparators(doc.endnote_separators.clone()),
        DocPartKind::Glossary => DocPart::Glossary(doc.glossary.clone()),
    })
}

fn kind_of(part: &DocPart) -> DocPartKind {
    match part {
        DocPart::Settings(_) => DocPartKind::Settings,
        DocPart::LastSection(_) => DocPartKind::LastSection,
        DocPart::Core(_) => DocPartKind::Core,
        DocPart::Sources(_) => DocPartKind::Sources,
        DocPart::CustomProps(_) => DocPartKind::CustomProps,
        DocPart::FootnoteSeparators(_) => DocPartKind::FootnoteSeparators,
        DocPart::EndnoteSeparators(_) => DocPartKind::EndnoteSeparators,
        DocPart::Glossary(_) => DocPartKind::Glossary,
        DocPart::StyleDefaults { .. } => DocPartKind::Styles,
    }
}

// ---------------------------------------------------------------------------------------------
// Tracked-change numbers

fn revision_ids(ids: &DocIds) -> Vec<BlockId> {
    (0u32..).map_while(|i| ids.revision_id(i)).collect()
}

fn position(table: &mut Vec<BlockId>, id: BlockId) -> Option<u32> {
    let at = table.iter().position(|t| *t == id).unwrap_or_else(|| {
        table.push(id);
        table.len() - 1
    });
    u32::try_from(at).ok()
}

/// `block` with its tracked-change numbers, indexes into `from`, made positions in `to`.
fn retable(block: &Arc<Block>, from: &[BlockId], to: &mut Vec<BlockId>) -> Option<Arc<Block>> {
    if from.is_empty() {
        return Some(block.clone());
    }
    map_revisions(block, &mut |n| position(to, *from.get(n as usize)?)).map(Arc::new)
}

/// `block` with its tracked-change numbers, positions in `table`, made the indexes `index_of`
/// gives; `None` when one names a record that is not there.
fn localize(block: &Arc<Block>, table: &[BlockId], index_of: &dyn Fn(BlockId) -> Option<u32>) -> Option<Arc<Block>> {
    if table.is_empty() {
        return Some(block.clone());
    }
    map_revisions(block, &mut |n| index_of(*table.get(n as usize)?)).map(Arc::new)
}

/// Whether two blocks, each numbered by its own table, say the same.
fn same_content(a: &Arc<Block>, a_table: &[BlockId], b: &Arc<Block>, b_table: &[BlockId]) -> bool {
    if a_table.is_empty() && b_table.is_empty() {
        return a == b;
    }
    let (mut a_ids, mut b_ids) = (Vec::new(), Vec::new());
    let a = retable(a, a_table, &mut a_ids);
    a.is_some() && a == retable(b, b_table, &mut b_ids) && a_ids == b_ids
}

// ---------------------------------------------------------------------------------------------
// Undoing

/// Whether a block the action made or changed may be taken back.
enum Fit {
    Yes,
    /// Someone changed it since, or it is gone: left for good.
    Changed,
    /// It is as the person left it, but someone else holds it now.
    Held,
}

fn held_by_other(state: &SharedState, me: Participant, id: BlockId) -> bool {
    let Some(holder) = state.holds.holder(id) else { return false };
    holder != me && state.holds.alive_ms.get(&holder).is_some_and(|alive| state.last_stamp_ms.saturating_sub(*alive) < STALE_MS)
}

fn fits(state: &SharedState, me: Participant, block: &GuardedBlock, table: &[BlockId]) -> Fit {
    let Some(after) = &block.after else { return Fit::Changed };
    let Some(now) = block_at(&state.doc, &state.ids, block.id) else { return Fit::Changed };
    if state.ids.version(block.id) != block.after_version {
        return Fit::Changed;
    }
    let index_of = |id: BlockId| state.ids.revision_index(id);
    if localize(after, table, &index_of).is_none_or(|after| after != *now) {
        return Fit::Changed;
    }
    let nested = if now.as_table().is_some() { state.ids.nested_in(block.id) } else { Vec::new() };
    if std::iter::once(block.id).chain(nested).any(|id| held_by_other(state, me, id)) {
        return Fit::Held;
    }
    Fit::Yes
}

/// Removed blocks brought back together after one anchor.
struct Group {
    container: Container,
    anchor: Option<BlockId>,
    blocks: Vec<(BlockId, Arc<Block>)>,
}

/// What taking an action back does to the current state.
struct Plan {
    /// The current document with the document-level changes made; its body is not used.
    target: Document,
    change: Change,
    left: usize,
    held: usize,
    /// Document-level parts left alone.
    parts_left: usize,
    /// For each container, the old identities of the blocks of each insert, in op order.
    inserts: BTreeMap<Container, Vec<Vec<BlockId>>>,
    /// For each part brought back, in `change.parts_created` order, its blocks' old identities.
    parts: Vec<Vec<BlockId>>,
    /// The tracked-change records brought back, in the order the entry adds them.
    revisions: Vec<BlockId>,
    /// The old identities of the blocks nested in each table brought back or put back, by its
    /// own, in the document order of the content the entry sends.
    nested: BTreeMap<BlockId, Vec<BlockId>>,
}

impl Plan {
    /// Old identities of `old` and what it holds, paired with those the entry gave them.
    fn pair(&self, old: &[BlockId], new: &[(BlockId, WireBlock)], out: &mut BTreeMap<BlockId, BlockId>) {
        for (old, (new, wire)) in old.iter().zip(new) {
            out.insert(*old, *new);
            self.pair_nested(*old, wire, out);
        }
    }

    /// The blocks nested in table `old`, put back as `wire`: the content is the one recorded,
    /// so position `i` of `wire.nested` is the block that had the `i`-th recorded identity.
    /// One kept as it was pairs with itself and is left out.
    fn pair_nested(&self, old: BlockId, wire: &WireBlock, out: &mut BTreeMap<BlockId, BlockId>) {
        let Some(nested) = self.nested.get(&old) else { return };
        if nested.len() != wire.nested.len() {
            return;
        }
        out.extend(nested.iter().zip(&wire.nested).filter(|(old, (new, _))| *old != new).map(|(old, (new, _))| (*old, *new)));
    }

    /// The new identity of every block and record the entry brings back, by its old one.
    fn renamed(&self, entry: &Entry) -> (BTreeMap<BlockId, BlockId>, BTreeMap<BlockId, BlockId>) {
        let (mut blocks, mut revisions) = (BTreeMap::new(), BTreeMap::new());
        let Entry::Blocks(sent) = entry else { return (blocks, revisions) };
        for ops in &sent.containers {
            let mut groups = self.inserts.get(&ops.container).into_iter().flatten();
            for op in &ops.ops {
                match op {
                    Op::Insert { blocks: new, .. } => {
                        if let Some(old) = groups.next() {
                            self.pair(old, new, &mut blocks);
                        }
                    }
                    Op::Replace { id, block, .. } => self.pair_nested(*id, block, &mut blocks),
                    Op::Remove { .. } => {}
                }
            }
        }
        for (part, old) in sent.parts_created.iter().zip(&self.parts) {
            self.pair(old, &part.blocks, &mut blocks);
        }
        revisions.extend(self.revisions.iter().zip(&sent.revisions_added).map(|(old, (new, _))| (*old, *new)));
        (blocks, revisions)
    }
}

fn container_exists(state: &SharedState, container: &Container) -> bool {
    state.ids.depth(container).is_some() && blocks_of(&state.doc, &state.ids, container, 0).is_some()
}

/// What taking `action` back does now.
fn plan(action: &UndoAction, state: &SharedState, me: Participant) -> Plan {
    let mut planner = Planner {
        action,
        state,
        me,
        target: state.doc.clone(),
        change: Change::default(),
        left: 0,
        held: 0,
        parts_left: 0,
        failed: false,
        target_revs: Vec::new(),
        brought: Vec::new(),
        stories_out: BTreeMap::new(),
        stories_in: BTreeMap::new(),
        ops: BTreeMap::new(),
        groups: Vec::new(),
        touched: BTreeMap::new(),
    };
    planner.revisions();
    planner.stories();
    for block in &action.blocks {
        planner.block(block);
    }
    planner.whole_stories();
    for part in &action.doc_parts {
        planner.doc_part(part);
    }
    planner.finish()
}

/// [`plan`] as it goes.
struct Planner<'a> {
    action: &'a UndoAction,
    state: &'a SharedState,
    me: Participant,
    target: Document,
    change: Change,
    left: usize,
    held: usize,
    parts_left: usize,
    /// Something the action did cannot be taken back.
    failed: bool,
    /// The tracked-change records the target has, in its order.
    target_revs: Vec<BlockId>,
    /// The records brought back, in the order the entry adds them.
    brought: Vec<BlockId>,
    /// Parts the action made, which go, with the blocks found as the action left them.
    stories_out: BTreeMap<u32, Vec<BlockId>>,
    /// Parts the action removed, which come back, with their blocks.
    stories_in: BTreeMap<u32, (StoryShape, Vec<(BlockId, Arc<Block>)>)>,
    ops: BTreeMap<Container, Vec<BlockOp>>,
    groups: Vec<Group>,
    /// The blocks the undo replaces (with their new content) or removes.
    touched: BTreeMap<BlockId, Option<Arc<Block>>>,
}

impl Planner<'_> {
    /// A document-level part others changed since is left.
    fn leave_part(&mut self) {
        self.parts_left += 1;
        self.failed = true;
    }

    fn leave(&mut self, fit: Fit) {
        self.left += 1;
        self.failed = true;
        if matches!(fit, Fit::Held) {
            self.held += 1;
        }
    }

    /// `block`'s content with its tracked-change numbers as the target has them.
    fn in_target(&self, block: &Arc<Block>) -> Option<Arc<Block>> {
        let index_of = |id: BlockId| self.target_revs.iter().position(|t| *t == id).and_then(|i| u32::try_from(i).ok());
        localize(block, &self.action.revisions, &index_of)
    }

    /// Tracked-change records: those the action made go, those it removed come back last.
    fn revisions(&mut self) {
        let state = self.state;
        let current = revision_ids(&state.ids);
        let mut dropped = BTreeSet::new();
        let mut brought: Vec<(BlockId, Revision)> = Vec::new();
        for part in &self.action.doc_parts {
            let GuardedDocPart::Revision { id, before, after } = part else { continue };
            let here = state.ids.revision_index(*id);
            match (before, after) {
                (None, Some(record)) if here.is_some_and(|i| state.doc.revisions.get(i as usize) == Some(record)) => {
                    dropped.insert(*id);
                }
                (Some(record), None) if here.is_none() => brought.push((*id, record.clone())),
                (None, None) => {}
                _ => self.leave_part(),
            }
        }
        self.target_revs = current.iter().filter(|id| !dropped.contains(id)).copied().collect();
        self.target_revs.extend(brought.iter().map(|(id, _)| *id));
        if !dropped.is_empty() || !brought.is_empty() {
            let kept = current.iter().zip(&state.doc.revisions).filter(|(id, _)| !dropped.contains(id)).map(|(_, r)| r.clone());
            self.target.revisions = kept.chain(brought.iter().map(|(_, r)| r.clone())).collect();
            self.change.revisions_changed = true;
        }
        self.brought = brought.into_iter().map(|(id, _)| id).collect();
    }

    /// Parts the action made go; parts it removed come back; parts it reshaped are put back.
    fn stories(&mut self) {
        for part in &self.action.doc_parts {
            let GuardedDocPart::Story { id, before, after } = part else { continue };
            let now = self.state.doc.parts.get(id).map(|p| StoryShape { kind: p.kind, body: p.body });
            match (before, after) {
                (None, Some(shape)) if now == Some(*shape) => {
                    self.stories_out.insert(*id, Vec::new());
                }
                (Some(shape), None) => {
                    self.stories_in.insert(*id, (*shape, Vec::new()));
                }
                (Some(was), Some(shape)) if now == Some(*shape) => {
                    if let Some(p) = self.target.parts.get_mut(id) {
                        p.kind = was.kind;
                        p.body = was.body;
                        self.change.parts_changed.push(*id);
                    }
                }
                (None, None) => {}
                _ => self.leave_part(),
            }
        }
    }

    fn block(&mut self, block: &GuardedBlock) {
        let (state, me, table) = (self.state, self.me, &self.action.revisions);
        let story = match block.container {
            Container::Part(id) => Some(id),
            _ => None,
        };
        if story.is_some_and(|id| self.stories_out.contains_key(&id)) {
            match fits(state, me, block, table) {
                Fit::Yes => self.stories_out.entry(story.unwrap_or_default()).or_default().push(block.id),
                fit => self.leave(fit),
            }
            return;
        }
        if block.after.is_none() && story.is_some_and(|id| self.stories_in.contains_key(&id)) {
            match block.before.as_ref().and_then(|b| self.in_target(b)) {
                Some(content) => {
                    if let Some((_, blocks)) = story.and_then(|id| self.stories_in.get_mut(&id)) {
                        blocks.push((block.id, content));
                    }
                }
                None => self.leave(Fit::Changed),
            }
            return;
        }
        match (&block.before, &block.after) {
            (Some(before), Some(_)) => self.put_back(block, before),
            (None, Some(_)) => match (fits(state, me, block, table), state.ids.locate(block.id)) {
                (Fit::Yes, Some((container, _))) => {
                    self.ops.entry(container).or_default().push(BlockOp::Remove { id: block.id });
                    self.touched.insert(block.id, None);
                }
                (fit, _) => self.leave(fit),
            },
            (Some(before), None) => self.bring_back(block, before),
            (None, None) => {}
        }
    }

    /// A block the action changed gets its content from before.
    fn put_back(&mut self, block: &GuardedBlock, before: &Arc<Block>) {
        let state = self.state;
        let fit = fits(state, self.me, block, &self.action.revisions);
        if !matches!(fit, Fit::Yes) {
            return self.leave(fit);
        }
        let (Some(content), Some((container, _)), Some(now)) =
            (self.in_target(before), state.ids.locate(block.id), block_at(&state.doc, &state.ids, block.id))
        else {
            return self.leave(Fit::Changed);
        };
        let table_structure = now.as_table().is_some() || content.as_table().is_some();
        self.ops.entry(container).or_default().push(BlockOp::Replace { id: block.id, block: content.clone(), table_structure });
        self.touched.insert(block.id, Some(content));
    }

    /// A block the action removed comes back after its anchor, with a new identity.
    fn bring_back(&mut self, block: &GuardedBlock, before: &Arc<Block>) {
        let Some(content) = self.in_target(before) else { return self.leave(Fit::Changed) };
        // After a block this undo also brings back, in the same insert.
        if let Some(anchor) = block.anchor
            && let Some(group) = self.groups.iter_mut().find(|g| g.blocks.last().map(|(id, _)| *id) == Some(anchor))
        {
            group.blocks.push((block.id, content));
            return;
        }
        let state = self.state;
        let container = match block.anchor {
            Some(anchor) => state.ids.locate(anchor).map(|(c, _)| c),
            None => container_exists(state, &block.container).then_some(block.container),
        };
        match container {
            Some(container) => self.groups.push(Group { container, anchor: block.anchor, blocks: vec![(block.id, content)] }),
            None => self.leave(Fit::Changed),
        }
    }

    /// A part goes only with exactly the blocks the action made in it.
    fn whole_stories(&mut self) {
        for (id, gone) in &self.stories_out {
            if self.state.ids.ids_in(&Container::Part(*id)) != *gone {
                self.failed = true;
                self.left += gone.len();
            }
        }
    }

    fn kind(&mut self, kind: DocPartKind) {
        if !self.change.doc_parts.contains(&kind) {
            self.change.doc_parts.push(kind);
        }
    }

    fn doc_part(&mut self, part: &GuardedDocPart) {
        let doc = &self.state.doc;
        match part {
            GuardedDocPart::Style { id, before, after } => {
                if doc.styles.get(id) != after.as_deref() {
                    self.leave_part();
                    return;
                }
                let sheet = Arc::make_mut(&mut self.target.styles);
                match before {
                    Some(style) => sheet.upsert((**style).clone()),
                    None => {
                        sheet.remove(id);
                    }
                }
                self.kind(DocPartKind::Styles);
            }
            GuardedDocPart::Part { before, after } => {
                let kind = kind_of(after);
                if doc_part(doc, kind).as_ref() != Some(&**after) {
                    self.leave_part();
                    return;
                }
                set_doc_part(&mut self.target, before);
                self.kind(kind);
            }
            GuardedDocPart::Num { id, before, after } => {
                if doc.numbering.nums.iter().find(|n| n.id == *id) != after.as_ref() {
                    self.leave_part();
                    return;
                }
                let numbering = Arc::make_mut(&mut self.target.numbering);
                numbering.nums.retain(|n| n.id != *id);
                numbering.nums.extend(before.iter().cloned());
                self.kind(DocPartKind::Numbering);
            }
            GuardedDocPart::Abstract { id, before, after } => {
                if doc.numbering.abstracts.iter().find(|n| n.id == *id) != after.as_ref() {
                    self.leave_part();
                    return;
                }
                let numbering = Arc::make_mut(&mut self.target.numbering);
                numbering.abstracts.retain(|n| n.id != *id);
                numbering.abstracts.extend(before.iter().cloned());
                self.kind(DocPartKind::Numbering);
            }
            GuardedDocPart::Comment { id, before, after } => {
                if doc.comments.get(id) != after.as_ref() {
                    self.leave_part();
                    return;
                }
                match before {
                    Some(comment) => {
                        self.target.comments.insert(*id, comment.clone());
                        self.change.comments_changed.push(*id);
                    }
                    None => {
                        self.target.comments.remove(id);
                        self.change.comments_removed.push(*id);
                    }
                }
            }
            GuardedDocPart::Story { .. } | GuardedDocPart::Revision { .. } => {}
        }
    }

    fn finish(mut self) -> Plan {
        for id in self.stories_out.keys() {
            self.target.parts.remove(id);
            self.change.parts_removed.push(*id);
        }
        let mut parts = Vec::new();
        for (id, (shape, blocks)) in std::mem::take(&mut self.stories_in) {
            parts.push(blocks.iter().map(|(old, _)| *old).collect());
            self.target.parts.insert(id, Part { kind: shape.kind, blocks: blocks.into_iter().map(|(_, b)| b).collect(), body: shape.body });
            self.change.parts_created.push(id);
        }
        let action = self.action;
        if action.structural() && (self.failed || still_named(action, self.state, &self.target, &self.touched, &self.stories_out)) {
            return Plan {
                target: self.target,
                change: Change::default(),
                left: action.blocks.len(),
                held: self.held,
                parts_left: action.doc_parts.len(),
                inserts: BTreeMap::new(),
                parts: Vec::new(),
                revisions: Vec::new(),
                nested: BTreeMap::new(),
            };
        }
        let mut inserts: BTreeMap<Container, Vec<Vec<BlockId>>> = BTreeMap::new();
        for group in std::mem::take(&mut self.groups) {
            inserts.entry(group.container).or_default().push(group.blocks.iter().map(|(id, _)| *id).collect());
            let blocks = group.blocks.into_iter().map(|(_, b)| b).collect();
            self.ops.entry(group.container).or_default().push(BlockOp::Insert { after: group.anchor, blocks });
        }
        self.change.containers = std::mem::take(&mut self.ops).into_iter().map(|(container, ops)| ContainerChange { container, ops }).collect();
        let nested = action.blocks.iter().filter(|b| !b.nested.is_empty()).map(|b| (b.id, b.nested.clone())).collect();
        Plan {
            target: self.target,
            change: self.change,
            left: self.left,
            held: self.held,
            parts_left: self.parts_left,
            inserts,
            parts,
            revisions: self.brought,
            nested,
        }
    }
}

/// Whether something the undo would remove (a part, a list, a comment) is still named once it
/// applies, by a block it leaves, a style, a comment or the last section: then it stays, and so
/// does the rest of the action.
fn still_named(
    action: &UndoAction,
    state: &SharedState,
    target: &Document,
    touched: &BTreeMap<BlockId, Option<Arc<Block>>>,
    stories_out: &BTreeMap<u32, Vec<BlockId>>,
) -> bool {
    let mut nums = BTreeSet::new();
    let mut comments = BTreeSet::new();
    for part in &action.doc_parts {
        match part {
            GuardedDocPart::Num { id, before: None, after: Some(_) } => {
                nums.insert(*id);
            }
            GuardedDocPart::Comment { id, before: None, after: Some(_) } => {
                comments.insert(*id);
            }
            _ => {}
        }
    }
    let stories: BTreeSet<u32> = stories_out.keys().copied().collect();
    if nums.is_empty() && comments.is_empty() && stories.is_empty() {
        return false;
    }
    for (id, container) in state.ids.blocks() {
        if matches!(container, Container::Part(part) if stories.contains(&part)) {
            continue;
        }
        let block = match touched.get(&id) {
            Some(Some(content)) => content,
            Some(None) => continue,
            None => match block_at(&state.doc, &state.ids, id) {
                Some(block) => block,
                None => continue,
            },
        };
        if block.as_para().is_none() {
            continue;
        }
        let refs = block_refs(block);
        if refs.nums.iter().any(|n| nums.contains(n))
            || refs.notes.iter().chain(&refs.parts).any(|p| stories.contains(p))
            || refs.comments.iter().any(|c| comments.contains(c))
        {
            return true;
        }
    }
    let named_by_style = target.styles.styles.iter().any(|s| s.para.numbering.as_ref().is_some_and(|n| nums.contains(&n.num)));
    let named_by_comment = target.comments.values().any(|c| stories.contains(&c.part) || c.parent.is_some_and(|p| comments.contains(&p)));
    let headers = &target.last_section;
    let named_by_section =
        [&headers.headers, &headers.footers].into_iter().flat_map(|set| [set.default, set.first, set.even]).flatten().any(|p| stories.contains(&p));
    named_by_style || named_by_comment || named_by_section
}
