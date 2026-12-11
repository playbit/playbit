use super::{Content, Link, Mark, Row, theme, ui};
use crate::ui::desktop::controls::{Control, Kind, Properties};
use gpui::{Context, Entity, div, prelude::*};
use std::{ops::Range, rc::Rc};

// Leave space for the sidebar in the window's 1024-node semantic tree. Even a 4 KiB
// bullet made entirely of the shortest supported links fits with its release heading.
const PAGE_NODES: usize = 384;
pub(super) const PAGE_TEXT_BYTES: usize = gpui::MAX_ACCESSIBILITY_TEXT_BYTES / 2;

#[derive(Clone, Copy, Default)]
struct PageSize {
    nodes: usize,
    text_bytes: usize,
}

impl PageSize {
    fn with_row(mut self, row: &Row) -> Self {
        self.nodes += 1;
        self.text_bytes += row.text.len();
        for (range, mark) in &row.marks {
            if let Mark::Link(link) = mark {
                self.nodes += 1;
                self.text_bytes += range.len(); // The link repeats its label from the paragraph.
                if let Link::Web(url) = link {
                    self.text_bytes += url.len();
                }
            }
        }
        self
    }

    fn fits(self) -> bool {
        self.nodes <= PAGE_NODES && self.text_bytes <= PAGE_TEXT_BYTES
    }
}

pub(super) struct Page {
    pub heading: usize,
    pub rows: Range<usize>,
}

pub(super) fn paginate(rows: &[Row]) -> Vec<Page> {
    let mut pages = Vec::new();
    let mut start = 0;
    let mut page_heading = 0;
    let mut index = 0;
    let mut used = PageSize::default();
    for release in rows.chunk_by(|_, next| !next.heading) {
        let heading = index;
        // A release normally fits on one page. Keep its heading with its bullets.
        if used.nodes > 0 && !release.iter().fold(used, PageSize::with_row).fits() {
            pages.push(Page { heading: page_heading, rows: start..index });
            start = index;
            page_heading = heading;
            used = PageSize::default();
        }
        for row in release {
            let next = used.with_row(row);
            if !next.fits() {
                pages.push(Page { heading: page_heading, rows: start..index });
                start = index;
                page_heading = heading;
                // Long lists continue under a copy of the same release heading.
                used = PageSize::default().with_row(&release[0]).with_row(row);
            } else {
                used = next;
            }
            index += 1;
        }
    }
    pages.push(Page { heading: page_heading, rows: start..index });
    pages
}

impl Content {
    pub(super) fn page_controls(&mut self, cx: &mut Context<Self>) -> gpui::Div {
        let mut bar = div().h(ui(40.)).flex_none().flex().items_center().gap(ui(8.)).px(ui(16.));
        for (slot, label, disabled) in [
            (0, "Newer releases", self.page == 0),
            (1, "Older releases", self.page + 1 == self.document.pages.len()),
        ] {
            let theme = theme::theme();
            let properties = Properties {
                kind: Kind::Button(playbit_api::ui::ButtonStyle::Default),
                label,
                disabled,
                theme: &theme,
            };
            let reader = cx.weak_entity();
            let button: &Entity<Control> = self.page_buttons[slot].get_or_insert_with(|| {
                cx.new(|cx| {
                    Control::new(
                        0,
                        properties,
                        Rc::new(move |_, cx| {
                            let _ = reader.update(cx, |reader, cx| {
                                reader.page = if slot == 0 {
                                    reader.page.saturating_sub(1)
                                } else {
                                    (reader.page + 1).min(reader.document.pages.len() - 1)
                                };
                                reader.scrollbars.read(cx).handle().set_offset(Default::default());
                                reader.retire_page(cx);
                            });
                        }),
                        cx,
                    )
                })
            });
            button.update(cx, |button, cx| button.set(properties, cx));
            bar = bar.child(button.clone());
        }
        bar
    }
}
