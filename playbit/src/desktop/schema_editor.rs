//! One local docdb schema draft, with ordered declarations and one file operation at a time.

mod draft;
mod file;
mod history;
mod review;
mod view;

use crate::docdb_schema::{Declaration, FieldKind, Mode};
use crate::ui::desktop::{
    controls,
    text_editor::{Redo as TextRedo, TextEditor, Undo as TextUndo},
};
use draft::{Draft, Edit};
use gpui::{
    AnyWindowHandle, App, AppContext, Bounds, Context, Entity, FocusHandle, ListAlignment,
    ListState, PathPromptOptions, ScrollStrategy, UniformListScrollHandle, Window, WindowBounds,
    WindowHandle, WindowOptions, px, size,
};
use history::{History, Selection};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

const MODES: &[(Mode, &str)] =
    &[(Mode::Root, "Root"), (Mode::Anon, "Anonymous"), (Mode::Table, "Table")];
const KINDS: &[(FieldKind, &str)] = &[
    (FieldKind::Utf8String, "utf8-string"),
    (FieldKind::Bytes, "bytes"),
    (FieldKind::RichTextDocument, "rich-text-document"),
    (FieldKind::I8, "i8"),
    (FieldKind::I16, "i16"),
    (FieldKind::I32, "i32"),
    (FieldKind::I64, "i64"),
    (FieldKind::U8, "u8"),
    (FieldKind::U16, "u16"),
    (FieldKind::U32, "u32"),
    (FieldKind::U64, "u64"),
    (FieldKind::ListOfLinks, "list-of-links"),
    (FieldKind::ListOfI8, "list-of-i8"),
    (FieldKind::ListOfI16, "list-of-i16"),
    (FieldKind::ListOfI32, "list-of-i32"),
    (FieldKind::ListOfI64, "list-of-i64"),
    (FieldKind::ListOfU8, "list-of-u8"),
    (FieldKind::ListOfU16, "list-of-u16"),
    (FieldKind::ListOfU32, "list-of-u32"),
    (FieldKind::ListOfU64, "list-of-u64"),
];

fn label<T: Copy + Eq>(choices: &[(T, &'static str)], value: T) -> &'static str {
    choices.iter().find(|(choice, _)| *choice == value).map_or("", |(_, label)| label)
}

gpui::actions!(docdb_schema_editor, [New, Open, Save, SaveAs]);

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum Action {
    New,
    Open,
    Save,
    SaveAs,
    AddType,
    RemoveType,
    AddField,
    RemoveField,
    MoveUp,
    MoveDown,
    Mode,
    FieldKind,
    ToggleBindings,
    Review(ReviewChoice),
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum ReviewChoice {
    Cancel,
    Discard,
    Save,
}

#[derive(Clone, Copy)]
enum List {
    Types,
    Fields,
}

pub(super) enum OpenTarget {
    FileUrl(String),
    LocalPath(PathBuf),
}

enum Navigation {
    New,
    Open(Option<OpenTarget>),
    Close,
    #[cfg(target_os = "macos")]
    Quit {
        finish: fn(&mut App),
        cancel: fn(&mut App),
    },
}

struct SaveReview {
    save_as: bool,
    regenerate_bindings: bool,
    after: Option<Navigation>,
    changes: Rc<review::Changes>,
    list: ListState,
    replacement: Option<file::Destination>,
}

enum SaveTarget {
    Current(file::Source),
    Chosen(file::Destination),
}

pub(super) struct Editor {
    draft: Arc<Draft>,
    source: Option<file::Source>,
    review: Option<SaveReview>,
    history: History,
    activity: Option<&'static str>,
    error: Option<String>,
    selected_type: Option<usize>,
    selected_field: Option<usize>,
    type_name: Option<Entity<TextEditor>>,
    field_key: Option<Entity<TextEditor>>,
    focus: FocusHandle,
    types_focus: FocusHandle,
    fields_focus: FocusHandle,
    types_scroll: UniformListScrollHandle,
    fields_scroll: UniformListScrollHandle,
    controls: BTreeMap<Action, Entity<controls::Control>>,
    window: AnyWindowHandle,
}

fn window_handle(cx: &App) -> Option<WindowHandle<Editor>> {
    cx.windows().iter().find_map(|window| window.downcast::<Editor>())
}

pub(super) fn is_window(window: AnyWindowHandle) -> bool {
    window.downcast::<Editor>().is_some()
}

pub(super) fn show(cx: &mut App) {
    show_or_open(cx, None);
}

pub(super) fn show_or_open(cx: &mut App, target: Option<OpenTarget>) {
    let handle = match window_handle(cx) {
        Some(handle) => Ok(handle),
        None => {
            let minimum = minimum_size(cx);
            let bounds = Bounds::centered(
                None,
                size(px(840.).max(minimum.width), px(590.).max(minimum.height)),
                cx,
            );
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(minimum),
                    titlebar: Some(gpui::TitlebarOptions {
                        title: Some("docdb Schema Editor".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                |window, cx| cx.new(|cx| Editor::new(window, cx)),
            )
        }
    };
    if let Err(error) = handle.and_then(|handle| {
        handle.update(cx, |editor, window, cx| {
            window.activate_window();
            if let Some(target) = target {
                editor.navigate(Navigation::Open(Some(target)), window, cx);
            }
        })
    }) {
        crate::ui::desktop::alert::show(
            crate::ui::desktop::alert::Kind::Recoverable,
            &format!("Could not open the schema editor. {error}"),
            cx,
        );
    }
}

fn minimum_size(cx: &App) -> gpui::Size<gpui::Pixels> {
    let scale = crate::ui::desktop::zoom::factor(cx).max(1.);
    size(px(670. * scale), px(420. * scale))
}

#[cfg(target_os = "macos")]
pub(super) fn defer_quit(cx: &mut App, finish: fn(&mut App), cancel: fn(&mut App)) -> bool {
    window_handle(cx).is_some_and(|handle| {
        handle
            .update(cx, |editor, window, cx| {
                if editor.activity.is_some() {
                    cancel(cx);
                    true
                } else if editor.history.is_dirty() {
                    window.activate_window();
                    editor.navigate(Navigation::Quit { finish, cancel }, window, cx);
                    true
                } else {
                    false
                }
            })
            .unwrap_or(false)
    })
}

impl Editor {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let weak = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            weak.update(cx, |editor, cx| {
                if editor.activity.is_none() && !editor.history.is_dirty() {
                    true
                } else {
                    editor.request_close(window, cx);
                    false
                }
            })
            .unwrap_or(true)
        });
        let focus = cx.focus_handle();
        window.focus(&focus);
        Self {
            draft: Arc::default(),
            source: None,
            review: None,
            history: History::default(),
            activity: None,
            error: None,
            selected_type: None,
            selected_field: None,
            type_name: None,
            field_key: None,
            focus,
            types_focus: cx.focus_handle().tab_stop(true),
            fields_focus: cx.focus_handle().tab_stop(true),
            types_scroll: UniformListScrollHandle::new(),
            fields_scroll: UniformListScrollHandle::new(),
            controls: BTreeMap::new(),
            window: window.window_handle(),
        }
    }

    pub(super) fn request_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.navigate(Navigation::Close, window, cx);
    }

    fn navigate(&mut self, action: Navigation, window: &mut Window, cx: &mut Context<Self>) {
        if self.activity.is_some() {
            if matches!(action, Navigation::Open(Some(_))) {
                self.error = Some("Finish the current action and reopen the schema.".into());
                cx.notify();
            }
            return;
        }
        if !self.history.is_dirty() {
            self.apply_navigation(action, window, cx);
            return;
        }
        self.review_save(false, Some(action), window, cx);
    }

    fn apply_navigation(
        &mut self,
        action: Navigation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            Navigation::New => self.replace(Draft::default(), None, cx),
            Navigation::Open(target) => self.open(target, cx),
            Navigation::Close => window.remove_window(),
            #[cfg(target_os = "macos")]
            Navigation::Quit { finish, .. } => cx.defer(finish),
        }
    }

    fn open(&mut self, target: Option<OpenTarget>, cx: &mut Context<Self>) {
        self.set_activity(Some("Opening schema…"), cx);
        self.error = None;
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let result = match target {
                Some(OpenTarget::FileUrl(url)) => {
                    executor.spawn(async move { file::open_url(&url) }).await.map(Some)
                }
                Some(OpenTarget::LocalPath(path)) => {
                    executor.spawn(async move { file::open(path) }).await.map(Some)
                }
                None => {
                    let Ok(paths) = cx.update(|cx| {
                        cx.prompt_for_paths(PathPromptOptions {
                            files: true,
                            directories: false,
                            multiple: false,
                            prompt: Some("Open Schema".into()),
                        })
                    }) else {
                        return;
                    };
                    match paths.await {
                        Ok(Ok(paths)) => match paths.and_then(|paths| paths.into_iter().next()) {
                            Some(path) => {
                                executor.spawn(async move { file::open(path) }).await.map(Some)
                            }
                            None => Ok(None),
                        },
                        _ => Err(std::io::Error::other("Could not select a schema file.")),
                    }
                }
            };
            let _ = this.update(cx, |editor, cx| {
                editor.set_activity(None, cx);
                match result {
                    Ok(Some((schema, source))) => editor.replace(schema, Some(source), cx),
                    Ok(None) => {}
                    Err(error) => editor.error = Some(format!("Could not open schema. {error}")),
                }
            });
        })
        .detach();
    }

    fn review_save(
        &mut self,
        save_as: bool,
        after: Option<Navigation>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.activity.is_some() {
            return;
        }
        self.history.finish_rename();
        self.normalize_name(List::Types, cx);
        self.normalize_name(List::Fields, cx);
        self.set_activity(Some("Preparing change review…"), cx);
        self.error = None;
        let saved = self.source.as_ref().map(|source| source.schema.clone());
        let draft = self.draft.clone();
        let changes = cx.background_executor().spawn(async move {
            review::Changes::compare(saved.as_deref().map_or(&[], Vec::as_slice), &draft)
        });
        cx.spawn_in(window, async move |this, cx| {
            let changes = changes.await;
            let _ = this.update_in(cx, |editor, window, cx| {
                let list = ListState::new(changes.rows.len(), ListAlignment::Top, px(0.));
                editor.review = Some(SaveReview {
                    save_as,
                    regenerate_bindings: true,
                    after,
                    changes: Rc::new(changes),
                    list,
                    replacement: None,
                });
                window.focus(&editor.focus);
                cx.notify();
            });
        })
        .detach();
    }

    fn resolve_review(
        &mut self,
        choice: ReviewChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(mut review) = self.review.take() else { return };
        window.focus(&self.focus);
        match choice {
            ReviewChoice::Cancel => {
                self.set_activity(None, cx);
                if let Some(action) = review.after {
                    action.cancel(cx);
                }
            }
            ReviewChoice::Discard => self.discard(review.after, window, cx),
            ReviewChoice::Save => {
                let target = if let Some(destination) = review.replacement.take() {
                    SaveTarget::Chosen(destination)
                } else if let Some(source) = self.source.clone().filter(|_| !review.save_as) {
                    SaveTarget::Current(source)
                } else {
                    self.choose_destination(review, window, cx);
                    return;
                };
                self.save(target, review.regenerate_bindings, review.after, window, cx);
            }
        }
    }

    fn discard(&mut self, after: Option<Navigation>, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(action) = after {
            self.set_activity(None, cx);
            #[cfg(target_os = "macos")]
            if matches!(action, Navigation::Quit { .. }) {
                self.replace(Draft::default(), None, cx);
            }
            self.apply_navigation(action, window, cx);
            return;
        }
        self.set_activity(Some("Discarding changes…"), cx);
        let source = self.source.clone();
        let restore = cx.background_executor().spawn(async move {
            let draft = source
                .as_ref()
                .map_or_else(Draft::default, |source| Draft::from_saved_schema(&source.schema));
            (draft, source)
        });
        cx.spawn_in(window, async move |this, cx| {
            let (draft, source) = restore.await;
            let _ = this.update_in(cx, |editor, _, cx| {
                editor.set_activity(None, cx);
                editor.replace(draft, source, cx);
            });
        })
        .detach();
    }

    fn choose_destination(
        &mut self,
        mut review: SaveReview,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.set_activity(Some("Choosing a save destination…"), cx);
        let directory = self
            .source
            .as_ref()
            .and_then(|source| source.path.parent())
            .map(Path::to_path_buf)
            .or_else(dirs::document_dir);
        let picker = cx.prompt_for_new_path(
            directory.as_deref().unwrap_or(Path::new(".")),
            Some("schema.pbdoc-schema"),
        );
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = match picker.await {
                Ok(Ok(Some(path))) => executor
                    .spawn(async move { file::Destination::open(path, None) })
                    .await
                    .map(Some),
                Ok(Ok(None)) => Ok(None),
                _ => Err(std::io::Error::other("Could not select a destination.")),
            };
            let _ = this.update_in(cx, |editor, window, cx| match result {
                Ok(Some(destination)) if destination.replaces_file() => {
                    review.replacement = Some(destination);
                    editor.review = Some(review);
                    editor.set_activity(Some("Reviewing replacement…"), cx);
                    window.focus(&editor.focus);
                }
                Ok(Some(destination)) => {
                    editor.save(
                        SaveTarget::Chosen(destination),
                        review.regenerate_bindings,
                        review.after,
                        window,
                        cx,
                    );
                }
                result => {
                    editor.set_activity(None, cx);
                    if let Err(error) = result {
                        editor.error = Some(format!("Could not save schema. {error}"));
                    }
                    if let Some(action) = review.after {
                        action.cancel(cx);
                    }
                }
            });
        })
        .detach();
    }

    fn save(
        &mut self,
        target: SaveTarget,
        regenerate_bindings: bool,
        after: Option<Navigation>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.set_activity(Some("Saving schema…"), cx);
        self.error = None;
        let draft = self.draft.clone();
        let saved = cx.background_executor().spawn(async move {
            // The source owns its snapshot so the next edit can mutate the
            // draft in place. Build the saved position map on this lane too.
            let schema = Arc::new(draft.schema.as_ref().clone());
            let source = match target {
                SaveTarget::Current(source) => {
                    file::save(source.path.clone(), &schema, Some(&source))
                }
                SaveTarget::Chosen(destination) => destination.save(&schema),
            }?;
            let bindings =
                if regenerate_bindings { file::regenerate_bindings(&source) } else { Ok(()) };
            Ok::<_, std::io::Error>((draft.positions(), source, bindings))
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = saved.await;
            let _ = this.update_in(cx, |editor, window, cx| {
                editor.set_activity(None, cx);
                match result {
                    Ok((positions, source, bindings)) => {
                        editor.draft_mut().saved_positions = positions;
                        editor.source = Some(source);
                        editor.history.mark_saved();
                        if let Err(error) = bindings {
                            editor.error = Some(format!(
                                "Schema saved, but source bindings could not be regenerated. {error}"
                            ));
                            if let Some(action) = after {
                                action.cancel(cx);
                            }
                        } else if let Some(action) = after {
                            editor.apply_navigation(action, window, cx);
                        }
                    }
                    Err(error) => {
                        editor.error = Some(format!("Could not save schema. {error}"));
                        if let Some(action) = after {
                            action.cancel(cx);
                        }
                    }
                }
            });
        })
        .detach();
    }

    fn replace(&mut self, draft: Draft, source: Option<file::Source>, cx: &mut Context<Self>) {
        self.draft = Arc::new(draft);
        self.source = source;
        self.history = History::default();
        self.error = None;
        self.selected_type = None;
        self.selected_field = None;
        self.type_name = None;
        self.field_key = None;
        self.types_scroll = UniformListScrollHandle::new();
        if !self.draft.schema.is_empty() {
            self.select(List::Types, 0, cx);
        }
        cx.notify();
    }

    fn set_activity(&mut self, activity: Option<&'static str>, cx: &mut Context<Self>) {
        self.activity = activity;
        for editor in [&self.type_name, &self.field_key].into_iter().flatten() {
            editor.update(cx, |editor, cx| {
                editor.set_enabled(activity.is_none());
                cx.notify();
            });
        }
        cx.notify();
    }

    fn record(&mut self, edit: Edit, before: Selection, rename: bool, cx: &mut Context<Self>) {
        self.history.record(edit, before, self.selection(), rename, &self.draft);
        self.error = None;
        cx.notify();
    }

    fn replay(&mut self, redo: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.activity.is_some()
            || [&self.type_name, &self.field_key]
                .into_iter()
                .flatten()
                .any(|input| input.read(cx).is_composing())
        {
            return;
        }
        let draft = Arc::get_mut(&mut self.draft).expect("the editor owns the draft while editing");
        let selection = if redo { self.history.redo(draft) } else { self.history.undo(draft) };
        let Some(selection) = selection else { return };

        if self.selection() != selection {
            window.focus(&self.focus);
        }
        if self.selected_type != selection.declaration {
            if let Some(index) = selection.declaration {
                self.select(List::Types, index, cx);
            } else {
                self.selected_type = None;
                self.type_name = None;
                self.selected_field = None;
                self.field_key = None;
            }
        }
        if self.selected_field != selection.field {
            if let Some(position) = selection.field {
                self.select(List::Fields, position, cx);
            } else {
                self.selected_field = None;
                self.field_key = None;
            }
        }
        self.normalize_name(List::Types, cx);
        self.normalize_name(List::Fields, cx);
        self.error = None;
        cx.notify();
    }

    fn draft_mut(&mut self) -> &mut Draft {
        Arc::get_mut(&mut self.draft).expect("the editor owns the draft while editing")
    }

    fn declaration(&self) -> Option<&Declaration> {
        self.selected_type.and_then(|index| self.draft.schema.get(index))
    }

    fn selection(&self) -> Selection {
        Selection { declaration: self.selected_type, field: self.selected_field }
    }

    fn select(&mut self, list: List, index: usize, cx: &mut Context<Self>) {
        self.history.finish_rename();
        match list {
            List::Types => {
                let Some(declaration) = self.draft.schema.get(index) else { return };
                self.type_name = Some(Self::text_input(List::Types, &declaration.name, cx));
                self.selected_type = Some(index);
                self.selected_field = None;
                self.field_key = None;
                self.types_scroll.scroll_to_item(index, ScrollStrategy::Top);
                self.fields_scroll = UniformListScrollHandle::new();
            }
            List::Fields => {
                let Some(field) = self.declaration().and_then(|item| item.fields.get(index)) else {
                    return;
                };
                self.field_key = Some(Self::text_input(List::Fields, &field.key, cx));
                self.selected_field = Some(index);
                self.fields_scroll.scroll_to_item(index, ScrollStrategy::Top);
            }
        }
        cx.notify();
    }

    fn text_input(list: List, value: &str, cx: &mut Context<Self>) -> Entity<TextEditor> {
        let owner = cx.weak_entity();
        cx.new(|cx| {
            let id = cx.entity_id();
            let reset_owner = owner.clone();
            let reset: crate::ui::desktop::text_editor::CommitCallback =
                Arc::new(move |_, _, cx| {
                    let owner = reset_owner.clone();
                    cx.defer(move |cx| {
                        let _ = owner.update(cx, |editor, cx| {
                            if editor.input(list).is_some_and(|input| input.entity_id() == id) {
                                editor.history.finish_rename();
                                editor.normalize_name(list, cx);
                            }
                        });
                    });
                    true
                });
            TextEditor::new(value, cx)
                .literal()
                .inspector_field()
                .external_undo()
                .placeholder(match list {
                    List::Types => "Type name",
                    List::Fields => "Field key",
                })
                .bound_edits(crate::docdb_schema::MAX_NAME_BYTES)
                .on_blur(reset.clone())
                .on_commit(reset)
                .on_change(Arc::new(move |value, _, cx| {
                    owner
                        .update(cx, |editor, cx| {
                            if editor.activity.is_some()
                                || !editor.input(list).is_some_and(|input| input.entity_id() == id)
                            {
                                return false;
                            }
                            editor.rename(list, value, cx);
                            true
                        })
                        .unwrap_or(false)
                }))
        })
    }

    fn input(&self, list: List) -> Option<&Entity<TextEditor>> {
        match list {
            List::Types => self.type_name.as_ref(),
            List::Fields => self.field_key.as_ref(),
        }
    }

    fn accepted_name(&self, list: List) -> Option<&str> {
        let declaration = self.declaration()?;
        match list {
            List::Types => Some(&declaration.name),
            List::Fields => Some(&declaration.fields.get(self.selected_field?)?.key),
        }
    }

    fn normalize_name(&self, list: List, cx: &mut Context<Self>) {
        if let (Some(input), Some(name)) = (self.input(list), self.accepted_name(list)) {
            input.update(cx, |input, cx| {
                if input.text() != name {
                    input.clear(cx);
                    input.acknowledge(None, name, cx);
                }
            });
        }
    }

    fn rename(&mut self, list: List, name: &str, cx: &mut Context<Self>) {
        let Some(index) = self.selected_type else { return };
        let changed = match list {
            List::Types => {
                let mode = self.draft.schema[index].mode;
                self.draft_mut().edit_type(index, name, mode)
            }
            List::Fields => {
                let Some(position) = self.selected_field else { return };
                let kind = self.draft.schema[index].fields[position].kind;
                self.draft_mut().edit_field(index, position, name, kind)
            }
        };
        if let Err(error) = changed {
            let previous = self.accepted_name(list).unwrap_or_default();
            self.error = Some(format!("{error} Saving keeps “{previous}”."));
            cx.notify();
        } else {
            self.apply_edit(changed, true, cx);
        }
    }

    fn apply_edit(
        &mut self,
        result: Result<Option<Edit>, &'static str>,
        rename: bool,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(Some(edit)) => self.record(edit, self.selection(), rename, cx),
            Ok(None) => {
                if self.error.take().is_some() {
                    cx.notify();
                }
            }
            Err(error) => {
                self.error = Some(error.into());
                cx.notify();
            }
        }
    }

    fn set_mode(&mut self, mode: Mode, cx: &mut Context<Self>) {
        if let Some(index) = self.selected_type {
            let name = self.draft.schema[index].name.clone();
            let result = self.draft_mut().edit_type(index, &name, mode);
            self.apply_edit(result, false, cx);
        }
    }

    fn set_kind(&mut self, kind: FieldKind, cx: &mut Context<Self>) {
        if let (Some(index), Some(position)) = (self.selected_type, self.selected_field) {
            let key = self.draft.schema[index].fields[position].key.clone();
            let result = self.draft_mut().edit_field(index, position, &key, kind);
            self.apply_edit(result, false, cx);
        }
    }

    fn add_type(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let before = self.selection();
        match self.draft_mut().add_type() {
            Ok((index, edit)) => {
                self.select(List::Types, index, cx);
                if let Some(input) = &self.type_name {
                    input.update(cx, |input, cx| input.focus_from_tab(window, cx));
                }
                self.record(edit, before, false, cx);
            }
            Err(error) => self.apply_edit(Err(error), false, cx),
        }
    }

    fn remove_type(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let before = self.selection();
        if let Some(index) = self.selected_type.take() {
            let edit = self.draft_mut().remove_type(index);
            self.type_name = None;
            self.field_key = None;
            self.selected_field = None;
            if let Some(last) = self.draft.schema.len().checked_sub(1) {
                self.select(List::Types, index.min(last), cx);
            } else {
                window.focus(&self.focus);
            }
            self.record(edit, before, false, cx);
        }
    }

    fn add_field(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let before = self.selection();
        let Some(index) = self.selected_type else { return };
        match self.draft_mut().add_field(index) {
            Ok((position, edit)) => {
                self.select(List::Fields, position, cx);
                if let Some(input) = &self.field_key {
                    input.update(cx, |input, cx| input.focus_from_tab(window, cx));
                }
                self.record(edit, before, false, cx);
            }
            Err(error) => self.apply_edit(Err(error), false, cx),
        }
    }

    fn remove_field(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let before = self.selection();
        let (Some(index), Some(position)) = (self.selected_type, self.selected_field.take()) else {
            return;
        };
        let edit = self.draft_mut().remove_field(index, position);
        self.field_key = None;
        if let Some(last) = self.draft.schema[index].fields.len().checked_sub(1) {
            self.select(List::Fields, position.min(last), cx);
        } else {
            window.focus(&self.focus);
        }
        self.record(edit, before, false, cx);
    }

    fn move_field(&mut self, offset: isize, cx: &mut Context<Self>) {
        let before = self.selection();
        let (Some(index), Some(from)) = (self.selected_type, self.selected_field) else { return };
        let Some(to) = from
            .checked_add_signed(offset)
            .filter(|to| *to < self.draft.schema[index].fields.len())
        else {
            return;
        };
        let edit = self.draft_mut().swap_fields(index, from, to);
        self.selected_field = Some(to);
        self.fields_scroll.scroll_to_item(to, ScrollStrategy::Top);
        self.record(edit, before, false, cx);
    }
}

impl Navigation {
    fn cancel(self, _cx: &mut App) {
        #[cfg(target_os = "macos")]
        if let Self::Quit { cancel, .. } = self {
            cancel(_cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(window: WindowHandle<Editor>, key: &str, cx: &mut gpui::TestAppContext) {
        cx.simulate_keystrokes(window.into(), key);
        cx.dispatch_key_up(window.into(), gpui::Keystroke::parse(key).expect("valid key"));
        cx.run_until_parked();
    }

    fn activate(window: WindowHandle<Editor>, action: Action, cx: &mut gpui::TestAppContext) {
        window
            .update(cx, |editor, window, cx| editor.controls[&action].read(cx).focus(window))
            .expect("focus the control");
        press(window, "space", cx);
    }

    fn bindings_checkbox(window: &Window) -> (gpui::accesskit::NodeId, &gpui::accesskit::Node) {
        window
            .accessibility_nodes_for_test()
            .find(|(_, node)| node.label() == Some("Regenerate Source Bindings"))
            .expect("bindings checkbox")
    }

    #[gpui::test]
    fn undo_and_redo_share_one_history_with_focused_schema_names(cx: &mut gpui::TestAppContext) {
        cx.update(crate::ui::desktop::text_editor::install_keybindings);
        cx.update(super::super::menus::install);
        cx.update(show);
        let handle = cx.update(|cx| window_handle(cx).expect("schema editor opened"));
        let actions = |cx: &mut gpui::TestAppContext| {
            handle
                .update(cx, |_, window, cx| {
                    (
                        window.is_action_available(&TextUndo, cx),
                        window.is_action_available(&TextRedo, cx),
                    )
                })
                .expect("Edit menu availability")
        };
        cx.run_until_parked();
        assert_eq!(actions(cx), (false, false));

        activate(handle, Action::AddType, cx);
        cx.simulate_input(handle.into(), "Note");
        press(handle, "enter", cx);
        assert_eq!(actions(cx), (true, false));
        let check = |cx: &mut gpui::TestAppContext, name, dirty| {
            handle
                .update(cx, |editor, _, cx| {
                    assert_eq!(editor.declaration().map(|item| item.name.as_str()), name);
                    assert_eq!(editor.type_name.as_ref().map(|input| input.read(cx).text()), name);
                    assert_eq!(editor.history.is_dirty(), dirty);
                })
                .expect("selected type and unsaved status");
        };
        check(cx, Some("Note"), true);
        press(handle, "cmd-z", cx);
        check(cx, Some("Type"), true);
        press(handle, "cmd-z", cx);
        check(cx, None, false);
        assert_eq!(actions(cx), (false, true));
        press(handle, "cmd-shift-z", cx);
        check(cx, Some("Type"), true);
        handle
            .update(cx, |_, window, cx| window.dispatch_action(Box::new(TextRedo), cx))
            .expect("dispatch Edit menu Redo");
        cx.run_until_parked();
        check(cx, Some("Note"), true);

        activate(handle, Action::RemoveType, cx);
        check(cx, None, true);
        press(handle, "cmd-z", cx);
        check(cx, Some("Note"), true);
        activate(handle, Action::AddField, cx);
        assert_eq!(actions(cx), (true, false));
    }

    #[gpui::test]
    fn finder_opens_schemas_without_discarding_unsaved_changes(cx: &mut gpui::TestAppContext) {
        // Cancel a Finder-initiated navigation, then discard explicitly and reopen.
        let (host, _, _) = crate::desktop::test_support::host(cx);
        let directory = tempfile::tempdir().expect("temporary directory");
        let first = directory.path().join("My café #1.pbdoc-schema");
        let second = directory.path().join("second.pbdoc-schema");
        std::fs::write(&first, r#"[{"name":"Note","mode":"root","fields":[]}]"#)
            .expect("first schema");
        std::fs::write(&second, b"[]").expect("second schema");
        let first_url =
            format!("file://{}/My%20caf%C3%A9%20%231.pbdoc-schema", directory.path().display());
        let second_url = format!("file://{}", second.display());
        host.update(cx, |host, cx| host.open_url_result(Ok(first_url), cx));
        cx.run_until_parked();

        let handle = cx.update(|cx| window_handle(cx).expect("schema editor opened"));
        let editor = handle.root(cx).expect("schema editor");
        handle
            .update(cx, |editor, window, cx| {
                assert_eq!(
                    editor.source.as_ref().expect("schema source").path,
                    first.canonicalize().expect("path")
                );
                assert_eq!(editor.draft.schema[0].name, "Note");
                editor.add_type(window, cx);
            })
            .expect("add a type");

        host.update(cx, |host, cx| host.open_url_result(Ok(second_url.clone()), cx));
        cx.run_until_parked();
        press(handle, "escape", cx);
        editor.read_with(cx, |editor, _| {
            assert!(editor.history.is_dirty());
            assert_eq!(editor.draft.schema.len(), 2);
        });

        host.update(cx, |host, cx| host.open_url_result(Ok(second_url), cx));
        cx.run_until_parked();
        activate(handle, Action::Review(ReviewChoice::Discard), cx);
        editor.read_with(cx, |editor, _| {
            assert!(!editor.history.is_dirty());
            assert_eq!(
                editor.source.as_ref().expect("schema source").path,
                second.canonicalize().expect("path")
            );
            assert!(editor.draft.schema.is_empty());
        });
    }

    #[gpui::test]
    fn save_review_requires_confirmation_and_discards_to_the_latest_saved_schema(
        cx: &mut gpui::TestAppContext,
    ) {
        // Confirm a mixed edit with the default bindings option, then discard a second edit.
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("note.pbdoc-schema");
        let bindings = path.with_extension("rs");
        let original = br#"[{"name":"Note","mode":"root","fields":[{"key":"count","type":"u8"}]}]"#;
        std::fs::write(&path, original).expect("schema fixture");
        std::fs::write(&bindings, "previous bindings").expect("bindings fixture");
        let (draft, source) = file::open(path.clone()).expect("load the local schema");
        cx.update(super::super::menus::install);
        cx.update(show);
        let handle = cx.update(|cx| window_handle(cx).expect("schema editor opened"));
        handle
            .update(cx, |editor, _, cx| {
                editor.replace(draft, Some(source), cx);
                editor.select(List::Fields, 0, cx);
                editor.rename(List::Fields, "revision", cx);
                editor.set_kind(FieldKind::U16, cx);
            })
            .expect("edit the draft");
        cx.run_until_parked();

        activate(handle, Action::Save, cx);
        assert_eq!(std::fs::read(&path).expect("file before confirmation"), original);
        assert_eq!(std::fs::read_to_string(&bindings).expect("bindings"), "previous bindings");
        handle
            .update(cx, |_, window, _| {
                let (_, checkbox) = bindings_checkbox(window);
                assert_eq!(checkbox.role(), gpui::accesskit::Role::CheckBox);
                assert_eq!(checkbox.toggled(), Some(gpui::accesskit::Toggled::True));
                let values = window
                    .accessibility_nodes_for_test()
                    .filter_map(|(_, node)| node.value())
                    .collect::<Vec<_>>();
                assert!(values.contains(&"Note, Renamed field “count” to “revision”"));
                assert!(
                    values.contains(
                        &"Note, Changed field “revision” from u8 to u16, breaking change"
                    )
                );
            })
            .expect("visible review rows");
        activate(handle, Action::Review(ReviewChoice::Save), cx);
        let saved = std::fs::read(&path).expect("saved file");
        let schema = crate::docdb_schema::decode(&saved).expect("valid saved file");
        assert_eq!(schema[0].fields[0].key, "revision");
        assert_eq!(schema[0].fields[0].kind, FieldKind::U16);
        let generated_bindings = crate::docdb_schema::generate_rust(&schema);
        assert_eq!(
            std::fs::read_to_string(&bindings).expect("regenerated bindings"),
            generated_bindings
        );
        press(handle, "cmd-z", cx);
        press(handle, "cmd-z", cx);
        assert_eq!(std::fs::read(&path).expect("undo leaves the file as saved"), saved);
        assert_eq!(
            std::fs::read_to_string(&bindings).expect("undo leaves the generated bindings"),
            generated_bindings
        );
        handle
            .update(cx, |editor, _, _| {
                assert!(editor.history.is_dirty());
                let changes = review::Changes::compare(&schema, &editor.draft);
                assert_eq!(changes.rows[0].description, "Renamed field “revision” to “count”");
                assert_eq!(changes.rows[1].description, "Changed field “count” from u16 to u8");
            })
            .expect("undo across save preserves field identity and uses the new baseline");
        press(handle, "cmd-shift-z", cx);
        press(handle, "cmd-shift-z", cx);
        handle
            .update(cx, |editor, _, _| assert!(!editor.history.is_dirty()))
            .expect("redo returns to the saved revision");
        handle
            .update(cx, |_, window, _| {
                assert!(
                    window
                        .accessibility_nodes_for_test()
                        .any(|(_, node)| node.label() == Some("Review and Save"))
                );
            })
            .expect("main save button");
        activate(handle, Action::Save, cx);
        handle
            .update(cx, |_, window, _| {
                let mut nodes = window.accessibility_nodes_for_test();
                assert!(nodes.any(|(_, node)| node.value() == Some("No changes to review")));
                let buttons = window
                    .accessibility_nodes_for_test()
                    .filter(|(_, node)| node.role() == gpui::accesskit::Role::Button)
                    .filter_map(|(_, node)| node.label())
                    .collect::<Vec<_>>();
                assert_eq!(buttons, ["Close"]);
            })
            .expect("empty review can be dismissed");
        activate(handle, Action::Review(ReviewChoice::Cancel), cx);
        handle
            .update(cx, |editor, _, cx| editor.rename(List::Fields, "version", cx))
            .expect("edit after saving");
        cx.run_until_parked();
        activate(handle, Action::SaveAs, cx);
        assert!(!cx.did_prompt_for_new_path());
        handle
            .update(cx, |editor, _, _| {
                let changes = &editor.review.as_ref().expect("review after saving").changes;
                assert_eq!(changes.rows.len(), 1);
                assert_eq!(changes.rows[0].description, "Renamed field “revision” to “version”");
                assert_eq!(changes.breaking, 0);
            })
            .expect("review uses the latest saved baseline");
        activate(handle, Action::Review(ReviewChoice::Discard), cx);
        assert_eq!(std::fs::read(path).expect("unchanged file after discard"), saved);
        handle
            .update(cx, |editor, _, _| {
                assert!(editor.review.is_none());
                assert!(!editor.history.is_dirty());
                assert_eq!(editor.draft.schema[0].fields[0].key, "revision");
            })
            .expect("discard restored the latest saved draft");
    }

    #[gpui::test]
    fn save_as_reviews_the_loaded_baseline_before_replacing_the_destination(
        cx: &mut gpui::TestAppContext,
    ) {
        // Cancel once, then replace a different schema with regeneration turned off.
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("Notes.pbdoc-schema");
        let destination = directory.path().join("Archive.pbdoc-schema");
        let bindings = destination.with_extension("rs");
        let original = br#"[{"name":"Note","mode":"root","fields":[{"key":"count","type":"u8"}]}]"#;
        let previous_destination = br#"[{"name":"Archive","mode":"table","fields":[]}]"#;
        std::fs::write(&path, original).expect("source fixture");
        std::fs::write(&destination, previous_destination).expect("destination fixture");
        std::fs::write(&bindings, "archive bindings").expect("bindings fixture");
        let (draft, source) = file::open(path.clone()).expect("load the source schema");
        cx.update(show);
        let handle = cx.update(|cx| window_handle(cx).expect("schema editor opened"));
        handle
            .update(cx, |editor, _, cx| {
                editor.replace(draft, Some(source), cx);
                editor.select(List::Fields, 0, cx);
                editor.rename(List::Fields, "revision", cx);
            })
            .expect("edit the source schema");
        cx.run_until_parked();

        for confirm in [false, true] {
            activate(handle, Action::SaveAs, cx);
            if confirm {
                let mut visual = gpui::VisualTestContext::from_window(handle.into(), cx);
                let target_node = visual.update(|window, _| bindings_checkbox(window).0);
                visual.simulate_accessibility_action(gpui::accesskit::ActionRequest {
                    action: gpui::accesskit::Action::Click,
                    target_node,
                    target_tree: gpui::accesskit::TreeId::ROOT,
                    data: None,
                });
                visual.update(|window, _| {
                    assert_eq!(
                        bindings_checkbox(window).1.toggled(),
                        Some(gpui::accesskit::Toggled::False)
                    );
                });
            }
            activate(handle, Action::Review(ReviewChoice::Save), cx);
            cx.simulate_new_path_selection(|_| Some(destination.clone()));
            cx.run_until_parked();

            assert_eq!(
                std::fs::read(&destination).expect("file awaiting confirmation"),
                previous_destination
            );
            handle
                .update(cx, |_, window, _| {
                    let (_, checkbox) = bindings_checkbox(window);
                    let checked = if confirm {
                        gpui::accesskit::Toggled::False
                    } else {
                        gpui::accesskit::Toggled::True
                    };
                    assert_eq!(checkbox.toggled(), Some(checked));
                    let values = window
                        .accessibility_nodes_for_test()
                        .filter_map(|(_, node)| node.value())
                        .collect::<Vec<_>>();
                    assert!(values.contains(&"Note, Renamed field “count” to “revision”"));
                    assert!(values.contains(&concat!(
                        "Replacing “Archive.pbdoc-schema”. The listed changes are compared with ",
                        "the version of “Notes.pbdoc-schema” you last opened or saved. ",
                        "Compatibility with the destination file is unverified."
                    )));
                    assert!(
                        window
                            .accessibility_nodes_for_test()
                            .any(|(_, node)| { node.label() == Some("Replace File") })
                    );
                })
                .expect("visible replacement warning");

            let choice = if confirm { ReviewChoice::Save } else { ReviewChoice::Cancel };
            activate(handle, Action::Review(choice), cx);
            assert_eq!(std::fs::read_to_string(&bindings).expect("bindings"), "archive bindings");
            if !confirm {
                assert_eq!(
                    std::fs::read(&destination).expect("file after canceling"),
                    previous_destination
                );
            }
        }

        assert_eq!(std::fs::read(&path).expect("source file"), original);
        let (saved, _) = file::open(destination).expect("replacement schema");
        assert_eq!(saved.schema[0].fields[0].key, "revision");
        handle
            .update(cx, |editor, _, _| assert!(!editor.history.is_dirty()))
            .expect("replacement completed");
    }

    #[gpui::test]
    fn bindings_failure_reports_that_the_schema_was_saved(cx: &mut gpui::TestAppContext) {
        // Save a new schema where the sibling bindings path is already a directory.
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("note.pbdoc-schema");
        std::fs::create_dir(path.with_extension("rs")).expect("blocked bindings path");
        cx.update(show);
        let handle = cx.update(|cx| window_handle(cx).expect("schema editor opened"));
        cx.run_until_parked();
        activate(handle, Action::AddType, cx);
        activate(handle, Action::Save, cx);
        activate(handle, Action::Review(ReviewChoice::Save), cx);
        cx.simulate_new_path_selection(|_| Some(path.clone()));
        cx.run_until_parked();

        let (saved, _) = file::open(path).expect("schema was saved");
        assert_eq!(saved.schema.len(), 1);
        handle
            .update(cx, |editor, window, _| {
                assert!(!editor.history.is_dirty());
                assert!(editor.history.can_undo());
                assert!(window.accessibility_nodes_for_test().any(|(_, node)| {
                    node.value().is_some_and(|text| {
                        text.starts_with(
                            "Schema saved, but source bindings could not be regenerated.",
                        )
                    })
                }));
            })
            .expect("visible bindings error");
    }
}
