//! A live room (`WordApp::live`): commands that change the document go through the link, Undo
//! and Redo to the person's own history, caret moves stay in the session, and a Save is a
//! stamped copy that leaves the shared document alone (F17, F18).

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use craft::host::{Host, ScriptedFiles};
use serde_json::{Value, json};
use wordcraft_doc::Document;
use wordcraft_engine::Session;
use wordcraft_ui_egui::live::{LiveLink, OtherPlace, ShownNotice};
use wordcraft_ui_egui::{Services, WordApp};

/// What the app asked of the room.
#[derive(Default)]
struct Calls {
    submitted: Vec<String>,
    undos: usize,
    redos: usize,
}

struct FakeLink {
    calls: Rc<RefCell<Calls>>,
    may_edit: bool,
}

impl LiveLink for FakeLink {
    fn may_edit(&self) -> bool {
        self.may_edit
    }

    fn offline(&self) -> bool {
        false
    }

    fn submit(&self, _session: &mut Session, id: &str, _params: &Value) -> Result<Value, String> {
        self.calls.borrow_mut().submitted.push(id.to_owned());
        Ok(json!("shared"))
    }

    fn undo(&self, _session: &mut Session) -> Result<(), String> {
        self.calls.borrow_mut().undos += 1;
        Ok(())
    }

    fn redo(&self, _session: &mut Session) -> Result<(), String> {
        self.calls.borrow_mut().redos += 1;
        Ok(())
    }

    fn after_frame(&self, _session: &mut Session) -> Option<Duration> {
        None
    }

    fn others(&self) -> Vec<OtherPlace> {
        Vec::new()
    }

    fn take_notices(&self) -> Vec<ShownNotice> {
        Vec::new()
    }

    fn undo_labels(&self) -> Vec<String> {
        vec!["Typing".to_owned()]
    }

    fn redo_labels(&self) -> Vec<String> {
        Vec::new()
    }
}

fn app() -> WordApp {
    let mut app = WordApp::new(Session::new(Document::from_text("alpha")), Services::default());
    app.ui.language = "en".into();
    app
}

fn join(app: &mut WordApp, may_edit: bool) -> Rc<RefCell<Calls>> {
    let calls = Rc::new(RefCell::new(Calls::default()));
    app.live = Some(Box::new(FakeLink { calls: calls.clone(), may_edit }));
    calls
}

fn text(app: &WordApp) -> String {
    app.session.doc.body[0].as_para().map(|p| p.plain_text()).unwrap_or_default()
}

#[test]
fn live_room_routes_mutating_commands_through_the_link() {
    let mut app = app();
    let calls = join(&mut app, true);
    let result = app.run("text.insert", json!({"text": "x"})).unwrap();
    assert_eq!(result, json!("shared"), "the room's result comes back");
    assert_eq!(calls.borrow().submitted, ["text.insert"]);
    assert_eq!(text(&app), "alpha", "the app did not change the session itself");
    app.execute("para.bullets", json!({})).unwrap();
    assert_eq!(calls.borrow().submitted.len(), 2, "a script's command goes the same way");
}

#[test]
fn undo_and_redo_go_to_the_personal_history() {
    let mut app = app();
    app.run("text.insert", json!({"text": "mine "})).unwrap();
    let before = text(&app);
    let calls = join(&mut app, true);
    app.run("edit.undo", json!({})).unwrap();
    app.run("edit.redo", json!({})).unwrap();
    assert_eq!((calls.borrow().undos, calls.borrow().redos), (1, 1));
    assert_eq!(text(&app), before, "the session's own history (others' work among it) is not used");
    assert!(calls.borrow().submitted.is_empty());
}

#[test]
fn read_only_room_refuses_edits_with_a_notice() {
    let mut app = app();
    let calls = join(&mut app, false);
    let refused = app.run("text.insert", json!({"text": "x"})).unwrap_err();
    assert!(refused.contains("only view"), "the person is told why: {refused}");
    assert!(app.run("edit.undo", json!({})).is_err());
    assert!(calls.borrow().submitted.is_empty() && calls.borrow().undos == 0, "nothing reached the room");
    assert_eq!(text(&app), "alpha");
}

#[test]
fn caret_moves_stay_local() {
    let mut app = app();
    let calls = join(&mut app, true);
    let before = app.session.sel.clone();
    app.run("caret.docEnd", json!({})).unwrap();
    assert_ne!(app.session.sel, before, "the caret moved");
    assert!(calls.borrow().submitted.is_empty(), "and the room heard nothing of it");
}

/// In a live room Save hands the browser a copy with fresh stamps; the shared document keeps its
/// own, so no stamp edit is shared (F17).
#[test]
fn a_save_in_a_live_room_stamps_a_copy() {
    let files = Arc::new(ScriptedFiles::new().in_browser().saving_suggested());
    let host = Host::builder(wordcraft_ui_egui::APP).files(files.clone()).build();
    let mut app = app().with_host(Arc::new(host));
    app.session.author = "Bob".into();
    let calls = join(&mut app, true);
    let core = app.session.doc.core.clone();
    app.run("file.save", json!({})).unwrap();
    let name = files.requests().last().and_then(|r| r.file_name.clone()).expect("the save asked for a name");
    let bytes = files.file(std::path::Path::new(&name)).expect("the save handed over its bytes");
    let saved = wordcraft_engine::io::open_bytes(&name, &bytes).unwrap();
    assert!(saved.core.revision > core.revision && !saved.core.modified.is_empty(), "the copy is stamped");
    assert_eq!(saved.core.last_modified_by, "Bob");
    assert_eq!(app.session.doc.core, core, "the shared document keeps its stamps");
    assert!(calls.borrow().submitted.is_empty(), "nothing is shared by a save");
    assert!(app.run("file.save", json!({"password": "pw"})).is_err(), "a document edited together takes no password");
}
