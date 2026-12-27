use super::analyze::*;
use crate::{lsp::*, models::*, utils};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use tokio::{
    sync::{RwLock, watch},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;
use tower_lsp_server::gen_lsp_types;
use tower_lsp_server::jsonrpc;
use tower_lsp_server::{Client, LanguageServer, LspService};

#[derive(serde::Deserialize, Clone, Debug)]
#[serde(rename_all = "snake_case")]
pub struct AnalyzeRequest {}
#[derive(serde::Serialize, Clone, Debug)]
pub struct AnalyzeResponse {}

/// RustOwl LSP server backend
pub struct Backend {
    client: Client,
    analyzers: Arc<RwLock<Vec<Analyzer>>>,
    status: Arc<RwLock<progress::AnalysisStatus>>,
    analyzed: Arc<RwLock<Option<Crate>>>,
    processes: Arc<RwLock<JoinSet<()>>>,
    process_tokens: Arc<RwLock<BTreeMap<usize, CancellationToken>>>,
    work_done_progress: Arc<RwLock<bool>>,
    /// paths the editor currently has open; the compiler analyses only these
    open_files: Arc<RwLock<BTreeSet<PathBuf>>>,
    /// open files the current or last analysis was launched with
    analyzed_files: Arc<RwLock<BTreeSet<PathBuf>>>,
    /// bumped when an analysis finishes, so waiters can tell a stale run
    analysis_done: Arc<watch::Sender<u64>>,
    analysis_run: Arc<AtomicU64>,
}

impl Backend {
    pub fn new(client: Client) -> Self {
        Self {
            client,
            analyzers: Arc::new(RwLock::new(Vec::new())),
            analyzed: Arc::new(RwLock::new(None)),
            status: Arc::new(RwLock::new(progress::AnalysisStatus::Finished)),
            processes: Arc::new(RwLock::new(JoinSet::new())),
            process_tokens: Arc::new(RwLock::new(BTreeMap::new())),
            work_done_progress: Arc::new(RwLock::new(false)),
            open_files: Arc::new(RwLock::new(BTreeSet::new())),
            analyzed_files: Arc::new(RwLock::new(BTreeSet::new())),
            analysis_done: Arc::new(watch::channel(0).0),
            analysis_run: Arc::new(AtomicU64::new(0)),
        }
    }

    async fn add_analyze_target(&self, path: &Path) -> bool {
        if let Ok(new_analyzer) = Analyzer::new(&path).await {
            let mut analyzers = self.analyzers.write().await;
            for analyzer in &*analyzers {
                if analyzer.target_path() == new_analyzer.target_path() {
                    return true;
                }
            }
            analyzers.push(new_analyzer);
            true
        } else {
            false
        }
    }

    pub async fn analyze(&self, _params: AnalyzeRequest) -> jsonrpc::Result<AnalyzeResponse> {
        tracing::info!("rustowl/analyze request received");
        self.do_analyze().await;
        Ok(AnalyzeResponse {})
    }
    async fn do_analyze(&self) {
        self.shutdown_subprocesses().await;
        self.analyze_with_options(false, false).await;
    }

    async fn analyze_with_options(&self, all_targets: bool, all_features: bool) {
        tracing::info!("wait 100ms for rust-analyzer");
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        tracing::info!("stop running analysis processes");
        self.shutdown_subprocesses().await;

        tracing::info!("start analysis");
        let run = self.analysis_run.fetch_add(1, Ordering::SeqCst) + 1;
        let open_files: Vec<PathBuf> = self.open_files.read().await.iter().cloned().collect();
        *self.analyzed_files.write().await = open_files.iter().cloned().collect();
        *self.status.write().await = progress::AnalysisStatus::Analyzing;
        let analyzers = { self.analyzers.read().await.clone() };

        tracing::info!("analyze {} workspace(s)...", analyzers.len());
        for analyzer in analyzers {
            let analyzed = self.analyzed.clone();
            let client = self.client.clone();
            let work_done_progress = self.work_done_progress.clone();
            let cancellation_token = CancellationToken::new();

            let cancellation_token_key = {
                let token = cancellation_token.clone();
                let mut tokens = self.process_tokens.write().await;
                let key = if let Some(key) = tokens.last_entry().map(|v| *v.key()) {
                    key + 1
                } else {
                    1
                };
                tokens.insert(key, token);
                key
            };

            let process_tokens = self.process_tokens.clone();
            let open_files = open_files.clone();
            self.processes.write().await.spawn(async move {
                let mut progress_token = None;
                if *work_done_progress.read().await {
                    progress_token = Some(progress::ProgressToken::begin(client).await);
                }

                let Some(mut iter) = analyzer
                    .analyze(all_targets, all_features, &open_files)
                    .await
                else {
                    tracing::error!(
                        "could not launch rustowl for {}",
                        analyzer.target_path().display()
                    );
                    return;
                };
                let mut analyzed_package_count = 0;
                while let Some(event) = tokio::select! {
                    _ = cancellation_token.cancelled() => None,
                    event = iter.next_event() => event,
                } {
                    match event {
                        AnalyzerEvent::CrateChecked {
                            package,
                            package_count,
                        } => {
                            analyzed_package_count += 1;
                            if let Some(token) = &progress_token {
                                let percentage =
                                    (analyzed_package_count * 100 / package_count).min(100);
                                token
                                    .report(format!("{package} analyzed"), percentage as u32)
                                    .await;
                            }
                        }
                        AnalyzerEvent::Analyzed(ws) => {
                            let write = &mut *analyzed.write().await;
                            for krate in ws.0.into_values() {
                                if let Some(write) = write {
                                    write.merge(krate);
                                } else {
                                    *write = Some(krate);
                                }
                            }
                        }
                    }
                }
                // remove cancellation token from list
                process_tokens.write().await.remove(&cancellation_token_key);

                if let Some(progress_token) = progress_token {
                    progress_token.finish().await;
                }
            });
        }

        let processes = self.processes.clone();
        let status = self.status.clone();
        let analyzed = self.analyzed.clone();
        let analysis_done = self.analysis_done.clone();
        let analysis_run = self.analysis_run.clone();
        tokio::spawn(async move {
            while { processes.write().await.join_next().await }.is_some() {}
            let mut status = status.write().await;
            if analysis_run.load(Ordering::SeqCst) != run {
                return;
            }
            let analyzed = analyzed.write().await;
            if *status != progress::AnalysisStatus::Error {
                if analyzed.as_ref().map(|v| v.0.len()).unwrap_or(0) == 0 {
                    *status = progress::AnalysisStatus::Error;
                } else {
                    *status = progress::AnalysisStatus::Finished;
                }
            }
            drop(analyzed);
            drop(status);
            analysis_done.send_modify(|v| *v = v.wrapping_add(1));
        });
    }

    async fn decos(
        &self,
        filepath: &Path,
        position: Loc,
    ) -> Result<Vec<decoration::Deco>, progress::AnalysisStatus> {
        let mut selected = decoration::SelectLocal::new(position);
        let mut error = progress::AnalysisStatus::Error;
        if let Some(analyzed) = &*self.analyzed.read().await {
            for (filename, file) in analyzed.0.iter() {
                if &filepath.to_string_lossy() == filename {
                    if !file.items.is_empty() {
                        error = progress::AnalysisStatus::Finished;
                    }
                    for item in &file.items {
                        utils::mir_visit(item, &mut selected);
                    }
                }
            }

            let mut calc = decoration::CalcDecos::new(selected.selected().iter().copied());
            for (filename, file) in analyzed.0.iter() {
                if &filepath.to_string_lossy() == filename {
                    for item in &file.items {
                        utils::mir_visit(item, &mut calc);
                    }
                }
            }
            calc.handle_overlapping();
            let decos = calc.decorations();
            if !decos.is_empty() {
                Ok(decos)
            } else {
                Err(error)
            }
        } else {
            Err(error)
        }
    }

    /// Make sure `path` has been through an analysis.
    ///
    /// A file opened after the last analysis is only in the results once the
    /// analysis `did_open` started finishes, and the editor does not ask again
    /// by itself, so a cursor request waits for it.
    async fn ensure_analyzed(&self, path: &Path) {
        let name = path.to_string_lossy();
        let has_file = |analyzed: &Option<Crate>| {
            analyzed
                .as_ref()
                .is_some_and(|a| a.0.contains_key(name.as_ref()))
        };
        loop {
            if has_file(&*self.analyzed.read().await) {
                return;
            }
            let mut done = self.analysis_done.subscribe();
            let included = self.analyzed_files.read().await.contains(path);
            let analyzing = *self.status.read().await == progress::AnalysisStatus::Analyzing;
            if !included {
                self.open_files.write().await.insert(path.to_path_buf());
                self.do_analyze().await;
            } else if !analyzing {
                return;
            }
            while *self.status.read().await == progress::AnalysisStatus::Analyzing {
                if done.changed().await.is_err() {
                    return;
                }
            }
        }
    }

    pub async fn cursor(
        &self,
        params: decoration::CursorRequest,
    ) -> jsonrpc::Result<decoration::Decorations> {
        if let Some(path) = params.path() {
            self.ensure_analyzed(&path).await;
        }
        let is_analyzed = self.analyzed.read().await.is_some();
        let status = *self.status.read().await;
        if let Some(path) = params.path()
            && let Ok(text) = std::fs::read_to_string(&path)
        {
            let position = params.position();
            let pos = Loc(utils::line_char_to_index(
                &text,
                position.line,
                position.character,
            ));
            let (decos, status) = match self.decos(&path, pos).await {
                Ok(v) => (v, status),
                Err(e) => (
                    Vec::new(),
                    if status == progress::AnalysisStatus::Finished {
                        e
                    } else {
                        status
                    },
                ),
            };
            let decorations = decos.into_iter().map(|v| v.to_lsp_range(&text)).collect();
            return Ok(decoration::Decorations {
                is_analyzed,
                status,
                path: Some(path),
                decorations,
            });
        }
        Ok(decoration::Decorations {
            is_analyzed,
            status,
            path: None,
            decorations: Vec::new(),
        })
    }

    pub async fn check(path: impl AsRef<Path>) -> bool {
        Self::check_with_options(path, false, false).await
    }

    pub async fn check_with_options(
        path: impl AsRef<Path>,
        all_targets: bool,
        all_features: bool,
    ) -> bool {
        let path = path.as_ref();
        let (service, _) = LspService::build(Backend::new).finish();
        let backend = service.inner();

        if backend.add_analyze_target(path).await {
            backend
                .analyze_with_options(all_targets, all_features)
                .await;
            while backend.processes.write().await.join_next().await.is_some() {}
            backend
                .analyzed
                .read()
                .await
                .as_ref()
                .map(|v| !v.0.is_empty())
                .unwrap_or(false)
        } else {
            false
        }
    }

    pub async fn shutdown_subprocesses(&self) {
        {
            let mut tokens = self.process_tokens.write().await;
            while let Some((_, token)) = tokens.pop_last() {
                token.cancel();
            }
        }
        self.processes.write().await.shutdown().await;
    }
}

impl LanguageServer for Backend {
    async fn initialize(
        &self,
        params: gen_lsp_types::InitializeParams,
    ) -> jsonrpc::Result<gen_lsp_types::InitializeResult> {
        let mut workspaces = Vec::new();
        if let Some(gen_lsp_types::WorkspaceFolders::WorkspaceFolderList(folders)) =
            params.workspace_folders_initialize_params.workspace_folders
        {
            workspaces.extend(
                folders
                    .iter()
                    .filter_map(|v| utils::uri_to_file_path(&v.uri)),
            );
        }
        for path in workspaces {
            self.add_analyze_target(&path).await;
        }
        self.do_analyze().await;

        let sync_options = gen_lsp_types::TextDocumentSyncOptions {
            open_close: Some(true),
            save: Some(gen_lsp_types::Save::Bool(true)),
            change: Some(gen_lsp_types::TextDocumentSyncKind::Incremental),
            ..Default::default()
        };
        let workspace_cap = gen_lsp_types::WorkspaceOptions {
            workspace_folders: Some(gen_lsp_types::WorkspaceFoldersServerCapabilities {
                supported: Some(true),
                change_notifications: Some(gen_lsp_types::ChangeNotifications::Bool(true)),
            }),
            ..Default::default()
        };
        let server_cap = gen_lsp_types::ServerCapabilities {
            text_document_sync: Some(gen_lsp_types::TextDocumentSync::Options(sync_options)),
            workspace: Some(workspace_cap),
            ..Default::default()
        };
        let init_res = gen_lsp_types::InitializeResult {
            capabilities: server_cap,
            ..Default::default()
        };
        let health_checker = async move {
            // `processId` is an `i32` per the spec, while `process_alive` takes a
            // `u32` pid, so a nonsensical negative value just disables the check.
            if let Some(pid) = params.process_id.and_then(|v| u32::try_from(v).ok()) {
                loop {
                    tokio::time::sleep(tokio::time::Duration::from_secs(30)).await;
                    if !process_alive::state(process_alive::Pid::from(pid)).is_alive() {
                        panic!("The client process is dead");
                    }
                }
            }
        };
        if params
            .capabilities
            .window
            .and_then(|v| v.work_done_progress)
            .unwrap_or(false)
        {
            *self.work_done_progress.write().await = true;
        }
        tokio::spawn(health_checker);
        Ok(init_res)
    }

    async fn did_change_workspace_folders(
        &self,
        params: gen_lsp_types::DidChangeWorkspaceFoldersParams,
    ) -> () {
        for added in params.event.added {
            if let Some(path) = utils::uri_to_file_path(&added.uri)
                && self.add_analyze_target(&path).await
            {
                self.do_analyze().await;
            }
        }
    }

    async fn did_open(&self, params: gen_lsp_types::DidOpenTextDocumentParams) {
        if let Some(path) = utils::uri_to_file_path(&params.text_document.uri)
            && path.is_file()
            && params.text_document.language_id == gen_lsp_types::LanguageKind::Rust
        {
            self.open_files.write().await.insert(path.clone());
            if self.add_analyze_target(&path).await {
                self.do_analyze().await;
            }
        }
    }

    async fn did_close(&self, params: gen_lsp_types::DidCloseTextDocumentParams) {
        if let Some(path) = utils::uri_to_file_path(&params.text_document.uri) {
            self.open_files.write().await.remove(&path);
        }
    }

    async fn did_change(&self, _params: gen_lsp_types::DidChangeTextDocumentParams) {
        *self.analyzed.write().await = None;
        self.shutdown_subprocesses().await;
    }

    async fn shutdown(&self) -> jsonrpc::Result<()> {
        self.shutdown_subprocesses().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[tokio::test]
    async fn cursor_waits_for_the_analysis_that_includes_a_new_file() {
        let (service, _) = LspService::build(Backend::new).finish();
        let backend = service.inner();
        let path = Path::new("/tmp/late.rs");
        backend
            .analyzed_files
            .write()
            .await
            .insert(path.to_path_buf());
        *backend.status.write().await = progress::AnalysisStatus::Analyzing;
        let analyzed = backend.analyzed.clone();
        let status = backend.status.clone();
        let done = backend.analysis_done.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            let key = path.to_string_lossy().to_string();
            *analyzed.write().await =
                Some(Crate(HashMap::from([(key, File { items: Vec::new() })])));
            *status.write().await = progress::AnalysisStatus::Finished;
            done.send_modify(|v| *v = v.wrapping_add(1));
        });

        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            backend.ensure_analyzed(path),
        )
        .await
        .unwrap();
        let analyzed = backend.analyzed.read().await;
        assert!(analyzed.as_ref().unwrap().0.contains_key("/tmp/late.rs"));
    }

    #[tokio::test]
    async fn cursor_does_not_restart_analysis_for_an_empty_analysed_file() {
        let (service, _) = LspService::build(Backend::new).finish();
        let backend = service.inner();
        let path = Path::new("/tmp/empty.rs");
        backend
            .analyzed_files
            .write()
            .await
            .insert(path.to_path_buf());
        *backend.status.write().await = progress::AnalysisStatus::Finished;

        tokio::time::timeout(
            std::time::Duration::from_millis(50),
            backend.ensure_analyzed(path),
        )
        .await
        .expect("an empty file that was already analysed must not trigger another analysis");
    }
}
