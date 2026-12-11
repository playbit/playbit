//! The release notes are ordinary Markdown shared by the website and this native reader.
use crate::desktop::theme::color_or as theme_color_or;
use crate::{
    desktop::{host_text, theme},
    release_channel::ReleaseChannel,
    ui::desktop::{
        UI_FONT_FAMILY,
        controls::ID_FONT,
        scrollbar::Scrollbars,
        text_editor::accessibility_text_ids,
        zoom::{length as ui, scaled},
    },
};
use gpui::{
    Context, Entity, EventEmitter, FocusHandle, FontWeight, InteractiveText, SharedString,
    StyledText, TextLayout, WeakEntity, Window, div, prelude::*,
};
use playbit_api::ui::ThemeColor;
use std::{ops::Range, rc::Rc, time::Duration};

mod pages;

const BUNDLED: &str = include_str!("../../../../release-notes.md");
const MAX_DOWNLOAD_BYTES: u64 = 2 * 1024 * 1024;
const MAX_ROW_BYTES: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::desktop) enum ViewLink {
    Apps,
    Volumes,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Link {
    View(ViewLink),
    Web(SharedString),
}

#[derive(Clone)]
struct LinkOwner {
    reader: WeakEntity<Content>,
    row: WeakEntity<()>,
}

impl Link {
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "playbit:view:apps" => Some(Self::View(ViewLink::Apps)),
            "playbit:view:volumes" => Some(Self::View(ViewLink::Volumes)),
            _ => {
                let uri = raw.parse::<ureq::http::Uri>().ok()?;
                (matches!(uri.scheme_str(), Some("https" | "http"))
                    && !uri.host()?.is_empty()
                    && !raw.contains(['\\', ' '])
                    && !raw.chars().any(char::is_control))
                .then(|| Self::Web(raw.to_owned().into()))
            }
        }
    }

    fn open(&self, owner: &LinkOwner, cx: &mut gpui::App) {
        if owner.row.upgrade().is_none() {
            return;
        }
        match self {
            Self::View(view) => {
                let _ = owner.reader.update(cx, |_, cx| cx.emit(*view));
            }
            Self::Web(url) => cx.open_url(url),
        }
    }

    // A URL may itself contain balanced parentheses, as in Wikipedia article URLs.
    fn destination(markdown: &str) -> Option<(&str, &str)> {
        let mut depth = 0;
        for (offset, ch) in markdown.char_indices() {
            match ch {
                ')' if depth == 0 => return Some((&markdown[..offset], &markdown[offset + 1..])),
                ')' => depth -= 1,
                '(' => depth += 1,
                _ => {}
            }
        }
        None
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Mark {
    Code,
    Strong,
    Link(Link),
}

#[derive(Debug, PartialEq, Eq)]
struct Row {
    heading: bool,
    text: SharedString,
    marks: Vec<(Range<usize>, Mark)>,
}

impl Row {
    fn bullet(mut source: &str) -> Self {
        let mut text = String::new();
        let mut marks = Vec::new();
        while let Some(at) = source.find(['[', '`', '*']) {
            text.push_str(&source[..at]);
            source = &source[at..];
            let inline = if let Some(rest) = source.strip_prefix('[') {
                rest.split_once("](").and_then(|(label, target)| {
                    if label.contains('[') {
                        return None;
                    }
                    let (url, rest) = Link::destination(target)?;
                    Some((label, Link::parse(url).map(Mark::Link), rest))
                })
            } else if let Some(rest) = source.strip_prefix('`') {
                rest.split_once('`').map(|(code, rest)| (code, Some(Mark::Code), rest))
            } else {
                source
                    .strip_prefix("**")
                    .and_then(|s| s.split_once("**"))
                    .map(|(strong, rest)| (strong, Some(Mark::Strong), rest))
            };
            if let Some((label, mark, rest)) = inline {
                let start = text.len();
                text.push_str(label);
                if let Some(mark) = mark
                    && start < text.len()
                {
                    marks.push((start..text.len(), mark));
                }
                source = rest;
            } else {
                // Delimiters are ASCII. Leave unmatched Markdown punctuation visible.
                text.push(source.as_bytes()[0] as char);
                source = &source[1..];
            }
        }
        text.push_str(source);
        Self { heading: false, text: text.into(), marks }
    }
}

/// The published format is an H2 per release followed by short, possibly wrapped list items.
fn parse(source: &str) -> Option<Vec<Row>> {
    let mut rows = Vec::new();
    let mut bullet = String::new();
    for line in source.lines().map(str::trim_end).filter(|s| !s.is_empty()) {
        if line.starts_with(char::is_whitespace) && !bullet.is_empty() {
            let continuation = line.trim_start();
            if bullet.len() + 1 + continuation.len() > MAX_ROW_BYTES {
                return None;
            }
            bullet.push(' ');
            bullet.push_str(continuation);
            continue;
        }
        if !bullet.is_empty() {
            rows.push(Row::bullet(&bullet));
            bullet.clear();
        }
        if line.len() > MAX_ROW_BYTES {
            return None;
        }
        if let Some(title) = line.strip_prefix("## ") {
            if rows.last().is_some_and(|row| row.heading) || title.is_empty() {
                return None;
            }
            rows.push(Row { heading: true, text: title.to_owned().into(), marks: vec![] });
        } else {
            let item = line.strip_prefix("- ")?;
            if rows.is_empty() || item.is_empty() {
                return None;
            }
            bullet.push_str(item);
        }
    }
    if bullet.is_empty() {
        return None;
    }
    rows.push(Row::bullet(&bullet));
    Some(rows)
}

// A CDN may already have the next release or still have the previous one.
// Only replace the installed notes when we can start at their first version.
fn published_history<'a>(source: &'a str, bundled: &str) -> Option<&'a str> {
    let (_, version) = bundled.lines().next()?.rsplit_once(" (v")?;
    let mut offset = 0;
    for line in source.split_inclusive('\n') {
        if line.starts_with("## ")
            && line.trim_end().rsplit_once(" (v").is_some_and(|(_, v)| v == version)
        {
            return Some(&source[offset..]);
        }
        offset += line.len();
    }
    None
}

struct Document {
    rows: Vec<Row>,
    pages: Vec<pages::Page>,
    digest: blake3::Hash,
}

impl Document {
    fn parse(source: &str, digest: blake3::Hash) -> Option<Self> {
        let rows = parse(source)?;
        Some(Self { pages: pages::paginate(&rows), rows, digest })
    }
}

fn fetch(
    channel: ReleaseChannel,
    current: blake3::Hash,
) -> Result<Option<Document>, Box<dyn std::error::Error + Send + Sync>> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .https_only(true)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(10)))
        .build()
        .into();
    let mut response = agent.get(format!("{}/release-notes.md", channel.website())).call()?;
    if response.status() != 200 {
        return Err("Release notes request did not return a document".into());
    }
    let bytes = response.body_mut().with_config().limit(MAX_DOWNLOAD_BYTES).read_to_vec()?;
    let source = published_history(std::str::from_utf8(&bytes)?, BUNDLED)
        .ok_or("Release notes unavailable for the installed version")?;
    let digest = blake3::hash(source.as_bytes());
    if digest == current {
        return Ok(None);
    }
    Ok(Some(Document::parse(source, digest).ok_or("Invalid published release notes")?))
}

pub(in crate::desktop) struct Content {
    document: Document,
    focus: FocusHandle,
    page: usize,
    page_buttons: [Option<Entity<crate::ui::desktop::controls::Control>>; 2],
    scrollbars: Entity<Scrollbars>,
    text_ids: Vec<Entity<()>>,
    links: Vec<Vec<Entity<FocusHandle>>>,
    refreshing: bool,
}

impl EventEmitter<ViewLink> for Content {}

impl gpui::Focusable for Content {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Content {
    pub(in crate::desktop) fn new(cx: &mut Context<Self>) -> Self {
        Self::with_source(BUNDLED, cx)
    }

    fn with_source(source: &str, cx: &mut Context<Self>) -> Self {
        Self {
            document: Document::parse(source, blake3::hash(source.as_bytes()))
                .expect("bundled release notes must contain releases with bullets"),
            focus: cx.focus_handle(),
            page: 0,
            page_buttons: [None, None],
            scrollbars: cx.new(|_| Scrollbars::new(false)),
            text_ids: Vec::new(),
            links: Vec::new(),
            refreshing: false,
        }
    }

    pub(in crate::desktop) fn refresh(&mut self, channel: ReleaseChannel, cx: &mut Context<Self>) {
        if self.refreshing {
            return;
        }
        self.refreshing = true;
        let current = self.document.digest;
        cx.spawn(async move |this, cx| {
            let result =
                cx.background_executor().spawn(async move { fetch(channel, current) }).await;
            let _ = this.update(cx, |this, cx| {
                this.refreshing = false;
                match result {
                    Ok(Some(document)) => this.replace_document(document, cx),
                    Ok(None) => (),
                    Err(error) => {
                        crate::diagnostic!("Could not refresh release notes: {error}");
                    }
                }
            });
        })
        .detach();
    }

    fn replace_document(&mut self, document: Document, cx: &mut Context<Self>) {
        let old = std::mem::replace(&mut self.document, document);
        cx.background_executor().spawn(async move { drop(old) }).detach();
        self.page = self.page.min(self.document.pages.len() - 1);
        self.retire_page(cx);
    }

    pub(super) fn retire_page(&mut self, cx: &mut Context<Self>) {
        self.text_ids.clear();
        // Keep the old focus handles until the window can move any focus they still own.
        cx.notify();
    }

    fn bullet(&self, row: &Row, index: usize, window: &Window, cx: &Context<Self>) -> gpui::Div {
        let mut base = window.text_style();
        base.font_family = UI_FONT_FAMILY.into();
        base.font_weight = FontWeight::MEDIUM;
        base.letter_spacing = scaled(window, 0.14);
        base.color = theme_color_or(ThemeColor::TextSecondary, gpui::black().alpha(0.64));
        let mut runs = Vec::new();
        let mut links = Vec::new();
        let mut ranges = Vec::new();
        let mut offset = 0;
        for (range, mark) in &row.marks {
            if range.start > offset {
                runs.push(base.to_run(range.start - offset));
            }
            let mut run = base.to_run(range.len());
            match mark {
                Mark::Code => run.font.family = ID_FONT.into(),
                Mark::Strong => run.font.weight = FontWeight::BOLD,
                Mark::Link(link) => {
                    if self.links[index][links.len()].read(cx).is_focused(window) {
                        run.background_color =
                            Some(theme_color_or(ThemeColor::TextSelection, gpui::rgba(0x0022ff26)));
                    }
                    run.color = theme_color_or(ThemeColor::FocusRing, gpui::rgba(0x0022ffa3));
                    run.underline = Some(gpui::UnderlineStyle {
                        thickness: scaled(window, 1.),
                        color: Some(theme_color_or(ThemeColor::FocusRing, gpui::rgba(0x0022ff80))),
                        ..Default::default()
                    });
                    ranges.push(range.clone());
                    links.push(link.clone());
                }
            }
            runs.push(run);
            offset = range.end;
        }
        if offset < row.text.len() {
            runs.push(base.to_run(row.text.len() - offset));
        }
        let text = StyledText::new(row.text.clone()).with_runs(runs);
        let layout = text.layout().clone();
        let row_id = &self.text_ids[index];
        let owner = LinkOwner { reader: cx.weak_entity(), row: row_id.downgrade() };
        let controls = self.links[index]
            .iter()
            .zip(&ranges)
            .zip(&links)
            .map(|((identity, range), target)| {
                link_control(
                    identity,
                    range.clone(),
                    target.clone(),
                    &row.text,
                    &layout,
                    &owner,
                    cx,
                )
            })
            .collect::<Vec<_>>();
        let body = if links.is_empty() {
            text.into_any_element()
        } else {
            InteractiveText::new(("release-note", row_id.entity_id()), text)
                .on_click(ranges, move |i, _, cx| links[i].open(&owner, cx))
                .into_any_element()
        };
        div()
            .relative()
            .flex()
            .flex_col()
            .w_full()
            .flex_none()
            .pl(ui(20.))
            .child(div().absolute().top_0().left_0().w(ui(20.)).text_center().child("•"))
            .child(
                host_text::element_with_value(
                    body,
                    row.text.clone(),
                    accessibility_text_ids(row_id.entity_id()).0,
                    false,
                    false,
                )
                .flex()
                .flex_col()
                .w_full()
                .flex_none()
                .children(controls),
            )
    }
}

// Keyboard and VoiceOver activate the same target as a pointer click. The native text
// layout supplies the bounds after wrapping, without inserting boxes into the paragraph.
fn link_control(
    identity: &Entity<FocusHandle>,
    range: Range<usize>,
    target: Link,
    text: &SharedString,
    layout: &TextLayout,
    owner: &LinkOwner,
    cx: &Context<Content>,
) -> impl IntoElement + use<> {
    use gpui::accesskit::{Action, Node, Rect, Role};
    let focus = identity.read(cx).clone();
    let id = accessibility_text_ids(identity.entity_id()).0;
    let layout = layout.clone();
    let label = text[range.clone()].to_owned();
    let owner = owner.clone();
    let keyboard_owner = owner.clone();
    let keyboard_target = target.clone();
    div()
        .id(("release-link", identity.entity_id()))
        .absolute()
        .top_0()
        .left_0()
        .w(gpui::px(0.))
        .h_full()
        .track_focus(&focus)
        .on_key_down(move |event, _, cx| {
            if event.keystroke.key == "enter" && !event.keystroke.modifiers.modified() {
                keyboard_target.open(&keyboard_owner, cx);
                cx.stop_propagation();
            }
        })
        .child(gpui::canvas(
            move |_, window, _| {
                let (Some(start), Some(end)) =
                    (layout.position_for_index(range.start), layout.position_for_index(range.end))
                else {
                    return;
                };
                let (left, right) = if start.y == end.y {
                    (start.x.min(end.x), start.x.max(end.x))
                } else {
                    (layout.bounds().left(), layout.bounds().right())
                };
                let bounds = gpui::Bounds::from_corners(
                    gpui::point(left, start.y),
                    gpui::point(right, end.y + layout.line_height()),
                )
                .intersect(&window.content_mask().bounds);
                let mut node = Node::new(Role::Link);
                node.set_label(label.clone());
                if let Link::Web(url) = &target {
                    node.set_url(url.as_str());
                }
                node.set_bounds(Rect::new(
                    bounds.left().to_f64(),
                    bounds.top().to_f64(),
                    bounds.right().max(bounds.left()).to_f64(),
                    bounds.bottom().max(bounds.top()).to_f64(),
                ));
                node.add_action(Action::Focus);
                node.add_action(Action::Click);
                let focused = focus.is_focused(window);
                window.insert_accessibility_node(
                    id,
                    node,
                    focused,
                    Some(Rc::new(move |request, window, cx| match request.action {
                        Action::Click => target.open(&owner, cx),
                        Action::Focus if owner.row.upgrade().is_some() => focus.focus(window),
                        _ => {}
                    })),
                );
            },
            |_, _, _, _| {},
        ))
}

impl Render for Content {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.text_ids.is_empty() {
            let retired_link =
                self.links.iter().flatten().any(|link| link.read(cx).is_focused(window));
            let disabled_page_button =
                self.page_buttons.iter().enumerate().any(|(index, button)| {
                    button.as_ref().is_some_and(|b| b.read(cx).focused(window))
                        && ((index == 0 && self.page == 0)
                            || (index == 1 && self.page + 1 == self.document.pages.len()))
                });
            if retired_link || disabled_page_button {
                self.focus.focus(window);
            }
            self.links.clear();
        }
        let page = &self.document.pages[self.page];
        let continued = (page.rows.start != page.heading).then_some(page.heading);
        let count = page.rows.len() + usize::from(continued.is_some());
        self.text_ids.resize_with(count, || cx.new(|_| ()));
        self.links.resize_with(count, Vec::new);
        let mut notes = div()
            .flex()
            .flex_col()
            .flex_none()
            .gap(ui(8.))
            .w(ui(480.))
            .max_w_full()
            .letter_spacing(scaled(window, 0.14));
        for (index, row) in continued.into_iter().chain(page.rows.clone()).enumerate() {
            let row = &self.document.rows[row];
            let count = row.marks.iter().filter(|(_, m)| matches!(m, Mark::Link(_))).count();
            self.links[index].resize_with(count, || cx.new(|cx| cx.focus_handle().tab_stop(true)));
            notes = notes.child(if row.heading {
                host_text::element(
                    row.text.clone(),
                    accessibility_text_ids(self.text_ids[index].entity_id()).0,
                    true,
                    false,
                )
                .text_color(theme_color_or(ThemeColor::Text, gpui::black().alpha(0.8)))
                .when(index != 0, |heading| heading.mt(ui(28.)))
            } else {
                self.bullet(row, index, window, cx)
            });
        }
        let title_id = accessibility_text_ids(cx.entity_id()).0;
        div()
            .track_focus(&self.focus)
            .size_full()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme_color_or(ThemeColor::ControlBackground, gpui::white()))
            .font_family(UI_FONT_FAMILY)
            .font_weight(FontWeight::MEDIUM)
            .text_size(ui(14.))
            .line_height(ui(20.))
            .text_color(theme_color_or(ThemeColor::TextSecondary, gpui::black().alpha(0.64)))
            .child(
                div()
                    .h(ui(44.))
                    .min_h(gpui::px(44.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .px(ui(16.))
                    .window_control_area(gpui::WindowControlArea::Drag)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::section_title_color(window.is_window_active()))
                    .child(host_text::element("What's new".into(), title_id, true, false)),
            )
            .child(
                div()
                    .relative()
                    .min_h_0()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .id("release-notes-scroll")
                            .flex_1()
                            .min_h_0()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .overflow_y_scroll()
                            .track_scroll(&self.scrollbars.read(cx).handle())
                            .p(ui(16.))
                            .child(notes),
                    )
                    .child(Scrollbars::overlay(&self.scrollbars)),
            )
            .when(self.document.pages.len() > 1, |pane| pane.child(self.page_controls(cx)))
    }
}

#[cfg(test)]
mod tests;
