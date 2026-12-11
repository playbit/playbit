//! The account's trash uses the same entry browser and inspector as a listed volume.
use super::*;
use crate::desktop::theme::color_or as theme_color_or;
use crate::ui::desktop::scrollbar::Scrollbars;
use crate::ui::desktop::zoom::{length as ui, scaled};
use playbit_api::ui::ThemeColor;

pub(in crate::desktop) const RETENTION_NOTE: &str =
    "Playbit automatically deletes volumes after 30 days in the Trash.";
const PAGE_SIZE: usize = 256;

/// Native menus, prompts and pointer presses can outlive a worker connection.
#[derive(Clone)]
pub(in crate::desktop) struct ActionTarget {
    pub(in crate::desktop) volume: Id,
    account: Id,
    sender: RequestSender,
    epoch: u64,
}

impl ActionTarget {
    pub(in crate::desktop) fn new(host: &Shell, volume: Id) -> Self {
        Self {
            volume,
            account: host.account.id,
            sender: host.send.clone(),
            epoch: host.send.gate().epoch(),
        }
    }

    pub(in crate::desktop) fn current(&self, host: &Shell) -> bool {
        self.account == host.account.id
            && self.sender.same_worker(&host.send)
            && self.sender.gate().accepts(self.epoch)
            && !host.signing_out
    }

    pub(in crate::desktop) fn send(&self, host: &mut Shell, request: Request) {
        if self.current(host) {
            host.error =
                self.sender.enqueue_at(self.epoch, request).err().unwrap_or_default().into();
        }
    }
}

#[derive(Clone, gpui::IntoElement)]
pub(in crate::desktop) struct Column {
    title: gpui::accesskit::NodeId,
    rows: Vec<Entity<controls::Control>>,
    bars: Entity<Scrollbars>,
    paging: Option<[Entity<controls::Control>; 2]>,
    pub(in crate::desktop) restore: Option<Entity<controls::Control>>,
}

impl gpui::RenderOnce for Column {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let list = div()
            .id("trashed-volumes")
            .flex_1()
            .min_h_0()
            .px(ui(4.))
            .overflow_y_scroll()
            .track_scroll(&self.bars.read(cx).handle())
            .child(controls::virtual_rows(self.rows, scaled(window, 32.), px(0.)));
        div()
            .debug_selector(|| "trash-column".into())
            .w(ui(240.))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .horizontal_focus_reveal_scope()
            .bg(theme_color_or(ThemeColor::WindowBackground, gpui::rgb(0xececec)))
            .border_r_1()
            .border_color(theme::column_divider_color())
            .child(
                div()
                    .h(ui(44.))
                    .flex_none()
                    .window_control_area(gpui::WindowControlArea::Drag)
                    .flex()
                    .items_center()
                    .gap(ui(6.))
                    .px(ui(12.))
                    .text_size(ui(14.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme::section_title_color(window.is_window_active()))
                    .child(
                        gpui::svg()
                            .path("volume-trash")
                            .size(ui(16.))
                            .text_color(theme::section_title_color(window.is_window_active())),
                    )
                    .child(host_text::element("Trash".into(), self.title, true, false)),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(list)
                    .child(Scrollbars::overlay(&self.bars)),
            )
            .when_some(self.paging, |column, buttons| {
                column.child(
                    div()
                        .h(ui(32.))
                        .flex_none()
                        .px(ui(6.))
                        .flex()
                        .items_center()
                        .justify_between()
                        .children(buttons),
                )
            })
    }
}

impl Shell {
    pub(in crate::desktop) fn select_trashed_volume(
        &mut self,
        index: usize,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.select_volume(self.trashed_volumes[index].clone(), cx) {
            return false;
        }
        self.trash_open = true;
        self.applications.trash_page = index / PAGE_SIZE;
        true
    }

    pub(in crate::desktop) fn shows_trash_row(&self) -> bool {
        self.trash_open || !self.trashed_volumes.is_empty()
    }

    pub(in crate::desktop) fn trash_sidebar_row(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<controls::Control> {
        let row = self.application_row(
            0,
            Row {
                key: "application-trash".into(),
                target: Target::Trash,
                selected: self.trash_open,
            },
            "Trash",
            Some("volume-trash"),
            !self.trash_open || self.browser.is_none(),
            cx,
        );
        row.update(cx, |row, cx| {
            row.set_navigation_detail(&self.trashed_volumes.len().to_string(), cx)
        });
        row
    }

    pub(in crate::desktop) fn trash_panel(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let count = self.trashed_volumes.len();
        let last = count.saturating_sub(1) / PAGE_SIZE;
        self.applications.trash_page = self.applications.trash_page.min(last);
        let page = self.applications.trash_page;
        let start = page * PAGE_SIZE;
        let selected = self.browser.as_ref().map(|browser| browser.read(cx).volume.id);
        let bars = self
            .applications
            .trash_scrolling
            .get_or_insert_with(|| cx.new(|_| Scrollbars::new(false)))
            .clone();
        let mut rows = Vec::new();
        for index in start..(start + PAGE_SIZE).min(count) {
            let volume = &self.trashed_volumes[index];
            let (id, name) = (volume.id, volume.name.clone());
            rows.push(self.application_row(
                1,
                Row {
                    key: format!("application-trash-{id}"),
                    target: Target::TrashedVolume(id),
                    selected: selected == Some(id),
                },
                &name,
                Some("volume-cell"),
                true,
                cx,
            ));
        }
        let paging = (last > 0).then(|| {
            [
                ("previous-trash-page", "Previous Page", page.checked_sub(1)),
                ("next-trash-page", "Next Page", (page < last).then_some(page + 1)),
            ]
            .map(|(key, title, target)| {
                let bars = bars.clone();
                self.host_callback(
                    key,
                    title,
                    target.is_none(),
                    move |host, cx| {
                        if let Some(target) = target {
                            host.applications.trash_page = target;
                            bars.read(cx).handle().set_offset(Default::default());
                        }
                    },
                    cx,
                )
            })
        });
        let column = Column {
            title: self.application_text_id("trash-heading", cx),
            rows,
            bars,
            paging,
            restore: selected.map(|volume| self.trash_restore_button(volume, cx)),
        };
        // The sidebar owns its fixed width. Give both preview states the exact
        // remaining viewport, independent of the intrinsic width of their text.
        let frame = div().relative().flex_1().min_w_0().h_full();
        let panel = div().absolute().inset_0().flex().flex_col();
        if let Some(browser) = &self.browser {
            browser.update(cx, |browser, _| browser.trash = Some(column));
            return frame.child(panel.child(browser.clone()));
        }
        let height = browser::upper_height(window, false, cx);
        frame.child(
            panel
                .bg(theme_color_or(ThemeColor::WindowBackground, gpui::rgb(0xececec)))
                .child(div().h(ui(height)).flex_none().flex().child(column))
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(theme_color_or(ThemeColor::PanelBackground, gpui::rgb(0xf6f6f6)))
                        .border_t_1()
                        .border_color(theme::column_divider_color())
                        .child(
                            self.application_text("trash-retention", RETENTION_NOTE, cx)
                                .text_size(ui(14.))
                                .text_color(theme_color_or(
                                    ThemeColor::TextSecondary,
                                    gpui::rgba(0x00000070),
                                )),
                        ),
                ),
        )
    }

    fn trash_restore_button(
        &mut self,
        volume: Id,
        cx: &mut Context<Self>,
    ) -> Entity<controls::Control> {
        let target = ActionTarget::new(self, volume);
        if self.applications.restore_target.as_ref().is_none_or(|previous| {
            previous.volume != volume
                || previous.account != target.account
                || previous.epoch != target.epoch
                || !previous.sender.same_worker(&target.sender)
        }) {
            if let Some(old) = self.host_controls.remove("restore-volume") {
                old.update(cx, |control, _| control.retire());
            }
            self.applications.restore_target = Some(target.clone());
        }
        self.host_callback(
            "restore-volume",
            "Restore",
            !target.current(self),
            move |host, cx| {
                if host.trash_open
                    && host
                        .browser
                        .as_ref()
                        .is_some_and(|browser| browser.read(cx).volume.id == volume)
                {
                    target.send(host, Request::RestoreVolume { volume });
                }
            },
            cx,
        )
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    reason = "The UI fixture validates the selected volume and issued command."
)]
mod tests {
    use super::*;

    #[gpui::test]
    fn trash_sidebar_opens_contents_and_restores_the_selected_volume(
        cx: &mut gpui::TestAppContext,
    ) {
        let (host, window, requests, responses) = test_support::host_with_responses(cx);
        let volume = crate::store::Volume {
            id: Id::from_bytes([3; 16]),
            owner: Id::from_bytes([1; 16]),
            name: "Sunday Game Club".into(),
            personal: true,
            share_key_with_service: true,
        };
        host.update(cx, |host, _| host.sidebar_volumes = true);
        let mut status = WorkerResponse::new(Ok(()));
        status.status_volumes = Some(Vec::new());
        status.trashed_volumes = vec![volume.clone()];
        responses.try_send(status).unwrap();
        cx.run_until_parked();
        window
            .update(cx, |host, window, cx| {
                host.navigation_controls["application-trash"].read(cx).focus(window);
            })
            .unwrap();
        test_support::press(window, "enter", cx);
        host.read_with(cx, |host, _| {
            assert!(host.trash_open && host.browser.is_none());
        });
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        let assert_full_preview = |visual: &mut gpui::VisualTestContext| {
            let left = visual.debug_bounds("trash-column").unwrap().left().to_f64();
            visual.update(|window, _| {
                let note = window
                    .accessibility_nodes_for_test()
                    .find_map(|(_, node)| {
                        (node.value() == Some(RETENTION_NOTE)).then(|| node.bounds().unwrap())
                    })
                    .unwrap();
                let right = window.viewport_size().width.to_f64();
                assert!(
                    ((note.x0 + note.x1) - (left + right)).abs() <= 2.,
                    "expected centered retention note across {left}..{right}, found {note:?}"
                );
            });
        };
        assert_full_preview(&mut visual);
        test_support::press(window, "right", cx);
        assert_full_preview(&mut visual);
        host.read_with(cx, |host, cx| {
            assert_eq!(host.browser.as_ref().unwrap().read(cx).volume.id, volume.id);
            assert!(!host.navigation_controls.contains_key(&format!("volume-{}", volume.id)));
        });
        let (old_button, position) = window
            .update(cx, |_, window, _| {
                let (id, bounds) = window
                    .accessibility_nodes_for_test()
                    .find_map(|(id, node)| {
                        (node.label() == Some("Restore")).then(|| (id, node.bounds().unwrap()))
                    })
                    .unwrap();
                (
                    id,
                    gpui::point(
                        px(((bounds.x0 + bounds.x1) / 2.) as f32),
                        px(((bounds.y0 + bounds.y1) / 2.) as f32),
                    ),
                )
            })
            .unwrap();
        visual.simulate_mouse_down(position, gpui::MouseButton::Left, Default::default());
        host.update(cx, |host, cx| {
            host.account.id = Id::from_bytes([4; 16]);
            cx.notify();
        });
        cx.run_until_parked();
        window
            .update(cx, |_, window, _| {
                assert!(
                    window
                        .accessibility_nodes_for_test()
                        .any(|(id, node)| id != old_button && node.label() == Some("Restore"))
                );
            })
            .unwrap();
        visual.simulate_mouse_up(position, gpui::MouseButton::Left, Default::default());
        test_support::focus_button(window, "restore-volume", cx);
        test_support::press(window, "enter", cx);
        let mut read_entries = false;
        let mut restores = 0;
        while let Ok(message) = requests.try_recv() {
            if let Message::Request(queued) = message {
                match queued.request {
                    Request::RestoreVolume { volume: id } if id == volume.id => restores += 1,
                    Request::DirectoryEntries { volume: id, .. } if id == volume.id => {
                        read_entries = true
                    }
                    _ => {}
                }
            }
        }
        assert!(read_entries);
        assert_eq!(restores, 1, "only the new account's own activation can restore");
        let mut status = WorkerResponse::new(Ok(()));
        status.status_volumes = Some(vec![volume.clone()]);
        responses.try_send(status).unwrap();
        cx.run_until_parked();
        host.read_with(cx, |host, _| {
            assert!(host.browser.is_none() && host.trashed_volumes.is_empty());
            assert_eq!(host.volumes, [volume]);
        });
    }
}
