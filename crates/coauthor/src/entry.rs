//! The `wordcraft/1` live format: what one change says, as strict JSON.
//!
//! Every type here refuses unknown fields and uses lists rather than maps, so a repeated key is
//! refused too (plan ruling P18). Block content uses the document model's own serde.

use protocol::live::MAX_PAYLOAD_BYTES;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use wordcraft_doc::numbering::{AbstractNum, Num};
use wordcraft_doc::{
    Block, BuildingBlock, CharProps, CoreProps, CustomProp, NoteSeparators, ParaProps, PartKind, Revision, SectionProps, Settings, Source, Style,
    TextBody,
};

use crate::{BlockId, CoauthorError, Container};

/// The format name of WordCraft's live entries.
pub const WORDCRAFT_LIVE_FORMAT: &str = "wordcraft/1";
/// The `v` every payload carries.
pub const ENTRY_VERSION: u32 = 1;

/// One change, as every editor applies it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub enum Entry {
    /// The sender starts editing these blocks.
    Hold { blocks: Vec<BlockId> },
    /// The sender stops editing these blocks.
    Release { blocks: Vec<BlockId> },
    /// The sender is still editing what they hold.
    Keep,
    /// Everything one command changed (D490), with its author (D483). Document-level parts,
    /// comment fields and picture references ride in it too, so there is no other content entry
    /// (F10).
    Blocks(Box<BlocksEntry>),
}

/// Everything one command changed.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BlocksEntry {
    /// The display name of the person who made the change (D483).
    pub author: String,
    /// The blocks the sender holds once the entry applies: those it replaced or made.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub holds: Vec<BlockId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub containers: Vec<ContainerOps>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts_created: Vec<NewPart>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts_removed: Vec<u32>,
    /// Parts whose kind or text box settings changed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts_changed: Vec<ChangedPart>,
    /// Added or changed comments.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub comments: Vec<(u32, wordcraft_doc::Comment)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub comments_removed: Vec<u32>,
    /// The tracked-change records the sent blocks name: a block's revision number `n` means
    /// the record `rev_table[n]` (P9).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rev_table: Vec<BlockId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub revisions_added: Vec<(BlockId, Revision)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub revisions_removed: Vec<BlockId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub styles: Vec<StyleOp>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub numbering: Vec<NumberingOp>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub doc_parts: Vec<DocPart>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub media: Vec<MediaRef>,
}

/// The changes to one list of blocks. Existing blocks are found by identity wherever they are
/// now; the container matters only for an insert at its start.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContainerOps {
    pub container: Container,
    /// For an insert at the start of a part or cell: the block that was first there. Another
    /// person's entry may have renumbered the part or moved the cell's row since; the insert
    /// goes where this block now is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first: Option<BlockId>,
    pub ops: Vec<Op>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase", deny_unknown_fields)]
pub enum Op {
    /// New content for a block made from its version `base_version` (D489).
    Replace {
        id: BlockId,
        base_version: u64,
        block: Box<WireBlock>,
    },
    /// New blocks after `after` (`None`: at the start of the container).
    Insert {
        after: Option<BlockId>,
        blocks: Vec<(BlockId, WireBlock)>,
    },
    Remove {
        id: BlockId,
        base_version: u64,
    },
}

/// A block as sent, with the identities and versions of every block nested in it, in document
/// order (P10). A new nested block is at version 0.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WireBlock {
    pub block: Block,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nested: Vec<(BlockId, u64)>,
}

/// A header, footer, note, comment or text box part made by the command, with its blocks.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NewPart {
    pub id: u32,
    pub kind: PartKind,
    #[serde(default)]
    pub body: TextBody,
    pub blocks: Vec<(BlockId, WireBlock)>,
}

/// A part's new kind and text box settings; its blocks change through [`ContainerOps`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChangedPart {
    pub id: u32,
    pub kind: PartKind,
    #[serde(default)]
    pub body: TextBody,
}

/// A picture, named by the SHA-256 of its bytes (64 lowercase hex digits).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MediaRef {
    pub sha256: String,
    pub mime: String,
    pub size: u64,
}

impl MediaRef {
    /// The key the picture has in [`wordcraft_doc::Document::media`] (P11).
    pub fn key(&self) -> String {
        crate::media::media_key(&self.sha256, &self.mime)
    }

    /// Whether the hash is 64 lowercase hex digits.
    pub fn is_well_formed(&self) -> bool {
        self.sha256.len() == 64 && self.sha256.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }
}

/// A document-level part that travels whole.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase", deny_unknown_fields)]
pub enum DocPart {
    Settings(Box<Settings>),
    LastSection(SectionProps),
    Core(CoreProps),
    Sources(Vec<Source>),
    CustomProps(Vec<CustomProp>),
    FootnoteSeparators(NoteSeparators),
    EndnoteSeparators(NoteSeparators),
    Glossary(Vec<BuildingBlock>),
    /// The style sheet's own fields: document defaults, whether a paragraph default is written,
    /// and the file's latent styles.
    StyleDefaults {
        chr: Box<CharProps>,
        para: Box<ParaProps>,
        default_para_present: bool,
        latent_styles: Option<String>,
    },
}

/// One style set or removed by id (P7).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub enum StyleOp {
    Set(Box<Style>),
    Remove(String),
}

/// One list definition set or removed by id (P7).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub enum NumberingOp {
    /// A new list; renumbered when its id is taken by then (D480).
    AddNum(Num),
    /// A new abstract list; renumbered when its id is taken by then (D480).
    AddAbstract(AbstractNum),
    SetNum(Num),
    RemoveNum(u32),
    SetAbstract(AbstractNum),
    RemoveAbstract(u32),
}

#[derive(Serialize)]
#[serde(deny_unknown_fields)]
struct WireOut<'a> {
    v: u32,
    entry: &'a Entry,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireIn {
    v: u32,
    entry: Entry,
}

#[derive(Deserialize)]
struct Version {
    v: u32,
}

/// The payload of `entry`; refused when it would pass [`MAX_PAYLOAD_BYTES`].
pub fn encode(entry: &Entry) -> Result<String, CoauthorError> {
    let payload = serde_json::to_string(&WireOut { v: ENTRY_VERSION, entry }).map_err(malformed)?;
    check_size(&payload)?;
    Ok(payload)
}

/// Reads a payload: strict, and only this version.
pub fn decode(payload: &str) -> Result<Entry, CoauthorError> {
    check_size(payload)?;
    // The version first: a newer format may well have fields this one refuses.
    let Version { v } = serde_json::from_str(payload).map_err(malformed)?;
    if v != ENTRY_VERSION {
        return Err(CoauthorError::UnsupportedVersion(v));
    }
    let WireIn { v, entry } = serde_json::from_str(payload).map_err(malformed)?;
    if v != ENTRY_VERSION {
        return Err(CoauthorError::UnsupportedVersion(v));
    }
    Ok(entry)
}

fn check_size(payload: &str) -> Result<(), CoauthorError> {
    if payload.len() > MAX_PAYLOAD_BYTES {
        return Err(CoauthorError::OversizedPayload { bytes: payload.len(), max: MAX_PAYLOAD_BYTES });
    }
    Ok(())
}

fn malformed(e: serde_json::Error) -> CoauthorError {
    CoauthorError::Malformed(e.to_string())
}

/// Rewrites the tracked-change numbers in `block` (`ins` and `del` of characters, `rev` of
/// formatting and cell merge changes) with `map`; `None` when one has no new number.
pub(crate) fn map_revisions(block: &Block, map: &mut dyn FnMut(u32) -> Option<u32>) -> Option<Block> {
    let mut value = serde_json::to_value(block).ok()?;
    map_value(&mut value, map)?;
    serde_json::from_value(value).ok()
}

fn map_value(value: &mut Value, map: &mut dyn FnMut(u32) -> Option<u32>) -> Option<()> {
    match value {
        Value::Object(fields) => {
            for (key, v) in fields.iter_mut() {
                match (key.as_str(), v.as_u64()) {
                    ("ins" | "del" | "rev", Some(n)) => *v = Value::from(map(u32::try_from(n).ok()?)?),
                    _ => map_value(v, map)?,
                }
            }
        }
        Value::Array(items) => {
            for v in items {
                map_value(v, map)?;
            }
        }
        _ => {}
    }
    Some(())
}
