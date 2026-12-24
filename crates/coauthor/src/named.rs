//! What a document names by number: comments, lists, notes and other parts.
//!
//! An entry may not leave a name with nothing behind it, whichever order the log puts it in. If
//! it removes something that is still named once it applies, or it names something someone
//! removed first, it has no effect, alike on every editor, and its author is told (D484, "Must
//! not happen"). The removal is the one refused when the other entry came first, so nobody's
//! typed text is lost to an undo; text refused because what it names is gone is told back to
//! its author.

use std::collections::BTreeSet;

use wordcraft_doc::edit::block_refs;
use wordcraft_doc::{Block, Document, SectionProps};

use crate::entry::{BlocksEntry, DocPart, NumberingOp, Op, StyleOp};

/// Things named, or things there, by number.
#[derive(Default)]
struct Names {
    comments: BTreeSet<u32>,
    nums: BTreeSet<u32>,
    abstracts: BTreeSet<u32>,
    parts: BTreeSet<u32>,
}

impl Names {
    /// What `doc` holds.
    fn there(doc: &Document) -> Names {
        Names {
            comments: doc.comments.keys().copied().collect(),
            nums: doc.numbering.nums.iter().map(|n| n.id).collect(),
            abstracts: doc.numbering.abstracts.iter().map(|a| a.id).collect(),
            parts: doc.parts.keys().copied().collect(),
        }
    }

    /// Everything `doc` names: in its blocks, its comments, its styles, its lists and its last
    /// section.
    fn named(doc: &Document) -> Names {
        let mut names = Names::default();
        for block in doc.body.iter().chain(doc.parts.values().flat_map(|p| &p.blocks)) {
            names.block(block);
        }
        for comment in doc.comments.values() {
            names.comment(comment);
        }
        for style in doc.styles.styles.iter() {
            names.nums.extend(style.para.numbering.as_ref().map(|n| n.num));
        }
        names.abstracts.extend(doc.numbering.nums.iter().map(|n| n.abstract_id));
        names.section(&doc.last_section);
        names.no_list();
        names
    }

    /// What `entry` names in what it writes.
    fn written(entry: &BlocksEntry) -> Names {
        let mut names = Names::default();
        for op in entry.containers.iter().flat_map(|c| &c.ops) {
            match op {
                Op::Replace { block, .. } => names.block(&block.block),
                Op::Insert { blocks, .. } => blocks.iter().for_each(|(_, wire)| names.block(&wire.block)),
                Op::Remove { .. } => {}
            }
        }
        for part in &entry.parts_created {
            part.blocks.iter().for_each(|(_, wire)| names.block(&wire.block));
        }
        for (_, comment) in &entry.comments {
            names.comment(comment);
        }
        for style in &entry.styles {
            if let StyleOp::Set(style) = style {
                names.nums.extend(style.para.numbering.as_ref().map(|n| n.num));
            }
        }
        for op in &entry.numbering {
            if let NumberingOp::AddNum(num) | NumberingOp::SetNum(num) = op {
                names.abstracts.insert(num.abstract_id);
            }
        }
        for part in &entry.doc_parts {
            if let DocPart::LastSection(section) = part {
                names.section(section);
            }
        }
        names.no_list();
        names
    }

    fn block(&mut self, block: &Block) {
        let refs = block_refs(block);
        self.comments.extend(refs.comments);
        self.nums.extend(refs.nums);
        self.parts.extend(refs.notes);
        self.parts.extend(refs.parts);
    }

    fn comment(&mut self, comment: &wordcraft_doc::Comment) {
        self.parts.insert(comment.part);
        self.comments.extend(comment.parent);
    }

    fn section(&mut self, section: &SectionProps) {
        let sets = [&section.headers, &section.footers];
        self.parts.extend(sets.into_iter().flat_map(|set| [set.default, set.first, set.even]).flatten());
    }

    /// List 0 is "no list".
    fn no_list(&mut self) {
        self.nums.remove(&0);
    }

    fn is_empty(&self) -> bool {
        self.comments.is_empty() && self.nums.is_empty() && self.abstracts.is_empty() && self.parts.is_empty()
    }

    fn without(&self, other: &Names) -> Names {
        Names {
            comments: self.comments.difference(&other.comments).copied().collect(),
            nums: self.nums.difference(&other.nums).copied().collect(),
            abstracts: self.abstracts.difference(&other.abstracts).copied().collect(),
            parts: self.parts.difference(&other.parts).copied().collect(),
        }
    }

    fn within(&self, other: &Names) -> Names {
        Names {
            comments: self.comments.intersection(&other.comments).copied().collect(),
            nums: self.nums.intersection(&other.nums).copied().collect(),
            abstracts: self.abstracts.intersection(&other.abstracts).copied().collect(),
            parts: self.parts.intersection(&other.parts).copied().collect(),
        }
    }

    /// The first name, as words.
    fn first(&self) -> Option<String> {
        let lists = [("comment", &self.comments), ("list", &self.nums), ("list definition", &self.abstracts), ("part", &self.parts)];
        lists.into_iter().find_map(|(what, ids)| ids.first().map(|id| format!("{what} {id}")))
    }
}

/// What applying `entry`, which turned `before` into `after`, leaves named with nothing behind
/// it that was not so before; `None` when nothing is. Something the entry removes may not still
/// be named, and what it writes may not name something that is not there, unless the document
/// already named it so (a file can come that way, and editing near it must still work).
///
/// The whole document is read only when the entry removes something or names something missing.
pub(crate) fn left_unnamed(before: &Document, after: &Document, entry: &BlocksEntry) -> Option<String> {
    let (was, now) = (Names::there(before), Names::there(after));
    let removed = was.without(&now);
    let fresh = Names::written(entry).without(&now);
    if removed.is_empty() && fresh.is_empty() {
        return None;
    }
    if let Some(what) = Names::named(after).within(&removed).first() {
        return Some(format!("{what} is removed but still named"));
    }
    let already = Names::named(before).without(&was);
    fresh.without(&already).first().map(|what| format!("{what} is named but gone"))
}
