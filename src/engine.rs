use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::Value;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::config::PluginConfig;
use crate::context::ContextEngine;
use crate::document::{parse_changes, DocumentStore};
use crate::fim::{FimClient, FimError, FimRequest, FimResponse, SessionStats};
use crate::lsp_context::{
    find_lsp_query_symbol, format_display_path, parse_lsp_hover_text, parse_lsp_locations,
    to_lsp_position, LspDefinitionEntry, LspEncoding, LspServerInfo,
};
use crate::postprocess::{
    advance_position, clean_completion, clean_completion_with_syntax, normalize_lf, take_next_word,
    ActiveGhost, CompletionCache, GhostAdvance, DEFAULT_MAX_GHOST_BYTES, DEFAULT_MAX_GHOST_LINES,
};
use crate::rpc::{Position, RpcSender};
use crate::{log_debug, log_warn};

const STATUS_ID: &str = "ghost-tab";
const MIN_GHOST_PROTOCOL_REVISION: u64 = 47;
/// Maximum age for an unanswered JSON-RPC request before it is evicted from `pending_rpc`.
const PENDING_RPC_TTL: Duration = Duration::from_secs(10);
/// Cooldown before re-probing `winc/lspServers` on a document that previously reported none.
const LSP_RECHECK_COOLDOWN: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
struct CursorState {
    document: u64,
    revision: u64,
    position: Position,
    has_selection: bool,
    multi_cursor: bool,
}

#[derive(Debug, Clone)]
struct PendingTrigger {
    document: u64,
    revision: u64,
    position: Position,
    manual: bool,
    deadline: Instant,
}

#[derive(Debug)]
struct PendingRpcEntry {
    sent_at: Instant,
    request: PendingRpcRequest,
}

#[derive(Debug)]
enum PendingRpcRequest {
    GetApiKey,
    ResyncEditor,
    LspServers {
        document: u64,
    },
    LspDefinition {
        document: u64,
        revision: u64,
        symbol: String,
        lsp_line: u32,
        lsp_char: u32,
        fallback_to_hover: bool,
    },
    LspHover {
        symbol: String,
    },
    PartialAccept {
        document: u64,
        base_revision: u64,
        insert_pos: Position,
        accepted_word: String,
        remainder: String,
    },
}

#[derive(Debug, Clone)]
enum LspServerLookup {
    Attached(LspServerInfo),
    Unavailable { checked_at: Instant },
}

/// Tracks an in-flight `accept-word` edit so `winc/documentChanged` and the `winc/applyEdit`
/// response can arrive in either order without triggering a duplicate completion or dropping
/// the remaining ghost text.
#[derive(Debug, Clone)]
struct PendingPartialAccept {
    document: u64,
    insert_pos: Position,
    accepted_word_lf: String,
    remainder: String,
    next_pos: Position,
    doc_change_revision: Option<u64>,
    rpc_response_revision: Option<u64>,
}

/// Events produced by background FIM streaming tasks and consumed by [`Engine`].
pub enum WorkerEvent {
    Partial {
        seq: u64,
        document: u64,
        revision: u64,
        position: Position,
        suffix: String,
        single_line: bool,
        raw: String,
    },
    Done {
        seq: u64,
        document: u64,
        revision: u64,
        position: Position,
        language: String,
        prefix: String,
        suffix: String,
        single_line: bool,
        cache_key: u64,
        result: Result<FimResponse, FimError>,
    },
}

/// Core plugin state machine coordinating Winc JSON-RPC notifications, LSP prefetching,
/// cross-file context retrieval, debounced FIM streaming, and ghost-text lifecycle.
pub struct Engine {
    rpc: RpcSender,
    fim: FimClient,
    config: PluginConfig,
    runtime_paused: bool,
    should_exit: bool,
    ghost_supported: bool,
    max_ghost_bytes: usize,
    max_ghost_lines: usize,
    secret_api_key: Option<String>,
    api_key_loaded: bool,
    next_rpc_id: u64,
    pending_rpc: HashMap<u64, PendingRpcEntry>,
    docs: DocumentStore,
    lsp_servers: HashMap<u64, LspServerLookup>,
    last_lsp_query: Option<(u64, String, Position)>,
    context: ContextEngine,
    cursor: Option<CursorState>,
    active_ghost: Option<ActiveGhost>,
    pending_partial_accept: Option<PendingPartialAccept>,
    pending_trigger: Option<PendingTrigger>,
    awaiting_selection_for: Option<(u64, u64)>,
    in_flight_seq: u64,
    in_flight_task: Option<JoinHandle<()>>,
    worker_tx: mpsc::UnboundedSender<WorkerEvent>,
    cache: CompletionCache,
    stats: SessionStats,
    last_error: Option<String>,
}

impl Engine {
    /// Creates a new [`Engine`] wired to the JSON-RPC sender, HTTP FIM client, and worker channel.
    pub fn new(
        rpc: RpcSender,
        fim: FimClient,
        worker_tx: mpsc::UnboundedSender<WorkerEvent>,
    ) -> Self {
        Self {
            rpc,
            fim,
            config: PluginConfig::default(),
            runtime_paused: false,
            should_exit: false,
            ghost_supported: false,
            max_ghost_bytes: DEFAULT_MAX_GHOST_BYTES,
            max_ghost_lines: DEFAULT_MAX_GHOST_LINES,
            secret_api_key: None,
            api_key_loaded: false,
            next_rpc_id: 1,
            pending_rpc: HashMap::new(),
            docs: DocumentStore::default(),
            lsp_servers: HashMap::new(),
            last_lsp_query: None,
            context: ContextEngine::default(),
            cursor: None,
            active_ghost: None,
            pending_partial_accept: None,
            pending_trigger: None,
            awaiting_selection_for: None,
            in_flight_seq: 0,
            in_flight_task: None,
            worker_tx,
            cache: CompletionCache::new(64),
            stats: SessionStats::default(),
            last_error: None,
        }
    }

    /// Returns `true` once a `winc/exit` notification has requested graceful shutdown.
    pub fn should_exit(&self) -> bool {
        self.should_exit
    }

    /// Returns the deadline of the currently scheduled debounced trigger, if any.
    pub fn next_trigger_deadline(&self) -> Option<Instant> {
        self.pending_trigger.as_ref().map(|t| t.deadline)
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_rpc_id;
        self.next_rpc_id += 1;
        id
    }

    fn insert_pending_rpc(&mut self, id: u64, request: PendingRpcRequest) {
        self.pending_rpc.insert(
            id,
            PendingRpcEntry {
                sent_at: Instant::now(),
                request,
            },
        );
    }

    /// Removes unanswered JSON-RPC entries older than `PENDING_RPC_TTL` so a stalled
    /// server cannot permanently exhaust the in-flight RPC budget.
    fn evict_stale_pending_rpc(&mut self) {
        let now = Instant::now();
        self.pending_rpc
            .retain(|_, entry| now.duration_since(entry.sent_at) < PENDING_RPC_TTL);
    }

    fn has_pending_lsp_servers_query(&self, document: u64) -> bool {
        self.pending_rpc.values().any(|entry| {
            matches!(
                entry.request,
                PendingRpcRequest::LspServers { document: d } if d == document
            )
        })
    }

    fn effective_api_key(&self) -> Option<String> {
        if let Some(ref key) = self.secret_api_key {
            let trimmed = key.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
        for env_name in self.config.provider.env_var_names() {
            if let Ok(env_key) = std::env::var(env_name) {
                let trimmed = env_key.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_owned());
                }
            }
        }
        None
    }

    fn is_auto_enabled(&self) -> bool {
        self.config.enabled && !self.runtime_paused
    }

    fn format_stats_line(&self) -> String {
        if self.stats.requests == 0 && self.stats.cache_served_local == 0 {
            return format!(
                "GhostTab ({} / {})\nClick to pause/resume · Alt+\\ trigger · Alt+Right accept word",
                self.config.provider.as_str(),
                self.config.effective_model()
            );
        }
        let cache_str = match self.stats.cache_hit_ratio() {
            Some(r) => format!("{:.0}% KV cache hit", r * 100.0),
            None => "KV cache n/a".to_owned(),
        };
        let cost_suffix = match self.stats.estimated_usd(self.config.provider) {
            Some(usd) => format!(" · ~${usd:.4}"),
            None => String::new(),
        };
        format!(
            "GhostTab ({} / {}) · {} reqs ({} local) · {}{}\nClick to pause/resume · Alt+\\ trigger · Alt+Right accept word",
            self.config.provider.as_str(),
            self.config.effective_model(),
            self.stats.requests,
            self.stats.cache_served_local,
            cache_str,
            cost_suffix,
        )
    }

    fn update_status(&self, state_label: Option<&str>) {
        if !self.ghost_supported {
            self.rpc.set_status(
                STATUS_ID,
                Some("GhostTab: Upgrade Winc"),
                Some("Ghost text requires Winc code plugin protocol revision >= 47."),
            );
            return;
        }
        if !self.is_auto_enabled() {
            self.rpc.set_status(
                STATUS_ID,
                Some("GhostTab: Off"),
                Some("GhostTab paused (click or Alt+Shift+I to enable)"),
            );
            return;
        }
        let has_key =
            self.effective_api_key().is_some() || !self.config.provider.requires_api_key();
        if self.api_key_loaded && !has_key {
            let env_hint = self.config.provider.env_var_names().join(" / ");
            let tip = format!("Configure API Key in GhostTab settings or set {env_hint}");
            self.rpc
                .set_status(STATUS_ID, Some("GhostTab: No Key"), Some(&tip));
            return;
        }
        if let Some(label) = state_label {
            let text = format!("GhostTab: {label}");
            let tip = self
                .last_error
                .as_deref()
                .unwrap_or("GhostTab (click to toggle)");
            self.rpc.set_status(STATUS_ID, Some(&text), Some(tip));
            return;
        }
        let tip = self.format_stats_line();
        self.rpc.set_status(STATUS_ID, Some("GhostTab"), Some(&tip));
    }

    /// Aborts any active FIM streaming request and advances the sequence counter so stale
    /// worker events are discarded.
    pub fn cancel_in_flight(&mut self) {
        self.in_flight_seq += 1;
        if let Some(handle) = self.in_flight_task.take() {
            handle.abort();
        }
    }

    fn clear_ghost(&mut self, notify_editor: bool) {
        if let Some(ghost) = self.active_ghost.take() {
            if notify_editor {
                if let Some(doc) = self.docs.get(ghost.document) {
                    self.rpc
                        .set_ghost_text(doc.id, doc.revision, ghost.position, "");
                }
            }
        }
    }

    fn request_api_key(&mut self) {
        let id = self.alloc_id();
        self.insert_pending_rpc(id, PendingRpcRequest::GetApiKey);
        self.rpc.get_secret(id, "apiKey");
    }

    fn request_resync_editor(&mut self) {
        let id = self.alloc_id();
        self.insert_pending_rpc(id, PendingRpcRequest::ResyncEditor);
        self.rpc.get_editor(id, true);
    }

    fn request_lsp_servers(&mut self, document: u64) {
        if self.has_pending_lsp_servers_query(document) {
            return;
        }
        let req_id = self.alloc_id();
        self.insert_pending_rpc(req_id, PendingRpcRequest::LspServers { document });
        self.rpc.lsp_servers(req_id, document);
    }

    /// Dispatches an inbound JSON-RPC notification or response message from Winc.
    pub fn handle_message(&mut self, msg: Value) {
        self.evict_stale_pending_rpc();
        if let Some(method) = msg.get("method").and_then(Value::as_str) {
            let params = msg.get("params").cloned().unwrap_or(Value::Null);
            self.handle_notification(method, &params);
        } else if let Some(id) = msg.get("id").and_then(Value::as_u64) {
            self.handle_response(id, &msg);
        }
    }

    fn handle_response(&mut self, id: u64, msg: &Value) {
        let Some(entry) = self.pending_rpc.remove(&id) else {
            return;
        };
        match entry.request {
            PendingRpcRequest::GetApiKey => self.on_api_key_response(msg),
            PendingRpcRequest::ResyncEditor => {
                if let Some(result) = msg.get("result").filter(|r| r.is_object()) {
                    self.docs.open_from_params(result);
                }
            }
            PendingRpcRequest::LspServers { document } => {
                self.on_lsp_servers_response(document, msg);
            }
            PendingRpcRequest::LspDefinition {
                document,
                revision,
                symbol,
                lsp_line,
                lsp_char,
                fallback_to_hover,
            } => {
                self.on_lsp_definition_response(
                    document,
                    revision,
                    symbol,
                    lsp_line,
                    lsp_char,
                    fallback_to_hover,
                    msg,
                );
            }
            PendingRpcRequest::LspHover { symbol } => {
                let lsp_res = msg
                    .get("result")
                    .and_then(|r| r.get("result"))
                    .unwrap_or(&Value::Null);
                if let Some(sig) = parse_lsp_hover_text(lsp_res) {
                    log_debug!("lsp hover resolved: {symbol} ({} bytes)", sig.len());
                    self.context.record_lsp_definition(LspDefinitionEntry {
                        symbol,
                        display_path: "lsp-hover".to_owned(),
                        start_line: 1,
                        content: sig,
                    });
                }
            }
            PendingRpcRequest::PartialAccept {
                document,
                base_revision,
                insert_pos,
                accepted_word,
                remainder,
            } => {
                self.on_partial_accept_response(
                    document,
                    base_revision,
                    insert_pos,
                    &accepted_word,
                    remainder,
                    msg,
                );
            }
        }
    }

    fn on_api_key_response(&mut self, msg: &Value) {
        self.api_key_loaded = true;
        self.secret_api_key = msg
            .get("result")
            .and_then(|r| r.get("value"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let key_src = if self
            .secret_api_key
            .as_deref()
            .is_some_and(|k| !k.trim().is_empty())
        {
            "keychain".to_owned()
        } else if let Some(env_name) =
            self.config
                .provider
                .env_var_names()
                .iter()
                .copied()
                .find(|name| {
                    std::env::var(name)
                        .ok()
                        .is_some_and(|k| !k.trim().is_empty())
                })
        {
            format!("env({env_name})")
        } else if !self.config.provider.requires_api_key() {
            "not-required".to_owned()
        } else {
            "missing".to_owned()
        };
        log_debug!("apiKey loaded: {key_src}");
        self.update_status(None);
    }

    fn on_lsp_servers_response(&mut self, document: u64, msg: &Value) {
        if let Some(first) = msg
            .get("result")
            .and_then(|r| r.get("servers"))
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
        {
            let name = first
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("lsp")
                .to_owned();
            let encoding = LspEncoding::from_name(
                first
                    .get("encoding")
                    .and_then(Value::as_str)
                    .unwrap_or("utf-16"),
            );
            log_debug!("lsp attached: doc={document} server={name}");
            self.lsp_servers.insert(
                document,
                LspServerLookup::Attached(LspServerInfo { name, encoding }),
            );
        } else {
            log_debug!("lsp unavailable for doc={document}; caching cooldown");
            self.lsp_servers.insert(
                document,
                LspServerLookup::Unavailable {
                    checked_at: Instant::now(),
                },
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_lsp_definition_response(
        &mut self,
        document: u64,
        revision: u64,
        symbol: String,
        lsp_line: u32,
        lsp_char: u32,
        fallback_to_hover: bool,
        msg: &Value,
    ) {
        let lsp_res = msg
            .get("result")
            .and_then(|r| r.get("result"))
            .unwrap_or(&Value::Null);
        let locations = parse_lsp_locations(lsp_res);
        let mut resolved_any = false;
        let lang_hint = self
            .docs
            .get(document)
            .map(|d| d.language.clone())
            .unwrap_or_else(|| "plaintext".to_owned());

        for loc in locations.into_iter().take(2) {
            if let Some(def_text) = self.context.extract_definition_from_path(
                &loc.path,
                loc.start_line,
                &lang_hint,
                &self.docs,
            ) {
                let display_path = format_display_path(&loc.path, self.context.workspace_root());
                log_debug!(
                    "lsp def resolved: {symbol} -> {display_path}:{} ({} bytes)",
                    loc.start_line,
                    def_text.len()
                );
                self.context.record_lsp_definition(LspDefinitionEntry {
                    symbol: symbol.clone(),
                    display_path,
                    start_line: loc.start_line,
                    content: def_text,
                });
                resolved_any = true;
            }
        }

        // If typeDefinition/definition returned nothing (e.g. external library symbol),
        // fall back once to `textDocument/hover` for the concise type signature.
        if !resolved_any
            && fallback_to_hover
            && self
                .docs
                .get(document)
                .is_some_and(|d| d.revision == revision)
        {
            let hover_id = self.alloc_id();
            self.insert_pending_rpc(hover_id, PendingRpcRequest::LspHover { symbol });
            self.rpc.lsp_request(
                hover_id,
                document,
                revision,
                "textDocument/hover",
                serde_json::json!({
                    "position": { "line": lsp_line, "character": lsp_char }
                }),
            );
        }
    }

    fn on_partial_accept_response(
        &mut self,
        document: u64,
        base_revision: u64,
        insert_pos: Position,
        accepted_word: &str,
        remainder: String,
        msg: &Value,
    ) {
        if msg.get("error").is_some() {
            self.pending_partial_accept = None;
            return;
        }
        let new_revision = msg
            .get("result")
            .and_then(|r| r.get("revision"))
            .and_then(Value::as_u64)
            .unwrap_or(base_revision + 1);

        // If `winc/documentChanged` already arrived first and published the remainder,
        // consume the tracker and avoid duplicating the ghost-text update.
        let already_handled = self
            .pending_partial_accept
            .as_ref()
            .is_some_and(|pa| pa.document == document && pa.doc_change_revision.is_some());
        if already_handled {
            self.pending_partial_accept = None;
            return;
        }

        if let Some(ref mut pa) = self.pending_partial_accept {
            if pa.document == document {
                pa.rpc_response_revision = Some(new_revision);
            }
        }

        if remainder.is_empty() {
            self.active_ghost = None;
            return;
        }
        let next_pos = advance_position(insert_pos, &normalize_lf(accepted_word));
        self.cursor = Some(CursorState {
            document,
            revision: new_revision,
            position: next_pos,
            has_selection: false,
            multi_cursor: false,
        });
        self.publish_ghost(document, new_revision, next_pos, remainder);
    }

    /// Attempts to reconcile an incoming single-insert `winc/documentChanged` with an
    /// in-flight `accept-word` edit. Returns `true` when the change was consumed.
    fn try_consume_partial_accept_change(
        &mut self,
        doc_id: u64,
        revision: u64,
        single_insert: Option<&(Position, String)>,
    ) -> bool {
        let Some((insert_pos, inserted)) = single_insert else {
            self.pending_partial_accept = None;
            return false;
        };
        let matches_pending = self.pending_partial_accept.as_ref().is_some_and(|pa| {
            pa.document == doc_id
                && pa.insert_pos == *insert_pos
                && normalize_lf(inserted) == pa.accepted_word_lf
                && pa.rpc_response_revision.is_none_or(|rev| rev == revision)
        });
        if !matches_pending {
            self.pending_partial_accept = None;
            return false;
        }

        let Some(mut pa) = self.pending_partial_accept.take() else {
            return false;
        };
        let next_pos = pa.next_pos;
        let remainder = pa.remainder.clone();
        let rpc_already_replied = pa.rpc_response_revision.is_some();

        self.cursor = Some(CursorState {
            document: doc_id,
            revision,
            position: next_pos,
            has_selection: false,
            multi_cursor: false,
        });
        self.pending_trigger = None;
        self.awaiting_selection_for = None;

        if remainder.is_empty() {
            self.active_ghost = None;
        } else {
            // `publish_ghost` deduplicates if the RPC response already published this exact ghost.
            self.publish_ghost(doc_id, revision, next_pos, remainder);
        }

        if !rpc_already_replied {
            pa.doc_change_revision = Some(revision);
            self.pending_partial_accept = Some(pa);
        }
        true
    }

    fn handle_notification(&mut self, method: &str, params: &Value) {
        match method {
            "winc/initialize" => self.on_initialize(params),
            "winc/workspaceChanged" | "winc/foldersChanged" => self.on_workspace_changed(params),
            "winc/settingsChanged" => self.on_settings_changed(params),
            "winc/documentOpened" => self.on_document_opened(params),
            "winc/documentChanged" => self.on_document_changed(params),
            "winc/documentClosed" => self.on_document_closed(params),
            "winc/selectionChanged" => self.on_selection_changed(params),
            "winc/ghostTextAccepted" => self.on_ghost_accepted(),
            "winc/ghostTextDismissed" => self.on_ghost_dismissed(params),
            "winc/action" => self.on_action(params),
            "winc/statusClicked" => self.on_status_clicked(params),
            "winc/exit" => {
                self.cancel_in_flight();
                self.should_exit = true;
            }
            _ => {}
        }
    }

    fn on_initialize(&mut self, params: &Value) {
        if let Some(settings) = params.get("settings") {
            self.config = PluginConfig::from_settings(settings);
        }

        let workspace_root = extract_workspace_root(params);
        self.context.set_workspace_root(workspace_root.clone());

        let caps = params.get("capabilities");
        let revision = caps
            .and_then(|c| c.get("revision"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let has_ghost_method = caps
            .and_then(|c| c.get("notifications"))
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("winc/setGhostText")));

        self.ghost_supported = revision >= MIN_GHOST_PROTOCOL_REVISION || has_ghost_method;

        if let Some(limits) = caps.and_then(|c| c.get("limits")) {
            if let Some(b) = limits.get("ghostBytes").and_then(Value::as_u64) {
                self.max_ghost_bytes = (b as usize).clamp(512, DEFAULT_MAX_GHOST_BYTES);
            }
            if let Some(l) = limits.get("ghostLines").and_then(Value::as_u64) {
                self.max_ghost_lines = (l as usize).clamp(1, DEFAULT_MAX_GHOST_LINES);
            }
        }

        log_debug!(
            "initialized: protocol_rev={revision} ghost={} provider={} model={} cross_file={} has_root={}",
            self.ghost_supported,
            self.config.provider.as_str(),
            self.config.effective_model(),
            self.config.cross_file_context,
            workspace_root.is_some(),
        );

        self.rpc.watch_selection(true);
        self.request_api_key();
        self.update_status(None);

        if !self.ghost_supported {
            self.rpc.show_notice(
                "GhostTab requires Winc with ghost text support (protocol revision >= 47).",
            );
        }
    }

    fn on_workspace_changed(&mut self, params: &Value) {
        let root = extract_workspace_root(params);
        self.context.set_workspace_root(root);
        self.cache.clear();
    }

    fn on_settings_changed(&mut self, params: &Value) {
        if let Some(settings) = params.get("settings") {
            let new_cfg = PluginConfig::from_settings(settings);
            if new_cfg.effective_model() != self.config.effective_model()
                || new_cfg.provider != self.config.provider
                || new_cfg.base_url != self.config.base_url
                || new_cfg.cross_file_context != self.config.cross_file_context
                || new_cfg.cross_file_chars != self.config.cross_file_chars
            {
                self.cache.clear();
                self.context.bump_epoch();
            }
            self.config = new_cfg;
        }
        self.request_api_key();
        if !self.is_auto_enabled() {
            self.pending_trigger = None;
            self.pending_partial_accept = None;
            self.cancel_in_flight();
            self.clear_ghost(true);
        }
        self.update_status(None);
    }

    fn on_document_opened(&mut self, params: &Value) {
        if let Some(id) = self.docs.open_from_params(params) {
            self.context.bump_epoch();
            self.request_lsp_servers(id);
            if let Some(doc) = self.docs.get(id) {
                log_debug!(
                    "document opened: id={} rev={} lang={} chars={}",
                    doc.id,
                    doc.revision,
                    doc.language,
                    doc.rope.len_chars()
                );
            }
        }
    }

    fn on_document_closed(&mut self, params: &Value) {
        let Some(doc_id) = params.get("document").and_then(Value::as_u64) else {
            return;
        };
        self.docs.close(doc_id);
        self.lsp_servers.remove(&doc_id);
        self.context.bump_epoch();
        if self
            .active_ghost
            .as_ref()
            .is_some_and(|g| g.document == doc_id)
        {
            self.active_ghost = None;
        }
        if self
            .pending_partial_accept
            .as_ref()
            .is_some_and(|pa| pa.document == doc_id)
        {
            self.pending_partial_accept = None;
        }
        if self
            .pending_trigger
            .as_ref()
            .is_some_and(|p| p.document == doc_id)
        {
            self.pending_trigger = None;
        }
        if self.cursor.as_ref().is_some_and(|c| c.document == doc_id) {
            self.cursor = None;
            self.cancel_in_flight();
        }
    }

    fn on_document_changed(&mut self, params: &Value) {
        let Some(doc_id) = params.get("document").and_then(Value::as_u64) else {
            return;
        };
        let Some(revision) = params.get("revision").and_then(Value::as_u64) else {
            return;
        };

        let mut single_insert: Option<(Position, String)> = None;
        let mut edit_line: Option<usize> = None;
        let mut synced = false;

        if let Some(doc) = self.docs.get_mut(doc_id) {
            if let Some(full_text) = params.get("text").and_then(Value::as_str) {
                doc.apply_full_text(revision, full_text);
                synced = true;
            } else if let Some(changes_val) = params.get("changes") {
                if let Some(changes) = parse_changes(changes_val) {
                    if let Some(first) = changes.first() {
                        edit_line = Some(first.start.line);
                    }
                    if changes.len() == 1
                        && changes[0].start == changes[0].end
                        && !changes[0].text.is_empty()
                    {
                        single_insert = Some((changes[0].start, changes[0].text.clone()));
                    }
                    let base = params.get("baseRevision").and_then(Value::as_u64);
                    synced = doc.apply_changes(revision, base, &changes);
                }
            }
        }

        if !synced {
            self.active_ghost = None;
            self.pending_partial_accept = None;
            self.cancel_in_flight();
            self.request_resync_editor();
            return;
        }

        if let (Some(line), Some(doc)) = (edit_line, self.docs.get(doc_id)) {
            self.context.record_edit(doc, line);
        }

        // Reconcile edits triggered by our own `accept-word` (`winc/applyEdit`) regardless
        // of whether `winc/documentChanged` arrives before or after the RPC response.
        if self.try_consume_partial_accept_change(doc_id, revision, single_insert.as_ref()) {
            return;
        }

        // Keep prefix-eating in lockstep with Winc's native Document::follow_ghost.
        if let (Some(ghost), Some((insert_pos, inserted))) =
            (self.active_ghost.as_ref(), single_insert.as_ref())
        {
            match ghost.follow_single_insert(doc_id, revision, *insert_pos, inserted) {
                GhostAdvance::MatchedRemaining(next_ghost) => {
                    let next_pos = next_ghost.position;
                    self.active_ghost = Some(next_ghost);
                    self.cursor = Some(CursorState {
                        document: doc_id,
                        revision,
                        position: next_pos,
                        has_selection: false,
                        multi_cursor: false,
                    });
                    self.pending_trigger = None;
                    return;
                }
                GhostAdvance::Completed | GhostAdvance::Mismatch => {
                    self.active_ghost = None;
                }
            }
        } else if self
            .active_ghost
            .as_ref()
            .is_some_and(|g| g.document == doc_id)
        {
            self.active_ghost = None;
        }

        self.cancel_in_flight();

        if let Some((insert_pos, inserted)) = single_insert {
            let new_pos = advance_position(insert_pos, &normalize_lf(&inserted));
            let fast = is_fast_trigger(&inserted);
            self.cursor = Some(CursorState {
                document: doc_id,
                revision,
                position: new_pos,
                has_selection: false,
                multi_cursor: false,
            });
            self.awaiting_selection_for = None;
            self.schedule_trigger(doc_id, revision, new_pos, false, fast);
        } else {
            self.pending_trigger = None;
            self.awaiting_selection_for = Some((doc_id, revision));
        }
    }

    fn on_selection_changed(&mut self, params: &Value) {
        if params.get("document").is_none_or(Value::is_null) {
            self.cursor = None;
            self.pending_trigger = None;
            self.pending_partial_accept = None;
            self.awaiting_selection_for = None;
            self.active_ghost = None;
            self.cancel_in_flight();
            return;
        }
        let Some(doc_id) = params.get("document").and_then(Value::as_u64) else {
            return;
        };
        let Some(revision) = params.get("revision").and_then(Value::as_u64) else {
            return;
        };
        let Some(selections) = params.get("selections").and_then(Value::as_array) else {
            return;
        };
        let Some(primary) = selections.first() else {
            return;
        };
        let Some(start) = primary.get("start").and_then(Position::from_json) else {
            return;
        };
        let Some(end) = primary.get("end").and_then(Position::from_json) else {
            return;
        };
        let reversed = primary
            .get("reversed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let head = if reversed { start } else { end };
        let has_selection = start != end;
        let multi_cursor = selections.len() > 1;

        let new_cursor = CursorState {
            document: doc_id,
            revision,
            position: head,
            has_selection,
            multi_cursor,
        };

        let same_spot = self.cursor.as_ref().is_some_and(|prev| {
            prev.document == new_cursor.document
                && prev.revision == new_cursor.revision
                && prev.position == new_cursor.position
                && prev.has_selection == new_cursor.has_selection
                && prev.multi_cursor == new_cursor.multi_cursor
        });
        self.cursor = Some(new_cursor);

        if self.awaiting_selection_for == Some((doc_id, revision)) {
            self.awaiting_selection_for = None;
            if !has_selection && !multi_cursor {
                self.schedule_trigger(doc_id, revision, head, false, false);
            }
            return;
        }

        if let Some(ref mut pending) = self.pending_trigger {
            if pending.document == doc_id && pending.revision == revision {
                if has_selection || multi_cursor {
                    self.pending_trigger = None;
                } else {
                    pending.position = head;
                }
            }
        }

        if same_spot {
            return;
        }

        if let Some(ref ghost) = self.active_ghost {
            if ghost.document != doc_id
                || ghost.revision != revision
                || ghost.position != head
                || has_selection
                || multi_cursor
            {
                self.active_ghost = None;
                self.cancel_in_flight();
                self.pending_trigger = None;
            }
        }
    }

    fn on_ghost_accepted(&mut self) {
        self.active_ghost = None;
        self.pending_partial_accept = None;
        self.pending_trigger = None;
        self.cancel_in_flight();
        self.last_error = None;
        self.update_status(None);
    }

    fn on_ghost_dismissed(&mut self, params: &Value) {
        let doc_id = params.get("document").and_then(Value::as_u64);
        if self
            .active_ghost
            .as_ref()
            .is_some_and(|g| doc_id.is_none_or(|id| id == g.document))
        {
            self.active_ghost = None;
        }
        let reason = params.get("reason").and_then(Value::as_str).unwrap_or("");
        if reason == "escape" {
            self.pending_trigger = None;
            self.pending_partial_accept = None;
            self.cancel_in_flight();
        }
    }

    fn on_status_clicked(&mut self, params: &Value) {
        if params.get("id").and_then(Value::as_str) == Some(STATUS_ID) {
            self.toggle_paused();
        }
    }

    fn on_action(&mut self, params: &Value) {
        let Some(action) = params.get("action").and_then(Value::as_str) else {
            return;
        };
        match action {
            "trigger" => {
                if let Some(c) = self.cursor.clone() {
                    if !c.has_selection && !c.multi_cursor {
                        self.schedule_trigger(c.document, c.revision, c.position, true, true);
                    }
                }
            }
            "accept-word" => self.accept_next_word(),
            "toggle" => self.toggle_paused(),
            _ => {}
        }
    }

    fn toggle_paused(&mut self) {
        self.runtime_paused = !self.runtime_paused;
        if !self.is_auto_enabled() {
            self.pending_trigger = None;
            self.pending_partial_accept = None;
            self.cancel_in_flight();
            self.clear_ghost(true);
        }
        self.update_status(None);
    }

    fn accept_next_word(&mut self) {
        let Some(ghost) = self.active_ghost.clone() else {
            return;
        };
        let Some(doc) = self.docs.get(ghost.document) else {
            return;
        };
        if doc.revision != ghost.revision {
            self.active_ghost = None;
            return;
        }
        let (word, rest) = take_next_word(&ghost.text);
        if word.is_empty() {
            return;
        }
        let accepted_word_lf = normalize_lf(word);
        let next_pos = advance_position(ghost.position, &accepted_word_lf);
        let id = self.alloc_id();
        self.pending_partial_accept = Some(PendingPartialAccept {
            document: ghost.document,
            insert_pos: ghost.position,
            accepted_word_lf,
            remainder: rest.to_owned(),
            next_pos,
            doc_change_revision: None,
            rpc_response_revision: None,
        });
        self.insert_pending_rpc(
            id,
            PendingRpcRequest::PartialAccept {
                document: ghost.document,
                base_revision: ghost.revision,
                insert_pos: ghost.position,
                accepted_word: word.to_owned(),
                remainder: rest.to_owned(),
            },
        );
        self.rpc
            .set_ghost_text(ghost.document, ghost.revision, ghost.position, "");
        self.active_ghost = None;
        self.rpc
            .apply_insert(id, ghost.document, ghost.revision, ghost.position, word);
    }

    fn schedule_trigger(
        &mut self,
        document: u64,
        revision: u64,
        position: Position,
        manual: bool,
        fast_trigger: bool,
    ) {
        if !self.ghost_supported {
            return;
        }
        if !manual && !self.is_auto_enabled() {
            return;
        }
        let Some(doc) = self.docs.get(document) else {
            return;
        };
        if doc.read_only || doc.desynced {
            return;
        }
        if !manual && self.config.is_language_disabled(&doc.language) {
            return;
        }
        let delay_ms = if manual {
            0
        } else if fast_trigger {
            (self.config.debounce_ms * 3 / 4).max(120)
        } else {
            self.config.debounce_ms
        };
        self.pending_trigger = Some(PendingTrigger {
            document,
            revision,
            position,
            manual,
            deadline: Instant::now() + Duration::from_millis(delay_ms),
        });

        // Overlap LSP typeDefinition / definition lookup with the typing debounce window
        // so precise cross-file type definitions arrive with zero extra latency.
        if self.config.cross_file_context {
            self.prefetch_lsp_context(document, revision, position);
        }
    }

    fn prefetch_lsp_context(&mut self, document: u64, revision: u64, position: Position) {
        self.evict_stale_pending_rpc();

        let server = match self.lsp_servers.get(&document) {
            Some(LspServerLookup::Attached(info)) => info.clone(),
            Some(LspServerLookup::Unavailable { checked_at }) => {
                if checked_at.elapsed() >= LSP_RECHECK_COOLDOWN && self.pending_rpc.len() < 4 {
                    self.request_lsp_servers(document);
                }
                return;
            }
            None => {
                if self.pending_rpc.len() < 4 {
                    self.request_lsp_servers(document);
                }
                return;
            }
        };

        if self.pending_rpc.len() >= 6 {
            return;
        }
        let Some(doc) = self.docs.get(document) else {
            return;
        };
        let Some(target) = find_lsp_query_symbol(doc, position) else {
            return;
        };
        if self
            .last_lsp_query
            .as_ref()
            .is_some_and(|(d, s, p)| *d == document && *s == target.symbol && *p == target.position)
        {
            return;
        }
        let Some((lsp_line, lsp_char)) = to_lsp_position(doc, target.position, server.encoding)
        else {
            return;
        };
        self.last_lsp_query = Some((document, target.symbol.clone(), target.position));

        let pos_params = serde_json::json!({
            "position": { "line": lsp_line, "character": lsp_char }
        });

        // Query both `typeDefinition` (for variables like `book.`) and `definition` (for functions/types).
        let td_id = self.alloc_id();
        self.insert_pending_rpc(
            td_id,
            PendingRpcRequest::LspDefinition {
                document,
                revision,
                symbol: target.symbol.clone(),
                lsp_line,
                lsp_char,
                fallback_to_hover: true,
            },
        );
        self.rpc.lsp_request(
            td_id,
            document,
            revision,
            "textDocument/typeDefinition",
            pos_params.clone(),
        );

        let def_id = self.alloc_id();
        self.insert_pending_rpc(
            def_id,
            PendingRpcRequest::LspDefinition {
                document,
                revision,
                symbol: target.symbol,
                lsp_line,
                lsp_char,
                fallback_to_hover: false,
            },
        );
        self.rpc.lsp_request(
            def_id,
            document,
            revision,
            "textDocument/definition",
            pos_params,
        );
    }

    /// Fires the currently pending debounced trigger if the cursor and document revision
    /// are still valid.
    pub fn fire_pending_trigger(&mut self) {
        self.evict_stale_pending_rpc();
        let Some(trigger) = self.pending_trigger.take() else {
            return;
        };
        let Some(doc) = self.docs.get(trigger.document).cloned() else {
            return;
        };
        if doc.revision != trigger.revision || doc.read_only || doc.desynced {
            return;
        }
        if let Some(ref c) = self.cursor {
            if c.document != trigger.document
                || c.position != trigger.position
                || c.has_selection
                || c.multi_cursor
            {
                return;
            }
        }

        let api_key = self.effective_api_key().unwrap_or_default();
        if api_key.is_empty() && self.config.provider.requires_api_key() {
            if trigger.manual {
                let env_hint = self.config.provider.env_var_names().join(" / ");
                let notice = format!(
                    "{} API Key is not configured. Set it in GhostTab settings or {env_hint}.",
                    self.config.provider.as_str()
                );
                self.rpc.show_notice(&notice);
            }
            self.update_status(None);
            return;
        }

        let Some(ctx) = doc.extract_fim_context(
            trigger.position,
            self.config.prefix_chars,
            self.config.suffix_chars,
            self.config.multiline,
        ) else {
            return;
        };

        if !trigger.manual && ctx.prefix.trim().is_empty() && ctx.suffix.trim().is_empty() {
            return;
        }

        // Prepend KV-cache-pinned cross-file context when enabled.
        let cross_header = if self.config.cross_file_context && self.config.cross_file_chars >= 128
        {
            self.context.build_pinned_header(
                &doc,
                trigger.position,
                &self.docs,
                self.config.cross_file_chars,
                trigger.manual,
            )
        } else {
            String::new()
        };

        let full_prompt = if cross_header.is_empty() {
            ctx.prefix.clone()
        } else {
            let mut combined = String::with_capacity(cross_header.len() + ctx.prefix.len());
            combined.push_str(&cross_header);
            combined.push_str(&ctx.prefix);
            combined
        };

        let model_name = self.config.effective_model().to_owned();
        let base_url = self.config.effective_base_url().to_owned();
        let cache_key = CompletionCache::make_key(
            self.config.provider.as_str(),
            &base_url,
            &model_name,
            &cross_header,
            &ctx.prefix,
            &ctx.suffix,
            ctx.single_line,
        );
        if !trigger.manual {
            if let Some(cached) = self.cache.get(cache_key) {
                self.stats.cache_served_local += 1;
                self.publish_ghost(trigger.document, trigger.revision, trigger.position, cached);
                self.update_status(None);
                return;
            }
        }

        self.cancel_in_flight();
        let seq = self.in_flight_seq;
        let fim_req = FimRequest {
            provider: self.config.provider,
            base_url,
            api_key,
            model: model_name,
            prompt: full_prompt,
            suffix: ctx.suffix.clone(),
            max_tokens: self.config.max_tokens,
            single_line: ctx.single_line,
            max_bytes: self.max_ghost_bytes,
            max_lines: self.max_ghost_lines,
        };

        self.last_error = None;
        self.update_status(Some("…"));
        log_debug!(
            "req #{seq}: doc={} rev={} pos={}:{} model={} single_line={} xfile_bytes={} prompt_bytes={} suffix_bytes={}",
            trigger.document,
            trigger.revision,
            trigger.position.line,
            trigger.position.column,
            fim_req.model,
            fim_req.single_line,
            cross_header.len(),
            fim_req.prompt.len(),
            fim_req.suffix.len(),
        );

        let client = self.fim.clone();
        let worker_tx = self.worker_tx.clone();
        let lang_for_done = doc.language.clone();
        let prefix_for_done = ctx.prefix;
        let suffix_for_done = ctx.suffix;
        let single_line = ctx.single_line;

        let handle = tokio::spawn(async move {
            let result = client
                .complete_streaming(&fim_req, |partial| {
                    let _ = worker_tx.send(WorkerEvent::Partial {
                        seq,
                        document: trigger.document,
                        revision: trigger.revision,
                        position: trigger.position,
                        suffix: fim_req.suffix.clone(),
                        single_line,
                        raw: partial.to_owned(),
                    });
                })
                .await;

            let _ = worker_tx.send(WorkerEvent::Done {
                seq,
                document: trigger.document,
                revision: trigger.revision,
                position: trigger.position,
                language: lang_for_done,
                prefix: prefix_for_done,
                suffix: suffix_for_done,
                single_line,
                cache_key,
                result,
            });
        });

        self.in_flight_task = Some(handle);
    }

    /// Applies a partial or final completion event emitted by the background FIM task.
    pub fn handle_worker_event(&mut self, event: WorkerEvent) {
        match event {
            WorkerEvent::Partial {
                seq,
                document,
                revision,
                position,
                suffix,
                single_line,
                raw,
            } => {
                if seq != self.in_flight_seq {
                    return;
                }
                if !self.is_cursor_still_at(document, revision, position) {
                    return;
                }
                if let Some(cleaned) = clean_completion(
                    &raw,
                    &suffix,
                    single_line,
                    self.max_ghost_bytes,
                    self.max_ghost_lines,
                ) {
                    self.publish_ghost(document, revision, position, cleaned);
                }
            }
            WorkerEvent::Done {
                seq,
                document,
                revision,
                position,
                language,
                prefix,
                suffix,
                single_line,
                cache_key,
                result,
            } => {
                if seq != self.in_flight_seq {
                    return;
                }
                self.in_flight_task = None;

                match result {
                    Ok(resp) => {
                        if let Some(ref u) = resp.usage {
                            self.stats.record(u);
                            log_debug!(
                                "usage #{seq}: prompt={} (hit={} miss={}) out={} ttft={}ms total={}ms",
                                u.prompt_tokens,
                                u.cache_hit_tokens,
                                u.cache_miss_tokens,
                                u.completion_tokens,
                                resp.ttft_ms.unwrap_or(resp.total_ms),
                                resp.total_ms,
                            );
                        } else {
                            self.stats.requests += 1;
                        }
                        self.last_error = None;
                        self.update_status(None);
                        if let Some(cleaned) = clean_completion_with_syntax(
                            &language,
                            &prefix,
                            &resp.text,
                            &suffix,
                            single_line,
                            self.max_ghost_bytes,
                            self.max_ghost_lines,
                        ) {
                            log_debug!(
                                "done #{seq}: ghost {} bytes ({} lines) in {}ms",
                                cleaned.len(),
                                cleaned.split('\n').count(),
                                resp.total_ms,
                            );
                            self.cache.insert(cache_key, cleaned.clone());
                            if self.is_cursor_still_at(document, revision, position) {
                                self.publish_ghost(document, revision, position, cleaned);
                            }
                        } else {
                            log_debug!("done #{seq}: empty completion");
                        }
                    }
                    Err(err) => {
                        let detail = err.detail();
                        log_warn!("error #{seq} ({}): {detail}", err.short_label());
                        self.last_error = Some(detail);
                        self.update_status(Some(err.short_label()));
                    }
                }
            }
        }
    }

    fn is_cursor_still_at(&self, document: u64, revision: u64, position: Position) -> bool {
        let Some(doc) = self.docs.get(document) else {
            return false;
        };
        if doc.revision != revision || doc.read_only {
            return false;
        }
        self.cursor.as_ref().is_none_or(|c| {
            c.document == document && c.position == position && !c.has_selection && !c.multi_cursor
        })
    }

    fn publish_ghost(&mut self, document: u64, revision: u64, position: Position, text: String) {
        if self.active_ghost.as_ref().is_some_and(|g| {
            g.document == document
                && g.revision == revision
                && g.position == position
                && g.text == text
        }) {
            return;
        }
        self.active_ghost = Some(ActiveGhost {
            document,
            revision,
            position,
            text: text.clone(),
        });
        self.rpc.set_ghost_text(document, revision, position, &text);
    }
}

fn is_fast_trigger(inserted: &str) -> bool {
    inserted.ends_with('\n')
        || inserted.ends_with('.')
        || inserted.ends_with(':')
        || inserted.ends_with('(')
        || inserted.ends_with('{')
        || inserted.ends_with('=')
        || inserted.ends_with(',')
        || inserted.ends_with("->")
}

fn extract_workspace_root(params: &Value) -> Option<PathBuf> {
    if let Some(ws) = params.get("workspace") {
        if let Some(s) = ws.as_str().filter(|s| !s.is_empty()) {
            return Some(PathBuf::from(s));
        }
        if let Some(s) = ws
            .get("path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return Some(PathBuf::from(s));
        }
    }
    if let Some(folders) = params.get("folders").and_then(Value::as_array) {
        if let Some(first) = folders.first() {
            if let Some(s) = first.as_str().filter(|s| !s.is_empty()) {
                return Some(PathBuf::from(s));
            }
            if let Some(s) = first
                .get("path")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                return Some(PathBuf::from(s));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn make_engine() -> (
        Engine,
        mpsc::UnboundedReceiver<Value>,
        mpsc::UnboundedReceiver<WorkerEvent>,
    ) {
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        let (worker_tx, worker_rx) = mpsc::unbounded_channel();
        let engine = Engine::new(
            RpcSender::new(out_tx),
            FimClient::new().expect("http client"),
            worker_tx,
        );
        (engine, out_rx, worker_rx)
    }

    fn drain_messages(rx: &mut mpsc::UnboundedReceiver<Value>) -> Vec<Value> {
        let mut out = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            out.push(msg);
        }
        out
    }

    fn init_and_open_doc(engine: &mut Engine, out_rx: &mut mpsc::UnboundedReceiver<Value>) {
        engine.handle_message(json!({
            "jsonrpc": "2.0",
            "method": "winc/initialize",
            "params": {
                "capabilities": { "revision": 47 },
                "settings": { "enabled": true, "provider": "ollama" }
            }
        }));
        engine.handle_message(json!({
            "jsonrpc": "2.0",
            "method": "winc/documentOpened",
            "params": {
                "document": 1,
                "revision": 1,
                "name": "demo.rs",
                "language": "rust",
                "readOnly": false,
                "text": "fn f() {\n    \n}\n"
            }
        }));
        let _ = drain_messages(out_rx);
    }

    #[tokio::test]
    async fn exit_notification_sets_graceful_shutdown_flag() {
        let (mut engine, _out_rx, _worker_rx) = make_engine();
        assert!(!engine.should_exit());
        engine.handle_message(json!({
            "jsonrpc": "2.0",
            "method": "winc/exit",
            "params": {}
        }));
        assert!(engine.should_exit());
    }

    #[tokio::test]
    async fn partial_accept_handles_document_changed_before_apply_edit_response() {
        let (mut engine, mut out_rx, _worker_rx) = make_engine();
        init_and_open_doc(&mut engine, &mut out_rx);

        let pos = Position { line: 2, column: 5 };
        engine.publish_ghost(1, 1, pos, "let value = 42;".to_owned());
        let _ = drain_messages(&mut out_rx);

        engine.handle_message(json!({
            "jsonrpc": "2.0",
            "method": "winc/action",
            "params": { "action": "accept-word" }
        }));
        let msgs = drain_messages(&mut out_rx);
        let apply_req = msgs
            .iter()
            .find(|m| m.get("method").and_then(Value::as_str) == Some("winc/applyEdit"))
            .expect("applyEdit request");
        let req_id = apply_req["id"].as_u64().unwrap();
        assert_eq!(apply_req["params"]["edits"][0]["text"], "let");

        // Ordering A: editor emits `winc/documentChanged` BEFORE replying to `winc/applyEdit`.
        engine.handle_message(json!({
            "jsonrpc": "2.0",
            "method": "winc/documentChanged",
            "params": {
                "document": 1,
                "revision": 2,
                "baseRevision": 1,
                "changes": [{
                    "start": { "line": 2, "column": 5 },
                    "end": { "line": 2, "column": 5 },
                    "text": "let"
                }]
            }
        }));
        // Must NOT schedule a fresh FIM trigger and must immediately publish remainder ghost.
        assert!(engine.next_trigger_deadline().is_none());
        let msgs_after_change = drain_messages(&mut out_rx);
        assert!(msgs_after_change.iter().any(|m| {
            m["method"] == "winc/setGhostText"
                && m["params"]["revision"] == 2
                && m["params"]["position"] == json!({ "line": 2, "column": 8 })
                && m["params"]["text"] == " value = 42;"
        }));

        // RPC response arriving afterwards must NOT emit a duplicate setGhostText or drop ghost.
        engine.handle_message(json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": { "revision": 2 }
        }));
        assert!(drain_messages(&mut out_rx).is_empty());
        assert_eq!(
            engine.active_ghost.as_ref().map(|g| g.text.as_str()),
            Some(" value = 42;")
        );
    }

    #[tokio::test]
    async fn partial_accept_handles_apply_edit_response_before_document_changed() {
        let (mut engine, mut out_rx, _worker_rx) = make_engine();
        init_and_open_doc(&mut engine, &mut out_rx);

        let pos = Position { line: 2, column: 5 };
        engine.publish_ghost(1, 1, pos, "let value = 42;".to_owned());
        let _ = drain_messages(&mut out_rx);

        engine.handle_message(json!({
            "jsonrpc": "2.0",
            "method": "winc/action",
            "params": { "action": "accept-word" }
        }));
        let msgs = drain_messages(&mut out_rx);
        let req_id = msgs
            .iter()
            .find(|m| m.get("method").and_then(Value::as_str) == Some("winc/applyEdit"))
            .unwrap()["id"]
            .as_u64()
            .unwrap();

        // Ordering B: `winc/applyEdit` response arrives BEFORE `winc/documentChanged`.
        engine.handle_message(json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": { "revision": 2 }
        }));
        let msgs_after_resp = drain_messages(&mut out_rx);
        assert!(msgs_after_resp.iter().any(|m| {
            m["method"] == "winc/setGhostText"
                && m["params"]["revision"] == 2
                && m["params"]["text"] == " value = 42;"
        }));

        // Delayed `winc/documentChanged` must NOT clear the active remainder ghost or re-trigger.
        engine.handle_message(json!({
            "jsonrpc": "2.0",
            "method": "winc/documentChanged",
            "params": {
                "document": 1,
                "revision": 2,
                "baseRevision": 1,
                "changes": [{
                    "start": { "line": 2, "column": 5 },
                    "end": { "line": 2, "column": 5 },
                    "text": "let"
                }]
            }
        }));
        assert!(engine.next_trigger_deadline().is_none());
        assert_eq!(
            engine.active_ghost.as_ref().map(|g| g.text.as_str()),
            Some(" value = 42;")
        );
        assert!(drain_messages(&mut out_rx).is_empty());
    }

    #[tokio::test]
    async fn lsp_servers_negative_cache_prevents_keystroke_spam() {
        let (mut engine, mut out_rx, _worker_rx) = make_engine();
        engine.handle_message(json!({
            "jsonrpc": "2.0",
            "method": "winc/initialize",
            "params": {
                "capabilities": { "revision": 47 },
                "settings": { "enabled": true, "provider": "ollama" }
            }
        }));
        let _ = drain_messages(&mut out_rx);

        engine.handle_message(json!({
            "jsonrpc": "2.0",
            "method": "winc/documentOpened",
            "params": {
                "document": 1,
                "revision": 1,
                "name": "notes.txt",
                "language": "rust",
                "readOnly": false,
                "text": "let x = foo.\n"
            }
        }));
        let open_msgs = drain_messages(&mut out_rx);
        let lsp_req_id = open_msgs
            .iter()
            .find(|m| m.get("method").and_then(Value::as_str) == Some("winc/lspServers"))
            .unwrap()["id"]
            .as_u64()
            .unwrap();

        // Editor reports no LSP servers attached.
        engine.handle_message(json!({
            "jsonrpc": "2.0",
            "id": lsp_req_id,
            "result": { "servers": [] }
        }));

        // Subsequent keystrokes must NOT re-query `winc/lspServers` during the cooldown window.
        engine.prefetch_lsp_context(
            1,
            1,
            Position {
                line: 1,
                column: 13,
            },
        );
        engine.prefetch_lsp_context(
            1,
            1,
            Position {
                line: 1,
                column: 13,
            },
        );
        let msgs = drain_messages(&mut out_rx);
        assert!(msgs
            .iter()
            .all(|m| m.get("method").and_then(Value::as_str) != Some("winc/lspServers")));
    }

    #[tokio::test]
    async fn evicts_stale_pending_rpc_entries_after_ttl() {
        let (mut engine, mut out_rx, _worker_rx) = make_engine();
        init_and_open_doc(&mut engine, &mut out_rx);

        let initial_fresh = engine.pending_rpc.len();
        assert!(initial_fresh > 0);

        let expired = Instant::now() - PENDING_RPC_TTL - Duration::from_secs(1);
        for id in 100..106 {
            engine.pending_rpc.insert(
                id,
                PendingRpcEntry {
                    sent_at: expired,
                    request: PendingRpcRequest::LspHover {
                        symbol: "Stale".to_owned(),
                    },
                },
            );
        }
        assert_eq!(engine.pending_rpc.len(), initial_fresh + 6);

        engine.evict_stale_pending_rpc();
        assert_eq!(engine.pending_rpc.len(), initial_fresh);
        for id in 100..106 {
            assert!(!engine.pending_rpc.contains_key(&id));
        }
    }

    #[tokio::test]
    async fn desynced_document_change_triggers_resync_editor() {
        let (mut engine, mut out_rx, _worker_rx) = make_engine();
        init_and_open_doc(&mut engine, &mut out_rx);

        // Wrong baseRevision (expected 1, received 99) must trigger `winc/getEditor`.
        engine.handle_message(json!({
            "jsonrpc": "2.0",
            "method": "winc/documentChanged",
            "params": {
                "document": 1,
                "revision": 100,
                "baseRevision": 99,
                "changes": [{
                    "start": { "line": 1, "column": 1 },
                    "end": { "line": 1, "column": 1 },
                    "text": "x"
                }]
            }
        }));
        let msgs = drain_messages(&mut out_rx);
        assert!(msgs
            .iter()
            .any(|m| m.get("method").and_then(Value::as_str) == Some("winc/getEditor")));
    }

    #[tokio::test]
    async fn lsp_definition_empty_falls_back_to_hover_and_injects_context() {
        let (mut engine, mut out_rx, _worker_rx) = make_engine();
        engine.handle_message(json!({
            "jsonrpc": "2.0",
            "method": "winc/initialize",
            "params": {
                "capabilities": { "revision": 47 },
                "settings": { "enabled": true, "provider": "ollama", "crossFileContext": true }
            }
        }));
        engine.handle_message(json!({
            "jsonrpc": "2.0",
            "method": "winc/documentOpened",
            "params": {
                "document": 1,
                "revision": 1,
                "name": "app.rs",
                "path": "/repo/src/app.rs",
                "language": "rust",
                "readOnly": false,
                "text": "fn run(book: &OrderBook) {\n    book.\n}\n"
            }
        }));
        let open_msgs = drain_messages(&mut out_rx);
        let lsp_srv_id = open_msgs
            .iter()
            .find(|m| m["method"] == "winc/lspServers")
            .unwrap()["id"]
            .as_u64()
            .unwrap();

        engine.handle_message(json!({
            "jsonrpc": "2.0",
            "id": lsp_srv_id,
            "result": { "servers": [{ "name": "rust-analyzer", "encoding": "utf-16" }] }
        }));

        engine.prefetch_lsp_context(
            1,
            1,
            Position {
                line: 2,
                column: 10,
            },
        );
        let lsp_reqs = drain_messages(&mut out_rx);
        let td_req = lsp_reqs
            .iter()
            .find(|m| m["params"]["method"] == "textDocument/typeDefinition")
            .expect("typeDefinition request");
        let td_id = td_req["id"].as_u64().unwrap();

        // Empty typeDefinition response triggers fallback `textDocument/hover`.
        engine.handle_message(json!({
            "jsonrpc": "2.0",
            "id": td_id,
            "result": { "result": [] }
        }));
        let hover_msgs = drain_messages(&mut out_rx);
        let hover_req = hover_msgs
            .iter()
            .find(|m| m["params"]["method"] == "textDocument/hover")
            .expect("hover fallback request");
        let hover_id = hover_req["id"].as_u64().unwrap();

        engine.handle_message(json!({
            "jsonrpc": "2.0",
            "id": hover_id,
            "result": {
                "result": {
                    "contents": {
                        "kind": "markdown",
                        "value": "```rust\npub struct OrderBook { pub spread_bps: u32 }\n```"
                    }
                }
            }
        }));

        let doc = engine.docs.get(1).unwrap().clone();
        let header = engine.context.build_pinned_header(
            &doc,
            Position {
                line: 2,
                column: 10,
            },
            &engine.docs,
            2048,
            true,
        );
        assert!(header.contains("spread_bps"));
    }

    #[tokio::test]
    async fn worker_done_ignores_stale_seq_and_surfaces_api_errors() {
        let (mut engine, mut out_rx, _worker_rx) = make_engine();
        init_and_open_doc(&mut engine, &mut out_rx);

        engine.in_flight_seq = 5;
        let pos = Position { line: 2, column: 5 };

        // Stale sequence (4 != 5) must be ignored completely.
        engine.handle_worker_event(WorkerEvent::Done {
            seq: 4,
            document: 1,
            revision: 1,
            position: pos,
            language: "rust".to_owned(),
            prefix: "fn f() {\n    ".to_owned(),
            suffix: "\n}\n".to_owned(),
            single_line: false,
            cache_key: 111,
            result: Ok(FimResponse {
                text: "stale()".to_owned(),
                usage: None,
                ttft_ms: Some(10),
                total_ms: 15,
            }),
        });
        assert!(engine.active_ghost.is_none());
        assert!(drain_messages(&mut out_rx).is_empty());

        // Matching sequence with Unauthorized error sets Auth Error status.
        engine.handle_worker_event(WorkerEvent::Done {
            seq: 5,
            document: 1,
            revision: 1,
            position: pos,
            language: "rust".to_owned(),
            prefix: "fn f() {\n    ".to_owned(),
            suffix: "\n}\n".to_owned(),
            single_line: false,
            cache_key: 111,
            result: Err(FimError::Unauthorized("invalid key".to_owned())),
        });
        let err_msgs = drain_messages(&mut out_rx);
        assert!(err_msgs.iter().any(|m| {
            m["method"] == "winc/setStatus" && m["params"]["text"] == "GhostTab: Auth Error"
        }));

        // Subsequent Ok clears last_error and restores normal GhostTab status.
        engine.in_flight_seq = 6;
        engine.handle_worker_event(WorkerEvent::Done {
            seq: 6,
            document: 1,
            revision: 1,
            position: pos,
            language: "rust".to_owned(),
            prefix: "fn f() {\n    ".to_owned(),
            suffix: "\n}\n".to_owned(),
            single_line: false,
            cache_key: 222,
            result: Ok(FimResponse {
                text: "let x = 1;".to_owned(),
                usage: None,
                ttft_ms: Some(8),
                total_ms: 12,
            }),
        });
        assert!(engine.last_error.is_none());
        assert_eq!(
            engine.active_ghost.as_ref().map(|g| g.text.as_str()),
            Some("let x = 1;")
        );
    }

    #[tokio::test]
    async fn disabled_language_skips_auto_trigger_but_allows_manual_trigger() {
        let (mut engine, mut out_rx, _worker_rx) = make_engine();
        engine.handle_message(json!({
            "jsonrpc": "2.0",
            "method": "winc/initialize",
            "params": {
                "capabilities": { "revision": 47 },
                "settings": { "enabled": true, "provider": "ollama", "disabledLanguages": "markdown,plaintext" }
            }
        }));
        engine.handle_message(json!({
            "jsonrpc": "2.0",
            "method": "winc/documentOpened",
            "params": {
                "document": 2,
                "revision": 1,
                "name": "README.md",
                "language": "markdown",
                "readOnly": false,
                "text": "# Hello\n"
            }
        }));
        let _ = drain_messages(&mut out_rx);

        // Auto typing in markdown must NOT schedule a trigger.
        engine.handle_message(json!({
            "jsonrpc": "2.0",
            "method": "winc/documentChanged",
            "params": {
                "document": 2,
                "revision": 2,
                "baseRevision": 1,
                "changes": [{
                    "start": { "line": 2, "column": 1 },
                    "end": { "line": 2, "column": 1 },
                    "text": "world"
                }]
            }
        }));
        assert!(engine.next_trigger_deadline().is_none());

        // Manual trigger (`Alt+\`) overrides disabledLanguages.
        engine.handle_message(json!({
            "jsonrpc": "2.0",
            "method": "winc/action",
            "params": { "action": "trigger" }
        }));
        assert!(engine.next_trigger_deadline().is_some());
    }

    #[tokio::test]
    async fn status_click_pauses_clears_ghost_and_settings_change_invalidates_cache() {
        let (mut engine, mut out_rx, _worker_rx) = make_engine();
        init_and_open_doc(&mut engine, &mut out_rx);

        let pos = Position { line: 2, column: 5 };
        engine.cache.insert(42, "cached()".to_owned());
        engine.publish_ghost(1, 1, pos, "let a = 1;".to_owned());
        let _ = drain_messages(&mut out_rx);

        // Clicking status bar pauses GhostTab and clears active ghost.
        engine.handle_message(json!({
            "jsonrpc": "2.0",
            "method": "winc/statusClicked",
            "params": { "id": STATUS_ID }
        }));
        assert!(engine.active_ghost.is_none());
        let msgs = drain_messages(&mut out_rx);
        assert!(msgs
            .iter()
            .any(|m| m["method"] == "winc/setGhostText" && m["params"]["text"] == ""));
        assert!(msgs
            .iter()
            .any(|m| m["method"] == "winc/setStatus" && m["params"]["text"] == "GhostTab: Off"));

        // Switching provider/model clears the completion cache.
        engine.handle_message(json!({
            "jsonrpc": "2.0",
            "method": "winc/settingsChanged",
            "params": {
                "settings": { "enabled": true, "provider": "codestral", "model": "codestral-latest" }
            }
        }));
        assert!(engine.cache.get(42).is_none());
    }
}
