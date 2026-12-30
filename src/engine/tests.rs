use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::fim::{FimClient, FimError, FimResponse};
use crate::ignore::IGNORE_FILE_NAME;
use crate::rpc::{Position, RpcSender};

use super::{Engine, ErrorBackoff, ErrorState, WorkerEvent, STATUS_ID};

struct Harness {
    engine: Engine,
    out_rx: mpsc::UnboundedReceiver<Value>,
    _worker_rx: mpsc::UnboundedReceiver<WorkerEvent>,
}

impl Harness {
    fn new() -> Self {
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        let (worker_tx, worker_rx) = mpsc::unbounded_channel();
        let engine = Engine::new(
            RpcSender::new(out_tx),
            FimClient::new().expect("http client"),
            worker_tx,
        );
        Self {
            engine,
            out_rx,
            _worker_rx: worker_rx,
        }
    }

    fn send(&mut self, msg: Value) {
        self.engine.handle_message(msg);
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    fn reply(&mut self, id: u64, result: Value) {
        self.send(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
    }

    fn drain(&mut self) -> Vec<Value> {
        let mut out = Vec::new();
        while let Ok(msg) = self.out_rx.try_recv() {
            out.push(msg);
        }
        out
    }

    fn init(&mut self, settings: Value, workspace: Option<&Path>) -> Vec<Value> {
        let mut params = json!({
            "capabilities": { "revision": 47 },
            "settings": settings,
        });
        if let Some(ws) = workspace {
            params["workspace"] = json!(ws.to_string_lossy());
        }
        self.notify("winc/initialize", params);
        self.drain()
    }

    fn open_doc(&mut self, id: u64, path: &str, language: &str, text: &str) -> Vec<Value> {
        let name = Path::new(path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(path);
        self.notify(
            "winc/documentOpened",
            json!({
                "document": id,
                "revision": 1,
                "name": name,
                "path": path,
                "language": language,
                "readOnly": false,
                "text": text,
            }),
        );
        self.drain()
    }

    fn insert_at(&mut self, doc: u64, base: u64, line: usize, col: usize, text: &str) {
        self.notify(
            "winc/documentChanged",
            json!({
                "document": doc,
                "revision": base + 1,
                "baseRevision": base,
                "changes": [{
                    "start": { "line": line, "column": col },
                    "end": { "line": line, "column": col },
                    "text": text,
                }]
            }),
        );
    }

    fn click_status(&mut self) -> Vec<Value> {
        self.notify("winc/statusClicked", json!({ "id": STATUS_ID }));
        self.drain()
    }

    fn attach_lsp(&mut self, doc_id: u64, path: &str, language: &str, text: &str) {
        let msgs = self.open_doc(doc_id, path, language, text);
        let id = find_req_id(&msgs, "winc/lspServers").expect("winc/lspServers");
        self.reply(
            id,
            json!({ "servers": [{ "name": "test-lsp", "encoding": "utf-16" }] }),
        );
        let _ = self.drain();
    }

    fn prefetch_lsp(&mut self, doc_id: u64, pos: Position) -> (u64, u64) {
        self.engine.prefetch_lsp_context(doc_id, 1, pos);
        let reqs = self.drain();
        let td_id = find_lsp_id(&reqs, "textDocument/typeDefinition").expect("typeDefinition");
        let def_id = find_lsp_id(&reqs, "textDocument/definition").expect("definition");
        (td_id, def_id)
    }
}

fn find_req_id(msgs: &[Value], method: &str) -> Option<u64> {
    msgs.iter()
        .find(|m| m["method"] == method)
        .and_then(|m| m["id"].as_u64())
}

fn find_lsp_id(msgs: &[Value], lsp_method: &str) -> Option<u64> {
    msgs.iter()
        .find(|m| m["params"]["method"] == lsp_method)
        .and_then(|m| m["id"].as_u64())
}

fn has_status(msgs: &[Value], text: &str) -> bool {
    msgs.iter()
        .any(|m| m["method"] == "winc/setStatus" && m["params"]["text"] == text)
}

fn make_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("ghost_tab_engine_{label}_{nanos}"));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn file_uri(path: &Path) -> String {
    format!("file://{}", path.to_string_lossy().replace('\\', "/"))
}

#[tokio::test]
async fn provider_switch_isolates_secrets_and_rejects_stale_replies() {
    let mut h = Harness::new();
    let init = h.init(json!({ "provider": "deepseek" }), None);
    let ds_req = init
        .iter()
        .find(|m| m["method"] == "winc/getSecret")
        .unwrap();
    assert_eq!(ds_req["params"]["key"], "deepseekApiKey");
    h.reply(
        ds_req["id"].as_u64().unwrap(),
        json!({ "value": "sk-deepseek" }),
    );
    assert_eq!(h.engine.effective_api_key().as_deref(), Some("sk-deepseek"));
    let _ = h.drain();

    // Queue another DeepSeek secret lookup, then switch to Custom BEFORE it replies.
    h.engine.request_api_key(false, None);
    let stale_ds_id = find_req_id(&h.drain(), "winc/getSecret").unwrap();

    h.notify(
        "winc/settingsChanged",
        json!({ "settings": {
            "provider": "custom",
            "baseUrl": "https://other.example/v1",
            "model": "other"
        }}),
    );
    assert_eq!(h.engine.effective_api_key(), None);
    let switch = h.drain();
    let custom_req = switch
        .iter()
        .find(|m| m["method"] == "winc/getSecret")
        .unwrap();
    assert_eq!(custom_req["params"]["key"], "customApiKey");

    // Delayed DeepSeek reply must be ignored.
    h.reply(stale_ds_id, json!({ "value": "sk-deepseek" }));
    assert_eq!(h.engine.effective_api_key(), None);

    // Ollama must never query keychain or retain a key; Codestral uses its own slot.
    h.notify(
        "winc/settingsChanged",
        json!({ "settings": { "provider": "ollama" } }),
    );
    assert!(h.drain().iter().all(|m| m["method"] != "winc/getSecret"));
    assert_eq!(h.engine.effective_api_key(), None);

    h.notify(
        "winc/settingsChanged",
        json!({ "settings": { "provider": "friday" } }),
    );
    let friday_req = h
        .drain()
        .into_iter()
        .find(|m| m["method"] == "winc/getSecret")
        .unwrap();
    assert_eq!(friday_req["params"]["key"], "fridayApiKey");

    h.notify(
        "winc/settingsChanged",
        json!({ "settings": { "provider": "codestral" } }),
    );
    let codestral_req = h
        .drain()
        .into_iter()
        .find(|m| m["method"] == "winc/getSecret")
        .unwrap();
    assert_eq!(codestral_req["params"]["key"], "codestralApiKey");
}

#[tokio::test]
async fn api_key_recovers_via_poll_status_click_and_after_401() {
    let mut h = Harness::new();
    let init = h.init(json!({ "provider": "deepseek" }), None);
    let id = find_req_id(&init, "winc/getSecret").unwrap();
    h.reply(id, json!({ "value": "" }));
    assert!(has_status(&h.drain(), "GhostTab: No Key"));
    assert!(h.engine.next_wake_deadline().is_some());

    // Clicking "No Key" re-queries keychain and recovers cleanly without a stale notice.
    let recheck_id = find_req_id(&h.click_status(), "winc/getSecret").unwrap();
    h.reply(recheck_id, json!({ "value": "sk-wrong" }));
    let msgs = h.drain();
    assert!(has_status(&msgs, "GhostTab"));
    assert!(msgs.iter().all(|m| m["method"] != "winc/notify"));
    assert!(h.engine.api_key_poll_deadline.is_none());

    // 401 arms poll again; replacing the key via poll tick clears backoff automatically.
    h.engine.in_flight_seq = 1;
    h.engine.handle_worker_event(WorkerEvent::Done {
        seq: 1,
        document: 1,
        revision: 1,
        position: Position { line: 1, column: 1 },
        suffix: String::new(),
        single_line: true,
        strip_fences: false,
        cache_key: 1,
        result: Err(FimError::Unauthorized("bad key".into())),
    });
    let _ = h.drain();
    assert!(h.engine.api_key_poll_deadline.is_some());

    h.engine.api_key_poll_deadline = Some(Instant::now() - Duration::from_millis(10));
    h.engine.on_timer_tick();
    let poll_id = find_req_id(&h.drain(), "winc/getSecret").unwrap();
    h.reply(poll_id, json!({ "value": "sk-good" }));
    assert!(h.engine.last_error.is_none());
    assert!(has_status(&h.drain(), "GhostTab"));
}

#[tokio::test]
async fn lsp_hover_fallback_runs_only_when_no_sensitive_definition_found() {
    let ws = make_temp_dir("lsp_hover");
    fs::write(ws.join(IGNORE_FILE_NAME), "*.internal.ts\n").unwrap();
    let ignored_ts = ws.join("secrets.internal.ts");
    fs::write(&ignored_ts, "export const API_TOKEN = \"sk-secret\";\n").unwrap();
    let secrets_json = ws.join("secrets.json");
    fs::write(&secrets_json, "{\"TOKEN\": \"top-secret\"}\n").unwrap();
    let app_ts = ws.join("app.ts");
    let src = "const x = book.\nconst y = API_TOKEN.\nconst z = cfg.\n";
    fs::write(&app_ts, src).unwrap();

    let mut h = Harness::new();
    h.init(json!({ "provider": "ollama" }), Some(&ws));
    h.attach_lsp(1, &app_ts.to_string_lossy(), "typescript", src);

    // Case 1: Both typeDefinition & definition return empty -> falls back to hover & injects context.
    let (td1, def1) = h.prefetch_lsp(
        1,
        Position {
            line: 1,
            column: 16,
        },
    );
    h.reply(td1, json!({ "result": [] }));
    assert!(find_lsp_id(&h.drain(), "textDocument/hover").is_none());
    h.reply(def1, json!({ "result": [] }));
    let hover_id = find_lsp_id(&h.drain(), "textDocument/hover").expect("hover fallback");
    h.reply(
        hover_id,
        json!({ "result": { "contents": { "kind": "markdown", "value": "```ts\ninterface Book { spread: number }\n```" }}}),
    );
    let doc = h.engine.docs.get(1).unwrap().clone();
    let header = h.engine.context.build_pinned_header(
        &doc,
        Position {
            line: 1,
            column: 16,
        },
        &h.engine.docs,
        2048,
        true,
    );
    assert!(header.contains("spread: number"));

    // Case 2: TS const in `.ghosttabignore` (`typeDefinition` empty, `definition` ignored) -> skip hover.
    let (td2, def2) = h.prefetch_lsp(
        1,
        Position {
            line: 2,
            column: 21,
        },
    );
    h.reply(td2, json!({ "result": [] }));
    h.reply(
        def2,
        json!({ "result": [{ "uri": file_uri(&ignored_ts), "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 10 }}}] }),
    );
    assert!(find_lsp_id(&h.drain(), "textDocument/hover").is_none());

    // Case 3: Built-in sensitive file (`definition` replies FIRST, `typeDefinition` empty SECOND) -> skip hover.
    let (td3, def3) = h.prefetch_lsp(
        1,
        Position {
            line: 3,
            column: 15,
        },
    );
    h.reply(
        def3,
        json!({ "result": [{ "uri": file_uri(&secrets_json), "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 10 }}}] }),
    );
    h.reply(td3, json!({ "result": [] }));
    assert!(find_lsp_id(&h.drain(), "textDocument/hover").is_none());

    let _ = fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn lsp_servers_negative_cache_and_desync_resync() {
    let mut h = Harness::new();
    h.init(json!({ "provider": "ollama" }), None);
    let open = h.open_doc(1, "/repo/src/a.rs", "rust", "let x = foo.\n");
    let srv_id = find_req_id(&open, "winc/lspServers").unwrap();
    h.reply(srv_id, json!({ "servers": [] }));
    let _ = h.drain();

    // Unavailable LSP must not re-query on every keystroke during cooldown.
    h.engine.prefetch_lsp_context(
        1,
        1,
        Position {
            line: 1,
            column: 13,
        },
    );
    assert!(find_req_id(&h.drain(), "winc/lspServers").is_none());

    // Base revision mismatch must request full editor resync.
    h.insert_at(1, 99, 1, 1, "x");
    assert!(find_req_id(&h.drain(), "winc/getEditor").is_some());
}

#[tokio::test]
async fn worker_lifecycle_stale_seq_empty_done_and_error_backoff() {
    let mut h = Harness::new();
    h.init(json!({ "provider": "ollama" }), None);
    h.open_doc(1, "/repo/src/demo.rs", "rust", "fn f() {\n    \n}\n");
    let pos = Position { line: 2, column: 5 };
    h.engine.in_flight_seq = 5;

    // Stale seq ignored.
    h.engine.handle_worker_event(WorkerEvent::Done {
        seq: 4,
        document: 1,
        revision: 1,
        position: pos,
        suffix: "\n}\n".into(),
        single_line: false,
        strip_fences: false,
        cache_key: 1,
        result: Ok(FimResponse {
            text: "stale()".into(),
            usage: None,
            ttft_ms: Some(5),
            total_ms: 10,
        }),
    });
    assert!(h.engine.active_ghost.is_none());

    // Partial emitted, then Done cleans to empty -> stale partial ghost must be cleared.
    h.engine.handle_worker_event(WorkerEvent::Partial {
        seq: 5,
        document: 1,
        revision: 1,
        position: pos,
        suffix: "\n}\n".into(),
        single_line: false,
        strip_fences: false,
        raw: "let x = 1;\n".into(),
    });
    assert!(h.engine.active_ghost.is_some());
    let _ = h.drain();

    h.engine.handle_worker_event(WorkerEvent::Done {
        seq: 5,
        document: 1,
        revision: 1,
        position: pos,
        suffix: "let x = 1;\n}\n".into(),
        single_line: true,
        strip_fences: false,
        cache_key: 2,
        result: Ok(FimResponse {
            text: "let x = 1;".into(),
            usage: None,
            ttft_ms: Some(5),
            total_ms: 10,
        }),
    });
    assert!(h.engine.active_ghost.is_none());
    assert!(h
        .drain()
        .iter()
        .any(|m| m["method"] == "winc/setGhostText" && m["params"]["text"] == ""));

    // Content-safety block (Friday 450/451) must not trigger cooldown or status error.
    h.engine.handle_worker_event(WorkerEvent::Done {
        seq: 5,
        document: 1,
        revision: 1,
        position: pos,
        suffix: String::new(),
        single_line: true,
        strip_fences: true,
        cache_key: 20,
        result: Err(FimError::HttpStatus(450, "blocked".into())),
    });
    assert!(h.engine.last_error.is_none());
    assert!(h.engine.is_auto_enabled());

    // Chat-completion markdown fences are stripped when strip_fences is true.
    h.engine.handle_worker_event(WorkerEvent::Done {
        seq: 5,
        document: 1,
        revision: 1,
        position: pos,
        suffix: String::new(),
        single_line: true,
        strip_fences: true,
        cache_key: 21,
        result: Ok(FimResponse {
            text: "```rust\nlet y = 2;\n```".into(),
            usage: None,
            ttft_ms: Some(5),
            total_ms: 10,
        }),
    });
    assert_eq!(
        h.engine.active_ghost.as_ref().map(|g| g.text.as_str()),
        Some("let y = 2;")
    );
    let _ = h.drain();

    // Auth error suppresses auto-trigger until status click clears backoff without pausing.
    h.engine.handle_worker_event(WorkerEvent::Done {
        seq: 5,
        document: 1,
        revision: 1,
        position: pos,
        suffix: String::new(),
        single_line: true,
        strip_fences: false,
        cache_key: 3,
        result: Err(FimError::Unauthorized("invalid key".into())),
    });
    assert!(has_status(&h.drain(), "GhostTab: Auth Error"));
    h.insert_at(1, 1, 2, 5, "x");
    assert!(h.engine.next_trigger_deadline().is_none());
    let click = h.click_status();
    assert!(click.iter().any(|m| m["method"] == "winc/notify"));
    assert!(h.engine.is_auto_enabled() && h.engine.last_error.is_none());

    // Expired transient cooldown does NOT hijack status click; clicking pauses cleanly.
    h.engine.last_error = Some(ErrorState {
        label: "Network Error",
        detail: "blip".into(),
        backoff: ErrorBackoff::CooldownUntil(Instant::now() - Duration::from_secs(1)),
    });
    let expired_click = h.click_status();
    assert!(expired_click.iter().all(|m| m["method"] != "winc/notify"));
    assert!(!h.engine.is_auto_enabled());
}

#[tokio::test]
async fn trigger_gates_disabled_language_pure_deletion_and_sensitive_ignore() {
    let ws = make_temp_dir("gates");
    fs::write(ws.join(IGNORE_FILE_NAME), "*.internal.rs\n").unwrap();
    let internal = ws.join("billing.internal.rs");
    fs::write(&internal, "fn charge() {}\n").unwrap();

    let mut h = Harness::new();
    h.init(
        json!({ "provider": "ollama", "disabledLanguages": "markdown" }),
        Some(&ws),
    );

    // 1. Disabled language skips auto-trigger but allows manual trigger.
    h.open_doc(1, "/repo/README.md", "markdown", "# Hi\n");
    h.insert_at(1, 1, 2, 1, "abc");
    assert!(h.engine.next_trigger_deadline().is_none());
    h.notify("winc/action", json!({ "action": "trigger" }));
    assert!(h.engine.next_trigger_deadline().is_some());

    // 2. Pure deletion does not auto-trigger.
    h.open_doc(2, "/repo/src/lib.rs", "rust", "fn f() {\n    abc\n}\n");
    h.engine.pending_trigger = None;
    h.notify(
        "winc/documentChanged",
        json!({
            "document": 2,
            "revision": 2,
            "baseRevision": 1,
            "changes": [{ "start": { "line": 2, "column": 5 }, "end": { "line": 2, "column": 8 }, "text": "" }]
        }),
    );
    assert!(h.engine.next_trigger_deadline().is_none());

    // 3. `.ghosttabignore`-matched file blocks LSP, auto & manual triggers, and clears cache on reload.
    let open_sens = h.open_doc(3, &internal.to_string_lossy(), "rust", "fn charge() {}\n");
    assert!(open_sens.iter().all(|m| m["method"] != "winc/lspServers"));
    h.insert_at(3, 1, 1, 14, "\n");
    assert!(h.engine.next_trigger_deadline().is_none());
    h.notify("winc/action", json!({ "action": "trigger" }));
    assert!(h.engine.next_trigger_deadline().is_none());
    assert!(h.drain().iter().any(|m| m["method"] == "winc/notify"));

    h.engine.cache.insert(99, "cached".into());
    fs::write(ws.join(IGNORE_FILE_NAME), "*.secret.rs\n").unwrap();
    assert!(h.engine.sync_ignore_rules(true));
    assert!(h.engine.cache.get(99).is_none());

    let _ = fs::remove_dir_all(&ws);
}
