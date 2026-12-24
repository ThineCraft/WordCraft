//! The editor collab-live drives: the shared state every editor of a room holds alike, with
//! `wordcraft/1` entries applied to it in log order.

use std::collections::{BTreeMap, BTreeSet};

use collab_core::ids::Seq;
use collab_live::client::{Crash, Effect, EntryView, LiveEditor, Outcome};
use sha2::{Digest, Sha256};
use wordcraft_doc::edit::Renumber;

use crate::entry::{Entry, Op};
use crate::{Applying, BlockId, NoEffect, Participant, SharedState, apply, decode};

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
    /// The entry was refused only because a list, comment or part it used was removed first,
    /// and it changed no text: nothing typed was lost, only the change was not made.
    pub removed_first: bool,
}

impl std::fmt::Debug for LostText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LostText")
            .field("block", &self.block)
            .field("winner", &self.winner)
            .field("text_len", &self.text.len())
            .field("took_hold", &self.took_hold)
            .field("removed_first", &self.removed_first)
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
}

impl WordLiveEditor {
    pub fn new(state: SharedState) -> WordLiveEditor {
        WordLiveEditor { state, crash_note: None, expected: Vec::new(), applied_since_restore: BTreeSet::new(), own: BTreeMap::new() }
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
            .or_else(|| blocks.parts_created.iter().flat_map(|p| &p.blocks).map(|(id, _)| *id).next())?,
    };
    let winner = match no {
        NoEffect::HeldByOther { holder, .. } => Some(*holder),
        _ => state.holds.holder(block),
    };
    let mut lines = Vec::new();
    for op in blocks.containers.iter().flat_map(|c| &c.ops) {
        match op {
            Op::Replace { block, .. } => lines.extend(block.block.as_para().map(|p| p.plain_text())),
            Op::Insert { blocks, .. } => lines.extend(blocks.iter().filter_map(|(_, b)| b.block.as_para().map(|p| p.plain_text()))),
            Op::Remove { .. } => {}
        }
    }
    // A reply or a note carries its text in the part it makes.
    for part in &blocks.parts_created {
        lines.extend(part.blocks.iter().filter_map(|(_, b)| b.block.as_para().map(|p| p.plain_text())));
    }
    let removed_first = matches!(no, NoEffect::Unnamed(_)) && !types_text(state, blocks);
    Some(LostText { block, winner, text: lines.join("\n"), took_hold: blocks.holds.contains(&block), removed_first })
}

/// Whether `entry` changes any text: a paragraph it replaces reads otherwise than it does in
/// `state`, or a paragraph it makes has text.
fn types_text(state: &SharedState, entry: &crate::BlocksEntry) -> bool {
    let has_text = |block: &wordcraft_doc::Block| block.as_para().is_some_and(|p| !p.plain_text().is_empty());
    let made = entry.parts_created.iter().flat_map(|p| &p.blocks).any(|(_, b)| has_text(&b.block));
    made || entry.containers.iter().flat_map(|c| &c.ops).any(|op| match op {
        Op::Replace { id, block, .. } => {
            let now = crate::apply::block_at(&state.doc, &state.ids, *id).and_then(|b| b.as_para().map(|p| p.plain_text()));
            block.block.as_para().map(|p| p.plain_text()) != now
        }
        Op::Insert { blocks, .. } => blocks.iter().any(|(_, b)| has_text(&b.block)),
        Op::Remove { .. } => false,
    })
}

fn first_named(containers: &[crate::ContainerOps]) -> Option<BlockId> {
    containers.iter().flat_map(|c| &c.ops).find_map(|op| match op {
        Op::Replace { id, .. } | Op::Remove { id, .. } => Some(*id),
        Op::Insert { .. } => None,
    })
}
