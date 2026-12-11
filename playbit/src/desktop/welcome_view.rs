//! New session launcher for recent apps, bundled examples and project creation.
mod project;

use super::*;
use crate::ui::desktop::zoom::length as ui;
use playbit_api::ui::{Theme, ThemeColor as Role};

fn app_row() -> gpui::Div {
    div().flex().flex_wrap().gap(ui(12.))
}

fn heading(text: gpui::Div) -> gpui::Div {
    div()
        .text_size(ui(17.))
        .line_height(ui(24.))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme::color_or(Role::Text, gpui::rgb(0x373737)))
        .child(text)
}

impl Shell {
    fn make_project(&mut self, cx: &mut Context<Self>) {
        if self.making_project {
            return;
        }
        self.making_project = true;
        let paths = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose Project Folder".into()),
        });
        let account = self.account.id;
        let sender = self.send.clone();
        let profile = profile_path();
        cx.spawn(async move |host, cx| {
            let result: Result<(), String> = async {
                let directory = match paths.await {
                    Ok(Ok(Some(mut paths))) if paths.len() == 1 => paths.remove(0),
                    Ok(Ok(None)) => return Ok(()),
                    _ => return Err("Playbit couldn’t select a project folder.".into()),
                };
                let (source, opened) = (directory.clone(), profile.clone());
                let readme = cx
                    .background_executor()
                    .spawn(async move { project::initialize(&opened, &source) })
                    .await?;
                // Show the project now; its first build can take much longer.
                let _ = host.update(cx, |_, cx| cx.reveal_path(&readme));
                let app = cx
                    .background_executor()
                    .spawn(async move { project::add_to_apps(&profile, &directory) })
                    .await?;
                let _ = host.update(cx, |host, _| {
                    // The build was registered for the account and engine that started it.
                    if !host.signing_out
                        && host.account.id == account
                        && host.send.same_worker(&sender)
                    {
                        host.select_registered_app(app);
                    }
                });
                Ok(())
            }
            .await;
            let _ = host.update(cx, |host, cx| {
                // A profile change replaced the shell whose launcher started this.
                if !host.send.same_worker(&sender) {
                    return;
                }
                host.making_project = false;
                if let Err(error) = result {
                    // The shell's own error notice would replace this cause with general advice.
                    crate::ui::desktop::alert::show(
                        crate::ui::desktop::alert::Kind::MakeApp,
                        &error,
                        cx,
                    );
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Nothing is open or selected, so the main area shows this launcher alone.
    pub(super) fn showing_launcher(&self) -> bool {
        !self.whats_new.open
            && self.browser.is_none()
            && self.join_dialog.is_none()
            && !self.trash_open
            && self.personal.is_none()
            && self.opening.is_none()
            && self.invitation.is_none()
            && self.new_session.is_none()
            && self.selected_session_id().is_none()
            && !self.applications.has_selection()
            // Volumes without an open volume shows an empty main area instead.
            && !self.sidebar_volumes
    }

    pub(super) fn welcome_content(
        &mut self,
        window: &Window,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        use crate::ui::desktop::scrollbar::Scrollbars;
        let mut seen_apps = std::collections::BTreeSet::new();
        let recent: Vec<_> = self
            .recent_sessions
            .iter()
            .filter_map(|id| self.sessions.iter().find(|row| row.id == *id))
            .filter(|row| seen_apps.insert((row.app.publisher, row.app.app_id.as_str())))
            .take(session_icons::MAX_RECENT_TILES)
            .cloned()
            .collect();
        let side = (controls::APP_TILE_ICON_POINTS
            * crate::ui::desktop::zoom::factor(cx)
            * window.scale_factor())
        .round() as u32;
        let builds = recent.iter().map(|row| row.resolved_build_id.clone()).collect();
        if self.session_icons.request_tiles(&builds, side) {
            self.load_next_session_icon(cx);
        }
        let mut apps = app_row();
        for (index, row) in recent.iter().enumerate() {
            let id = row.id.clone();
            let weak = cx.weak_entity();
            let control = self.navigation_button(
                format!("recent-{index}"),
                row.app_name.as_deref().unwrap_or("App unavailable"),
                false,
                Rc::new(move |_, cx| {
                    let _ = weak.update(cx, |host, cx| host.open_retained_session(id.clone(), cx));
                }),
                None,
                cx,
            );
            let icon = self.session_icons.tile(&row.resolved_build_id);
            control.update(cx, |control, cx| {
                control.set_app_icon(icon, false, cx);
                control
                    .set_session_style(controls::SessionStyle::AppTile { bundled_icon: None }, cx);
            });
            apps = apps.child(control);
        }
        let mut featured = app_row();
        for example in new_session::EXAMPLES {
            let tile = self.host_callback(
                example.app_id,
                example.name,
                false,
                move |host, cx| {
                    host.show_new_session(
                        new_session::Target::Template { account: host.account.id, example },
                        cx,
                    );
                },
                cx,
            );
            tile.update(cx, |control, cx| {
                control.set_session_style(
                    controls::SessionStyle::AppTile { bundled_icon: Some(example.app_id) },
                    cx,
                );
            });
            featured = featured.child(tile);
        }
        let make = self.host_callback(
            "make-project",
            if self.making_project { "Making an app…" } else { "Make an App…" },
            self.making_project,
            Self::make_project,
            cx,
        );
        make.update(cx, |control, cx| {
            control.set_session_style(controls::SessionStyle::Template, cx)
        });
        let handle = self.welcome_scrollbars.read(cx).handle();
        div()
            .id("new-session-content")
            .flex_1()
            .min_h_0()
            .min_w_0()
            .relative()
            .bg(rgba(theme.color(Role::WindowBackground).0))
            .child(
                div()
                    .id("new-session-scroll")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&handle)
                    .child(
                        div()
                            .p(ui(24.))
                            .flex()
                            .flex_col()
                            .gap(ui(24.))
                            .when(!recent.is_empty(), |v| {
                                v.child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(ui(10.))
                                        .child(heading(self.host_text(
                                            HostText::RecentApps,
                                            "Recent apps",
                                            cx,
                                        )))
                                        .child(apps),
                                )
                            })
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(ui(10.))
                                    .child(heading(self.host_text(
                                        HostText::FeaturedApps,
                                        "Featured apps",
                                        cx,
                                    )))
                                    .child(featured),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(ui(10.))
                                    .pt(ui(20.))
                                    .border_t_1()
                                    .border_color(theme::column_divider_color())
                                    .child(heading(self.host_text(
                                        HostText::Templates,
                                        "Templates",
                                        cx,
                                    )))
                                    .child(make),
                            ),
                    ),
            )
            .child(Scrollbars::overlay(&self.welcome_scrollbars))
    }
}
