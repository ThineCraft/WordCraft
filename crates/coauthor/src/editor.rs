//! The editor collab-live drives: the shared state every editor of a room holds alike, with
//! `wordcraft/1` entries applied to it in log order.

use std::collections::BTreeMap;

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
}

impl std::fmt::Debug for LostText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LostText")
            .field("block", &self.block)
            .field("winner", &self.winner)
            .field("text_len", &self.text.len())
            .field("took_hold", &self.took_hold)
            .finish()
    }
}

/// What the last application of one own `blocks` entry did, by the SHA-256 of its payload.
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
    own: BTreeMap<[u8; 32], OwnResult>,
}

impl WordLiveEditor {
    pub fn new(state: SharedState) -> WordLiveEditor {
        WordLiveEditor { state, crash_note: None, own: BTreeMap::new() }
    }

    pub fn state(&self) -> &SharedState {
        &self.state
    }

    pub(crate) fn set_crash_note(&mut self, note: CrashNote) {
        self.crash_note = Some(note);
    }

    /// Moves the host's crash note and the own results over from the editor this one replaces.
    pub(crate) fn take_over(&mut self, previous: &mut WordLiveEditor) {
        self.crash_note = previous.crash_note.take();
        self.own = std::mem::take(&mut previous.own);
    }

    pub(crate) fn own_result(&self, key: &[u8; 32]) -> Option<&OwnResult> {
        self.own.get(key)
    }

    pub(crate) fn forget_own(&mut self, key: &[u8; 32]) -> Option<OwnResult> {
        self.own.remove(key)
    }

    pub(crate) fn forget_all_own(&mut self) {
        self.own.clear();
    }
}

/// The key own results are kept under.
pub(crate) fn payload_key(payload: &str) -> [u8; 32] {
    Sha256::digest(payload.as_bytes()).into()
}

impl LiveEditor for WordLiveEditor {
    type Snapshot = SharedState;

    fn snapshot(&self) -> SharedState {
        self.state.clone()
    }

    fn restore(&mut self, snapshot: &SharedState) {
        self.state = snapshot.clone();
    }

    fn apply(&mut self, view: &EntryView<'_>) -> Result<Outcome, Crash> {
        let entry = decode(view.payload).map_err(|_| Crash)?;
        let applying = Applying { participant: view.participant.0, stamp_ms: view.stamp.map(|s| s.at_ms) };
        let numbers = match (&entry, view.own) {
            (Entry::Blocks(blocks), true) => Some(crate::renumber::settle_numbers(&self.state, blocks)),
            _ => None,
        };
        let applied = apply(&mut self.state, &entry, applying);
        if let (Some(numbers), Entry::Blocks(_)) = (numbers, &entry) {
            let lost = applied.effect.as_ref().err().and_then(|no| lost_text(&self.state, &entry, no));
            self.own.insert(payload_key(view.payload), OwnResult { numbers, lost });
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
        NoEffect::NotHolder | NoEffect::Invalid(_) => blocks.holds.first().copied().or_else(|| first_named(&blocks.containers))?,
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
    Some(LostText { block, winner, text: lines.join("\n"), took_hold: blocks.holds.contains(&block) })
}

fn first_named(containers: &[crate::ContainerOps]) -> Option<BlockId> {
    containers.iter().flat_map(|c| &c.ops).find_map(|op| match op {
        Op::Replace { id, .. } | Op::Remove { id, .. } => Some(*id),
        Op::Insert { .. } => None,
    })
}
