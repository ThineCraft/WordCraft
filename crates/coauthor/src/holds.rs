//! Who is editing which block, and the rules for taking and letting go (design D473-D475).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{BlockId, Participant};

/// A hold goes stale once this much log time has passed since its holder's last hold or keep.
pub const STALE_MS: i64 = 30_000;

impl Holds {
    pub fn holder(&self, id: BlockId) -> Option<Participant> {
        self.by_block.get(&id).copied()
    }

    /// Whether `who` may take `id`: it is free, or `who`'s already, or its holder has sent no
    /// hold or keep for [`STALE_MS`] of log time. Without a stamp (an entry still waiting for
    /// the server) any hold counts as takeable; such an entry is applied again with its stamp.
    pub fn may_take(&self, id: BlockId, who: Participant, stamp_ms: Option<i64>) -> bool {
        let Some(holder) = self.holder(id) else { return true };
        if holder == who {
            return true;
        }
        let Some(stamp) = stamp_ms else { return true };
        match self.alive_ms.get(&holder) {
            Some(alive) => stamp.saturating_sub(*alive) >= STALE_MS,
            None => true,
        }
    }

    /// Gives `ids` to `who`; with a stamp, `who` counts as alive from then.
    pub fn take(&mut self, ids: &[BlockId], who: Participant, stamp_ms: Option<i64>) {
        for id in ids {
            self.by_block.insert(*id, who);
        }
        if let Some(stamp) = stamp_ms {
            self.alive_ms.insert(who, stamp);
        }
    }

    /// Frees those of `ids` that `who` holds.
    pub fn release(&mut self, ids: &[BlockId], who: Participant) {
        for id in ids {
            if self.holder(*id) == Some(who) {
                self.by_block.remove(id);
            }
        }
    }

    /// Frees `ids` whoever holds them: the blocks are gone.
    pub(crate) fn forget(&mut self, ids: &[BlockId]) {
        for id in ids {
            self.by_block.remove(id);
        }
    }

    pub fn keep(&mut self, who: Participant, stamp_ms: i64) {
        self.alive_ms.insert(who, stamp_ms);
    }

    pub fn held_by(&self, who: Participant) -> Vec<BlockId> {
        self.by_block.iter().filter(|(_, by)| **by == who).map(|(id, _)| *id).collect()
    }

    pub(crate) fn holds_any(&self, who: Participant) -> bool {
        self.by_block.values().any(|by| *by == who)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "WireHolds", into = "WireHolds")]
pub struct Holds {
    /// The holder of each held block.
    pub by_block: BTreeMap<BlockId, Participant>,
    /// The server stamp of each holder's last hold or keep, in milliseconds.
    pub alive_ms: BTreeMap<Participant, i64>,
}

/// [`Holds`] as stored: lists, so that a repeated entry can be refused.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireHolds {
    held: Vec<WireHeld>,
    alive: Vec<WireAlive>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireHeld {
    block: BlockId,
    by: Participant,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireAlive {
    participant: Participant,
    ms: i64,
}

impl From<Holds> for WireHolds {
    fn from(holds: Holds) -> Self {
        WireHolds {
            held: holds.by_block.into_iter().map(|(block, by)| WireHeld { block, by }).collect(),
            alive: holds.alive_ms.into_iter().map(|(participant, ms)| WireAlive { participant, ms }).collect(),
        }
    }
}

impl TryFrom<WireHolds> for Holds {
    type Error = String;

    fn try_from(wire: WireHolds) -> Result<Self, String> {
        let mut holds = Holds::default();
        for held in wire.held {
            if holds.by_block.insert(held.block, held.by).is_some() {
                return Err(format!("block {:?} is held twice", held.block));
            }
        }
        for alive in wire.alive {
            if holds.alive_ms.insert(alive.participant, alive.ms).is_some() {
                return Err(format!("participant {} is listed twice", alive.participant));
            }
        }
        Ok(holds)
    }
}
