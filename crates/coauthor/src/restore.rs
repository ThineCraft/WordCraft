//! What a checkpoint's file does not keep of the document it was written from, so that someone
//! who loads it holds exactly what everyone else holds (F5).
//!
//! A reload numbers parts in the order it meets them, drops tracked-change records nothing
//! names, merges records that look alike, gives comments durable ids and adds note separators.
//! The writer of a checkpoint reads its own file back and records, in the session data, each
//! part of the document that came back different. A block that came back as it was is named,
//! not carried, so it keeps the markup the reader kept for it.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use wordcraft_doc::{
    Block, Blocks, BuildingBlock, Comment, CoreProps, CustomProp, Document, NoteSeparators, Numbering, Part, PartKind, Revision, SectionProps,
    Settings, Source, StyleSheet, TextBody,
};

use crate::CoauthorError;
use crate::fingerprint::shown_media;

/// Far more blocks than a document that fits the live limits can hold.
const MAX_RESTORED_BLOCKS: usize = 1 << 22;

/// The differences; a field that is absent came back as it was.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Restore {
    #[serde(skip_serializing_if = "Option::is_none")]
    body: Option<Vec<Piece>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parts: Option<Vec<RestoredPart>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_section: Option<SectionProps>,
    #[serde(skip_serializing_if = "Option::is_none")]
    styles: Option<StyleSheet>,
    #[serde(skip_serializing_if = "Option::is_none")]
    numbering: Option<Numbering>,
    #[serde(skip_serializing_if = "Option::is_none")]
    comments: Option<Vec<(u32, Comment)>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    revisions: Option<Vec<Revision>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    settings: Option<Settings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    core: Option<CoreProps>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sources: Option<Vec<Source>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    custom_props: Option<Vec<CustomProp>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    footnote_separators: Option<NoteSeparators>,
    #[serde(skip_serializing_if = "Option::is_none")]
    endnote_separators: Option<NoteSeparators>,
    #[serde(skip_serializing_if = "Option::is_none")]
    glossary: Option<Vec<BuildingBlock>>,
    /// Kept package parts the file gives back that the document does not have.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    passthrough_removed: Vec<String>,
    /// Kept package parts the file does not give back as they were, as hex.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    passthrough: Vec<(String, String)>,
    /// Pictures the file names otherwise: the document's key, and the SHA-256 of the bytes.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    media: Vec<(String, String)>,
}

/// Part of a list of blocks.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
enum Piece {
    /// Blocks as the file gave them: the first, counting through the body and then the parts
    /// by id, and how many.
    Read(u32, u32),
    /// A block the file did not give back as it was.
    Own(Box<Block>),
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RestoredPart {
    id: u32,
    kind: PartKind,
    #[serde(default)]
    body: TextBody,
    blocks: Vec<Piece>,
}

/// Every top-level block of the body and then of the parts, in order.
fn pool(doc: &Document) -> impl Iterator<Item = &Arc<Block>> {
    doc.body.iter().chain(doc.parts.values().flat_map(|p| &p.blocks))
}

/// Whether two values are written alike.
fn alike<T: Serialize + ?Sized>(a: &T, b: &T) -> Result<bool, CoauthorError> {
    Ok(json(a)? == json(b)?)
}

fn json<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, CoauthorError> {
    serde_json::to_vec(value).map_err(|e| CoauthorError::Malformed(e.to_string()))
}

fn differing<T: Serialize + Clone>(own: &T, read: &T) -> Result<Option<T>, CoauthorError> {
    Ok((!alike(own, read)?).then(|| own.clone()))
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        // Writing to a `String` cannot fail.
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn unhex(text: &str) -> Result<Vec<u8>, CoauthorError> {
    let digit = |b: u8| (b as char).to_digit(16).and_then(|d| u8::try_from(d).ok());
    let pairs = text.as_bytes().chunks(2);
    pairs
        .map(|pair| match pair {
            [hi, lo] => digit(*hi).zip(digit(*lo)).map(|(hi, lo)| hi << 4 | lo),
            _ => None,
        })
        .collect::<Option<Vec<u8>>>()
        .ok_or_else(|| CoauthorError::Malformed("session data holds a kept part that is not hex".into()))
}

fn hash(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

impl Restore {
    /// What reading `file`, written from `own`, does not give back.
    pub(crate) fn between(own: &Document, file: &[u8]) -> Result<Restore, CoauthorError> {
        let read = wordcraft_docx::read(file).map_err(|e| CoauthorError::Docx(e.to_string()))?;
        let mut found: HashMap<Vec<u8>, u32> = HashMap::new();
        for (i, block) in (0u32..).zip(pool(&read)) {
            found.entry(json(block.as_ref())?).or_insert(i);
        }
        let read_blocks: Vec<&Arc<Block>> = pool(&read).collect();
        let pieces = |blocks: &Blocks, at: usize| -> Result<Vec<Piece>, CoauthorError> {
            let mut out: Vec<Piece> = Vec::new();
            for (i, block) in blocks.iter().enumerate() {
                let written = json(block.as_ref())?;
                // The block in the same place first: most are, and runs stay long.
                let here = read_blocks.get(at + i).map(|b| json(b.as_ref())).transpose()?;
                let from = if here.as_ref() == Some(&written) { u32::try_from(at + i).ok() } else { found.get(&written).copied() };
                match (from, out.last_mut()) {
                    (Some(from), Some(Piece::Read(first, count))) if *first + *count == from => *count += 1,
                    (Some(from), _) => out.push(Piece::Read(from, 1)),
                    (None, _) => out.push(Piece::Own(Box::new(block.as_ref().clone()))),
                }
            }
            Ok(out)
        };

        let same_parts = own.parts.len() == read.parts.len() && alike(&own.parts, &read.parts)?;
        let parts = if same_parts {
            None
        } else {
            let mut at = own.body.len();
            let mut parts = Vec::new();
            for (id, part) in &own.parts {
                parts.push(RestoredPart { id: *id, kind: part.kind, body: part.body, blocks: pieces(&part.blocks, at)? });
                at += part.blocks.len();
            }
            Some(parts)
        };
        let comments = (!alike(&own.comments, &read.comments)?).then(|| own.comments.iter().map(|(id, c)| (*id, c.clone())).collect());
        let mut media = Vec::new();
        for key in shown_media(own) {
            if let Some(bytes) = own.media.get(&key)
                && read.media.get(&key) != Some(bytes)
            {
                media.push((key, hash(bytes)));
            }
        }
        let passthrough_removed = read.passthrough.keys().filter(|key| !own.passthrough.contains_key(*key)).cloned().collect();
        let passthrough = own
            .passthrough
            .iter()
            .filter(|(key, bytes)| read.passthrough.get(*key) != Some(*bytes))
            .map(|(key, bytes)| (key.clone(), hex(bytes)))
            .collect();
        Ok(Restore {
            passthrough_removed,
            passthrough,
            body: (!alike(&own.body, &read.body)?).then(|| pieces(&own.body, 0)).transpose()?,
            parts,
            last_section: differing(&own.last_section, &read.last_section)?,
            styles: differing(own.styles.as_ref(), read.styles.as_ref())?,
            numbering: differing(own.numbering.as_ref(), read.numbering.as_ref())?,
            comments,
            revisions: differing(&own.revisions, &read.revisions)?,
            settings: differing(&own.settings, &read.settings)?,
            core: differing(&own.core, &read.core)?,
            sources: differing(&own.sources, &read.sources)?,
            custom_props: differing(&own.custom_props, &read.custom_props)?,
            footnote_separators: differing(&own.footnote_separators, &read.footnote_separators)?,
            endnote_separators: differing(&own.endnote_separators, &read.endnote_separators)?,
            glossary: differing(&own.glossary, &read.glossary)?,
            media,
        })
    }

    /// Turns `doc`, as read from the file, back into the document the file was written from.
    pub(crate) fn apply(self, doc: &mut Document) -> Result<(), CoauthorError> {
        let read: Vec<Arc<Block>> = pool(doc).cloned().collect();
        let mut room = MAX_RESTORED_BLOCKS;
        let mut blocks = |pieces: Vec<Piece>| -> Result<Blocks, CoauthorError> {
            let mut out = Blocks::new();
            for piece in pieces {
                let from_file = match piece {
                    Piece::Read(first, count) => {
                        let (first, count) = (first as usize, count as usize);
                        let range = first.checked_add(count).and_then(|end| read.get(first..end));
                        range.ok_or_else(|| CoauthorError::Malformed("session data names a block the file does not have".into()))?.to_vec()
                    }
                    Piece::Own(block) => vec![Arc::new(*block)],
                };
                room = room.checked_sub(from_file.len()).ok_or_else(|| CoauthorError::Malformed("too many blocks".into()))?;
                out.extend(from_file);
            }
            Ok(out)
        };
        if let Some(pieces) = self.body {
            doc.body = blocks(pieces)?;
        }
        if let Some(parts) = self.parts {
            let mut restored = BTreeMap::new();
            for part in parts {
                let value = Part { kind: part.kind, body: part.body, blocks: blocks(part.blocks)? };
                if restored.insert(part.id, value).is_some() {
                    return Err(CoauthorError::Malformed("session data lists a part twice".into()));
                }
            }
            doc.parts = restored;
        }
        if let Some(v) = self.last_section {
            doc.last_section = v;
        }
        if let Some(v) = self.styles {
            doc.styles = Arc::new(v);
        }
        if let Some(v) = self.numbering {
            doc.numbering = Arc::new(v);
        }
        if let Some(v) = self.comments {
            doc.comments = v.into_iter().collect();
        }
        if let Some(v) = self.revisions {
            doc.revisions = v;
        }
        if let Some(v) = self.settings {
            doc.settings = v;
        }
        if let Some(v) = self.core {
            doc.core = v;
        }
        if let Some(v) = self.sources {
            doc.sources = v;
        }
        if let Some(v) = self.custom_props {
            doc.custom_props = v;
        }
        if let Some(v) = self.footnote_separators {
            doc.footnote_separators = v;
        }
        if let Some(v) = self.endnote_separators {
            doc.endnote_separators = v;
        }
        if let Some(v) = self.glossary {
            doc.glossary = v;
        }
        for key in &self.passthrough_removed {
            doc.passthrough.remove(key);
        }
        for (key, text) in self.passthrough {
            doc.passthrough.insert(key, Arc::new(unhex(&text)?));
        }
        for (key, sha256) in self.media {
            let bytes = doc.media.values().find(|bytes| hash(bytes) == sha256).cloned();
            let bytes = bytes.ok_or_else(|| CoauthorError::MissingMedia(key.clone()))?;
            doc.media.insert(key, bytes);
        }
        Ok(())
    }
}
