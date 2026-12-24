//! The editor collab-live drives: the shared state every editor of a room holds alike, with
//! `wordcraft/1` entries applied to it in log order.

use std::collections::{BTreeMap, BTreeSet};

use collab_core::ids::Seq;
use collab_live::client::{Crash, Effect, EntryView, LiveEditor, Outcome};
use sha2::{Digest, Sha256};
use wordcraft_doc::edit::Renumber;
use wordcraft_doc::{Block, PARA_WALK_DEPTH};

use crate::entry::{BlocksEntry, Entry, Op, WireBlock};
use crate::{Applying, BlockId, Container, DocIds, NoEffect, Participant, SharedState, apply, decode};

/// Where the host keeps the crash note: called with the position of each received entry before
/// it is applied, and with `None` once it is. It must survive the editor stopping.
pub type CrashNote = Box<dyn FnMut(Option<Seq>) + Send>;

/// The text an own entry carried when it had no effect, so the person can copy it (D476).
#[derive(Clone, PartialEq, Eq)]
pub struct LostText {
    /// The block the entry could not change.
    pub block: BlockId,
    /// Who holds it now, if anyone.
    pub winner: Option<Participant>,
    /// The text of the paragraphs the entry replaced or made, one per line.
    pub text: String,
    /// Whether the entry was taking the block's hold (a race for a free paragraph), rather than
    /// changing one the person already held.
    pub took_hold: bool,
    /// The entry was refused only because a list, comment or part it used was removed first.
    pub removed_first: bool,
    /// Whether the entry changed any text, so that some was lost with it.
    pub typed: bool,
}

impl std::fmt::Debug for LostText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LostText")
            .field("block", &self.block)
            .field("winner", &self.winner)
            .field("text_len", &self.text.len())
            .field("took_hold", &self.took_hold)
            .field("removed_first", &self.removed_first)
            .field("typed", &self.typed)
            .finish()
    }
}

/// What the last application of one own `blocks` entry did.
#[derive(Clone, Debug, Default)]
pub(crate) struct OwnResult {
    /// The numbers the entry's new parts, comments and lists were given (D480).
    pub(crate) numbers: Renumber,
    pub(crate) lost: Option<LostText>,
}

/// WordCraft's side of collab-live: the shared state, applied to entry by entry.
pub struct WordLiveEditor {
    state: SharedState,
    crash_note: Option<CrashNote>,
    /// Own `blocks` entries not settled yet, by local number, oldest first, with the SHA-256 of
    /// their payloads.
    expected: Vec<(u64, [u8; 32])>,
    /// The expected entries applied since the editor last went back to a copy. The client
    /// applies own entries in the order it made them each time it goes back (folded, confirmed,
    /// then waiting), so the first expected entry with a payload not yet applied is the one
    /// being applied, even when two have the same payload.
    applied_since_restore: BTreeSet<u64>,
    /// What each expected entry's last application did, by local number.
    own: BTreeMap<u64, OwnResult>,
    /// The base was the empty document.
    empty_base: bool,
    /// An entry named a block of the base that the empty document never had: the log was made
    /// on another document. Nothing is applied from then on.
    wrong_base: bool,
}

impl WordLiveEditor {
    pub fn new(state: SharedState) -> WordLiveEditor {
        WordLiveEditor {
            state,
            crash_note: None,
            expected: Vec::new(),
            applied_since_restore: BTreeSet::new(),
            own: BTreeMap::new(),
            empty_base: false,
            wrong_base: false,
        }
    }

    /// The state is the empty document, given as the base of a log: check that entries fit it.
    pub(crate) fn on_empty_base(mut self, empty: bool) -> WordLiveEditor {
        self.empty_base = empty;
        self
    }

    pub(crate) fn wrong_base(&self) -> bool {
        self.wrong_base
    }

    pub fn state(&self) -> &SharedState {
        &self.state
    }

    pub(crate) fn set_crash_note(&mut self, note: CrashNote) {
        self.crash_note = Some(note);
    }

    /// Moves the host's crash note and the own entries over from the editor this one replaces.
    pub(crate) fn take_over(&mut self, previous: &mut WordLiveEditor) {
        self.crash_note = previous.crash_note.take();
        self.expected = std::mem::take(&mut previous.expected);
        self.own = std::mem::take(&mut previous.own);
    }

    /// The own `blocks` entry about to be made has local number `local`.
    pub(crate) fn expect(&mut self, local: u64, payload: &str) {
        self.expected.push((local, payload_key(payload)));
    }

    pub(crate) fn own_result(&self, local: u64) -> Option<&OwnResult> {
        self.own.get(&local)
    }

    /// The own entry `local` settled (or was never made): its result, which is forgotten.
    pub(crate) fn forget_own(&mut self, local: u64) -> Option<OwnResult> {
        self.expected.retain(|(l, _)| *l != local);
        self.applied_since_restore.remove(&local);
        self.own.remove(&local)
    }

    pub(crate) fn forget_all_own(&mut self) {
        self.expected.clear();
        self.applied_since_restore.clear();
        self.own.clear();
    }

    /// The local number of the own entry with `payload` being applied.
    fn applying_local(&mut self, payload: &str) -> Option<u64> {
        let key = payload_key(payload);
        let mut same = self.expected.iter().filter(|(_, k)| *k == key).map(|(l, _)| *l);
        let first = same.clone().next()?;
        let local = same.find(|l| !self.applied_since_restore.contains(l)).unwrap_or(first);
        self.applied_since_restore.insert(local);
        Some(local)
    }
}

/// The SHA-256 of a payload, to tell own entries apart from others with the same local order.
fn payload_key(payload: &str) -> [u8; 32] {
    Sha256::digest(payload.as_bytes()).into()
}

impl LiveEditor for WordLiveEditor {
    type Snapshot = SharedState;

    fn snapshot(&self) -> SharedState {
        self.state.clone()
    }

    fn restore(&mut self, snapshot: &SharedState) {
        self.state = snapshot.clone();
        self.applied_since_restore.clear();
    }

    fn apply(&mut self, view: &EntryView<'_>) -> Result<Outcome, Crash> {
        let entry = decode(view.payload).map_err(|_| Crash)?;
        let applying = Applying { participant: view.participant.0, stamp_ms: view.stamp.map(|s| s.at_ms) };
        self.wrong_base |= self.empty_base && names_unknown_base(&self.state.ids, &entry);
        if self.wrong_base {
            // Not a crash: that would have the room cancel a sound entry.
            return Ok(Outcome { effect: Effect::NoEffect { reason: "the log was not made on this base".into() }, read_stamp: false });
        }
        let numbers = match (&entry, view.own) {
            (Entry::Blocks(blocks), true) => Some(crate::renumber::settle_numbers(&self.state, blocks)),
            _ => None,
        };
        let applied = apply(&mut self.state, &entry, applying);
        if let (Some(numbers), Entry::Blocks(_)) = (numbers, &entry)
            && let Some(local) = self.applying_local(view.payload)
        {
            let lost = applied.effect.as_ref().err().and_then(|no| lost_text(&self.state, &entry, no));
            self.own.insert(local, OwnResult { numbers, lost });
        }
        let effect = match applied.effect {
            Ok(()) => Effect::Applied,
            Err(no) => Effect::NoEffect { reason: no.to_string() },
        };
        Ok(Outcome { effect, read_stamp: applied.read_stamp })
    }

    fn note_applying(&mut self, seq: Option<Seq>) {
        if let Some(note) = self.crash_note.as_mut() {
            note(seq);
        }
    }
}

/// The text an own entry that had no effect carried, from its payload.
fn lost_text(state: &SharedState, entry: &Entry, no: &NoEffect) -> Option<LostText> {
    let Entry::Blocks(blocks) = entry else { return None };
    let block = match no {
        NoEffect::HeldByOther { block, .. } | NoEffect::VersionChanged { block } | NoEffect::MissingAnchor { block } => *block,
        NoEffect::NotHolder | NoEffect::Invalid(_) | NoEffect::Unnamed(_) => blocks
            .holds
            .first()
            .copied()
            .or_else(|| first_named(&blocks.containers))
            .or_else(|| blocks.parts_created.iter().flat_map(|p| &p.blocks).map(|(id, _)| *id).next())
            .or_else(|| {
                blocks.containers.iter().flat_map(|c| &c.ops).find_map(|op| match op {
                    Op::Insert { blocks, .. } => blocks.first().map(|(id, _)| *id),
                    Op::Replace { .. } | Op::Remove { .. } => None,
                })
            })?,
    };
    let winner = match no {
        NoEffect::HeldByOther { holder, .. } => Some(*holder),
        _ => state.holds.holder(block),
    };
    let mut lines = entry_lines(blocks);
    let removed_first = matches!(no, NoEffect::Unnamed(_));
    let typed = types_text(state, blocks);
    // A change that only removes blocks leaves empty lines alone to copy.
    if lines.iter().all(String::is_empty) {
        lines.clear();
    }
    Some(LostText { block, winner, text: lines.join("\n"), took_hold: blocks.holds.contains(&block), removed_first, typed })
}

/// The lines of text `entry` sends: of the paragraphs it replaces or makes, in tables too, and
/// of the parts it makes (a reply or a note carries its text there).
pub(crate) fn entry_lines(entry: &BlocksEntry) -> Vec<String> {
    let mut lines = Vec::new();
    for block in sent_blocks(entry) {
        block_lines(&block.block, &mut lines);
    }
    lines
}

fn sent_blocks(entry: &BlocksEntry) -> impl Iterator<Item = &WireBlock> {
    let changed = entry.containers.iter().flat_map(|c| &c.ops).flat_map(|op| match op {
        Op::Replace { block, .. } => vec![&**block],
        Op::Insert { blocks, .. } => blocks.iter().map(|(_, b)| b).collect(),
        Op::Remove { .. } => Vec::new(),
    });
    changed.chain(entry.parts_created.iter().flat_map(|p| p.blocks.iter().map(|(_, b)| b)))
}

/// The text of `block`: a paragraph's own line, or every non-empty line of a table's cells.
pub(crate) fn block_lines(block: &Block, lines: &mut Vec<String>) {
    match block {
        Block::Para(p) => lines.push(p.plain_text()),
        Block::Table(_) => cell_lines(block, 0, lines),
    }
}

fn cell_lines(block: &Block, depth: usize, lines: &mut Vec<String>) {
    match block {
        Block::Para(p) => lines.extend(Some(p.plain_text()).filter(|line| !line.is_empty())),
        Block::Table(table) if depth <= PARA_WALK_DEPTH => {
            for cell in table.rows.iter().flat_map(|row| &row.cells) {
                for block in &cell.blocks {
                    cell_lines(block, depth + 1, lines);
                }
            }
        }
        Block::Table(_) => {}
    }
}

/// Whether `entry` changes any text: a paragraph it replaces reads otherwise than it does in
/// `state`, a table it sends has a line the block it replaces had not, or a block it makes has
/// text.
fn types_text(state: &SharedState, entry: &BlocksEntry) -> bool {
    let lines = |block: &Block| {
        let mut lines = Vec::new();
        block_lines(block, &mut lines);
        lines
    };
    let has_text = |block: &WireBlock| lines(&block.block).iter().any(|line| !line.is_empty());
    let made = entry.parts_created.iter().flat_map(|p| &p.blocks).any(|(_, b)| has_text(b));
    made || entry.containers.iter().flat_map(|c| &c.ops).any(|op| match op {
        Op::Replace { id, block, .. } => {
            let now = crate::apply::block_at(&state.doc, &state.ids, *id);
            match (&block.block, now.map(|b| &**b)) {
                (Block::Para(new), Some(Block::Para(old))) => new.plain_text() != old.plain_text(),
                (new, now) => {
                    let old = now.map(lines).unwrap_or_default();
                    lines(new).iter().any(|line| !line.is_empty() && !old.contains(line))
                }
            }
        }
        Op::Insert { blocks, .. } => blocks.iter().any(|(_, b)| has_text(b)),
        Op::Remove { .. } => false,
    })
}

/// Whether `entry` names a block or tracked change of the base file (participant 0) that was
/// never given out in `ids`. Only numbering a base gives those out, so on the empty document
/// one is proof that the log was made on another.
fn names_unknown_base(ids: &DocIds, entry: &Entry) -> bool {
    let unknown = |id: &BlockId| id.0 == 0 && ids.is_fresh(*id);
    let blocks = match entry {
        Entry::Hold { blocks } | Entry::Release { blocks } => return blocks.iter().any(unknown),
        Entry::Keep => return false,
        Entry::Blocks(blocks) => blocks,
    };
    // Tracked changes are numbered apart from blocks, and the empty document has none.
    let revision = |id: &BlockId| id.0 == 0 && ids.revision_index(*id).is_none();
    let in_ops = blocks.containers.iter().any(|c| {
        matches!(c.container, Container::Cell { table, .. } if unknown(&table))
            || c.first.as_ref().is_some_and(unknown)
            || c.ops.iter().any(|op| match op {
                Op::Replace { id, .. } | Op::Remove { id, .. } => unknown(id),
                Op::Insert { after, .. } => after.as_ref().is_some_and(unknown),
            })
    });
    in_ops
        || blocks.holds.iter().any(unknown)
        || sent_blocks(blocks).any(|b| b.nested.iter().any(|(id, _)| unknown(id)))
        || blocks.rev_table.iter().chain(&blocks.revisions_removed).any(revision)
}

fn first_named(containers: &[crate::ContainerOps]) -> Option<BlockId> {
    containers.iter().flat_map(|c| &c.ops).find_map(|op| match op {
        Op::Replace { id, .. } | Op::Remove { id, .. } => Some(*id),
        Op::Insert { .. } => None,
    })
}
