//! A live room (`WordApp::live`): commands that change the document go through the link, Undo
//! and Redo to the person's own history, caret moves stay in the session, and a Save is a
//! stamped copy that leaves the shared document alone (F17, F18).

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use craft::host::{Host, ScriptedFiles};
use craft::platform::clipboard::{Clipboard, MemoryClipboard};
use craft::ui::runtime::commands::ClipboardHandle;
use egui::accesskit::{Live, Role};
use egui::{Color32, Pos2, Rect, Shape};
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use serde_json::{Value, json};
use wordcraft_doc::{Document, Path, Pos, StoryRef};
use wordcraft_engine::Session;
use wordcraft_ui_egui::live::{LiveLink, OtherPlace, ShownNotice};
use wordcraft_ui_egui::{Services, WordApp};

use crate::harness::frame;

/// What the app asked of the room.
#[derive(Default)]
struct Calls {
    submitted: Vec<String>,
    undos: usize,
    redos: usize,
}

#[derive(Default)]
struct FakeLink {
    calls: Rc<RefCell<Calls>>,
    may_edit: bool,
    others: Vec<OtherPlace>,
    notices: RefCell<Vec<ShownNotice>>,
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
        self.others.clone()
    }

    fn take_notices(&self) -> Vec<ShownNotice> {
        self.notices.take()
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
    app.live = Some(Box::new(FakeLink { calls: calls.clone(), may_edit, ..FakeLink::default() }));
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

/// A picture still on its way from the room would be lost from the file, so the Save waits.
#[test]
fn a_save_waits_for_the_pictures_from_the_room() {
    let files = Arc::new(ScriptedFiles::new().in_browser().saving_suggested());
    let host = Host::builder(wordcraft_ui_egui::APP).files(files.clone()).build();
    let mut app = app().with_host(Arc::new(host));
    app.session
        .run("insert.picture", &json!({"data": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg=="}))
        .unwrap();
    let bytes = app.session.doc.media.values().next().cloned().unwrap();
    let old = app.session.doc.media.keys().next().cloned().unwrap();
    let key = format!("sha256-{}.png", "ab".repeat(32));
    let maps = wordcraft_doc::edit::Renumber { media: [(old, key.clone())].into(), ..Default::default() };
    for block in &mut app.session.doc.body {
        wordcraft_doc::edit::renumber_block(Arc::make_mut(block), &maps);
    }
    app.session.doc.media.clear();
    join(&mut app, true);
    let refused = app.run("file.save", json!({})).expect_err("the picture has not arrived");
    assert!(refused.contains("picture"), "{refused}");
    app.session.doc.media.insert(key, bytes);
    app.run("file.save", json!({})).unwrap();
    assert!(files.requests().last().is_some_and(|r| r.file_name.is_some()), "the save goes once it is here");
}

/// Ben's colour: already readable on a white page, so it is drawn as it is.
const BEN: Color32 = Color32::from_rgb(0x33, 0x66, 0x99);

fn ben(holds: Vec<(StoryRef, Path)>, caret: Option<Pos>) -> OtherPlace {
    OtherPlace { participant: 2, name: "Ben".into(), initials: "BE".into(), colour: BEN, caret: caret.clone(), anchor: caret, holds }
}

/// The whole window with the room open, `others` in it and `notices` to show.
fn window(others: Vec<OtherPlace>, notices: Vec<ShownNotice>) -> Harness<'static, WordApp> {
    let mut app = WordApp::new(Session::new(Document::from_text("alpha paragraph\nbeta paragraph\ngamma paragraph")), Services::default());
    app.ui.language = "en".into();
    app.live = Some(Box::new(FakeLink { may_edit: true, others, notices: RefCell::new(notices), ..FakeLink::default() }));
    let mut h = Harness::builder()
        .with_context_setup(|ctx| {
            // The default test spec has no readable clipboard.
            let spec = craft::ui::testing::install_spec().clipboard(Clipboard::new(MemoryClipboard::default()));
            craft::ui::shell::embed::install(ctx, spec, &wordcraft_ui_egui::ui_fonts(wordcraft_ui_egui::i18n::Lang::EN))
                .expect("the craft runtime installs on a fresh test context");
        })
        .with_size(egui::vec2(1440.0, 900.0))
        .build_ui_state(
            |ui, app: &mut WordApp| {
                let ctx = ui.ctx().clone();
                app.logic(&ctx);
                app.ui(ui);
            },
            app,
        );
    for _ in 0..8 {
        frame(&mut h);
    }
    h
}

/// Where the caret would stand at `pos`, on screen: (x, top, bottom).
fn on_screen(h: &mut Harness<'_, WordApp>, pos: Pos) -> (f32, f32, f32) {
    let layout = h.state_mut().session.layout();
    let caret = layout.caret(&pos).expect("laid out");
    let (_, page) = h.state().canvas.page_rects().find(|(page, _)| *page == caret.page).expect("on screen");
    let scale = page.width() / layout.pages[caret.page].w;
    let top = page.min.y + caret.top * scale;
    (page.min.x + caret.x * scale, top, top + caret.height * scale)
}

fn shapes<'a>(shape: &'a Shape, out: &mut Vec<&'a Shape>) {
    match shape {
        Shape::Vec(list) => list.iter().for_each(|s| shapes(s, out)),
        other => out.push(other),
    }
}

fn painted<'a>(h: &'a Harness<'_, WordApp>) -> Vec<&'a Shape> {
    let mut out = Vec::new();
    h.output().shapes.iter().for_each(|clipped| shapes(&clipped.shape, &mut out));
    out
}

/// The rects of the lines and paths stroked in `colour`.
fn stroked(h: &Harness<'_, WordApp>, colour: Color32) -> Vec<Rect> {
    let line = |points: &[Pos2]| Rect::from_points(points);
    painted(h)
        .into_iter()
        .filter_map(|shape| match shape {
            Shape::LineSegment { points, stroke } if stroke.color == colour => Some(line(points)),
            Shape::Path(path) if path.stroke.color == egui::epaint::ColorMode::Solid(colour) => Some(line(&path.points)),
            _ => None,
        })
        .collect()
}

#[test]
fn margin_bar_shows_the_holders_initials_and_names_them() {
    let mut h = window(vec![ben(vec![(StoryRef::Body, Path(vec![1]))], None)], Vec::new());
    let (x, top, bottom) = on_screen(&mut h, Pos::body(1, 0));
    let bar = h.get_by_label("BE: Ben is editing this paragraph").rect();
    assert!(bar.max.x < x, "in the left margin: {bar:?} against text at {x}");
    assert!(bar.min.y < bottom && bar.max.y > top, "beside its paragraph: {bar:?} against {top}..{bottom}");
    let initials = painted(&h).into_iter().any(|shape| matches!(shape, Shape::Text(t) if t.galley.job.text == "BE" && t.pos.x < x));
    assert!(initials, "the initials are written, so colour is not the only signal");
    assert!(h.query_by_label("Ben").is_none(), "the name alone only shows on hover");
    h.hover_at(bar.center());
    for _ in 0..60 {
        frame(&mut h);
    }
    assert!(h.query_by_label("Ben").is_some(), "hovering names them");
}

#[test]
fn remote_caret_is_drawn_in_its_paragraph() {
    let mut h = window(vec![ben(Vec::new(), Some(Pos::body(1, 2)))], Vec::new());
    let (x, top, bottom) = on_screen(&mut h, Pos::body(1, 2));
    let carets = stroked(&h, BEN);
    assert!(
        carets.iter().any(|r| (r.center().x - x).abs() <= 1.5 && r.center().y > top && r.center().y < bottom),
        "a bar in Ben's colour at {x}, {top}..{bottom}: {carets:?}"
    );
}

/// The room's next notice, shown on the frames that follow.
fn say(h: &mut Harness<'_, WordApp>, notice: ShownNotice) {
    let notices = RefCell::new(vec![notice]);
    h.state_mut().live = Some(Box::new(FakeLink { may_edit: true, notices, ..FakeLink::default() }));
    for _ in 0..3 {
        frame(h);
    }
}

/// The polite live region's words, if any.
fn heard(h: &Harness<'_, WordApp>) -> Vec<String> {
    h.query_all_by(|n| n.data().live() == Some(Live::Polite))
        .filter_map(|node| {
            let n = node.accesskit_node();
            n.value().or_else(|| n.label())
        })
        .collect()
}

#[test]
fn held_by_notice_appears_and_is_announced() {
    let mut h = window(Vec::new(), Vec::new());
    say(&mut h, ShownNotice::HeldBy { name: "Ben".into() });
    assert!(h.query_by_label("Ben is editing this paragraph").is_some(), "said beside the caret");
    assert!(heard(&h).iter().any(|t| t.contains("Ben is editing")), "and announced: {:?}", heard(&h));
}

#[test]
fn lost_race_offers_copy_my_text_which_fills_the_clipboard() {
    let mut h = window(Vec::new(), vec![ShownNotice::LostRace { name: "Ben".into(), text: "my own words".into() }]);
    assert!(heard(&h).iter().any(|t| t.contains("Ben started editing this paragraph first")), "{:?}", heard(&h));
    h.get_by_role_and_label(Role::Button, "Copy my text").click();
    for _ in 0..4 {
        frame(&mut h);
    }
    assert_eq!(ClipboardHandle::of(&h.ctx).read_text().ok().flatten().as_deref(), Some("my own words"));
    assert!(h.query_by_role_and_label(Role::Button, "Copy my text").is_none(), "the offer goes once taken");
}

#[test]
fn a_caret_without_a_held_paragraph_is_named_and_hovering_shows_who() {
    let mut h = window(vec![ben(Vec::new(), Some(Pos::body(1, 2)))], Vec::new());
    let (x, top, bottom) = on_screen(&mut h, Pos::body(1, 2));
    let node = h.get_by_label("BE: Ben's cursor");
    assert_eq!(node.accesskit_node().role(), Role::GraphicsObject);
    let mark = node.rect();
    assert!(mark.min.x <= x && mark.max.x >= x && mark.min.y < bottom && mark.max.y > top, "over the caret: {mark:?} at {x}, {top}..{bottom}");
    assert!(h.query_by_label("Ben").is_none());
    h.hover_at(mark.center());
    for _ in 0..60 {
        frame(&mut h);
    }
    assert!(h.query_by_label("Ben").is_some(), "hovering names them");
}

#[test]
fn notices_left_by_a_closed_room_are_still_offered() {
    let mut h = window(Vec::new(), Vec::new());
    h.state_mut().live = None;
    h.state_mut().queue_live_notices(vec![ShownNotice::NotKept { text: "my last words".into() }]);
    for _ in 0..4 {
        frame(&mut h);
    }
    h.get_by_role_and_label(Role::Button, "Copy my text").click();
    for _ in 0..4 {
        frame(&mut h);
    }
    assert_eq!(ClipboardHandle::of(&h.ctx).read_text().ok().flatten().as_deref(), Some("my last words"));
}

#[test]
fn debug_output_of_another_person_names_nobody() {
    let other = ben(vec![(StoryRef::Body, Path(vec![7]))], Some(Pos::body(1, 2)));
    let shown = format!("{other:?}");
    for private in ["Ben", "BE", "Body", "7", "Pos"] {
        assert!(!shown.contains(private), "{private} in {shown}");
    }
}

#[test]
fn a_save_waits_for_the_page_picture_from_the_room() {
    let files = Arc::new(ScriptedFiles::new().in_browser().saving_suggested());
    let host = Host::builder(wordcraft_ui_egui::APP).files(files.clone()).build();
    let mut app = app().with_host(Arc::new(host));
    let media = format!("sha256-{}.png", "cd".repeat(32));
    app.session.doc.settings.page_picture = Some(wordcraft_doc::PagePicture { media, fill_type: "tile".into(), title: String::new() });
    join(&mut app, true);
    let refused = app.run("file.save", json!({})).expect_err("the page picture has not arrived");
    assert!(refused.contains("picture"), "{refused}");
}

#[test]
fn text_still_waiting_to_be_copied_is_not_dropped_when_more_arrives() {
    let long = |mark: &str| format!("{mark}{}", "x".repeat(700 * 1024));
    let mut h = window(Vec::new(), Vec::new());
    say(&mut h, ShownNotice::NotKept { text: long("first ") });
    say(&mut h, ShownNotice::NotKept { text: long("second ") });
    h.get_by_role_and_label(Role::Button, "Copy my text").click();
    for _ in 0..4 {
        frame(&mut h);
    }
    let copied = ClipboardHandle::of(&h.ctx).read_text().ok().flatten().unwrap_or_default();
    assert!(copied.contains("first ") && copied.contains("second "), "both are copied");
}
