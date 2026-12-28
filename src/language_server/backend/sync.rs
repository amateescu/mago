use std::time::Instant;

use mago_analyzer::interrupt::Interrupt;
use tower_lsp_server::gen_lsp_types::{FileChangeType, FileEvent, MessageType, Uri};

use crate::config::language_server::Provider;
use crate::language_server::registry::{WorkspaceRegistry, WorkspaceUpdate, disk_events};

use super::Backend;
use super::restarts::WeakBackend;

impl Backend {
    /// Runs `step` until it returns an update, and publishes the update.
    ///
    /// If `lets_completion_pass` is set, a completion that arrives in the meantime is answered at once, and then
    /// `step` runs again. An edit that arrives in the meantime ends this without an update, because the update of
    /// the edit covers both. Every other message waits for the end.
    pub(super) async fn update_interruptibly(
        &self,
        lets_completion_pass: bool,
        mut step: impl FnMut(&mut WorkspaceRegistry, Interrupt<'_>) -> Option<WorkspaceUpdate>,
    ) {
        let started = Instant::now();
        let Some(session) = self.session.get() else { return };
        let is_interrupted = || self.tasks.buffer_follows() || lets_completion_pass && self.tasks.completion_waits();
        loop {
            let update = session.with_unfinished_registry(|registry| {
                let update = step(registry, Interrupt::when(&is_interrupted))?;
                Some((update, registry.take_warnings(), registry.has_deferred_project_hooks()))
            });
            if let Some((update, warnings, hooks_deferred)) = update {
                self.publish_update(started, update, warnings, hooks_deferred).await;
                return;
            }
            if self.tasks.buffer_follows() {
                return;
            }
            self.tasks.run_completions().await;
        }
    }

    /// Database writes and their analysis share one lock, so queries cannot see stale caches.
    /// Returns whether the update finished without errors.
    pub(super) async fn apply_registry_update<F>(&self, mutate: F) -> bool
    where
        F: FnOnce(&mut WorkspaceRegistry) -> WorkspaceUpdate + Send + 'static,
    {
        let started = Instant::now();
        let Some(session) = self.session.get() else { return false };
        let (update, warnings, hooks_deferred) = session.with_registry_mut(|registry| {
            (mutate(registry), registry.take_warnings(), registry.has_deferred_project_hooks())
        });
        self.publish_update(started, update, warnings, hooks_deferred).await
    }

    /// Returns whether the update finished without errors.
    pub(super) async fn publish_update(
        &self,
        started: Instant,
        update: WorkspaceUpdate,
        warnings: Vec<String>,
        hooks_deferred: bool,
    ) -> bool {
        let Some(session) = self.session.get() else { return false };
        let succeeded = update.errors.is_empty();

        if update.changed_files > 0 {
            tracing::debug!(files = update.changed_files, elapsed = ?started.elapsed(), "incremental analysis");
        }

        for error in update.errors {
            tracing::error!(%error, "incremental analysis failed");
            self.client
                .log_message(MessageType::Error, format!("mago-server: incremental analysis failed: {error}"))
                .await;
        }

        self.show_warnings(warnings).await;
        self.publish_diagnostics(update.diagnostics).await;
        if update.refresh_code_lenses
            && self.config.supports_provider(Provider::CodeLens)
            && self.providers().is_enabled(Provider::CodeLens)
        {
            session.refresh_code_lenses(&self.client);
        }
        if hooks_deferred {
            self.schedule_project_hooks();
        }
        succeeded
    }

    /// The run takes its turn behind queued edits and queries, like a restart.
    fn schedule_project_hooks(&self) {
        let Some(session) = self.session.get() else { return };
        let backend = WeakBackend::new(self);
        session.schedule_project_hooks(move || {
            if let Some(backend) = backend.upgrade() {
                let tasks = backend.tasks.clone();
                tasks.spawn(async move {
                    backend.update_interruptibly(true, WorkspaceRegistry::run_deferred_project_hooks).await;
                });
            }
        });
    }

    pub(super) async fn apply_disk_change(&self, uri: Uri) {
        self.apply_disk_changes(vec![FileEvent { uri, kind: FileChangeType::Changed }]).await;
    }

    pub(super) async fn apply_disk_changes(&self, changes: Vec<FileEvent>) {
        let events = disk_events(changes);
        let held = self.hold_for_restarts(&events);
        self.apply_registry_update(move |registry| {
            registry.change_disk_files(events, |folder| !held.iter().any(|held| held == folder))
        })
        .await;
        self.refresh_watchers();
    }
}
