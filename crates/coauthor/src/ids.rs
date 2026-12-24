//! Lasting identities for every block of every story, beside the document.
//!
//! Each [`Container`] (the body, a part, a table cell) has its own ordered list of identities,
//! one per block, so a change can name "this paragraph" however far it has moved. Tracked-change
//! records have identities of their own, parallel to [`Document::revisions`].

use std::collections::{BTreeMap, BTreeSet};

use collab_live::ids::{IdError, Lookup, OrderedIds};
use serde::{Deserialize, Serialize};
use wordcraft_doc::{Block, Blocks, Document, PARA_WALK_DEPTH, Path, Pos, StoryRef};

use crate::{BlockId, CoauthorError};

/// A list of blocks: the body, a part, or one table cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub enum Container {
    Body,
    Part(u32),
    Cell { table: BlockId, row: u32, cell: u32 },
}

/// The identities of one document.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "WireDocIds", into = "WireDocIds")]
pub struct DocIds {
    containers: BTreeMap<Container, OrderedIds>,
    /// Only blocks that have changed; every other block is at version 0.
    versions: BTreeMap<BlockId, u64>,
    /// The container of every live block, derived from `containers`.
    home: BTreeMap<BlockId, Container>,
    /// Parallel to [`Document::revisions`].
    revisions: Vec<BlockId>,
    /// For each participant, the lowest counter it has not used yet. An identity is given out
    /// once: one that was removed, from any container, is never used again.
    next: BTreeMap<u32, u64>,
}

impl DocIds {
    /// The identities of a base document: participant 0, numbered in document order (the body,
    /// then the parts by id; a table's cells row by row, depth first). Every editor that loads the
    /// same file gets the same identities.
    ///
    /// A container too fragmented for [`OrderedIds`] (tens of thousands of tables) is left short,
    /// which [`Self::check_against`] then refuses.
    pub fn number_base(doc: &Document) -> DocIds {
        let mut runs = BTreeMap::new();
        let mut next = 0u32;
        number(&mut runs, Container::Body, &doc.body, 0, &mut next);
        for (part, p) in &doc.parts {
            number(&mut runs, Container::Part(*part), &p.blocks, 0, &mut next);
        }
        let mut ids = DocIds::default();
        for (container, runs) in runs {
            let mut at = 0u32;
            for (first, count) in runs {
                if let Err(e) = ids.place(&container, at, BlockId(0, first), count) {
                    log::warn!("could not number {container:?}: {e}");
                    break;
                }
                at = at.saturating_add(count);
            }
        }
        ids.revisions = (0u32..).zip(&doc.revisions).map(|(i, _)| BlockId(0, i)).collect();
        // Tracked-change records are a list of their own, so theirs may repeat block numbers.
        ids.next.insert(0, u64::from(next).max(doc.revisions.len() as u64));
        ids
    }

    /// Whether `id` has never been given out in this document.
    pub fn is_fresh(&self, id: BlockId) -> bool {
        u64::from(id.1) >= self.next.get(&id.0).copied().unwrap_or(0)
    }

    /// Marks the `count` counters from `first` as given out.
    fn use_up(&mut self, first: BlockId, count: u32) {
        let end = u64::from(first.1) + u64::from(count);
        let next = self.next.entry(first.0).or_insert(0);
        *next = (*next).max(end);
    }

    /// Puts the `count` new identities starting at `first` into `container` at block `at`.
    pub fn insert(&mut self, container: &Container, at: u32, first: BlockId, count: u32) -> Result<(), CoauthorError> {
        if !self.is_fresh(first) {
            return Err(IdError::Taken(first).into());
        }
        self.place(container, at, first, count)?;
        self.use_up(first, count);
        Ok(())
    }

    /// Puts identities into `container` at block `at` without asking whether they are new:
    /// numbering a base, or putting back the blocks of a table that was replaced whole.
    fn place(&mut self, container: &Container, at: u32, first: BlockId, count: u32) -> Result<(), CoauthorError> {
        if self.home.len().saturating_add(count as usize) > MAX_STORED_BLOCKS {
            return Err(CoauthorError::Malformed("too many blocks".into()));
        }
        let mut added = Vec::new();
        for n in 0..count {
            let id = BlockId(first.0, first.1.checked_add(n).ok_or(IdError::Exhausted)?);
            if self.home.contains_key(&id) {
                return Err(IdError::Taken(id).into());
            }
            added.push(id);
        }
        match self.containers.get_mut(container) {
            Some(list) => list.insert(at, first, count)?,
            None => {
                let mut list = OrderedIds::base(0);
                list.insert(at, first, count)?;
                self.containers.insert(*container, list);
            }
        }
        self.home.extend(added.into_iter().map(|id| (id, *container)));
        Ok(())
    }

    /// Every block identity with the container it is in.
    pub fn blocks(&self) -> impl Iterator<Item = (BlockId, Container)> + '_ {
        self.home.iter().map(|(id, c)| (*id, *c))
    }

    pub fn id_at(&self, container: &Container, index: u32) -> Option<BlockId> {
        self.containers.get(container)?.id_at(index)
    }

    /// Where a block is now; `None` once it is gone.
    pub fn locate(&self, id: BlockId) -> Option<(Container, u32)> {
        let container = *self.home.get(&id)?;
        match self.containers.get(&container)?.find(id) {
            Lookup::At(index) => Some((container, index)),
            Lookup::Deleted { .. } | Lookup::Unknown => None,
        }
    }

    pub fn version(&self, id: BlockId) -> u64 {
        self.versions.get(&id).copied().unwrap_or(0)
    }

    pub fn bump(&mut self, id: BlockId) {
        let version = self.versions.entry(id).or_insert(0);
        *version = version.saturating_add(1);
    }

    pub(crate) fn set_version(&mut self, id: BlockId, version: u64) {
        if version == 0 {
            self.versions.remove(&id);
        } else {
            self.versions.insert(id, version);
        }
    }

    /// The identities of a container, in order.
    pub fn ids_in(&self, container: &Container) -> Vec<BlockId> {
        self.containers.get(container).map_or_else(Vec::new, |list| (0..list.len()).filter_map(|i| list.id_at(i)).collect())
    }

    /// How many tables deep a container is: 0 for the body and parts.
    pub(crate) fn depth(&self, container: &Container) -> Option<usize> {
        let mut container = *container;
        for depth in 0..=PARA_WALK_DEPTH + 1 {
            match container {
                Container::Body | Container::Part(_) => return Some(depth),
                Container::Cell { table, .. } => container = *self.home.get(&table)?,
            }
        }
        None
    }

    /// The cell containers of a table, in document order.
    fn cells_of(&self, table: BlockId) -> Vec<Container> {
        let (lo, hi) = (Container::Cell { table, row: 0, cell: 0 }, Container::Cell { table, row: u32::MAX, cell: u32::MAX });
        self.containers.range(lo..=hi).map(|(c, _)| *c).collect()
    }

    /// Every identity nested in the cells of `table`, at any depth, in document order.
    pub fn nested_in(&self, table: BlockId) -> Vec<BlockId> {
        let mut out = Vec::new();
        self.collect_nested(table, 0, &mut out);
        out
    }

    fn collect_nested(&self, table: BlockId, depth: usize, out: &mut Vec<BlockId>) {
        if depth > PARA_WALK_DEPTH {
            return;
        }
        for cell in self.cells_of(table) {
            for id in self.ids_in(&cell) {
                out.push(id);
                self.collect_nested(id, depth + 1, out);
            }
        }
    }

    /// Takes the block `id` out of its container. The identity is never used again. Blocks
    /// nested in it are left to [`Self::drop_cells`].
    pub(crate) fn remove(&mut self, id: BlockId) -> Result<(), CoauthorError> {
        let (container, index) = self.locate(id).ok_or_else(|| CoauthorError::UnknownIdentity(format!("{id:?}")))?;
        if let Some(list) = self.containers.get_mut(&container) {
            list.delete(index, 1)?;
        }
        self.home.remove(&id);
        self.versions.remove(&id);
        Ok(())
    }

    /// Forgets every block nested in `table`, at any depth, with their cell containers; returns
    /// them in document order.
    pub(crate) fn drop_cells(&mut self, table: BlockId) -> Vec<BlockId> {
        let gone = self.nested_in(table);
        let mut tables = vec![table];
        tables.extend(&gone);
        for t in tables {
            for cell in self.cells_of(t) {
                self.containers.remove(&cell);
            }
        }
        for id in &gone {
            self.home.remove(id);
            self.versions.remove(id);
        }
        gone
    }

    /// Forgets a whole container (a removed part) and everything nested in it; returns its
    /// blocks and theirs in document order.
    pub(crate) fn drop_container(&mut self, container: &Container) -> Vec<BlockId> {
        let mut gone = Vec::new();
        for id in self.ids_in(container) {
            gone.push(id);
            gone.extend(self.drop_cells(id));
            self.home.remove(&id);
            self.versions.remove(&id);
        }
        self.containers.remove(container);
        gone
    }

    /// Puts back, at block `at` of `container`, the identity of a block that was nested in a
    /// table replaced whole ([`Self::drop_cells`]).
    pub(crate) fn put_back(&mut self, container: &Container, at: u32, id: BlockId) -> Result<(), CoauthorError> {
        self.place(container, at, id, 1)
    }

    /// Puts a new identity, already checked to be fresh, at block `at` of `container`. Unlike
    /// [`Self::insert`] the order new identities arrive in does not matter: an entry may place a
    /// higher one (a new part's block) before a lower one (a block inserted in the body).
    pub(crate) fn place_new(&mut self, container: &Container, at: u32, id: BlockId) -> Result<(), CoauthorError> {
        self.place(container, at, id, 1)?;
        self.use_up(id, 1);
        Ok(())
    }

    /// Adds the identity of a new tracked-change record, already checked to be fresh, after
    /// the others.
    pub(crate) fn push_revision(&mut self, id: BlockId) -> Result<(), CoauthorError> {
        if self.revisions.contains(&id) {
            return Err(IdError::Taken(id).into());
        }
        self.revisions.push(id);
        self.use_up(id, 1);
        Ok(())
    }

    /// Forgets the tracked-change records at `removed`; their identities are never used again.
    pub(crate) fn drop_revisions(&mut self, removed: &BTreeSet<u32>) {
        let mut index = 0u32;
        self.revisions.retain(|_| {
            let keep = !removed.contains(&index);
            index = index.saturating_add(1);
            keep
        });
    }

    pub fn revision_id(&self, index: u32) -> Option<BlockId> {
        self.revisions.get(index as usize).copied()
    }

    pub fn revision_index(&self, id: BlockId) -> Option<u32> {
        let index = self.revisions.iter().position(|r| *r == id)?;
        u32::try_from(index).ok()
    }

    /// Whether there is exactly one identity for every block and tracked-change record of `doc`.
    pub fn check_against(&self, doc: &Document) -> Result<(), CoauthorError> {
        let mut blocks = 0usize;
        self.check_container(Container::Body, &doc.body, 0, &mut blocks)?;
        for (part, p) in &doc.parts {
            self.check_container(Container::Part(*part), &p.blocks, 0, &mut blocks)?;
        }
        // The counts catch identities in containers the document doesn't have, and one identity
        // used in two places.
        let listed: usize = self.containers.values().map(|list| list.len() as usize).sum();
        if listed != blocks || self.home.len() != blocks {
            return Err(mismatch("blocks"));
        }
        let distinct: BTreeSet<_> = self.revisions.iter().collect();
        if self.revisions.len() != doc.revisions.len() || distinct.len() != self.revisions.len() {
            return Err(mismatch("tracked changes"));
        }
        Ok(())
    }

    fn check_container(&self, container: Container, blocks: &Blocks, depth: usize, seen: &mut usize) -> Result<(), CoauthorError> {
        if depth > PARA_WALK_DEPTH {
            return Ok(());
        }
        let len = self.containers.get(&container).map_or(0, |list| list.len() as usize);
        if len != blocks.len() {
            return Err(mismatch("blocks"));
        }
        for (i, block) in (0u32..).zip(blocks) {
            let id = self.id_at(&container, i).ok_or_else(|| mismatch("blocks"))?;
            if self.home.get(&id) != Some(&container) {
                return Err(mismatch("blocks"));
            }
            *seen += 1;
            if let Block::Table(table) = &**block {
                for (row, r) in (0u32..).zip(&table.rows) {
                    for (cell, c) in (0u32..).zip(&r.cells) {
                        self.check_container(Container::Cell { table: id, row, cell }, &c.blocks, depth + 1, seen)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// The identity of the paragraph at `pos`, and the offset in it.
    pub fn pos_to_block(&self, doc: &Document, pos: &Pos) -> Option<(BlockId, usize)> {
        if pos.off > doc.para_at(pos)?.len() {
            return None;
        }
        let (last, parents) = pos.path.0.split_last()?;
        let mut container = match pos.story {
            StoryRef::Body => Container::Body,
            StoryRef::Part(part) => Container::Part(part),
        };
        for step in parents.chunks(3) {
            let [block, row, cell] = step else { return None };
            container = Container::Cell { table: self.id_at(&container, *block)?, row: *row, cell: *cell };
        }
        Some((self.id_at(&container, *last)?, pos.off))
    }

    /// Where paragraph `id` is now, with `off` brought inside its text. `None` for a table or a
    /// block that is gone.
    pub fn block_to_pos(&self, doc: &Document, id: BlockId, off: usize) -> Option<Pos> {
        let (story, path) = self.block_path(id)?;
        let off = doc.para(story, &path)?.clamp(off);
        Some(Pos::new(story, path, off))
    }

    /// The story and path of block `id`, paragraph or table; `None` for a block that is gone.
    pub fn block_path(&self, id: BlockId) -> Option<(StoryRef, Path)> {
        let (mut container, index) = self.locate(id)?;
        // The path, last index first.
        let mut path = vec![index];
        for _ in 0..=PARA_WALK_DEPTH {
            let story = match container {
                Container::Body => StoryRef::Body,
                Container::Part(part) => StoryRef::Part(part),
                Container::Cell { table, row, cell } => {
                    let (outer, at) = self.locate(table)?;
                    path.extend([cell, row, at]);
                    container = outer;
                    continue;
                }
            };
            path.reverse();
            return Some((story, Path(path)));
        }
        None
    }
}

fn mismatch(what: &str) -> CoauthorError {
    CoauthorError::Malformed(format!("identities do not match the document's {what}"))
}

/// Numbers `blocks` and everything nested in them, recording each container's runs of
/// consecutive counters as `(first, count)`.
fn number(runs: &mut BTreeMap<Container, Vec<(u32, u32)>>, container: Container, blocks: &Blocks, depth: usize, next: &mut u32) {
    if depth > PARA_WALK_DEPTH {
        return;
    }
    for block in blocks {
        let id = *next;
        *next = next.saturating_add(1);
        let list = runs.entry(container).or_default();
        match list.last_mut() {
            Some((first, count)) if first.checked_add(*count) == Some(id) => *count += 1,
            _ => list.push((id, 1)),
        }
        if let Block::Table(table) = &**block {
            for (row, r) in (0u32..).zip(&table.rows) {
                for (cell, c) in (0u32..).zip(&r.cells) {
                    number(runs, Container::Cell { table: BlockId(0, id), row, cell }, &c.blocks, depth + 1, next);
                }
            }
        }
    }
}

/// Far more blocks than a document that fits the live limits can hold. A stored run is a few
/// bytes however long it claims to be, so loading needs its own bound.
const MAX_STORED_BLOCKS: usize = 1 << 22;

/// [`DocIds`] as stored: lists, so that a repeated entry can be refused.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireDocIds {
    containers: Vec<WireContainer>,
    versions: Vec<WireVersion>,
    revisions: Vec<BlockId>,
    next: Vec<WireNext>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireNext {
    participant: u32,
    next: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireContainer {
    at: Container,
    ids: OrderedIds,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireVersion {
    block: BlockId,
    version: u64,
}

impl From<DocIds> for WireDocIds {
    fn from(ids: DocIds) -> Self {
        WireDocIds {
            containers: ids.containers.into_iter().map(|(at, ids)| WireContainer { at, ids }).collect(),
            versions: ids.versions.into_iter().map(|(block, version)| WireVersion { block, version }).collect(),
            revisions: ids.revisions,
            next: ids.next.into_iter().map(|(participant, next)| WireNext { participant, next }).collect(),
        }
    }
}

impl TryFrom<WireDocIds> for DocIds {
    type Error = String;

    fn try_from(wire: WireDocIds) -> Result<Self, String> {
        let mut ids = DocIds { revisions: wire.revisions, ..DocIds::default() };
        for WireContainer { at, ids: list } in wire.containers {
            if ids.home.len().saturating_add(list.len() as usize) > MAX_STORED_BLOCKS {
                return Err("too many blocks".into());
            }
            for id in (0..list.len()).filter_map(|i| list.id_at(i)) {
                if ids.home.insert(id, at).is_some() {
                    return Err(format!("identity {id:?} is used twice"));
                }
            }
            if ids.containers.insert(at, list).is_some() {
                return Err(format!("{at:?} is listed twice"));
            }
        }
        for v in wire.versions {
            if ids.versions.insert(v.block, v.version).is_some() {
                return Err(format!("the version of {:?} is listed twice", v.block));
            }
        }
        for n in wire.next {
            if ids.next.insert(n.participant, n.next).is_some() {
                return Err(format!("participant {} is listed twice", n.participant));
            }
        }
        if let Some(id) = ids.home.keys().chain(&ids.revisions).find(|id| ids.is_fresh(**id)) {
            return Err(format!("identity {id:?} is in use but marked as never given out"));
        }
        Ok(ids)
    }
}
