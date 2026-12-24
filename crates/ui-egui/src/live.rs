//! Editing together in a live room: the link the app runs document commands through while a
//! room is open, and what it shows of the others.
//!
//! The link is the host's (the browser's live seat). The app knows it only through
//! [`LiveLink`], in document and engine types, so this crate builds without the live-room
//! crates. While [`crate::WordApp::live`] is set, every command that changes the document goes
//! through [`LiveLink::submit`] instead of the session; Undo and Redo go to the person's own
//! history ([`LiveLink::undo`], [`LiveLink::redo`]); caret moves and other commands that change
//! nothing stay in the session.

use std::time::Duration;

use craft::theme::variant::Tone;
use craft::ui::contract::{Politeness, Show as _};
use craft::ui::notices::{Notice, NoticeAction, NoticeLayout};
use craft::ui::runtime::env::Label;
use serde_json::Value;
use wordcraft_doc::{Path, Pos, StoryRef};
use wordcraft_engine::Session;

/// The live room as the app sees it. Every call is quick and never waits for the network.
pub trait LiveLink {
    /// Whether the person may change the document: the page and the room both allow it.
    fn may_edit(&self) -> bool;
    /// Whether the connection is not live (dropped, reconnecting, catching up).
    fn offline(&self) -> bool;
    /// Runs a command that changes the document on `session` and shares it; its own result, or
    /// why it was refused (the session is then as it was).
    fn submit(&self, session: &mut Session, id: &str, params: &Value) -> Result<Value, String>;
    /// The person's own Undo.
    fn undo(&self, session: &mut Session) -> Result<(), String>;
    /// The person's own Redo.
    fn redo(&self, session: &mut Session) -> Result<(), String>;
    /// Once per frame: brings what the room changed into `session` and shares what changed in
    /// it by other routes (drag and drop). Returns when to run again at the latest, so typing
    /// waiting to be sent and holds to keep go out without input.
    fn after_frame(&self, session: &mut Session) -> Option<Duration>;
    /// Where the other people are and what they hold.
    fn others(&self) -> Vec<OtherPlace>;
    /// Notices to show, oldest first, each once.
    fn take_notices(&self) -> Vec<ShownNotice>;
    /// The person's own actions Undo would take back, newest first.
    fn undo_labels(&self) -> Vec<String>;
    /// The person's own actions Redo would bring back, newest first.
    fn redo_labels(&self) -> Vec<String>;
}

/// Another person in the room.
#[derive(Clone, PartialEq)]
pub struct OtherPlace {
    pub participant: u32,
    /// Empty when the page has not named them.
    pub name: String,
    pub initials: String,
    pub colour: egui::Color32,
    pub caret: Option<Pos>,
    pub anchor: Option<Pos>,
    /// The paragraphs and tables they are editing, by where each starts.
    pub holds: Vec<(StoryRef, Path)>,
}

/// Debug says nothing of who the person is or where.
impl std::fmt::Debug for OtherPlace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OtherPlace")
    }
}

/// Why a copy of the room could not be kept here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckpointProblem {
    TooLarge,
    MissingPicture,
    Other,
}

/// Something to tell the person about the room. Data only: the words are [`notice_text`]'s.
#[derive(Clone, PartialEq, Eq)]
pub enum ShownNotice {
    /// The paragraph is someone else's: the change was refused and nothing changed. `name` is
    /// empty when the page has not named them.
    HeldBy {
        name: String,
    },
    /// Someone else started editing a free paragraph first; `text` is the person's own text.
    LostRace {
        name: String,
        text: String,
    },
    /// The person's text in a paragraph was not kept; `text` is what they had typed.
    NotKept {
        text: String,
    },
    /// The change is over the entry limit and was taken back.
    TooLarge,
    /// The change alters a table someone else is editing a cell of.
    TableHeld,
    /// The command can't be shared and was not run.
    Unshared {
        command: String,
    },
    /// Undo or Redo left this many blocks and document-level parts as they were.
    UndoLeft {
        blocks: usize,
        parts: usize,
    },
    /// Undo or Redo was refused; `reason` is English.
    UndoRefused {
        reason: String,
    },
    /// A list, comment or part the change used was removed first; no text was lost.
    RemovedFirst,
    /// As [`Self::RemovedFirst`], for a change that carried text, offered to copy.
    RemovedWithText {
        text: String,
    },
    /// The document given to this editor was not the one being edited together; it left.
    WrongBase,
    /// The server refused the change; `reason` is the room's code (`read_only`, `too_large`,
    /// `rate_limited`, …).
    ChangeRefused {
        reason: String,
    },
    /// New changes wait until the latest version is stored.
    Paused {
        entries: u64,
        bytes: u64,
    },
    Resumed,
    /// The person came back after their place ended; this many of their changes did nothing.
    Returned {
        not_applied: usize,
    },
    /// The person's right to edit changed.
    ReadOnly {
        read_only: bool,
    },
    CannotOpen,
    Incompatible,
    BuildRefused,
    EngineMismatch,
    /// A picture's bytes could not be fetched or kept.
    MediaFailed,
    /// A picture the person added could not be uploaded, so the change was taken back.
    MediaNotShared,
    /// A picture was over the room's limit, so it was not added.
    PictureTooLarge,
    /// A copy of the room could not be kept here.
    CheckpointFailed {
        reason: CheckpointProblem,
    },
    /// The document has a password: it is not edited together, only by this person.
    Encrypted,
}

/// Debug shows the length of text, never the text.
impl std::fmt::Debug for ShownNotice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HeldBy { name } => f.debug_struct("HeldBy").field("name_len", &name.len()).finish(),
            Self::LostRace { name, text } => f.debug_struct("LostRace").field("name_len", &name.len()).field("text_len", &text.len()).finish(),
            Self::NotKept { text } => f.debug_struct("NotKept").field("text_len", &text.len()).finish(),
            Self::Unshared { command } => f.debug_struct("Unshared").field("command", command).finish(),
            Self::UndoLeft { blocks, parts } => f.debug_struct("UndoLeft").field("blocks", blocks).field("parts", parts).finish(),
            Self::UndoRefused { reason } => f.debug_struct("UndoRefused").field("reason_len", &reason.len()).finish(),
            Self::ChangeRefused { reason } => f.debug_struct("ChangeRefused").field("reason", reason).finish(),
            Self::Paused { entries, bytes } => f.debug_struct("Paused").field("entries", entries).field("bytes", bytes).finish(),
            Self::Returned { not_applied } => f.debug_struct("Returned").field("not_applied", not_applied).finish(),
            Self::ReadOnly { read_only } => f.debug_struct("ReadOnly").field("read_only", read_only).finish(),
            Self::CheckpointFailed { reason } => f.debug_struct("CheckpointFailed").field("reason", reason).finish(),
            Self::TooLarge => f.write_str("TooLarge"),
            Self::TableHeld => f.write_str("TableHeld"),
            Self::RemovedFirst => f.write_str("RemovedFirst"),
            Self::RemovedWithText { text } => f.debug_struct("RemovedWithText").field("text_len", &text.len()).finish(),
            Self::WrongBase => f.write_str("WrongBase"),
            Self::Resumed => f.write_str("Resumed"),
            Self::CannotOpen => f.write_str("CannotOpen"),
            Self::Incompatible => f.write_str("Incompatible"),
            Self::BuildRefused => f.write_str("BuildRefused"),
            Self::EngineMismatch => f.write_str("EngineMismatch"),
            Self::MediaFailed => f.write_str("MediaFailed"),
            Self::MediaNotShared => f.write_str("MediaNotShared"),
            Self::PictureTooLarge => f.write_str("PictureTooLarge"),
            Self::Encrypted => f.write_str("Encrypted"),
        }
    }
}

/// Why a change, Undo or Redo in a live room wasn't made, as the status line tells it. Data only,
/// worded by [`refusal_text`]: no participant numbers or internal errors reach the person.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LiveRefusal {
    /// The room refused it; the notice shown with it says why.
    Refused,
    /// The live session was in use by another call.
    Busy,
    /// The editor is still catching up with the room.
    NotReady,
    /// This tab may only view the document.
    ViewOnly,
    /// The change is too large to share.
    TooLarge,
    NothingToUndo,
    NothingToRedo,
    /// Others changed or hold everything the action did.
    UndoLeft,
    /// The last change is still being placed.
    UndoWaiting,
    /// Anything else that went wrong in the live session.
    Failed,
    /// The command itself failed, as it would outside a room, worded by the engine.
    Command(String),
}

/// What a refusal says on the status line, in the interface language.
pub fn refusal_text(refusal: &LiveRefusal) -> String {
    match refusal {
        LiveRefusal::Refused => tl!("Your change wasn't made while editing together.").to_string(),
        LiveRefusal::Busy => tl!("The shared document is busy. Try again.").to_string(),
        LiveRefusal::NotReady => tl!("The shared document is still loading, so your change wasn't made.").to_string(),
        LiveRefusal::ViewOnly => tl!("You can only view this document.").to_string(),
        LiveRefusal::TooLarge => tl!("That change is too large to share, so it wasn't made. Try a smaller one.").to_string(),
        LiveRefusal::NothingToUndo => tl!("There is nothing of yours to undo.").to_string(),
        LiveRefusal::NothingToRedo => tl!("There is nothing of yours to redo.").to_string(),
        LiveRefusal::UndoLeft => tl!("Others have changed or are editing everything that action did.").to_string(),
        LiveRefusal::UndoWaiting => tl!("Your last change is still being placed. Try again in a moment.").to_string(),
        LiveRefusal::Failed => tl!("Your change couldn't be shared, so it wasn't made.").to_string(),
        LiveRefusal::Command(text) => text.clone(),
    }
}

/// What a notice says, in the interface language.
pub fn notice_text(notice: &ShownNotice) -> String {
    let named = |name: &str, with: &'static str, without: &'static str| {
        if name.is_empty() { tl!(without).to_string() } else { crate::i18n::fmt(tl!(with), &[("name", name)]) }
    };
    match notice {
        ShownNotice::HeldBy { name } => named(
            name,
            "{name} is editing that paragraph, so your change wasn't made.",
            "Someone else is editing that paragraph, so your change wasn't made.",
        ),
        ShownNotice::LostRace { name, .. } => named(
            name,
            "{name} started editing this paragraph first, so your text there wasn't kept.",
            "Someone else started editing this paragraph first, so your text there wasn't kept.",
        ),
        ShownNotice::NotKept { .. } => tl!("Your text in a paragraph wasn't kept, because you stopped editing it.").to_string(),
        ShownNotice::TooLarge => tl!("That change is too large to share, so it wasn't made. Try a smaller one.").to_string(),
        ShownNotice::TableHeld => tl!("Someone is editing a cell of that table, so its rows and columns can't be changed now.").to_string(),
        ShownNotice::Unshared { .. } => tl!("That command isn't available while editing together.").to_string(),
        ShownNotice::UndoLeft { blocks, parts } => crate::i18n::fmt(
            tl!("Undo left {blocks} paragraphs and {parts} other parts as they were, because someone else changed or is editing them."),
            &[("blocks", &blocks.to_string()), ("parts", &parts.to_string())],
        ),
        ShownNotice::UndoRefused { reason } => crate::i18n::fmt(tl!("Undo isn't possible: {reason}"), &[("reason", tl!(reason))]),
        ShownNotice::RemovedFirst => {
            tl!("Your change wasn't made, because someone removed a list, comment or part it used. No text was lost.").to_string()
        }
        ShownNotice::RemovedWithText { .. } => {
            tl!("Your change wasn't made, because someone removed a list, comment or part it used. You can copy your text.").to_string()
        }
        ShownNotice::WrongBase => tl!("This document wasn't loaded correctly, so you have left the shared session. What you see may be incomplete: don't save it over the document. Reload the page to try again.").to_string(),
        ShownNotice::ChangeRefused { reason } => match reason.as_str() {
            "read_only" => tl!("You can only view this document, so your change wasn't kept."),
            "too_large" => tl!("That change is too large to share, so it wasn't kept. Try a smaller one."),
            "rate_limited" => tl!("Changes came too fast, so one wasn't kept. Try it again."),
            _ => tl!("Your change couldn't be shared, so it wasn't kept."),
        }
        .to_string(),
        ShownNotice::Paused { .. } => tl!("Changes are paused until the latest version is saved.").to_string(),
        ShownNotice::Resumed => tl!("Changes can be made again.").to_string(),
        ShownNotice::Returned { not_applied: 0 } => tl!("Welcome back. The changes you made while away have been added.").to_string(),
        ShownNotice::Returned { not_applied } => crate::i18n::fmt(
            tl!("Welcome back. {count} of the changes you made while away couldn't be applied."),
            &[("count", &not_applied.to_string())],
        ),
        ShownNotice::ReadOnly { read_only: true } => tl!("You can now only view this document.").to_string(),
        ShownNotice::ReadOnly { read_only: false } => tl!("You can edit this document again.").to_string(),
        ShownNotice::CannotOpen => tl!("This document can't be opened together, because one of its changes can't be applied.").to_string(),
        ShownNotice::Incompatible => tl!("This editor is out of date. Reload to keep working together.").to_string(),
        ShownNotice::BuildRefused => tl!("Editing together isn't available in this version of WordCraft.").to_string(),
        ShownNotice::EngineMismatch => {
            tl!("This document is open in a different version of WordCraft. Try again when the others have reloaded or closed it.").to_string()
        }
        ShownNotice::MediaFailed => tl!("A picture couldn't be fetched, so it isn't shown.").to_string(),
        ShownNotice::MediaNotShared => tl!("A picture couldn't be shared, so your change with it was taken back.").to_string(),
        ShownNotice::PictureTooLarge => tl!("A picture over 32 MB can't be shared while editing together, so it wasn't added.").to_string(),
        ShownNotice::CheckpointFailed { reason } => match reason {
            CheckpointProblem::TooLarge => tl!("This document is too large for a copy of it to be kept here."),
            CheckpointProblem::MissingPicture => tl!("A copy of this document couldn't be kept here, because a picture hasn't arrived."),
            CheckpointProblem::Other => tl!("A copy of this document couldn't be kept here."),
        }
        .to_string(),
        ShownNotice::Encrypted => tl!("This document has a password, so it is edited one person at a time. Reload the page to edit it.").to_string(),
    }
}

/// How long "Name is editing this paragraph" stays beside the caret after a refused edit.
const HELD_TIP_SECONDS: f64 = 4.0;

/// What the app is showing of the room's notices beyond the status line.
#[derive(Default)]
pub(crate) struct LiveUi {
    /// The words beside the caret after a refused edit, and when they go (egui's time).
    held: Option<(String, f64)>,
    /// Text the person lost, waiting to be copied: what happened, and the text.
    lost: Option<(String, String)>,
    /// Notices of a room that has closed, to show on the next frame: no link is left to ask.
    waiting: Vec<ShownNotice>,
}

impl LiveUi {
    /// The words to show beside the caret.
    pub(crate) fn tip(&self) -> Option<&str> {
        self.held.as_ref().map(|(text, _)| text.as_str())
    }

    /// Offers `lost` to copy. Text still waiting from before stays, ahead of it: it is nowhere
    /// else, so none of it is dropped.
    fn offer(&mut self, message: String, lost: &str) {
        let text = match self.lost.take() {
            Some((_, mut earlier)) => {
                earlier.push('\n');
                earlier.push_str(lost);
                earlier
            }
            None => lost.to_string(),
        };
        self.lost = Some((message, text));
    }
}

/// The offer to copy text that was not kept, until it is taken or dismissed. It stays after the
/// room closes: the text is nowhere else.
pub(crate) fn show_offer(app: &mut crate::WordApp, ctx: &egui::Context) {
    let Some((message, _)) = &app.live_ui.lost else { return };
    let notice = Notice::new(Tone::Warn, Label::from(message.clone()))
        .layout(NoticeLayout::Card)
        .button_actions()
        .action(NoticeAction::new(tl!("Copy my text")))
        .dismiss()
        .announce(Politeness::Polite);
    let out = egui::Area::new(egui::Id::unique("wordcraft.live.offer"))
        .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -48.0))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| notice.show(ui))
        .inner;
    if out.dismissed {
        app.live_ui.lost = None;
    } else if out.action.is_some()
        && let Some((_, text)) = &app.live_ui.lost
    {
        let params = serde_json::json!({ "text": text });
        match app.run("ui.live.copyMyText", params) {
            Ok(_) => app.live_ui.lost = None,
            Err(error) => app.status_long(error),
        }
    }
}

/// Whether `id` goes through the link while a room is open: Undo and Redo, and every command
/// that changes the document. Commands that change nothing (caret moves, selection, views) run
/// on the session.
pub(crate) fn goes_to_room(session: &Session, id: &str) -> bool {
    matches!(id, "edit.undo" | "edit.redo" | "edit.undoTo") || session.registry.get(id).is_some_and(|spec| spec.mutates)
}

/// Why a change is refused before it reaches the room: this tab may only view.
pub(crate) const VIEW_ONLY: &str = "You can only view this document while editing together.";

impl crate::WordApp {
    /// Takes the notices of a room that has no link any more, to show on the next frame.
    pub fn queue_live_notices(&mut self, notices: Vec<ShownNotice>) {
        self.live_ui.waiting.extend(notices);
    }

    /// The notices queued by [`Self::queue_live_notices`] and not yet shown.
    pub fn waiting_live_notices(&self) -> &[ShownNotice] {
        &self.live_ui.waiting
    }

    /// The live room's part of the frame: what the room changed comes into the session, what
    /// changed in it by other routes is shared, and the room's notices are shown.
    pub(crate) fn live_frame(&mut self, ctx: &egui::Context) {
        // A closed room's last notices, then the open one's.
        let mut notices = std::mem::take(&mut self.live_ui.waiting);
        if let Some(link) = self.live.as_deref() {
            if let Some(wake) = link.after_frame(&mut self.session) {
                ctx.request_repaint_after(wake);
            }
            notices.extend(link.take_notices());
        }
        let now = ctx.input(|i| i.time);
        let mut said = Vec::new();
        for notice in notices {
            let text = notice_text(&notice);
            self.status_long(text.clone());
            match notice {
                // The offer is its own live region.
                ShownNotice::LostRace { text: lost, .. } | ShownNotice::NotKept { text: lost } | ShownNotice::RemovedWithText { text: lost }
                    if !lost.is_empty() =>
                {
                    self.live_ui.offer(text, &lost);
                }
                ShownNotice::HeldBy { name } => {
                    self.live_ui.held = Some((crate::live_draw::editing_label(&name), now + HELD_TIP_SECONDS));
                    said.push(text);
                }
                _ => said.push(text),
            }
        }
        if !said.is_empty() {
            crate::announce::say(self, said.join(" "));
        }
        if let Some((_, until)) = &self.live_ui.held {
            if now >= *until {
                self.live_ui.held = None;
            } else {
                ctx.request_repaint_after(Duration::from_secs_f64(*until - now));
            }
        }
    }

    /// Whether Undo (`redo` false) or Redo has something of the person's own to act on: in a live
    /// room the session's own history is not theirs (it would take back others' work).
    pub(crate) fn live_history(&self, redo: bool) -> Option<bool> {
        let link = self.live.as_deref()?;
        Some(link.may_edit() && !if redo { link.redo_labels() } else { link.undo_labels() }.is_empty())
    }
}
