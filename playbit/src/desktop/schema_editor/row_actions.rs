//! List gestures are scoped to the document and list that supplied their row indices.
use super::*;
use crate::desktop::theme::{color as theme_color, color_or as theme_color_or};
use crate::{
    docdb_schema::Schema,
    runtime::{MenuEntry, MenuGlyph},
    ui::desktop::{popup, table, zoom},
};
use gpui::{
    Div, DragMoveEvent, MouseButton, MouseDownEvent, Stateful, WeakEntity, div, prelude::*,
};
use playbit_api::ui::ThemeColor;
use std::sync::Weak;

#[derive(Clone)]
pub(super) struct RowTarget {
    // Edits use Arc::make_mut on the schema, invalidating outstanding row targets.
    schema: Weak<Schema>,
    declaration: Option<usize>,
    index: usize,
}

impl RowTarget {
    fn current(&self, editor: &Editor, list: List) -> bool {
        editor.activity.is_none()
            && self.schema.ptr_eq(&Arc::downgrade(&editor.draft.schema))
            && match list {
                List::Types => self.declaration.is_none(),
                List::Fields => {
                    self.declaration.is_some() && self.declaration == editor.selected_type
                }
            }
    }
}

struct DragLabel {
    text: String,
    cursor_offset: gpui::Point<gpui::Pixels>,
}

impl gpui::Render for DragLabel {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
        // GPUI anchors the drag view at the source row's origin. Offset the label
        // by the grab position so its leading edge follows the pointer.
        div().child(
            div()
                .relative()
                .left(self.cursor_offset.x)
                .top(self.cursor_offset.y)
                .debug_selector(|| "schema-drag-label".into())
                .px(zoom::length(8.))
                .rounded(zoom::length(4.))
                .bg(theme_color_or(ThemeColor::ControlBackground, gpui::white()))
                .when(crate::desktop::theme::has_custom_palette(), |v| {
                    v.text_color(theme_color(ThemeColor::Text))
                })
                .shadow_sm()
                .text_size(zoom::length(11.))
                .child(self.text.clone()),
        )
    }
}

impl Editor {
    pub(super) fn row_interactions(
        &self,
        row: Stateful<Div>,
        list: List,
        index: usize,
        name: &str,
        owner: &WeakEntity<Self>,
    ) -> Stateful<Div> {
        if self.activity.is_some() {
            return row;
        }
        let target = RowTarget {
            schema: Arc::downgrade(&self.draft.schema),
            declaration: match list {
                List::Types => None,
                List::Fields => self.selected_type,
            },
            index,
        };
        let label = name.to_owned();
        let select = owner.clone();
        let menu = owner.clone();
        let drop = owner.clone();
        let menu_target = target.clone();
        row.on_click(move |_, window, cx| {
            let _ = select.update(cx, |editor, cx| editor.choose_row(list, index, window, cx));
        })
        .on_any_mouse_down(move |event, window, cx| {
            if event.button == MouseButton::Right
                || event.button == MouseButton::Left && event.modifiers.control
            {
                let _ = menu.update(cx, |editor, cx| {
                    editor.row_menu(list, &menu_target, event, window, cx)
                });
            }
        })
        .on_drag(target.clone(), move |_, cursor_offset, _, cx| {
            cx.new(|_| DragLabel { text: label.clone(), cursor_offset })
        })
        .drag_over::<RowTarget>(move |style, source, _, _| {
            if source.declaration != target.declaration
                || !source.schema.ptr_eq(&target.schema)
                || source.index == index
            {
                return style;
            }
            let line = if source.index < index { style.border_b_2() } else { style.border_t_2() };
            line.border_color(theme_color_or(ThemeColor::FocusRing, gpui::black().alpha(0.65)))
        })
        .on_drop(move |source: &RowTarget, window, cx| {
            let _ = drop.update(cx, |editor, cx| editor.drop_row(list, source, index, window, cx));
        })
    }

    pub(super) fn drop_row(
        &mut self,
        list: List,
        source: &RowTarget,
        to: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if source.current(self, list) {
            match list {
                List::Types => self.types_focus.focus(window),
                List::Fields => self.fields_focus.focus(window),
            }
            self.move_row(list, source.index, to, cx);
        }
    }

    pub(super) fn scroll_drag(
        &self,
        list: List,
        event: &DragMoveEvent<RowTarget>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pointer = event.event.position;
        if !event.bounds.contains(&pointer) || !event.drag(cx).current(self, list) {
            return;
        }
        let edge = zoom::pixels(window, table::ROW_HEIGHT);
        let step = if pointer.y < event.bounds.top() + edge {
            edge
        } else if pointer.y > event.bounds.bottom() - edge {
            -edge
        } else {
            return;
        };
        let scroll = match list {
            List::Types => &self.types_scroll,
            List::Fields => &self.fields_scroll,
        };
        let scroll = &scroll.0.borrow().base_handle;
        let mut offset = scroll.offset();
        offset.y = (offset.y + step).clamp(-scroll.max_offset().height, px(0.));
        if offset != scroll.offset() {
            scroll.set_offset(offset);
            cx.notify();
        }
    }

    fn row_menu(
        &mut self,
        list: List,
        target: &RowTarget,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !target.current(self, list) {
            return;
        }
        window.prevent_default();
        cx.stop_propagation();
        self.choose_row(list, target.index, window, cx);
        let target = target.clone();
        let handle = window.window_handle().downcast::<Editor>().expect("schema editor window");
        let activate = Rc::new(move |action, cx: &mut App| {
            let _ = handle.update(cx, |editor, window, cx| {
                if !target.current(editor, list) {
                    return;
                }
                editor.choose_row(list, target.index, window, cx);
                match action {
                    0 => {
                        if let Some(input) = editor.input(list) {
                            input.update(cx, |input, cx| input.focus_from_tab(window, cx));
                        }
                    }
                    1 => match list {
                        List::Types => editor.remove_type(window, cx),
                        List::Fields => editor.remove_field(window, cx),
                    },
                    2 => editor.move_type(-1, cx),
                    3 => editor.move_type(1, cx),
                    _ => unreachable!("schema row menu action"),
                }
            });
        });
        let item = |id, label: &'static str, icon, disabled| MenuEntry::Action {
            id,
            label: label.into(),
            icon: Some(MenuGlyph::Asset(icon)),
            checked: None,
            disabled,
            destructive: id == 1,
        };
        let mut items = vec![item(0, "Rename", "menu-rename", false)];
        if list == List::Types {
            items.push(item(2, "Move Up", "move-up", self.type_move_destination(-1).is_none()));
            items.push(item(3, "Move Down", "move-down", self.type_move_destination(1).is_none()));
        }
        items.push(item(1, "Delete", "menu-delete", false));
        let request = popup::Request::context(window, event.position, items, activate, cx);
        cx.defer(move |cx| popup::open(request, cx));
    }
}
