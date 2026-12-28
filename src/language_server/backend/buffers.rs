use tower_lsp_server::gen_lsp_types::Uri;

use crate::language_server::registry::WorkspaceRegistry;

use super::Backend;

impl Backend {
    pub(super) async fn apply_buffer_open(&self, uri: Uri, text: String, version: i32) {
        self.apply_buffer(|registry, last| registry.open_buffer(uri, text, version, last)).await;
    }

    pub(super) async fn apply_buffer_change(&self, uri: Uri, text: String, version: i32) {
        self.apply_buffer(|registry, last| registry.change_buffer(uri, text, version, last)).await;
    }

    pub(super) async fn apply_buffer_close(&self, uri: Uri) {
        self.apply_registry_update(move |registry| registry.close_buffer(&uri)).await;
    }

    /// Stores a text and updates its declarations, then analyzes it. Completion is already correct after the first
    /// part. An edit that arrives during the second part takes over the analysis, so it doesn't wait for the
    /// results of a text that it replaces.
    async fn apply_buffer(&self, store: impl FnOnce(&mut WorkspaceRegistry, bool)) {
        let Some(session) = self.session.get() else { return };
        let last = !self.tasks.buffer_follows();
        let completes_unfinished = session.with_unfinished_registry(|registry| {
            store(registry, last);
            registry.completes_unfinished()
        });
        if last {
            self.update_interruptibly(completes_unfinished, WorkspaceRegistry::continue_analysis).await;
        }
    }
}
