use std::time::Duration;

use serde_json::Value;
use tokio::time::Instant;

use crate::log_debug;
use crate::lsp_context::{
    find_lsp_query_symbol, format_display_path, parse_lsp_hover_text, parse_lsp_locations,
    to_lsp_position, LspDefinitionEntry, LspEncoding, LspServerInfo,
};
use crate::rpc::Position;

use super::{Engine, PendingRpcRequest};

/// Cooldown before re-probing `winc/lspServers` on a document that previously reported none.
const LSP_RECHECK_COOLDOWN: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub(super) enum LspServerLookup {
    Attached(LspServerInfo),
    Unavailable { checked_at: Instant },
}

impl Engine {
    fn has_pending_lsp_servers_query(&self, document: u64) -> bool {
        self.pending_rpc.values().any(|entry| {
            matches!(
                entry.request,
                PendingRpcRequest::LspServers { document: d } if d == document
            )
        })
    }

    pub(super) fn request_lsp_servers(&mut self, document: u64) {
        if self.has_pending_lsp_servers_query(document) {
            return;
        }
        let req_id = self.alloc_id();
        self.insert_pending_rpc(req_id, PendingRpcRequest::LspServers { document });
        self.rpc.lsp_servers(req_id, document);
    }

    pub(super) fn on_lsp_servers_response(&mut self, document: u64, msg: &Value) {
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
    pub(super) fn on_lsp_definition_response(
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

    pub(super) fn on_lsp_hover_response(&mut self, symbol: String, msg: &Value) {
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

    pub(super) fn prefetch_lsp_context(
        &mut self,
        document: u64,
        revision: u64,
        position: Position,
    ) {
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
}
