//! Who is editing which block. This is the data; the rules that change it come with the entries.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{BlockId, Participant};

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
