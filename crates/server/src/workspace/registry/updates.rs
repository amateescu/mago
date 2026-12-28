use super::{Workspace, Workspaces};
use mago_analyzer::interrupt::Interrupt;
use mago_database::file::FileId;
use mago_orchestrator::error::OrchestratorError;
use std::hash::Hash;
use std::path::PathBuf;

#[derive(Default)]
pub struct WorkspaceUpdate {
    pub changed_files: usize,
    pub queries_changed: bool,
    pub affected: Vec<WorkspaceChange>,
    pub errors: Vec<WorkspaceError>,
}

pub struct WorkspaceChange {
    pub index: usize,
    pub files: Vec<FileId>,
}

#[derive(Debug)]
pub struct WorkspaceError {
    pub root: PathBuf,
    pub cause: OrchestratorError,
}

impl std::fmt::Display for WorkspaceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.root.display(), self.cause)
    }
}

impl std::error::Error for WorkspaceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}

impl<K, W> Workspaces<K, W>
where
    K: Eq + Hash + Clone,
    W: AsRef<Workspace<K>> + AsMut<Workspace<K>>,
{
    /// Store file changes without analyzing them until [`Self::release_analysis`], so a run of
    /// changes shares one analysis. Held updates report nothing, and queries before the release
    /// see the old analysis.
    pub fn hold_analysis(&mut self) {
        self.held.get_or_insert_default();
    }

    pub fn release_analysis(&mut self) -> WorkspaceUpdate {
        self.start_held_analysis();
        self.finish_analysis()
    }

    /// Like [`Self::release_analysis`], but leaves most of the work to [`Self::continue_analysis`]. Until that is
    /// done, only completion may be answered, and only if [`Self::completes_unfinished`].
    pub fn start_held_analysis(&mut self) {
        let held = self.held.take().unwrap_or_default();
        self.start_changes(held);
    }

    /// Returns the update once all started changes are analyzed, or `None` if `interrupt` was requested before.
    pub fn continue_analysis(&mut self, interrupt: Interrupt<'_>) -> Option<WorkspaceUpdate> {
        for change in &self.unfinished {
            let workspace = self.entries[change.index].as_mut();
            match workspace.server.finish_refresh(interrupt) {
                Ok(true) => {}
                Ok(false) => return None,
                Err(cause) => self.errors.push(WorkspaceError { root: workspace.root.clone(), cause }),
            }
        }

        let affected = std::mem::take(&mut self.unfinished);
        Some(WorkspaceUpdate {
            changed_files: affected.iter().map(|change| change.files.len()).sum(),
            queries_changed: !affected.is_empty(),
            affected,
            errors: std::mem::take(&mut self.errors),
        })
    }

    /// Analyzes what [`Self::continue_analysis`] left, and keeps the results for its next update. Everything but
    /// completion needs this first.
    pub fn complete_analysis(&mut self) {
        if !self.unfinished.is_empty() {
            let WorkspaceUpdate { affected, errors, .. } = self.finish_analysis();
            self.unfinished = affected;
            self.errors = errors;
        }
    }

    /// Whether completion gives its full results while an analysis is unfinished.
    #[must_use]
    pub fn completes_unfinished(&self) -> bool {
        self.unfinished.iter().all(|change| self.entries[change.index].as_ref().server.completes_unfinished())
    }

    fn finish_analysis(&mut self) -> WorkspaceUpdate {
        self.continue_analysis(Interrupt::NEVER).unwrap_or_default()
    }

    fn start_changes(&mut self, changes: Vec<WorkspaceChange>) {
        for change in merge(changes) {
            let workspace = self.entries[change.index].as_mut();
            if change.files.is_empty() && workspace.server.is_initialized() {
                continue;
            }
            if let Err(cause) = workspace.server.start_refresh(&change.files) {
                self.errors.push(WorkspaceError { root: workspace.root.clone(), cause });
            }
            self.unfinished.push(change);
        }
        self.unfinished = merge(std::mem::take(&mut self.unfinished));
    }

    #[must_use]
    pub fn has_deferred_project_hooks(&self) -> bool {
        self.entries.iter().any(|entry| entry.as_ref().server.has_deferred_project_hooks())
    }

    /// Run the project-wide hooks left out by the last updates. Does nothing while an analysis is
    /// held, because its release leaves them out again. Returns `None` if `interrupt` was requested before they
    /// were done, and the next update then reports those that were.
    pub fn run_deferred_project_hooks(&mut self, interrupt: Interrupt<'_>) -> Option<WorkspaceUpdate> {
        if self.held.is_some() {
            return Some(WorkspaceUpdate::default());
        }
        self.complete_analysis();
        for index in 0..self.entries.len() {
            let workspace = self.entries[index].as_mut();
            match workspace.server.run_deferred_project_hooks(interrupt) {
                Ok(Some(false)) => {}
                Ok(Some(true)) => self.unfinished.push(WorkspaceChange { index, files: Vec::new() }),
                Ok(None) => return None,
                Err(cause) => self.errors.push(WorkspaceError { root: workspace.root.clone(), cause }),
            }
        }
        self.unfinished = merge(std::mem::take(&mut self.unfinished));
        Some(self.finish_analysis())
    }

    pub(super) fn refresh_changes(&mut self, changes: Vec<WorkspaceChange>) -> WorkspaceUpdate {
        if let Some(held) = &mut self.held {
            held.extend(changes);
            return WorkspaceUpdate::default();
        }
        self.start_changes(changes);
        self.finish_analysis()
    }
}

/// Sorts the changes and their files, with one change per workspace.
fn merge(mut changes: Vec<WorkspaceChange>) -> Vec<WorkspaceChange> {
    changes.sort_by_key(|change| change.index);
    changes.dedup_by(|next, change| {
        let same = next.index == change.index;
        if same {
            change.files.append(&mut next.files);
        }
        same
    });
    for change in &mut changes {
        change.files.sort_unstable();
        change.files.dedup();
    }
    changes
}
