#[cfg(not(target_arch = "wasm32"))]
extern crate playbit;

mod schema;

use playbit_api::abi::syscall::{Error, EventKind};
use playbit_api::context::Context;
use playbit_api::docdb::UUID;
use playbit_api::shared_doc::SharedDoc;
use playbit_api::ui::{CheckState, TextEvent, TextStyle, ViewEncoder};

enum Control {
    Draft = 1,
    List,
}

struct App {
    list: SharedDoc,
    draft: String,
    edit_error: Option<String>,
}

#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub fn playbit_app() -> playbit_api::App {
    let app = App {
        list: SharedDoc::session("docdb", b"session-list.snapshot"),
        draft: String::new(),
        edit_error: None,
    };
    playbit_api::app(app, turn, true)
}

fn describe_read(error: Error) -> String {
    match error {
        Error::AccessDenied => {
            "Couldn't read your list: This list can't be read right now. Check access and synchronization, \
             then reopen it if needed."
                .into()
        }
        _ => format!("Couldn't read your list: {error:?}"),
    }
}

impl App {
    fn render(&mut self, context: &mut Context<'_>, view: &mut ViewEncoder<'_>) {
        let busy = !self.list.can_edit();
        view.column_start();

        let state_root = schema::StateRoot::root();
        let items = state_root.items();

        view.text(TextStyle::Title, "Little List");
        let field = view.text_field(
            Control::Draft as u32,
            &mut self.draft,
            "New item (press Return)",
            false,
            busy,
            false,
        );
        if !busy {
            for event in field.events() {
                if let TextEvent::Submitted(text) = event {
                    // Leave room for the task link and DocDB transaction metadata.
                    if text.len() > playbit_api::abi::bloblog::MAX_BLOB_BYTES - 1024 {
                        self.edit_error = Some("A task can contain up to 31 KiB of text.".into());
                        continue;
                    }
                    let mut bytes = [0; 16];
                    if let Err(error) = context.random_fill(&mut bytes) {
                        self.edit_error = Some(format!("{error:?}"));
                        continue;
                    }
                    let id = UUID::from_bytes(bytes);
                    self.edit_error = self
                        .list
                        .edit(context, |doc| {
                            items.append(doc, id);
                            schema::Item::from_link(id).text().set(doc, text);
                        })
                        .err();
                    if self.edit_error.is_none() {
                        context.log("Task added locally.");
                    }
                }
            }
        }

        view.scroll_start(Control::List as u32, false);
        view.column_start();
        for task_index in 0..items.len(self.list.doc()) {
            let task = schema::Item::from_link(items.get(self.list.doc(), task_index));
            let mut state =
                if task.get_done(self.list.doc()) == 1 { CheckState::On } else { CheckState::Off };
            let checkbox = view.checkbox(
                100 + task_index as u32,
                task.text().get(self.list.doc()),
                &mut state,
                busy,
            );
            if checkbox.was_clicked() && !busy {
                self.edit_error = self
                    .list
                    .edit(context, |doc| {
                        task.set_done(doc, u8::from(state == CheckState::On));
                    })
                    .err();
                if self.edit_error.is_none() {
                    context.log("Task completion changed locally.");
                }
            }
        }
        view.column_end();
        view.scroll_end();

        if let Some(error) = self.list.snapshot_error() {
            view.text(TextStyle::Body, &format!("Offline copy unavailable: {error}"));
        }
        if let Some(error) = &self.edit_error {
            view.text(TextStyle::Body, &format!("Couldn't update the app: {error}"));
        } else if let Some(error) = self.list.append_error().filter(|e| *e != Error::Unavailable) {
            view.text(TextStyle::Body, &format!("Couldn't update the app: {error:?}"));
        }
        if let Some(error) = self.list.read_error().filter(|e| *e != Error::Unavailable) {
            view.text(TextStyle::Body, &describe_read(error));
        }
        view.column_end();
    }
}

fn turn(app: &mut App, context: &mut Context<'_>, view: &mut ViewEncoder<'_>) {
    if context.raw_events().any(|event| event.kind == EventKind::Started) {
        context.log("Opening the local list snapshot and shared log.");
    }
    let editable = app.list.can_edit();
    let read = app.list.read_error();
    let append = app.list.append_error();
    let snapshot = app.list.snapshot_error().map(str::to_owned);
    let edit = app.edit_error.clone();
    let history = app.list.doc().get_history_len();
    app.list.update(context);
    if history != app.list.doc().get_history_len() {
        let count = schema::StateRoot::root().items().len(app.list.doc());
        context.log(&format!("Applied list changes from storage. Task count: {count}."));
    }
    app.render(context, view);
    if editable != app.list.can_edit() {
        context.log(if app.list.can_edit() {
            "Local editing enabled."
        } else {
            "Local editing paused."
        });
    }
    for (operation, before, after) in [
        ("Shared log read", read, app.list.read_error()),
        ("Shared log append", append, app.list.append_error()),
    ] {
        if before != after {
            match after {
                Some(Error::Unavailable) => context.log(&format!("{operation} waiting for sync.")),
                Some(error) => context.log(&format!("{operation} failed: {error:?}")),
                None => context.log(&format!("{operation} succeeded.")),
            }
        }
    }
    for (operation, before, after, cleared) in [
        (
            "Local snapshot",
            snapshot.as_deref(),
            app.list.snapshot_error(),
            "Retrying local snapshot save.",
        ),
        ("Local edit", edit.as_deref(), app.edit_error.as_deref(), "Local edit succeeded."),
    ] {
        if before != after {
            match after {
                Some(error) => context.log(&format!("{operation} failed: {error}")),
                None => context.log(cleared),
            }
        }
    }
    view.submit(context).expect("submit UI scene");
}
