use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::fim::{FimClient, FimError, FimResponse, TokenUsage};
use crate::ignore::IGNORE_FILE_NAME;
use crate::rpc::{Position, RpcSender};

use super::{Engine, PendingRpcEntry, PendingRpcRequest, WorkerEvent, PENDING_RPC_TTL, STATUS_ID};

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
            "settings": { "provider": "ollama" }
        }
    }));
    engine.handle_message(json!({
        "jsonrpc": "2.0",
        "method": "winc/documentOpened",
        "params": {
            "document": 1,
            "revision": 1,
            "name": "demo.rs",
            "path": "/repo/src/demo.rs",
            "language": "rust",
            "readOnly": false,
            "text": "fn f() {\n    \n}\n"
        }
    }));
    let _ = drain_messages(out_rx);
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
async fn lsp_servers_negative_cache_prevents_keystroke_spam() {
    let (mut engine, mut out_rx, _worker_rx) = make_engine();
    engine.handle_message(json!({
        "jsonrpc": "2.0",
        "method": "winc/initialize",
        "params": {
            "capabilities": { "revision": 47 },
            "settings": { "provider": "ollama" }
        }
    }));
    let _ = drain_messages(&mut out_rx);

    engine.handle_message(json!({
        "jsonrpc": "2.0",
        "method": "winc/documentOpened",
        "params": {
            "document": 1,
            "revision": 1,
            "name": "notes.rs",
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
            "settings": { "provider": "ollama" }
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
async fn worker_done_ignores_stale_seq_sets_error_backoff_and_recovers_on_click() {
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

    // Matching sequence with Unauthorized error sets Auth Error status AND activates backoff.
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

    // Auto typing while in auth error backoff must NOT schedule another request.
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
                "text": "x"
            }]
        }
    }));
    assert!(engine.next_trigger_deadline().is_none());

    // Clicking the error status bar item shows error details & clears backoff (without pausing!).
    engine.handle_message(json!({
        "jsonrpc": "2.0",
        "method": "winc/statusClicked",
        "params": { "id": STATUS_ID }
    }));
    let click_msgs = drain_messages(&mut out_rx);
    assert!(click_msgs.iter().any(|m| m["method"] == "winc/notify"
        && m["params"]["message"]
            .as_str()
            .is_some_and(|s| s.contains("invalid key"))));
    assert!(engine.is_auto_enabled());
    assert!(engine.last_error.is_none());
}

#[tokio::test]
async fn disabled_language_skips_auto_trigger_but_allows_manual_trigger() {
    let (mut engine, mut out_rx, _worker_rx) = make_engine();
    engine.handle_message(json!({
        "jsonrpc": "2.0",
        "method": "winc/initialize",
        "params": {
            "capabilities": { "revision": 47 },
            "settings": { "provider": "ollama", "disabledLanguages": "markdown,plaintext" }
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
async fn pure_deletion_does_not_auto_trigger_completion() {
    let (mut engine, mut out_rx, _worker_rx) = make_engine();
    init_and_open_doc(&mut engine, &mut out_rx);

    engine.handle_message(json!({
        "jsonrpc": "2.0",
        "method": "winc/documentChanged",
        "params": {
            "document": 1,
            "revision": 2,
            "baseRevision": 1,
            "changes": [{
                "start": { "line": 2, "column": 1 },
                "end": { "line": 2, "column": 5 },
                "text": ""
            }]
        }
    }));
    engine.handle_message(json!({
        "jsonrpc": "2.0",
        "method": "winc/selectionChanged",
        "params": {
            "document": 1,
            "revision": 2,
            "selections": [{
                "start": { "line": 2, "column": 1 },
                "end": { "line": 2, "column": 1 }
            }]
        }
    }));
    assert!(engine.next_trigger_deadline().is_none());
}

#[tokio::test]
async fn custom_provider_without_base_url_or_model_never_sends_requests() {
    let (mut engine, mut out_rx, _worker_rx) = make_engine();
    engine.handle_message(json!({
        "jsonrpc": "2.0",
        "method": "winc/initialize",
        "params": {
            "locale": "en-US",
            "capabilities": { "revision": 47 },
            "settings": { "provider": "custom" }
        }
    }));
    let init_msgs = drain_messages(&mut out_rx);
    assert!(init_msgs
        .iter()
        .any(|m| { m["method"] == "winc/setStatus" && m["params"]["text"] == "GhostTab: No URL" }));

    // Clicking status bar notifies user to set Base URL instead of pausing.
    engine.handle_message(json!({
        "jsonrpc": "2.0",
        "method": "winc/statusClicked",
        "params": { "id": STATUS_ID }
    }));
    let click_msgs = drain_messages(&mut out_rx);
    assert!(click_msgs.iter().any(|m| m["method"] == "winc/notify"));
    assert!(engine.is_auto_enabled());

    // Setting baseUrl without model transitions cleanly to No Model.
    engine.handle_message(json!({
        "jsonrpc": "2.0",
        "method": "winc/settingsChanged",
        "params": {
            "settings": { "provider": "custom", "baseUrl": "http://localhost:8000/v1" }
        }
    }));
    let msgs = drain_messages(&mut out_rx);
    assert!(msgs.iter().any(|m| {
        m["method"] == "winc/setStatus" && m["params"]["text"] == "GhostTab: No Model"
    }));
}

#[tokio::test]
async fn sensitive_file_and_project_ghosttabignore_block_triggers_and_show_protected_status() {
    let ws = make_temp_dir("sensitive");
    fs::write(ws.join(IGNORE_FILE_NAME), "*.internal.rs\n").unwrap();
    let internal_file = ws.join("billing.internal.rs");
    fs::write(&internal_file, "fn charge() {}\n").unwrap();

    let (mut engine, mut out_rx, _worker_rx) = make_engine();
    engine.handle_message(json!({
        "jsonrpc": "2.0",
        "method": "winc/initialize",
        "params": {
            "locale": "zh-CN",
            "workspace": ws.to_string_lossy(),
            "capabilities": { "revision": 47 },
            "settings": { "provider": "ollama" }
        }
    }));
    engine.handle_message(json!({
        "jsonrpc": "2.0",
        "method": "winc/documentOpened",
        "params": {
            "document": 10,
            "revision": 1,
            "name": "billing.internal.rs",
            "path": internal_file.to_string_lossy(),
            "language": "rust",
            "readOnly": false,
            "text": "fn charge() {\n}\n"
        }
    }));
    let open_msgs = drain_messages(&mut out_rx);
    // Must not even probe LSP servers on a sensitive file.
    assert!(open_msgs.iter().all(|m| m["method"] != "winc/lspServers"));

    // Move selection into the sensitive document -> status shows Protected.
    engine.handle_message(json!({
        "jsonrpc": "2.0",
        "method": "winc/selectionChanged",
        "params": {
            "document": 10,
            "revision": 1,
            "selections": [{
                "start": { "line": 1, "column": 14 },
                "end": { "line": 1, "column": 14 }
            }]
        }
    }));
    let sel_msgs = drain_messages(&mut out_rx);
    assert!(sel_msgs.iter().any(|m| {
        m["method"] == "winc/setStatus" && m["params"]["text"] == "GhostTab: 已保护"
    }));

    // Auto typing in the sensitive file must NOT schedule a trigger.
    engine.handle_message(json!({
        "jsonrpc": "2.0",
        "method": "winc/documentChanged",
        "params": {
            "document": 10,
            "revision": 2,
            "baseRevision": 1,
            "changes": [{
                "start": { "line": 1, "column": 14 },
                "end": { "line": 1, "column": 14 },
                "text": "\n    "
            }]
        }
    }));
    assert!(engine.next_trigger_deadline().is_none());

    // Manual trigger on sensitive file shows protection notice and does NOT schedule.
    engine.handle_message(json!({
        "jsonrpc": "2.0",
        "method": "winc/action",
        "params": { "action": "trigger" }
    }));
    assert!(engine.next_trigger_deadline().is_none());
    let manual_msgs = drain_messages(&mut out_rx);
    assert!(manual_msgs.iter().any(|m| {
        m["method"] == "winc/notify"
            && m["params"]["message"]
                .as_str()
                .is_some_and(|s| s.contains(".ghosttabignore"))
    }));

    let _ = fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn status_click_pauses_clears_ghost_and_provider_switch_resets_stats_and_cache() {
    let (mut engine, mut out_rx, _worker_rx) = make_engine();
    init_and_open_doc(&mut engine, &mut out_rx);

    let pos = Position { line: 2, column: 5 };
    engine.cache.insert(42, "cached()".to_owned());
    engine.stats.record(&TokenUsage {
        prompt_tokens: 1000,
        completion_tokens: 50,
        cache_hit_tokens: 800,
        cache_miss_tokens: 200,
    });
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

    // Switching provider clears both the completion cache and accumulated session stats.
    engine.handle_message(json!({
        "jsonrpc": "2.0",
        "method": "winc/settingsChanged",
        "params": {
            "settings": { "provider": "codestral", "model": "codestral-latest" }
        }
    }));
    assert!(engine.cache.get(42).is_none());
    assert_eq!(engine.stats.requests, 0);
}

#[tokio::test]
async fn initializes_chinese_locale_and_ignores_removed_enabled_setting() {
    let (mut engine, mut out_rx, _worker_rx) = make_engine();
    engine.handle_message(json!({
        "jsonrpc": "2.0",
        "method": "winc/initialize",
        "params": {
            "locale": "zh-CN",
            "capabilities": { "revision": 47 },
            // Removed legacy `enabled: false` must NOT trap upgraded users in paused state.
            "settings": { "enabled": false, "provider": "ollama" }
        }
    }));
    let init_msgs = drain_messages(&mut out_rx);
    assert!(init_msgs
        .iter()
        .any(|m| m["method"] == "winc/setStatus" && m["params"]["text"] == "GhostTab"));

    // Clicking status bar pauses cleanly in Chinese.
    engine.handle_message(json!({
        "jsonrpc": "2.0",
        "method": "winc/statusClicked",
        "params": { "id": STATUS_ID }
    }));
    let pause_msgs = drain_messages(&mut out_rx);
    assert!(pause_msgs
        .iter()
        .any(|m| m["method"] == "winc/setStatus" && m["params"]["text"] == "GhostTab: 已暂停"));
}

#[tokio::test]
async fn empty_api_key_filled_later_updates_status_without_restart() {
    let (mut engine, mut out_rx, _worker_rx) = make_engine();
    engine.handle_message(json!({
        "jsonrpc": "2.0",
        "method": "winc/initialize",
        "params": {
            "locale": "zh-CN",
            "capabilities": { "revision": 47 },
            "settings": { "provider": "deepseek" }
        }
    }));
    let init_msgs = drain_messages(&mut out_rx);
    let init_secret_id = init_msgs
        .iter()
        .find(|m| m["method"] == "winc/getSecret")
        .unwrap()["id"]
        .as_u64()
        .unwrap();

    // Keychain initially empty -> status shows missing key AND arms bounded poll.
    engine.handle_message(json!({
        "jsonrpc": "2.0",
        "id": init_secret_id,
        "result": { "value": "" }
    }));
    let missing_msgs = drain_messages(&mut out_rx);
    assert!(missing_msgs
        .iter()
        .any(|m| m["method"] == "winc/setStatus" && m["params"]["text"] == "GhostTab: 缺少密钥"));
    assert!(engine.next_wake_deadline().is_some());

    // Simulate poll timer firing after the user saves their API Key in Settings
    // (without Winc sending `winc/settingsChanged`).
    engine.api_key_poll_deadline = Some(Instant::now() - Duration::from_millis(10));
    engine.on_timer_tick();
    let poll_msgs = drain_messages(&mut out_rx);
    let poll_secret_id = poll_msgs
        .iter()
        .find(|m| m["method"] == "winc/getSecret")
        .expect("poll must re-query winc/getSecret")["id"]
        .as_u64()
        .unwrap();

    engine.handle_message(json!({
        "jsonrpc": "2.0",
        "id": poll_secret_id,
        "result": { "value": "sk-newly-saved" }
    }));
    let recovered_msgs = drain_messages(&mut out_rx);
    assert!(recovered_msgs
        .iter()
        .any(|m| m["method"] == "winc/setStatus" && m["params"]["text"] == "GhostTab"));
    assert!(
        engine.api_key_poll_deadline.is_none(),
        "poll must stop once key is loaded"
    );
}

#[tokio::test]
async fn clicking_missing_key_status_picks_up_newly_saved_key_without_stale_notice() {
    let (mut engine, mut out_rx, _worker_rx) = make_engine();
    engine.handle_message(json!({
        "jsonrpc": "2.0",
        "method": "winc/initialize",
        "params": {
            "locale": "en-US",
            "capabilities": { "revision": 47 },
            "settings": { "provider": "deepseek" }
        }
    }));
    let init_msgs = drain_messages(&mut out_rx);
    let init_secret_id = init_msgs
        .iter()
        .find(|m| m["method"] == "winc/getSecret")
        .unwrap()["id"]
        .as_u64()
        .unwrap();
    engine.handle_message(json!({
        "jsonrpc": "2.0",
        "id": init_secret_id,
        "result": { "value": null }
    }));
    let _ = drain_messages(&mut out_rx);

    // User fills key in Settings, then clicks `GhostTab: No Key`.
    engine.handle_message(json!({
        "jsonrpc": "2.0",
        "method": "winc/statusClicked",
        "params": { "id": STATUS_ID }
    }));
    let click_msgs = drain_messages(&mut out_rx);
    let recheck_id = click_msgs
        .iter()
        .find(|m| m["method"] == "winc/getSecret")
        .expect("clicking No Key must re-query secret")["id"]
        .as_u64()
        .unwrap();

    engine.handle_message(json!({
        "jsonrpc": "2.0",
        "id": recheck_id,
        "result": { "value": "sk-valid-now" }
    }));
    let msgs = drain_messages(&mut out_rx);
    assert!(msgs
        .iter()
        .any(|m| m["method"] == "winc/setStatus" && m["params"]["text"] == "GhostTab"));
    assert!(
        msgs.iter().all(|m| m["method"] != "winc/notify"),
        "must not pop a stale missing-key notice when key is already saved"
    );
}

#[tokio::test]
async fn replacing_bad_api_key_after_401_clears_error_backoff_automatically() {
    let (mut engine, mut out_rx, _worker_rx) = make_engine();
    engine.handle_message(json!({
        "jsonrpc": "2.0",
        "method": "winc/initialize",
        "params": {
            "capabilities": { "revision": 47 },
            "settings": { "provider": "deepseek" }
        }
    }));
    let init_msgs = drain_messages(&mut out_rx);
    let init_secret_id = init_msgs
        .iter()
        .find(|m| m["method"] == "winc/getSecret")
        .unwrap()["id"]
        .as_u64()
        .unwrap();
    engine.handle_message(json!({
        "jsonrpc": "2.0",
        "id": init_secret_id,
        "result": { "value": "sk-wrong" }
    }));
    let _ = drain_messages(&mut out_rx);

    engine.in_flight_seq = 1;
    engine.handle_worker_event(WorkerEvent::Done {
        seq: 1,
        document: 1,
        revision: 1,
        position: Position { line: 1, column: 1 },
        language: "rust".to_owned(),
        prefix: String::new(),
        suffix: String::new(),
        single_line: true,
        cache_key: 1,
        result: Err(FimError::Unauthorized("bad key".to_owned())),
    });
    let _ = drain_messages(&mut out_rx);
    assert!(engine.api_key_poll_deadline.is_some());

    // Poll ticks and discovers the user replaced `sk-wrong` with `sk-good`.
    engine.api_key_poll_deadline = Some(Instant::now() - Duration::from_millis(10));
    engine.on_timer_tick();
    let poll_msgs = drain_messages(&mut out_rx);
    let recheck_id = poll_msgs
        .iter()
        .find(|m| m["method"] == "winc/getSecret")
        .unwrap()["id"]
        .as_u64()
        .unwrap();
    engine.handle_message(json!({
        "jsonrpc": "2.0",
        "id": recheck_id,
        "result": { "value": "sk-good" }
    }));
    let msgs = drain_messages(&mut out_rx);
    assert!(engine.last_error.is_none());
    assert!(msgs
        .iter()
        .any(|m| m["method"] == "winc/setStatus" && m["params"]["text"] == "GhostTab"));
}

#[tokio::test]
async fn empty_done_completion_clears_stale_partial_ghost() {
    let (mut engine, mut out_rx, _worker_rx) = make_engine();
    init_and_open_doc(&mut engine, &mut out_rx);

    let pos = Position { line: 2, column: 5 };
    engine.in_flight_seq = 7;

    engine.handle_worker_event(WorkerEvent::Partial {
        seq: 7,
        document: 1,
        revision: 1,
        position: pos,
        suffix: "\n}\n".to_owned(),
        single_line: false,
        raw: "let x = 1;\n".to_owned(),
    });
    let partial_msgs = drain_messages(&mut out_rx);
    assert!(partial_msgs
        .iter()
        .any(|m| m["method"] == "winc/setGhostText" && m["params"]["text"] == "let x = 1;"));
    assert!(engine.active_ghost.is_some());

    // Final cleaned completion ends up empty (e.g. entirely overlapping suffix) -> must clear!
    engine.handle_worker_event(WorkerEvent::Done {
        seq: 7,
        document: 1,
        revision: 1,
        position: pos,
        language: "rust".to_owned(),
        prefix: "fn f() {\n    ".to_owned(),
        suffix: "let x = 1;\n}\n".to_owned(),
        single_line: true,
        cache_key: 77,
        result: Ok(FimResponse {
            text: "let x = 1;".to_owned(),
            usage: None,
            ttft_ms: Some(10),
            total_ms: 20,
        }),
    });
    assert!(engine.active_ghost.is_none());
    let done_msgs = drain_messages(&mut out_rx);
    assert!(done_msgs
        .iter()
        .any(|m| m["method"] == "winc/setGhostText" && m["params"]["text"] == ""));
}

#[tokio::test]
async fn expired_transient_error_cooldown_allows_status_click_to_pause() {
    use super::{ErrorBackoff, ErrorState};

    let (mut engine, mut out_rx, _worker_rx) = make_engine();
    init_and_open_doc(&mut engine, &mut out_rx);

    engine.last_error = Some(ErrorState {
        label: "Network Error",
        detail: "temporary blip".to_owned(),
        backoff: ErrorBackoff::CooldownUntil(Instant::now() - Duration::from_secs(1)),
    });

    engine.handle_message(json!({
        "jsonrpc": "2.0",
        "method": "winc/statusClicked",
        "params": { "id": STATUS_ID }
    }));
    let msgs = drain_messages(&mut out_rx);
    assert!(
        msgs.iter().all(|m| m["method"] != "winc/notify"),
        "expired transient error must not pop a stale retry notice"
    );
    assert!(!engine.is_auto_enabled());
    assert!(msgs
        .iter()
        .any(|m| m["method"] == "winc/setStatus" && m["params"]["text"] == "GhostTab: Off"));
}

#[tokio::test]
async fn ghosttabignore_reload_clears_completion_cache() {
    let ws = make_temp_dir("ignore_cache");
    let (mut engine, mut out_rx, _worker_rx) = make_engine();
    engine.handle_message(json!({
        "jsonrpc": "2.0",
        "method": "winc/initialize",
        "params": {
            "workspace": ws.to_string_lossy(),
            "capabilities": { "revision": 47 },
            "settings": { "provider": "ollama" }
        }
    }));
    let _ = drain_messages(&mut out_rx);

    engine.cache.insert(999, "cached_value()".to_owned());
    fs::write(ws.join(IGNORE_FILE_NAME), "*.secret.rs\n").unwrap();

    assert!(engine.sync_ignore_rules(true));
    assert!(engine.cache.get(999).is_none());

    let _ = fs::remove_dir_all(&ws);
}
