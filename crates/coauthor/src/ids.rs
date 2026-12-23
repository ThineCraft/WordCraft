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
                if let Err(e) = ids.insert(&container, at, BlockId(0, first), count) {
                    log::warn!("could not number {container:?}: {e}");
                    break;
                }
                at = at.saturating_add(count);
            }
        }
        ids.revisions = (0u32..).zip(&doc.revisions).map(|(i, _)| BlockId(0, i)).collect();
        ids
    }

    /// Puts the `count` identities starting at `first` into `container` at block `at`.
    pub fn insert(&mut self, container: &Container, at: u32, first: BlockId, count: u32) -> Result<(), CoauthorError> {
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
            let path = Path(path);
            let off = doc.para(story, &path)?.clamp(off);
            return Some(Pos::new(story, path, off));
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
        Ok(ids)
    }
}
