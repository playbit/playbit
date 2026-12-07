//! The window's bounded, in-memory undo and redo history.

use super::draft::{Draft, Edit};
use crate::docdb_schema::MAX_BYTES;
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

const MAX_STEPS: usize = 128;
// Charge both directions of an add/remove by its compact JSON size so undoing
// an addition cannot increase the history budget. Name edits are size-limited.
const MAX_PAYLOAD_BYTES: usize = 4 * MAX_BYTES;
const RENAME_PAUSE: Duration = Duration::from_millis(350);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Selection {
    pub declaration: Option<usize>,
    pub field: Option<usize>,
}

struct Step {
    edit: Edit,
    before: (usize, Selection),
    after: (usize, Selection),
}

#[derive(Default)]
pub(super) struct History {
    undo: VecDeque<Step>,
    redo: Vec<Step>,
    payload_bytes: usize,
    revision: usize,
    latest_revision: usize,
    saved_revision: usize,
    rename_at: Option<Instant>,
}

impl History {
    pub fn is_dirty(&self) -> bool {
        self.revision != self.saved_revision
    }

    pub fn mark_saved(&mut self) {
        self.saved_revision = self.revision;
        self.finish_rename();
    }

    pub fn finish_rename(&mut self) {
        self.rename_at = None;
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn record(
        &mut self,
        edit: Edit,
        before: Selection,
        after: Selection,
        rename: bool,
        draft: &Draft,
    ) {
        let now = rename.then(Instant::now);
        let previous_rename = std::mem::replace(&mut self.rename_at, now);
        if now.zip(previous_rename).is_some_and(|(now, then)| now - then < RENAME_PAUSE)
            && let Some(previous) = self.undo.back()
            && previous.edit.same_name_target(&edit)
        {
            if previous.edit.is_current_name(draft) {
                self.revision = previous.before.0;
                self.undo.pop_back();
                self.finish_rename();
            }
            return;
        }

        for step in self.redo.drain(..) {
            self.payload_bytes -= step.edit.payload_bytes();
        }
        self.latest_revision += 1;
        self.payload_bytes += edit.payload_bytes();
        self.undo.push_back(Step {
            edit,
            before: (self.revision, before),
            after: (self.latest_revision, after),
        });
        self.revision = self.latest_revision;
        while self.undo.len() > MAX_STEPS || self.payload_bytes > MAX_PAYLOAD_BYTES {
            let oldest = self.undo.pop_front().expect("history exceeds its budget");
            self.payload_bytes -= oldest.edit.payload_bytes();
        }
    }

    pub fn undo(&mut self, draft: &mut Draft) -> Option<Selection> {
        let mut step = self.undo.pop_back()?;
        self.finish_rename();
        step.edit = step.edit.apply(draft);
        let (revision, selection) = step.before;
        self.revision = revision;
        self.redo.push(step);
        Some(selection)
    }

    pub fn redo(&mut self, draft: &mut Draft) -> Option<Selection> {
        let mut step = self.redo.pop()?;
        self.finish_rename();
        step.edit = step.edit.apply(draft);
        let (revision, selection) = step.after;
        self.revision = revision;
        self.undo.push_back(step);
        Some(selection)
    }
}
