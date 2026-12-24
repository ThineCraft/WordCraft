//! What people see of the others in a live room, over the pages: a bar with their initials in
//! the left margin beside each paragraph they hold (hovering names them), their caret and
//! selection in their room colour, and, after a refused edit, who is editing, beside the person's
//! own caret. Colour is never the only signal: initials go with it.

use craft::behavior::kurbo::Point;
use craft::behavior::{Input, Metrics, Sense};
use craft::pages::ui::{PageBody, PlacedPage};
use craft::ui::contract::{Common, Component, Cx, MeasureCx, PaintUi, Props as _, Role, Show as _, Tooltip, tooltip};
use craft::ui::primitives::{PaintShape, StrokeWidth, TextRun};
use craft::ui::runtime::env::Label;
use craft::ui::style::{ComponentStyle, DataColor, StyleColor, StyleCx, TypeRole};
use egui::{Color32, CornerRadius, Pos2, Rect, Response, Ui, pos2, vec2};
use wordcraft_layout::{DocLayout, Placed};

use crate::WordApp;
use crate::canvas::{page_doc, screen_rects};
use crate::live::OtherPlace;

/// The least contrast a room colour is drawn with against the paper: what small text needs, so
/// the initials read, and more than the 3:1 a bar or caret needs.
const CONTRAST: f32 = 4.5;
/// The margin bar's width, the initials' box and the gaps between them, in screen points.
const BAR_WIDTH: f32 = 3.0;
const CHIP: egui::Vec2 = vec2(20.0, 14.0);
const GAP: f32 = 2.0;
/// How far the bar stands left of the text area.
const FROM_TEXT: f32 = 6.0;

/// A held paragraph's mark on one page, as far as it shows there.
struct Bar {
    participant: u32,
    name: String,
    initials: String,
    colour: Color32,
    page: usize,
    hold: usize,
    rect: Rect,
}

struct Caret {
    participant: u32,
    name: String,
    line: [Pos2; 2],
    initials: String,
    colour: Color32,
}

impl Caret {
    /// The caret with the flag that carries its initials: what is pointed at.
    fn rect(&self) -> Rect {
        let [top, end] = self.line;
        let caret = Rect::from_two_pos(top, end).expand(GAP);
        if self.initials.is_empty() { caret } else { caret.union(self.flag()) }
    }

    fn flag(&self) -> Rect {
        let [top, _] = self.line;
        Rect::from_min_size(pos2(top.x, top.y - CHIP.y), CHIP)
    }
}

/// Draws the others on the visible pages of `body`, over `paper`.
pub(crate) fn show(app: &WordApp, ui: &mut Ui, layout: &DocLayout, body: &PageBody<'_>, paper: Color32) {
    let Some(link) = app.live.as_deref() else { return };
    let others = link.others();
    let doc = page_doc(app);
    let mut selected: Vec<(Rect, Color32)> = Vec::new();
    let mut carets = Vec::new();
    for other in &others {
        let Some(at) = &other.caret else { continue };
        let colour = legible(other.colour, paper);
        if let Some(anchor) = other.anchor.as_ref().filter(|anchor| *anchor != at && anchor.story == at.story) {
            let rects = layout.selection_rects(doc, anchor, at, app.session.page_hint);
            selected.extend(screen_rects(&rects, body.pages).into_iter().map(|rect| (rect, colour)));
        }
        let Some(caret) = layout.caret_on(at, app.session.page_hint) else { continue };
        let Some(page) = body.pages.iter().find(|p| p.page == caret.page) else { continue };
        let top = to_screen(page, caret.x, caret.top);
        // Turned text has the caret lying across the page.
        let end =
            if caret.width > 0.0 { to_screen(page, caret.x + caret.width, caret.top) } else { to_screen(page, caret.x, caret.top + caret.height) };
        carets.push(Caret { participant: other.participant, name: other.name.clone(), line: [top, end], initials: other.initials.clone(), colour });
    }
    if !selected.is_empty() {
        LiveMarks { common: Common::new(), selected: &selected }.show_at(ui, body.rect);
    }
    for caret in &carets {
        let name = person(&caret.name);
        let response = LiveCaret { common: Common::new(), caret, paper }
            .id_salt(("live.caret", caret.participant))
            .label(cursor_label(&caret.initials, &caret.name))
            .description(name.clone())
            .show_at(ui, caret.rect());
        hover_name(ui, &response, name);
    }
    for bar in bars(&others, layout, body.pages, paper) {
        let name = person(&bar.name);
        let response = LiveBar { common: Common::new(), initials: &bar.initials, colour: bar.colour, paper }
            .id_salt(("live.bar", bar.participant, bar.page, bar.hold))
            .label(bar_label(&bar.initials, &bar.name))
            .description(name.clone())
            .show_at(ui, bar.rect);
        hover_name(ui, &response, name);
    }
    show_tip(app, ui, layout, body);
}

/// "Name is editing this paragraph", or the same of someone the page has not named.
pub(crate) fn editing_label(name: &str) -> String {
    if name.is_empty() {
        tl!("Someone else is editing this paragraph").to_string()
    } else {
        crate::i18n::fmt(tl!("{name} is editing this paragraph"), &[("name", name)])
    }
}

fn person(name: &str) -> String {
    if name.is_empty() { tl!("Someone else").to_string() } else { name.to_string() }
}

/// A margin bar's name: it starts with the initials the bar shows.
fn bar_label(initials: &str, name: &str) -> String {
    if initials.is_empty() || name.is_empty() {
        editing_label(name)
    } else {
        crate::i18n::fmt(tl!("{initials}: {name} is editing this paragraph"), &[("initials", initials), ("name", name)])
    }
}

/// A remote caret's name: it starts with the initials its flag shows.
fn cursor_label(initials: &str, name: &str) -> String {
    if name.is_empty() {
        tl!("Someone else's cursor").to_string()
    } else if initials.is_empty() {
        crate::i18n::fmt(tl!("{name}'s cursor"), &[("name", name)])
    } else {
        crate::i18n::fmt(tl!("{initials}: {name}'s cursor"), &[("initials", initials), ("name", name)])
    }
}

/// Shows `name` while the pointer rests on a mark. The page's tool host takes the pointer over
/// the whole page, margins included, so a mark's own hover never fires: its tooltip goes by
/// where the pointer is.
fn hover_name(ui: &Ui, mark: &Response, name: String) {
    let over = mark.interact_rect;
    let pointer = ui.input(|i| i.pointer.hover_pos()).filter(|p| over.contains(*p) && ui.ctx().layer_id_at(*p) == Some(ui.layer_id()));
    let pressed = ui.input(|i| i.pointer.any_down());
    tooltip::at_pointer(ui, mark.id, Some(&Tooltip::from(name)), pointer, pressed);
}

fn to_screen(page: &PlacedPage, x: f32, y: f32) -> Pos2 {
    page.to_screen(Point::new(f64::from(x), f64::from(y)))
}

/// Where each held paragraph or table stands on the visible pages, as a bar left of the text
/// area. Marks that would cover each other stand side by side.
fn bars(others: &[OtherPlace], layout: &DocLayout, pages: &[PlacedPage], paper: Color32) -> Vec<Bar> {
    let mut out: Vec<Bar> = Vec::new();
    for placed in pages {
        let Some(page) = layout.pages.get(placed.page) else { continue };
        let left = to_screen(placed, page.body.x, 0.0).x - FROM_TEXT;
        for other in others {
            for (hold, (story, path)) in other.holds.iter().enumerate() {
                let mut extent: Option<(f32, f32)> = None;
                for item in page.items.iter().chain(&page.header).chain(&page.footer) {
                    let Placed::Lines { story: s, path: p, para, l0, l1, y, .. } = item else { continue };
                    if s != story || !p.0.starts_with(&path.0) {
                        continue;
                    }
                    let lines = para.lines.get(*l0..*l1).unwrap_or_default();
                    let (Some(first), Some(last)) = (lines.first(), lines.last()) else { continue };
                    let (top, bottom) = (*y, *y + last.top + last.height - first.top);
                    extent = Some(extent.map_or((top, bottom), |(a, b)| (a.min(top), b.max(bottom))));
                }
                let Some((top, bottom)) = extent else { continue };
                let top = to_screen(placed, 0.0, top).y;
                let bottom = to_screen(placed, 0.0, bottom).y.max(top + CHIP.y);
                let width = CHIP.x + GAP + BAR_WIDTH;
                let mut right = left;
                while out.iter().any(|b| b.page == placed.page && b.rect.max.x == right && b.rect.min.y < bottom && b.rect.max.y > top) {
                    right -= width + GAP;
                }
                out.push(Bar {
                    participant: other.participant,
                    name: other.name.clone(),
                    initials: other.initials.clone(),
                    colour: legible(other.colour, paper),
                    page: placed.page,
                    hold,
                    rect: Rect::from_min_max(pos2(right - width, top), pos2(right, bottom)),
                });
            }
        }
    }
    out
}

/// `colour`, darkened or lightened just as far as it takes to read on `paper`.
fn legible(colour: Color32, paper: Color32) -> Color32 {
    let toward = if contrast(Color32::BLACK, paper) >= contrast(Color32::WHITE, paper) { Color32::BLACK } else { Color32::WHITE };
    (0..=10u8).map(|step| colour.lerp_to_gamma(toward, f32::from(step) / 10.0)).find(|c| contrast(*c, paper) >= CONTRAST).unwrap_or(toward)
}

/// The WCAG contrast ratio of two opaque colours.
fn contrast(a: Color32, b: Color32) -> f32 {
    let luminance = |c: Color32| {
        let channel = |v: u8| {
            let v = f32::from(v) / 255.0;
            if v <= 0.040_45 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
        };
        0.2126 * channel(c.r()) + 0.7152 * channel(c.g()) + 0.0722 * channel(c.b())
    };
    let (x, y) = (luminance(a), luminance(b));
    (x.max(y) + 0.05) / (x.min(y) + 0.05)
}

/// Draws `initials` in a box of the person's colour.
fn chip(ui: &mut PaintUi<'_>, rect: Rect, initials: &str, colour: Color32, paper: Color32) {
    let draw = ui.draw();
    draw.data_fill(&PaintShape::Rect(rect, CornerRadius::same(2)), DataColor::new(colour));
    if !initials.is_empty() {
        draw.text(rect.shrink2(vec2(GAP, 0.0)), &TextRun::new(initials.to_string()).role(TypeRole::Caption).data_color(DataColor::new(paper)));
    }
}

#[derive(Clone, Debug, PartialEq, ComponentStyle)]
struct LiveStyle {
    #[style(metrics)]
    metrics: Metrics,
}

/// Others' selections. Display only, and unnamed: each one's caret names them.
#[derive(craft::ui::contract::Component, craft::ui::contract::Props)]
#[component(canvas_control)]
struct LiveMarks<'a> {
    #[common]
    common: Common,
    selected: &'a [(Rect, Color32)],
}

impl Component for LiveMarks<'_> {
    const ROLE: Role = Role::None;
    const INPUT: Input = Input::Display;
    const PARTS: bool = false;
    const STOPS: bool = false;
    const SHOWS_LABEL: bool = false;
    const OVERLAYS: bool = false;
    type Style = LiveStyle;
    type Output = Response;

    fn style(_: &StyleCx<'_>, _: LiveMarksStyleKey) -> LiveStyle {
        LiveStyle { metrics: Metrics::new() }
    }

    fn measure(&mut self, _: &MeasureCx<'_, Self>) -> egui::Vec2 {
        egui::Vec2::ZERO
    }

    fn sense(&self) -> Sense {
        Sense::empty()
    }

    fn paint(&mut self, ui: &mut PaintUi<'_>, _: &Cx<'_, Self>) {
        for &(rect, colour) in self.selected {
            ui.draw().data_fill(&PaintShape::Rect(rect, CornerRadius::ZERO), DataColor::new(colour.gamma_multiply(0.25)));
        }
    }

    fn finish(self, cx: Cx<'_, Self>) -> Response {
        cx.response.clone()
    }
}

/// One other person's caret with their initials: named as theirs, with the name on hover.
#[derive(craft::ui::contract::Component, craft::ui::contract::Props)]
#[component(canvas_control)]
struct LiveCaret<'a> {
    #[common]
    common: Common,
    caret: &'a Caret,
    paper: Color32,
}

impl Component for LiveCaret<'_> {
    const ROLE: Role = Role::GRAPHICS_OBJECT;
    const INPUT: Input = Input::Display;
    const PARTS: bool = false;
    const STOPS: bool = false;
    const OVERLAYS: bool = false;
    type Style = LiveStyle;
    type Output = Response;

    fn style(_: &StyleCx<'_>, _: LiveCaretStyleKey) -> LiveStyle {
        LiveStyle { metrics: Metrics::new() }
    }

    fn measure(&mut self, _: &MeasureCx<'_, Self>) -> egui::Vec2 {
        egui::Vec2::ZERO
    }

    fn sense(&self) -> Sense {
        Sense::empty()
    }

    fn paint(&mut self, ui: &mut PaintUi<'_>, _: &Cx<'_, Self>) {
        let caret = self.caret;
        ui.draw().stroke(&PaintShape::Path(caret.line.to_vec()), StrokeWidth::Medium, DataColor::new(caret.colour));
        if !caret.initials.is_empty() {
            chip(ui, caret.flag(), &caret.initials, caret.colour, self.paper);
        }
    }

    fn finish(self, cx: Cx<'_, Self>) -> Response {
        cx.response.clone()
    }
}

/// One margin bar: named "Name is editing this paragraph" after its initials, with the name on hover.
#[derive(craft::ui::contract::Component, craft::ui::contract::Props)]
#[component(canvas_control)]
struct LiveBar<'a> {
    #[common]
    common: Common,
    initials: &'a str,
    colour: Color32,
    paper: Color32,
}

impl Component for LiveBar<'_> {
    const ROLE: Role = Role::GRAPHICS_OBJECT;
    const INPUT: Input = Input::Display;
    const PARTS: bool = false;
    const STOPS: bool = false;
    const OVERLAYS: bool = false;
    type Style = LiveStyle;
    type Output = Response;

    fn style(_: &StyleCx<'_>, _: LiveBarStyleKey) -> LiveStyle {
        LiveStyle { metrics: Metrics::new() }
    }

    fn measure(&mut self, _: &MeasureCx<'_, Self>) -> egui::Vec2 {
        egui::Vec2::ZERO
    }

    fn sense(&self) -> Sense {
        Sense::empty()
    }

    fn paint(&mut self, ui: &mut PaintUi<'_>, cx: &Cx<'_, Self>) {
        let rect = cx.response.rect;
        let bar = Rect::from_min_max(pos2(rect.max.x - BAR_WIDTH, rect.min.y), rect.max);
        ui.draw().data_fill(&PaintShape::Rect(bar, CornerRadius::ZERO), DataColor::new(self.colour));
        chip(ui, Rect::from_min_size(rect.min, CHIP), self.initials, self.colour, self.paper);
    }

    fn finish(self, cx: Cx<'_, Self>) -> Response {
        cx.response.clone()
    }
}

/// Who is editing, beside the person's own caret, for a few seconds after a refused edit.
fn show_tip(app: &WordApp, ui: &mut Ui, layout: &DocLayout, body: &PageBody<'_>) {
    let Some(text) = app.live_ui.tip() else { return };
    let Some(caret) = layout.caret_on(&app.session.sel.focus, app.session.page_hint) else { return };
    let Some(page) = body.pages.iter().find(|p| p.page == caret.page) else { return };
    let at = to_screen(page, caret.x, caret.top + caret.height) + vec2(GAP, GAP);
    LiveTip { common: Common::new(), at, text }.label(Label::from(text.to_string())).show_at(ui, body.rect);
}

#[derive(Clone, Debug, PartialEq, ComponentStyle)]
struct LiveTipStyle {
    #[style(metrics)]
    metrics: Metrics,
    pad: f32,
    radius: f32,
    back: StyleColor,
    ink: StyleColor,
}

#[derive(craft::ui::contract::Component, craft::ui::contract::Props)]
#[component(canvas_control)]
struct LiveTip<'a> {
    #[common]
    common: Common,
    at: Pos2,
    text: &'a str,
}

impl Component for LiveTip<'_> {
    const ROLE: Role = Role::GRAPHICS_OBJECT;
    const INPUT: Input = Input::Display;
    const PARTS: bool = false;
    const STOPS: bool = false;
    const OVERLAYS: bool = false;
    type Style = LiveTipStyle;
    type Output = Response;

    fn style(cx: &StyleCx<'_>, _: LiveTipStyleKey) -> LiveTipStyle {
        let t = cx.tokens;
        LiveTipStyle {
            metrics: Metrics::new(),
            pad: t.space.pad.chip,
            radius: t.shape.radius.sm,
            back: cx.color(t.color.accent.strong),
            ink: cx.color(t.color.text.on_strong),
        }
    }

    fn measure(&mut self, _: &MeasureCx<'_, Self>) -> egui::Vec2 {
        egui::Vec2::ZERO
    }

    fn sense(&self) -> Sense {
        Sense::empty()
    }

    fn paint(&mut self, ui: &mut PaintUi<'_>, cx: &Cx<'_, Self>) {
        let draw = ui.draw();
        let style = cx.style;
        let run = TextRun::new(self.text.to_string()).role(TypeRole::Caption).color(style.ink);
        let size = draw.layout(&run, f32::INFINITY).galley.size();
        let tip = Rect::from_min_size(self.at, size + vec2(2.0 * style.pad, 2.0 * GAP));
        draw.fill(&PaintShape::Rect(tip, CornerRadius::from(style.radius)), style.back);
        draw.text(tip.shrink2(vec2(style.pad, GAP)), &run);
    }

    fn finish(self, cx: Cx<'_, Self>) -> Response {
        cx.response.clone()
    }
}
