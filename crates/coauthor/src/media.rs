//! Pictures in a live room (D481): named by the SHA-256 of their bytes, carried beside the log,
//! and kept here, outside the editor's snapshots, so a rewind never drops one (P11).

use std::collections::BTreeMap;
use std::sync::Arc;

use sha2::{Digest, Sha256};
use wordcraft_doc::Document;

use crate::MediaSource;
use crate::entry::MediaRef;

/// The largest picture the room keeps.
pub const MAX_MEDIA_BYTES: u64 = 32 << 20;

/// The key of a picture added in a live room: `sha256-<64 hex>.<ext>`, the extension from its
/// type, as other keys have one (P11).
pub fn media_key(sha256_hex: &str, mime: &str) -> String {
    format!("sha256-{sha256_hex}.{}", extension(mime))
}

/// The hash a picture added in a live room has in its key, with or without an extension.
pub(crate) fn recorded_hash(key: &str) -> Option<&str> {
    let rest = key.strip_prefix("sha256-")?;
    let (hash, extension) = rest.split_once('.').map_or((rest, None), |(hash, extension)| (hash, Some(extension)));
    let hex = hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    let plain = extension.is_none_or(|e| !e.is_empty() && e.len() <= 4 && e.bytes().all(|b| b.is_ascii_alphanumeric()));
    (hex && plain).then_some(hash)
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// The picture types the room keeps, with their extensions.
const TYPES: [(&str, &str); 9] = [
    ("image/png", "png"),
    ("image/jpeg", "jpg"),
    ("image/gif", "gif"),
    ("image/bmp", "bmp"),
    ("image/tiff", "tif"),
    ("image/webp", "webp"),
    ("image/x-emf", "emf"),
    ("image/x-wmf", "wmf"),
    ("image/svg+xml", "svg"),
];

fn extension(mime: &str) -> &'static str {
    TYPES.iter().find(|(known, _)| *known == mime).map_or("bin", |(_, extension)| extension)
}

/// The type a key's extension names, for a picture whose bytes are not here.
pub(crate) fn mime_of_key(key: &str) -> &'static str {
    let extension = key.rsplit_once('.').map_or("", |(_, extension)| extension);
    TYPES.iter().find(|(_, known)| *known == extension).map_or("application/octet-stream", |(mime, _)| mime)
}

/// The picture type its first bytes show.
pub(crate) fn sniff(bytes: &[u8]) -> &'static str {
    const KINDS: [(&[u8], &str); 9] = [
        (b"\x89PNG\r\n\x1a\n", "image/png"),
        (b"\xff\xd8\xff", "image/jpeg"),
        (b"GIF8", "image/gif"),
        (b"BM", "image/bmp"),
        (b"II*\0", "image/tiff"),
        (b"MM\0*", "image/tiff"),
        (b"\x01\0\0\0", "image/x-emf"),
        (b"\xd7\xcd\xc6\x9a", "image/x-wmf"),
        (b"\x01\0\x09\0", "image/x-wmf"),
    ];
    if let Some((_, mime)) = KINDS.iter().find(|(magic, _)| bytes.starts_with(magic)) {
        return mime;
    }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        return "image/webp";
    }
    let head = bytes.get(..bytes.len().min(512)).unwrap_or_default();
    if head.trim_ascii_start().starts_with(b"<") && head.windows(4).any(|w| w == b"<svg") {
        return "image/svg+xml";
    }
    "application/octet-stream"
}

/// The bytes of the pictures added, uploaded or fetched in this session, by SHA-256.
#[derive(Default)]
pub struct MediaStore(BTreeMap<String, Arc<Vec<u8>>>);

impl std::fmt::Debug for MediaStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MediaStore").field("pictures", &self.0.len()).finish()
    }
}

impl MediaStore {
    /// Keeps `bytes`; returns their SHA-256 in hex.
    pub fn add(&mut self, bytes: Arc<Vec<u8>>) -> String {
        let sha256 = sha256_hex(&bytes);
        self.0.entry(sha256.clone()).or_insert(bytes);
        sha256
    }

    pub fn get(&self, sha256: &str) -> Option<Arc<Vec<u8>>> {
        self.0.get(sha256).cloned()
    }

    /// Gives `doc` the pictures of `missing` that are here, which then stop being missing.
    pub fn fill(&self, doc: &mut Document, missing: &mut BTreeMap<String, MediaRef>) {
        missing.retain(|key, media| {
            let Some(bytes) = self.0.get(&media.sha256) else { return true };
            doc.media.insert(key.clone(), bytes.clone());
            false
        });
    }
}

impl MediaSource for MediaStore {
    fn bytes(&self, key: &str) -> Option<Arc<Vec<u8>>> {
        self.get(recorded_hash(key)?)
    }
}
