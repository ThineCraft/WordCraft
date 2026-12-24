//! The fingerprint editors of one room compare (D481): a SHA-256 of everything a checkpoint is
//! written from, with each picture as the SHA-256 of its bytes rather than the bytes.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};

use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use wordcraft_doc::Document;

/// The hashes of the pictures hashed so far, by key, so that each is read once.
#[derive(Debug, Default)]
pub struct MediaHashes(Mutex<BTreeMap<String, Hashed>>);

/// The bytes a hash was made from, and the hash.
type Hashed = (Arc<Vec<u8>>, [u8; 32]);

impl MediaHashes {
    /// The hash of the picture `key`: the one its `sha256-` key records, whether or not its
    /// bytes are here yet, or else the hash of its bytes.
    fn hex(&self, key: &str, media: &BTreeMap<String, Arc<Vec<u8>>>) -> Option<String> {
        if let Some(recorded) = recorded_hash(key) {
            return Some(recorded.to_owned());
        }
        let bytes = media.get(key)?;
        let mut cache = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let hash = match cache.get(key) {
            Some((of, hash)) if Arc::ptr_eq(of, bytes) => *hash,
            _ => {
                let hash: [u8; 32] = Sha256::digest(bytes.as_slice()).into();
                cache.insert(key.to_owned(), (bytes.clone(), hash));
                hash
            }
        };
        Some(hash.iter().map(|b| format!("{b:02x}")).collect())
    }
}

/// The hash a picture added in a live room has in its key (P11).
pub(crate) fn recorded_hash(key: &str) -> Option<&str> {
    let hash = key.strip_prefix("sha256-")?;
    (hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))).then_some(hash)
}

/// Every picture key `value` names.
fn media_keys(value: &Value, keys: &mut BTreeSet<String>) {
    match value {
        Value::Object(fields) => {
            for (name, field) in fields {
                match field {
                    Value::String(key) if name == "media" && !key.is_empty() => {
                        keys.insert(key.clone());
                    }
                    other => media_keys(other, keys),
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                media_keys(item, keys);
            }
        }
        _ => {}
    }
}

/// The parts of a document a checkpoint is written from, as JSON, in a fixed order. The values
/// a save writes from the log (modified, last-modified-by, revision) are left out.
fn content(doc: &Document) -> Vec<Value> {
    fn json<T: Serialize + ?Sized>(value: &T) -> Value {
        serde_json::to_value(value).unwrap_or_else(|error| {
            log::warn!(target: "wordcraft_coauthor", "part of the document cannot be fingerprinted: {error}");
            Value::Null
        })
    }
    let mut core = doc.core.clone();
    core.modified.clear();
    core.last_modified_by.clear();
    core.revision = 0;
    vec![
        json(&doc.body),
        json(&doc.last_section),
        json(&doc.parts),
        json(doc.styles.as_ref()),
        json(doc.numbering.as_ref()),
        json(&doc.comments),
        json(&doc.revisions),
        json(&doc.settings),
        json(&core),
        json(&doc.sources),
        json(&doc.custom_props),
        json(&doc.footnote_separators),
        json(&doc.endnote_separators),
        json(&doc.glossary),
    ]
}

/// The keys of the pictures the content of `doc` shows.
pub(crate) fn shown_media(doc: &Document) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    for part in content(doc) {
        media_keys(&part, &mut keys);
    }
    keys
}

/// The SHA-256 of the content of `doc`. Pictures nothing shows do not count, and neither does
/// whether the bytes of a picture added live have arrived.
pub fn fingerprint(doc: &Document, media: &MediaHashes) -> [u8; 32] {
    let mut digest = Sha256::new();
    let mut add = |bytes: &[u8]| {
        digest.update((bytes.len() as u64).to_be_bytes());
        digest.update(bytes);
    };
    let mut keys = BTreeSet::new();
    for part in content(doc) {
        media_keys(&part, &mut keys);
        add(part.to_string().as_bytes());
    }
    for key in keys {
        add(key.as_bytes());
        add(media.hex(&key, &doc.media).unwrap_or_default().as_bytes());
    }
    digest.finalize().into()
}
