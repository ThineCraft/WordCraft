//! The draft layer (D477): keystrokes not yet sent, as new content for paragraphs the person
//! holds. It sits beside the live client and goes back on top of the shared document after every
//! rewind and remote entry, which is safe because nobody else may change a paragraph you hold.

use std::collections::BTreeMap;
use std::sync::Arc;

use wordcraft_doc::edit::{Renumber, renumber_block};
use wordcraft_doc::{Block, Document};

use crate::BlockId;
use crate::apply::{SharedState, blocks_mut};

/// Unsent content for held paragraphs.
#[derive(Clone, Debug, Default)]
pub(crate) struct Draft {
    blocks: BTreeMap<BlockId, Arc<Block>>,
    /// When the oldest unsent edit was made.
    first_unsent_ms: Option<u64>,
    /// When the newest edit was made.
    last_edit_ms: u64,
}

impl Draft {
    pub(crate) fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    pub(crate) fn contains(&self, id: BlockId) -> bool {
        self.blocks.contains_key(&id)
    }

    pub(crate) fn ids(&self) -> impl Iterator<Item = BlockId> + '_ {
        self.blocks.keys().copied()
    }

    /// The serialised size of every block, roughly what sending the draft costs.
    pub(crate) fn size(&self) -> usize {
        self.blocks.values().map(|b| block_size(b)).sum()
    }

    /// New content for `id`, typed at `now_ms`.
    pub(crate) fn put(&mut self, id: BlockId, block: Arc<Block>, now_ms: u64) {
        self.blocks.insert(id, block);
        self.first_unsent_ms.get_or_insert(now_ms);
        self.last_edit_ms = now_ms;
    }

    /// Whether the oldest unsent edit is at least `after_ms` old.
    pub(crate) fn due(&self, now_ms: u64, after_ms: u64) -> bool {
        self.first_unsent_ms.is_some_and(|first| now_ms.saturating_sub(first) >= after_ms)
    }

    pub(crate) fn last_edit_ms(&self) -> u64 {
        self.last_edit_ms
    }

    pub(crate) fn remove(&mut self, id: BlockId) -> Option<Arc<Block>> {
        let block = self.blocks.remove(&id);
        if self.blocks.is_empty() {
            self.first_unsent_ms = None;
        }
        block
    }

    pub(crate) fn clear(&mut self) {
        self.blocks.clear();
        self.first_unsent_ms = None;
    }

    /// Rewrites part, note, comment and list numbers in every block, when an own entry that
    /// made them was renumbered under the draft (D480).
    pub(crate) fn renumber(&mut self, map: &Renumber) {
        for block in self.blocks.values_mut() {
            renumber_block(Arc::make_mut(block), map);
        }
    }

    /// The shared document with the draft on top. A draft block whose paragraph is gone is left
    /// out; the caller drops it.
    pub(crate) fn overlay(&self, state: &SharedState) -> Document {
        let mut doc = state.doc.clone();
        for (id, block) in &self.blocks {
            let Some((container, index)) = state.ids.locate(*id) else { continue };
            if let Some(slot) = blocks_mut(&mut doc, &state.ids, &container, 0).and_then(|list| list.get_mut(index as usize)) {
                *slot = block.clone();
            }
        }
        doc
    }
}

/// How many bytes a block takes as JSON.
pub(crate) fn block_size(block: &Block) -> usize {
    serde_json::to_string(block).map_or(usize::MAX, |s| s.len())
}
