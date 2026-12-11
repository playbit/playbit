//! Native schema editor controls and virtualized declaration lists.

use super::super::theme::{column_divider_color, section_title_color};
use super::*;
use crate::{
    runtime::MenuEntry,
    ui::desktop::{UI_FONT_FAMILY, table, zoom},
};
use gpui::prelude::*;
use gpui::{
    Div, Focusable, InteractiveElement, IntoElement, Modifiers, ParentElement, Render, Styled,
    canvas, div, rgba,
};
use playbit_api::ui::{ButtonStyle, CheckState, ThemeColor as Role};
// The editor reserves these IDs for its two lists and two status labels.
const ACCESSIBILITY_BASE: u64 = 1 << 40;
const REVIEW_ACCESSIBILITY_BASE: u64 = ACCESSIBILITY_BASE + (1 << 32);

impl Render for Editor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        zoom::apply(window, cx);
        #[cfg(target_os = "macos")]
        window.set_min_size(minimum_size(cx));
        div()
            .track_focus(&self.focus)
            .key_context("DocdbSchemaEditor")
            .when(self.activity.is_none(), |editor| {
                editor
                    .on_action(cx.listener(|this, _: &New, window, cx| {
                        this.navigate(Navigation::New, window, cx)
                    }))
                    .on_action(cx.listener(|this, _: &Open, window, cx| {
                        this.navigate(Navigation::Open(None), window, cx)
                    }))
                    .on_action(cx.listener(|this, _: &SaveAs, window, cx| {
                        this.review_save(true, None, window, cx)
                    }))
            })
            .when(self.action_available(Action::Save), |editor| {
                editor.on_action(cx.listener(|this, _: &Save, window, cx| {
                    this.activate(Action::Save, 0, window, cx)
                }))
            })
            .when(self.activity.is_none() && self.history.can_undo(), |editor| {
                editor.on_action(
                    cx.listener(|this, _: &TextUndo, window, cx| this.replay(false, window, cx)),
                )
            })
            .when(self.activity.is_none() && self.history.can_redo(), |editor| {
                editor.on_action(
                    cx.listener(|this, _: &TextRedo, window, cx| this.replay(true, window, cx)),
                )
            })
            .capture_key_down(cx.listener(Self::key_down))
            .size_full()
            .flex()
            .flex_col()
            .font_family(UI_FONT_FAMILY)
            .text_size(zoom::length(13.))
            .text_color(color(Role::Text))
            .bg(color(Role::ControlBackground))
            .when(self.review.is_none() || cfg!(target_os = "macos"), |editor| {
                editor.child(self.toolbar(window, cx))
            })
            .child(if self.review.is_some() {
                self.review_view(cx)
            } else {
                self.editor_view(window, cx)
            })
    }
}

impl Editor {
    pub(super) fn filename(&self) -> String {
        self.source
            .as_ref()
            .and_then(|source| source.path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Untitled Schema".into())
    }

    fn toolbar(&mut self, _window: &Window, cx: &mut Context<Self>) -> Div {
        let toolbar = row()
            .flex_none()
            .px(zoom::length(20.))
            .py(zoom::length(12.))
            .bg(color(Role::WindowBackground))
            .border_b_1()
            .border_color(column_divider_color());
        #[cfg(target_os = "macos")]
        let toolbar = super::super::docdb_titlebar::integrate(toolbar, _window, 1.);
        toolbar.when(self.review.is_none(), |toolbar| {
            toolbar.child(
                row()
                    .ml_auto()
                    .flex_none()
                    .child(self.button(Action::New, "New", false, cx))
                    .child(self.button(Action::Open, "Open…", false, cx))
                    .child(self.button(Action::SaveAs, "Save As…", false, cx))
                    .child(self.button(Action::Save, "Review and Save…", false, cx)),
            )
        })
    }

    fn editor_view(&mut self, window: &Window, cx: &mut Context<Self>) -> Div {
        let sidebar = div()
            .w(zoom::length(240.))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .border_r_1()
            .border_color(column_divider_color())
            .bg(color(Role::WindowBackground))
            .child(
                row()
                    .px(zoom::length(14.))
                    .py(zoom::length(12.))
                    .child(heading("Types").flex_1())
                    .child(self.button(Action::AddType, "Add Type", false, cx)),
            )
            .child(self.list(List::Types, cx).my(zoom::length(8.)));
        let content = if self.selected_type.is_some() {
            self.details(window, cx)
        } else {
            div().size_full().flex().items_center().justify_center().child(
                div()
                    .text_center()
                    .child(heading("No types"))
                    .child(caption("Add a type or open a DocDB schema.")),
            )
        };
        let footer = self.status_footer();
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(sidebar)
                    .child(div().flex_1().min_w_0().child(content)),
            )
            .child(footer)
    }

    fn status_footer(&self) -> Div {
        let state = self.activity.unwrap_or(if self.dirty {
            "Unsaved changes"
        } else if self.source.is_some() {
            "No changes from saved schema."
        } else {
            "New JSON schema"
        });
        let feedback =
            self.error.as_deref().or_else(|| self.name_error.map(|(_, message)| message));
        let error = feedback.is_some();
        let message = feedback.unwrap_or(state);
        let line_height = zoom::length(18.);
        div()
            .flex_none()
            .px(zoom::length(20.))
            .py(zoom::length(9.))
            .border_t_1()
            .border_color(column_divider_color())
            .text_color(section_title_color(true))
            .when(error, |footer| {
                footer
                    .bg(color(Role::DestructiveBackground).alpha(0.06))
                    .text_color(super::super::theme::error_color(color(Role::DestructivePressed)))
            })
            .child(
                super::super::host_text::element_with_value(
                    message.replace(['\r', '\n'], " "),
                    message.to_owned().into(),
                    gpui::accesskit::NodeId(ACCESSIBILITY_BASE + u64::from(error)),
                    false,
                    true,
                )
                .h(line_height)
                .line_height(line_height)
                .text_size(zoom::length(11.))
                .truncate(),
            )
    }

    pub(super) fn present_review(
        &mut self,
        review: SaveReview,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.review = Some(review);
        self.button(Action::Review(ReviewChoice::Cancel), "Cancel", false, cx).update(
            cx,
            |cancel, cx| {
                cancel.focus(window);
                cancel.show_keyboard_focus_if_focused(window, cx);
            },
        );
        cx.notify();
    }

    fn review_view(&mut self, cx: &mut Context<Self>) -> Div {
        let review = self.review.as_ref().expect("a review is visible");
        let count = review.changes.rows.len();
        let breaking = review.changes.breaking;
        let leaving = review.after.is_some();
        let show_save = count > 0 || leaving || review.save_as;
        let count_label = match count {
            0 => "No changes to review".into(),
            1 => "1 change".into(),
            _ => format!("{count} changes"),
        };
        let breaking_label = if breaking == 1 {
            "1 change is incompatible with existing data".to_owned()
        } else {
            format!("{breaking} changes are incompatible with existing data")
        };
        let title = super::super::host_text::element(
            "Review Schema Changes".into(),
            gpui::accesskit::NodeId(REVIEW_ACCESSIBILITY_BASE),
            true,
            false,
        )
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_size(zoom::length(20.));
        let header = div()
            .flex_none()
            .child(title)
            .when(!cfg!(target_os = "macos"), |header| {
                header.child(
                    div().text_color(section_title_color(true)).truncate().child(self.filename()),
                )
            })
            .child(
                row()
                    .mt(zoom::length(12.))
                    .child(super::super::host_text::element(
                        count_label.into(),
                        gpui::accesskit::NodeId(REVIEW_ACCESSIBILITY_BASE + 1),
                        false,
                        false,
                    ))
                    .when(breaking > 0, |header| {
                        header.child(
                            super::super::host_text::element(
                                breaking_label.into(),
                                gpui::accesskit::NodeId(REVIEW_ACCESSIBILITY_BASE + 2),
                                false,
                                false,
                            )
                            .text_color(
                                super::super::theme::error_color(color(Role::DestructivePressed)),
                            ),
                        )
                    }),
            );
        let list = gpui::list(review.list.clone(), {
            let changes = review.changes.clone();
            move |index, _, _| review_row(index, &changes.rows[index]).into_any_element()
        });
        let replacement_warning = review.replacement.as_ref().map(|destination| {
            let name = destination
                .path
                .file_name()
                .expect("a schema destination has a filename")
                .to_string_lossy();
            let baseline = if self.source.is_some() {
                format!("the version of “{}” you last opened or saved", self.filename())
            } else {
                "an empty schema".into()
            };
            format!(
                "Replacing “{name}”. These changes are relative to {baseline}. Playbit hasn’t \
                 verified compatibility with the file you’re replacing."
            )
        });
        let save = if review.replacement.is_some() {
            "Replace File"
        } else if review.save_as || self.source.is_none() {
            "Save As…"
        } else {
            "Save"
        };
        let dismiss = if show_save { "Cancel" } else { "Close" };
        let bindings = if review.regenerate_bindings { CheckState::On } else { CheckState::Off };
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(zoom::length(12.))
            .p(zoom::length(24.))
            .child(header)
            .when_some(replacement_warning, |review, warning| {
                review.child(
                    super::super::host_text::element(
                        warning.into(),
                        gpui::accesskit::NodeId(REVIEW_ACCESSIBILITY_BASE + 3),
                        false,
                        true,
                    )
                    .flex_none()
                    .rounded(zoom::length(6.))
                    .p(zoom::length(12.))
                    .bg(color(Role::DestructiveBackground).alpha(0.06))
                    .text_color(super::super::theme::error_color(color(Role::DestructivePressed))),
                )
            })
            .child(div().flex_1().min_h_0().when(count > 0, |content| {
                content
                    .rounded(zoom::length(6.))
                    .border_1()
                    .border_color(column_divider_color())
                    .bg(color(Role::PanelBackground))
                    .overflow_hidden()
                    .child(list.size_full())
            }))
            .child(
                row()
                    .flex_none()
                    .when(leaving, |footer| {
                        footer.child(self.button(
                            Action::Review(ReviewChoice::Discard),
                            "Discard Changes",
                            false,
                            cx,
                        ))
                    })
                    .child(div().flex_1())
                    .when(show_save, |footer| {
                        footer.child(self.control(
                            Action::ToggleBindings,
                            "Regenerate Source Bindings",
                            controls::Kind::Checkbox(bindings),
                            false,
                            cx,
                        ))
                    })
                    .child(self.button(Action::Review(ReviewChoice::Cancel), dismiss, false, cx))
                    .when(show_save, |footer| {
                        footer.child(self.button(
                            Action::Review(ReviewChoice::Save),
                            save,
                            false,
                            cx,
                        ))
                    }),
            )
    }

    fn key_down(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.as_str();
        let modifiers = event.keystroke.modifiers;
        match (key, &self.review) {
            ("tab", _) if modifiers == Modifiers::none() || modifiers == Modifiers::shift() => {
                if modifiers.shift {
                    window.focus_prev();
                } else {
                    window.focus_next();
                }
                if self.review.is_none() && self.activity.is_none() {
                    if self.fields_focus.is_focused(window) && self.selected_field.is_none() {
                        self.select(List::Fields, 0, cx);
                    }
                    for input in [&self.type_name, &self.field_key].into_iter().flatten() {
                        if input.read(cx).focus_handle(cx).is_focused(window) {
                            input.update(cx, |input, cx| input.focus_from_tab(window, cx));
                        }
                    }
                }
            }
            ("escape", Some(_)) => self.resolve_review(ReviewChoice::Cancel, window, cx),
            ("up" | "down", Some(review)) if !review.changes.rows.is_empty() => {
                let top = review.list.logical_scroll_top().item_ix;
                let index = if key == "up" {
                    top.saturating_sub(1)
                } else {
                    (top + 1).min(review.changes.rows.len() - 1)
                };
                review.list.scroll_to(gpui::ListOffset { item_ix: index, offset_in_item: px(0.) });
                cx.notify();
            }
            _ => return,
        }
        window.prevent_default();
        cx.stop_propagation();
    }
    fn details(&mut self, window: &Window, cx: &mut Context<Self>) -> Div {
        let (mode, fields) =
            self.declaration().map_or((Mode::Root, 0), |item| (item.mode, item.fields.len()));
        let mode = self.popup(Action::Mode, mode, MODES, cx);
        let field_type = self
            .selected_field
            .and_then(|index| self.declaration()?.fields.get(index))
            .map(|field| field.kind);
        let selected = self.selected_field;
        for list in [List::Types, List::Fields] {
            if let Some(input) = self.input(list) {
                let error = self
                    .name_error
                    .filter(|(invalid, _)| *invalid == list)
                    .map(|(_, message)| message);
                input.update(cx, |input, cx| input.set_validation_error(error, cx));
            }
        }
        let type_header = row()
            .items_end()
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .child(caption("Type name"))
                    .children(self.type_name.clone()),
            )
            .child(div().w(zoom::length(120.)).child(caption("Mode")).child(mode))
            .child(div().child(self.button(Action::RemoveType, "Remove Type", false, cx)));
        let field_header = row()
            .child(heading("Fields").flex_1())
            .when_some(selected, |header, index| {
                header.child(self.button(Action::MoveUp, "Move Up", index == 0, cx)).child(
                    self.button(
                        Action::MoveDown,
                        "Move Down",
                        Some(index) == fields.checked_sub(1),
                        cx,
                    ),
                )
            })
            .child(self.button(Action::AddField, "Add Field", false, cx));
        let columns = table::header(
            [div().child("Field key"), div().child("Field type")],
            table::Column::Name,
            window,
        );
        let fields_panel = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .border_1()
            .border_color(column_divider_color())
            .rounded(zoom::length(6.))
            .overflow_hidden()
            .child(columns)
            .when(fields == 0, |panel| panel.child(caption("No fields yet").p(zoom::length(12.))))
            .child(self.list(List::Fields, cx).my(zoom::length(8.)));
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap(zoom::length(10.))
            .px(zoom::length(20.))
            .py(zoom::length(14.))
            .child(type_header)
            .child(field_header)
            .child(fields_panel)
            .when_some(field_type, |pane, kind| {
                let kind = self.popup(Action::FieldKind, kind, KINDS, cx);
                pane.child(
                    row()
                        .items_end()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(caption("Field key"))
                                .children(self.field_key.clone()),
                        )
                        .child(div().w(zoom::length(150.)).child(caption("Field type")).child(kind))
                        .child(div().child(self.button(
                            Action::RemoveField,
                            "Remove Field",
                            false,
                            cx,
                        ))),
                )
            })
            .child(caption("Changing field order can change how existing data is read."))
    }

    fn list(&self, list: List, cx: &mut Context<Self>) -> impl IntoElement + Styled + use<> {
        let (count, focus, scroll) = match list {
            List::Types => (self.draft.schema.len(), &self.types_focus, &self.types_scroll),
            List::Fields => (
                self.declaration().map_or(0, |declaration| declaration.fields.len()),
                &self.fields_focus,
                &self.fields_scroll,
            ),
        };
        let weak = cx.weak_entity();
        let visible = Rc::new(std::cell::Cell::new(Vec::new()));
        let rendered = visible.clone();
        div()
            .relative()
            .id(match list {
                List::Types => "schema-types",
                List::Fields => "schema-fields",
            })
            .when(count > 0, |list| list.track_focus(focus))
            .when(list == List::Types && self.activity.is_none(), |row| {
                row.key_context("SchemaTypeList")
                    .when(self.type_move_destination(-1).is_some(), |row| {
                        row.on_action(
                            cx.listener(|editor, _: &MoveTypeUp, _, cx| editor.move_type(-1, cx)),
                        )
                    })
                    .when(self.type_move_destination(1).is_some(), |row| {
                        row.on_action(
                            cx.listener(|editor, _: &MoveTypeDown, _, cx| editor.move_type(1, cx)),
                        )
                    })
            })
            .on_drag_move(cx.listener(move |editor, event, window, cx| {
                editor.scroll_drag(list, event, window, cx);
            }))
            .on_key_down(cx.listener(move |editor, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.modifiers.modified() {
                    return;
                }
                let selected = match list {
                    List::Types => editor.selected_type,
                    List::Fields => editor.selected_field,
                };
                let index = match event.keystroke.key.as_str() {
                    "up" => selected.map_or(0, |index| index.saturating_sub(1)),
                    "down" => selected.map_or(0, |index| (index + 1).min(count.saturating_sub(1))),
                    _ => return,
                };
                cx.stop_propagation();
                window.prevent_default();
                if index < count {
                    editor.choose_row(list, index, window, cx);
                }
            }))
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .child(
                gpui::uniform_list("rows", count, move |range, window, cx| {
                    weak.read_with(cx, |editor, _| {
                        let (ids, rows) = range
                            .filter_map(|index| editor.list_row(list, index, &weak, window))
                            .unzip();
                        rendered.set(ids);
                        rows
                    })
                    .unwrap_or_default()
                })
                .track_scroll(scroll.clone())
                .size_full(),
            )
            .child(
                canvas(
                    move |bounds, window, _| {
                        use gpui::accesskit::{Node, NodeId, Rect, Role};
                        let mut node = Node::new(Role::ListBox);
                        node.set_label(match list {
                            List::Types => "Types",
                            List::Fields => "Fields",
                        });
                        node.set_children(visible.take());
                        node.set_bounds(Rect::new(
                            bounds.left().to_f64(),
                            bounds.top().to_f64(),
                            bounds.right().to_f64(),
                            bounds.bottom().to_f64(),
                        ));
                        window.insert_accessibility_node(
                            NodeId(ACCESSIBILITY_BASE + 2 + u64::from(list == List::Fields)),
                            node,
                            false,
                            None,
                        );
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0(),
            )
    }

    fn list_row(
        &self,
        list: List,
        index: usize,
        owner: &gpui::WeakEntity<Self>,
        window: &Window,
    ) -> Option<(gpui::accesskit::NodeId, Div)> {
        use crate::desktop::docdb_icons::Icon;
        let (name, detail, icon, selected, focus, member) = match list {
            List::Types => {
                let item = self.draft.schema.get(index)?;
                (
                    item.name.as_str(),
                    label(MODES, item.mode),
                    Icon::for_mode(item.mode).0,
                    self.selected_type,
                    &self.types_focus,
                    self.draft.member_id(index, None),
                )
            }
            List::Fields => {
                let field = self.declaration()?.fields.get(index)?;
                (
                    field.key.as_str(),
                    label(KINDS, field.kind),
                    Icon::for_field(field.kind).0,
                    self.selected_field,
                    &self.fields_focus,
                    self.draft.member_id(self.selected_type?, Some(index)),
                )
            }
        };
        let id = gpui::accesskit::NodeId(ACCESSIBILITY_BASE + 4 + member as u64);
        let selected = selected == Some(index);
        let active = selected && focus.is_focused(window) && window.is_window_active();
        let accessibility = row_accessibility(
            id,
            format!("{name}, {detail}"),
            (list, index),
            selected,
            self.activity.is_some(),
            focus.clone(),
            owner.clone(),
        );
        let key = div()
            .flex()
            .items_center()
            .gap(zoom::length(5.))
            .min_w_0()
            .flex_1()
            .child(
                div()
                    .w(zoom::length(30.))
                    .flex_none()
                    .flex()
                    .justify_center()
                    .items_center()
                    .child(icon.element(color(if active {
                        Role::MenuSelectionText
                    } else {
                        Role::TextSecondary
                    }))),
            )
            .child(div().min_w_0().flex_1().truncate().child(name.to_owned()));
        let row = table::row_content(
            table::Column::Name,
            key,
            div()
                .min_w_0()
                .flex_1()
                .truncate()
                .when(matches!(list, List::Types), |cell| cell.text_right())
                .child(detail),
            window,
        )
        .child(accessibility)
        .when(selected, |row| {
            let (background, text) = if active {
                (Role::MenuSelection, Role::MenuSelectionText)
            } else {
                (Role::ColumnSelectionInactive, Role::ColumnSelectionInactiveText)
            };
            row.bg(color(background)).text_color(color(text))
        })
        .when(!selected, |row| {
            row.hover(|row| row.bg(color(Role::ColumnSelectionInactive).alpha(0.06)))
        });
        // The drop target paints a square insertion edge above the rounded selection.
        let target = div().id(index).absolute().inset_0().when(
            self.activity.is_none() && super::super::theme::has_custom_palette(),
            |target| {
                let foreground = color(if active { Role::MenuSelectionText } else { Role::Text });
                let press_tint = foreground.alpha(if active { 0.12 } else { 0.16 });
                target.rounded(zoom::length(4.)).active(move |target| target.bg(press_tint))
            },
        );
        let row = row.child(self.row_interactions(target, list, index, name, owner));
        Some((id, div().px(zoom::length(4.)).child(row)))
    }

    pub(super) fn choose_row(
        &mut self,
        list: List,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.activity.is_some() {
            return;
        }
        let (focus, selected) = match list {
            List::Types => (&self.types_focus, self.selected_type),
            List::Fields => (&self.fields_focus, self.selected_field),
        };
        focus.focus(window);
        if selected != Some(index) {
            self.select(list, index, cx);
        }
    }

    fn button(
        &mut self,
        action: Action,
        label: &str,
        disabled: bool,
        cx: &mut Context<Self>,
    ) -> Entity<controls::Control> {
        let style = match action {
            Action::Save | Action::Review(ReviewChoice::Save) => ButtonStyle::Primary,
            Action::Review(ReviewChoice::Discard) => ButtonStyle::Destructive,
            _ => ButtonStyle::Default,
        };
        let button = self.control(action, label, controls::Kind::Button(style), disabled, cx);
        let glyph = match action {
            Action::AddType | Action::AddField => "add",
            Action::MoveUp => "move-up",
            Action::MoveDown => "move-down",
            _ => return button,
        };
        button.update(cx, |button, cx| button.set_navigation_accessory_icon(glyph, cx));
        button
    }

    fn popup<T: Copy + Eq>(
        &mut self,
        action: Action,
        value: T,
        choices: &[(T, &'static str)],
        cx: &mut Context<Self>,
    ) -> Entity<controls::Control> {
        let control = self.control(action, label(choices, value), controls::Kind::Popup, false, cx);
        let items: Vec<_> = choices
            .iter()
            .enumerate()
            .map(|(index, (choice, label))| MenuEntry::Action {
                icon: None,
                id: index as u32,
                label: (*label).into(),
                checked: Some(*choice == value),
                disabled: false,
                destructive: false,
            })
            .collect();
        control.update(cx, |control, cx| {
            control.set_popup_items(&items, cx);
            if action == Action::FieldKind {
                control.set_popup_above();
            }
        });
        control
    }

    fn control(
        &mut self,
        action: Action,
        label: &str,
        kind: controls::Kind,
        disabled: bool,
        cx: &mut Context<Self>,
    ) -> Entity<controls::Control> {
        let theme = super::super::theme();
        let properties = controls::Properties {
            kind,
            label,
            disabled: disabled || !self.action_available(action),
            theme: &theme,
        };
        let owner = cx.weak_entity();
        let window_handle = self.window;
        let activate: controls::Activate = Rc::new(move |item, cx| {
            let owner = owner.clone();
            cx.defer(move |cx| {
                let _ = window_handle.update(cx, |_, window, cx| {
                    let _ = owner.update(cx, |editor, cx| {
                        editor.activate(action, item, window, cx);
                    });
                });
            });
        });
        let control = self.controls.entry(action).or_insert_with(|| {
            cx.new(|cx| {
                let control = controls::Control::new(0, properties, activate.clone(), cx);
                match action {
                    Action::Mode => control.accessibility_label("Mode".into()),
                    Action::FieldKind => control.accessibility_label("Field type".into()),
                    _ => control,
                }
            })
        });
        control.update(cx, |control, cx| {
            control.set(properties, cx);
            control.set_activation(activate);
        });
        control.clone()
    }

    fn action_available(&self, action: Action) -> bool {
        match action {
            Action::Review(ReviewChoice::Discard) => {
                self.review.as_ref().is_some_and(|review| review.after.is_some())
            }
            Action::ToggleBindings | Action::Review(_) => self.review.is_some(),
            Action::Save => self.activity.is_none() && self.dirty,
            _ => self.activity.is_none(),
        }
    }

    fn activate(&mut self, action: Action, item: u32, window: &mut Window, cx: &mut Context<Self>) {
        if !self.action_available(action) {
            return;
        }
        match action {
            Action::New => self.navigate(Navigation::New, window, cx),
            Action::Open => self.navigate(Navigation::Open(None), window, cx),
            Action::Save => self.review_save(false, None, window, cx),
            Action::SaveAs => self.review_save(true, None, window, cx),
            Action::AddType => self.add_type(window, cx),
            Action::RemoveType => self.remove_type(window, cx),
            Action::AddField => self.add_field(window, cx),
            Action::RemoveField => self.remove_field(window, cx),
            Action::MoveUp => self.move_field(-1, cx),
            Action::MoveDown => self.move_field(1, cx),
            Action::Mode => {
                if let Some(&(mode, _)) = MODES.get(item as usize) {
                    self.set_mode(mode, cx);
                }
            }
            Action::FieldKind => {
                if let Some(&(kind, _)) = KINDS.get(item as usize) {
                    self.set_kind(kind, cx);
                }
            }
            Action::ToggleBindings => {
                if let Some(review) = &mut self.review {
                    review.regenerate_bindings = !review.regenerate_bindings;
                    cx.notify();
                }
            }
            Action::Review(choice) => self.resolve_review(choice, window, cx),
        }
    }
}

fn review_row(index: usize, change: &review::Change) -> Div {
    let id = REVIEW_ACCESSIBILITY_BASE + 4 + index as u64;
    let description = change.description.clone();
    let warning = if change.breaking { ", breaking change" } else { "" };
    let accessibility = format!("{}, {}{warning}", change.declaration, change.description);
    div()
        .px(zoom::length(14.))
        .py(zoom::length(8.))
        .border_b_1()
        .border_color(column_divider_color())
        .child(
            row()
                .items_start()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(super::super::host_text::element_with_value(
                            description,
                            accessibility.into(),
                            gpui::accesskit::NodeId(id),
                            false,
                            false,
                        ))
                        .child(
                            div()
                                .text_size(zoom::length(11.))
                                .text_color(section_title_color(true))
                                .child(change.declaration.as_ref().to_owned()),
                        ),
                )
                .when(change.breaking, |row| {
                    row.child(
                        div()
                            .flex_none()
                            .text_color(super::super::theme::error_color(color(
                                Role::DestructivePressed,
                            )))
                            .child("Breaking"),
                    )
                }),
        )
}

fn row_accessibility(
    id: gpui::accesskit::NodeId,
    label: String,
    (list, index): (List, usize),
    selected: bool,
    disabled: bool,
    focus: FocusHandle,
    owner: gpui::WeakEntity<Editor>,
) -> impl IntoElement {
    use gpui::accesskit::{Action, ActionRequest, Node, Rect, Role};

    canvas(
        move |bounds, window, _| {
            let mut node = Node::new(Role::ListBoxOption);
            node.set_label(label);
            node.set_selected(selected);
            node.set_bounds(Rect::new(
                bounds.left().to_f64(),
                bounds.top().to_f64(),
                bounds.right().to_f64(),
                bounds.bottom().to_f64(),
            ));
            if disabled {
                node.set_disabled();
            } else {
                node.add_action(Action::Click);
                node.add_action(Action::Focus);
            }
            window.insert_accessibility_node(
                id,
                node,
                selected && focus.is_focused(window),
                Some(Rc::new(move |request: &ActionRequest, window, cx| {
                    if matches!(request.action, Action::Click | Action::Focus) {
                        let _ = owner.update(cx, |editor, cx| {
                            editor.choose_row(list, index, window, cx);
                        });
                    }
                })),
            );
        },
        |_, _, _, _| {},
    )
    .absolute()
    .inset_0()
}

fn row() -> Div {
    div().flex().items_center().gap(zoom::length(8.))
}

fn heading(text: &'static str) -> Div {
    div().font_weight(gpui::FontWeight::SEMIBOLD).child(text)
}

fn caption(text: &'static str) -> Div {
    div().text_size(zoom::length(11.)).text_color(section_title_color(true)).child(text)
}

fn color(role: Role) -> gpui::Hsla {
    rgba(super::super::theme().color(role).0).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::accesskit::{Live, NodeId};

    #[gpui::test]
    fn error_footer_preserves_layout(cx: &mut gpui::TestAppContext) {
        cx.update(show);
        let handle = cx.update(|cx| window_handle(cx).expect("schema editor opened"));
        handle
            .update(cx, |editor, window, cx| {
                editor.add_type(window, cx);
                editor.add_field(window, cx);
            })
            .expect("add a field");

        let bounds = |cx: &mut gpui::TestAppContext, value: Option<&str>| {
            cx.run_until_parked();
            handle
                .update(cx, |_, window, _| {
                    let footer = window.accessibility_nodes_for_test().find_map(|(id, node)| {
                        (id == NodeId(ACCESSIBILITY_BASE + 1)).then_some(node)
                    });
                    let remove = window
                        .accessibility_nodes_for_test()
                        .find(|(_, node)| node.label() == Some("Remove Field"))
                        .expect("remove field button")
                        .1;
                    assert_eq!(footer.and_then(|node| node.value()), value);
                    assert_eq!(footer.and_then(|node| node.live()), value.map(|_| Live::Polite));
                    remove.bounds().expect("remove field bounds")
                })
                .expect("footer and details layout")
        };

        let normal = bounds(cx, None);
        handle
            .update(cx, |editor, _, cx| editor.rename(List::Fields, "", cx))
            .expect("reject an empty field key");
        assert_eq!(bounds(cx, Some("Enter a field key.")), normal);

        handle
            .update(cx, |editor, window, cx| {
                let (_, input) = window
                    .accessibility_nodes_for_test()
                    .find(|(_, node)| node.label() == Some("Field key"))
                    .expect("Field key input");
                assert_eq!(input.invalid(), Some(gpui::accesskit::Invalid::True));
                assert_eq!(input.description(), Some("Enter a field key."));
                editor.normalize_name(List::Fields, cx);
            })
            .expect("inspect field validation");
        assert_eq!(bounds(cx, None), normal);

        let long_error = format!("Could not save schema.\n{}", "File details. ".repeat(100));
        handle
            .update(cx, |editor, _, cx| {
                editor.error = Some(long_error.clone());
                cx.notify();
            })
            .expect("show a long file error");
        assert_eq!(bounds(cx, Some(&long_error)), normal);
    }
}
