use std::sync::Arc;
use std::sync::OnceLock;

use foldhash::HashMap;

use mago_analyzer::artifacts::editor::EditorFileData;
use mago_analyzer::interrupt::Interrupt;
use mago_analyzer::plugin::PluginRegistry;
use mago_codex::metadata::CodebaseMetadata;
use mago_codex::reference::SymbolReferences;
use mago_database::Database;
use mago_database::DatabaseReader;
use mago_database::file::{File, FileId};
use mago_database::membership::PathExclusions;
use mago_formatter::settings::FormatSettings;
use mago_orchestrator::error::OrchestratorError;
use mago_orchestrator::service::incremental_analysis::IncrementalAnalysisService;
use mago_php_version::PHPVersion;
use mago_reporting::IssueCollection;

use crate::capabilities::call_hierarchy::CallGraph;
use crate::capabilities::code_lens::{LensReferences, LensRelations};
use crate::file_analysis::FileAnalysis;
use crate::file_analysis::cache::FileAnalyses;
use crate::linter::LinterContext;
use crate::settings::Settings;
use crate::suppressions::Suppressions;

#[cfg(test)]
mod tests;

pub struct Server {
    database: Database<'static>,
    pub(crate) tokens: crate::lookup::TokenCache,
    service: IncrementalAnalysisService,
    pub(crate) php_version: PHPVersion,
    pub(crate) formatter: FormatSettings,
    pub(crate) formatter_enabled: bool,
    analyzer_enabled: bool,
    analyzer_excludes: PathExclusions,
    pub(crate) formatter_excludes: PathExclusions,
    pub suppressions: Suppressions,
    fallback_registry: Option<Arc<PluginRegistry>>,
    /// Problems that the user should hear about, for the frontend to take and show.
    pub warnings: Vec<String>,
    /// Whether the user can confirm single edits of a rename. Without it, a rename with a possible use is refused.
    pub confirms_renames: bool,
    file_analyses: FileAnalyses,
    pub(crate) call_graph: Option<CallGraph>,
    pub(crate) lens_references: HashMap<FileId, LensReferences>,
    pub(crate) lens_relations: HashMap<FileId, LensRelations>,
    /// Changed files whose linter and guard issues are not up to date yet.
    unfinished: Vec<FileId>,
    query_place: Option<QueryPlace>,
}

/// The place of a query in a file that still needs an analysis. The editor data is built on first use.
struct QueryPlace {
    file: FileId,
    offset: u32,
    editor: OnceLock<Option<Arc<EditorFileData>>>,
}

impl Server {
    #[must_use]
    pub fn new(
        database: Database<'static>,
        metadata: CodebaseMetadata,
        symbol_references: SymbolReferences,
        settings: Settings,
    ) -> Self {
        let Settings {
            php_version,
            features,
            mut parser,
            analyzer,
            linter,
            formatter,
            guard,
            plugin_registry,
            fallback_registry,
            external_linter,
            excludes,
            suppressions,
        } = settings;
        parser.recover_incomplete = true;

        let mut service = IncrementalAnalysisService::new(
            database.read_only(),
            metadata,
            symbol_references,
            analyzer,
            parser,
            plugin_registry,
        );
        service.set_editor_artifacts(features.analyzer);
        service.set_scan_only(!features.analyzer);

        let linter = LinterContext::new(linter, parser, features.linter)
            .with_excludes(excludes.linter)
            .with_external(external_linter);
        let file_analyses = FileAnalyses::new(linter, guard, features.analyzer, excludes.analyzer.clone());

        Self {
            database,
            tokens: crate::lookup::TokenCache::new(parser.lexer),
            service,
            php_version,
            formatter,
            formatter_enabled: features.formatter,
            analyzer_enabled: features.analyzer,
            analyzer_excludes: excludes.analyzer,
            formatter_excludes: excludes.formatter,
            suppressions,
            fallback_registry,
            warnings: Vec::new(),
            confirms_renames: false,
            file_analyses,
            call_graph: None,
            lens_references: HashMap::default(),
            lens_relations: HashMap::default(),
            unfinished: Vec::new(),
            query_place: None,
        }
    }

    /// Leave the after-analysis hooks of extensions out of [`Self::refresh_changed_files`], for
    /// [`Self::run_deferred_project_hooks`] to run once the edits stop.
    pub fn defer_project_hooks(&mut self) {
        self.service.defer_project_hooks(true);
    }

    #[must_use]
    pub fn has_deferred_project_hooks(&self) -> bool {
        self.service.has_deferred_project_hooks()
    }

    /// Returns whether the hooks ran, or `None` if `interrupt` was requested before they were done.
    ///
    /// # Errors
    ///
    /// Returns an error if a hook fails, and the analysis then fails without the extension hosts too.
    pub fn run_deferred_project_hooks(&mut self, interrupt: Interrupt<'_>) -> Result<Option<bool>, OrchestratorError> {
        match self.service.run_deferred_project_hooks(interrupt) {
            Ok(ran) => Ok(ran),
            Err(error) => self.recover(Err(error)).map(|()| Some(true)),
        }
    }

    #[must_use]
    pub fn database(&self) -> &Database<'static> {
        &self.database
    }

    fn clear_query_caches(&mut self) {
        self.call_graph = None;
        self.lens_references.clear();
        self.lens_relations.clear();
    }

    /// Builtin and plugin-owned sources are read-only; host buffers need no disk path.
    pub(crate) fn editable_file(&self, file: FileId) -> Option<Arc<File>> {
        self.database.get(&file).ok().filter(|file| !file.file_type.is_builtin() && !file.file_type.is_external())
    }

    pub(crate) fn can_edit_files(&self, files: impl IntoIterator<Item = FileId>) -> bool {
        files.into_iter().all(|file| self.editable_file(file).is_some())
    }

    pub(crate) fn parser_settings(&self) -> mago_syntax::settings::ParserSettings {
        self.file_analyses.parser_settings()
    }

    pub fn database_mut(&mut self) -> &mut Database<'static> {
        self.clear_query_caches();
        &mut self.database
    }

    #[must_use]
    pub fn codebase(&self) -> &CodebaseMetadata {
        self.service.codebase()
    }

    #[must_use]
    pub fn is_initialized(&self) -> bool {
        self.service.is_initialized()
    }

    pub fn analyzer_issues(&self) -> impl Iterator<Item = &IssueCollection> + '_ {
        self.service.issue_collections().filter(|_| self.analyzer_enabled)
    }

    #[must_use]
    pub fn excludes_analyzer_issues(&self, file: FileId) -> bool {
        !self.analyzer_excludes.is_empty()
            && self.database.get_ref(&file).is_ok_and(|file| self.analyzer_excludes.excludes_file(file))
    }

    #[must_use]
    pub fn reports_file_diagnostics(&self) -> bool {
        self.file_analyses.reports_any()
    }

    pub fn shared_analyzer_issues(&self) -> impl Iterator<Item = (Option<FileId>, bool, &Arc<IssueCollection>)> + '_ {
        self.service.shared_issue_collections().filter(|_| self.analyzer_enabled)
    }

    /// # Errors
    ///
    /// Returns an error if the analysis fails.
    pub fn analyze(&mut self) -> Result<(), OrchestratorError> {
        self.prepare_analysis();
        let result = self.service.analyze_without_collecting();
        self.recover(result)
    }

    /// An extension host that fails ends the analysis. Try again, because a dead worker starts again,
    /// then go on without the hosts rather than without an analysis.
    fn recover(&mut self, result: Result<(), OrchestratorError>) -> Result<(), OrchestratorError> {
        let Err(error) = result else { return Ok(()) };
        if self.fallback_registry.is_some() && self.service.analyze_without_collecting().is_ok() {
            return Ok(());
        }
        let Some(registry) = self.fallback_registry.take() else { return Err(error) };
        self.warnings.push(format!("analyzer plugins from extension hosts are off until the project reloads: {error}"));
        self.service.set_plugin_registry(registry);
        self.service.analyze_without_collecting()
    }

    fn warn_about_external_rules(&mut self) {
        let failure = self.file_analyses.take_external_failure();
        self.warnings.extend(
            failure
                .map(|error| format!("linter rules from extension hosts are off until the project reloads: {error}")),
        );
    }

    fn prepare_analysis(&mut self) {
        self.clear_query_caches();
        self.service.update_database(self.database.read_only());
    }

    /// # Errors
    ///
    /// Returns an error if the analysis fails.
    pub fn refresh_changed_files(&mut self, changed: &[FileId]) -> Result<(), OrchestratorError> {
        let started = self.start_refresh(changed);
        let finished = self.finish_refresh(Interrupt::NEVER);
        started.and(finished.map(drop))
    }

    /// Updates the declarations of changed files, and leaves the rest of [`Self::refresh_changed_files`] to
    /// [`Self::finish_refresh`]. Until then only [`Self::get_completion`] gives current results.
    ///
    /// # Errors
    ///
    /// Returns an error if the analysis fails.
    pub fn start_refresh(&mut self, changed: &[FileId]) -> Result<(), OrchestratorError> {
        self.invalidate_artifacts(changed);
        self.tokens.invalidate(changed.iter().copied());
        self.prepare_analysis();
        self.unfinished.extend_from_slice(changed);
        self.unfinished.sort_unstable();
        self.unfinished.dedup();
        let result = self.service.start_incremental(Some(changed));
        self.recover(result)
    }

    /// Returns `false` if `interrupt` was requested before everything was up to date. Call it again then, or
    /// after another [`Self::start_refresh`].
    ///
    /// # Errors
    ///
    /// Returns an error if the analysis fails.
    pub fn finish_refresh(&mut self, interrupt: Interrupt<'_>) -> Result<bool, OrchestratorError> {
        let result = match self.service.finish_incremental(interrupt) {
            Ok(false) => return Ok(false),
            Ok(true) if interrupt.is_requested() && !self.unfinished.is_empty() => return Ok(false),
            result => self.recover(result.map(drop)),
        };
        let changed = std::mem::take(&mut self.unfinished);
        self.file_analyses.refresh_diagnostics(&self.database, &changed);
        self.warn_about_external_rules();
        result.map(|()| true)
    }

    /// Whether [`Self::get_completion`] gives its full results before [`Self::finish_refresh`].
    #[must_use]
    pub fn completes_unfinished(&self) -> bool {
        self.service.can_analyze_around()
    }

    /// Makes [`Self::editor_file`] cover the code around `offset` while the file needs an analysis.
    pub(crate) fn enter_query(&mut self, file: FileId, offset: u32) {
        self.query_place =
            self.service.needs_analysis(file).then(|| QueryPlace { file, offset, editor: OnceLock::new() });
    }

    pub(crate) fn leave_query(&mut self) {
        self.query_place = None;
    }

    pub fn editor_file(&self, file_id: FileId) -> Option<Arc<EditorFileData>> {
        match self.query_place.as_ref().filter(|place| place.file == file_id) {
            Some(place) => {
                place.editor.get_or_init(|| self.service.analyze_around(place.file, place.offset).map(Arc::new)).clone()
            }
            None => self.service.editor_file(file_id).map(Arc::clone),
        }
    }

    pub fn invalidate_artifacts(&mut self, files: &[FileId]) {
        self.clear_query_caches();
        self.file_analyses.invalidate(files);
    }

    pub fn file_analysis_for(&mut self, file_id: FileId) -> Option<Arc<FileAnalysis>> {
        let file = self.database.get(&file_id).ok()?;
        Some(if self.unfinished.contains(&file_id) {
            self.file_analyses.get_or_build_without_issues(&file)
        } else {
            self.file_analyses.get_or_build(&file)
        })
    }

    pub fn refresh_all_host_analyses(&mut self) {
        self.clear_query_caches();
        self.file_analyses.refresh_all(&self.database);
        self.warn_about_external_rules();
    }

    pub fn lint_issues(&self) -> impl Iterator<Item = &IssueCollection> + '_ {
        self.file_analyses.analyses().map(|analysis| &analysis.lint_issues)
    }

    pub fn lint_issue_sources(&self) -> impl Iterator<Item = (FileId, &Arc<FileAnalysis>)> + '_ {
        self.file_analyses.sources()
    }

    pub fn analyses(&self) -> impl Iterator<Item = &Arc<FileAnalysis>> + '_ {
        self.file_analyses.analyses()
    }
}
