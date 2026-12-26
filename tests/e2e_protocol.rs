use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::time::timeout;

async fn write_frame<W: AsyncWriteExt + Unpin>(w: &mut W, msg: &Value) {
    let body = serde_json::to_vec(msg).unwrap();
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    w.write_all(header.as_bytes()).await.unwrap();
    w.write_all(&body).await.unwrap();
    w.flush().await.unwrap();
}

async fn read_frame<R: AsyncBufReadExt + AsyncReadExt + Unpin>(r: &mut R) -> Option<Value> {
    let mut len: Option<usize> = None;
    let mut line = String::new();
    loop {
        line.clear();
        let n = r.read_line(&mut line).await.unwrap();
        if n == 0 {
            return None;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if len.is_some() {
                break;
            }
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                len = Some(v.trim().parse().unwrap());
            }
        }
    }
    let mut buf = vec![0u8; len?];
    r.read_exact(&mut buf).await.unwrap();
    Some(serde_json::from_slice(&buf).unwrap())
}

async fn read_until<R, F>(r: &mut R, mut pred: F) -> Value
where
    R: AsyncBufReadExt + AsyncReadExt + Unpin,
    F: FnMut(&Value) -> bool,
{
    timeout(Duration::from_secs(5), async {
        loop {
            let msg = read_frame(r).await.expect("unexpected EOF from plugin");
            if pred(&msg) {
                return msg;
            }
        }
    })
    .await
    .expect("timed out waiting for expected plugin message")
}

#[tokio::test]
async fn e2e_ghost_tab_cross_file_fim_prefix_eating_and_partial_accept() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hit_count = Arc::new(AtomicUsize::new(0));
    let hit_count_srv = hit_count.clone();

    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            hit_count_srv.fetch_add(1, Ordering::SeqCst);

            let mut buf = vec![0u8; 16384];
            let n = socket.read(&mut buf).await.unwrap_or(0);
            let req_text = String::from_utf8_lossy(&buf[..n]);
            assert!(
                req_text.starts_with("POST /completions HTTP/1.1"),
                "unexpected request line: {req_text}"
            );
            assert!(
                req_text
                    .to_ascii_lowercase()
                    .contains("authorization: bearer sk-test-key"),
                "missing bearer auth header: {req_text}"
            );
            let body_str = req_text.split("\r\n\r\n").nth(1).unwrap_or("");
            let body_json: Value = serde_json::from_str(body_str).unwrap();
            assert_eq!(body_json["model"], "deepseek-flash");
            assert_eq!(body_json["stream"], true);
            let prompt = body_json["prompt"].as_str().unwrap();
            assert!(prompt.contains("def fib(a):"));
            // Verify cross-file context from neighbor tab was injected!
            assert!(
                prompt.contains("MAX_FIB_LIMIT"),
                "expected cross-file symbol from neighbor tab in prompt: {prompt}"
            );
            assert!(body_json["suffix"].as_str().unwrap().contains("return fib"));

            let sse = concat!(
                "HTTP/1.1 200 OK\r\n",
                "Content-Type: text/event-stream\r\n",
                "Connection: close\r\n\r\n",
                "data: {\"choices\":[{\"text\":\"    if a <= 1:\\n\"}]}\n\n",
                "data: {\"choices\":[{\"text\":\"        return a\"}],\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":10,\"prompt_cache_hit_tokens\":64,\"prompt_cache_miss_tokens\":56}}\n\n",
                "data: [DONE]\n\n"
            );
            let _ = socket.write_all(sse.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    });

    let bin = env!("CARGO_BIN_EXE_ghost-tab");
    let mut child = Command::new(bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn ghost-tab binary");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    write_frame(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "winc/initialize",
            "params": {
                "protocol": 1,
                "version": "0.3.1030",
                "workspace": "/repo",
                "capabilities": {
                    "revision": 47,
                    "limits": { "ghostBytes": 16384, "ghostLines": 64 },
                    "notifications": ["winc/setGhostText", "winc/watchSelection", "winc/setStatus"]
                },
                "settings": {
                    "enabled": true,
                    "provider": "custom",
                    "baseUrl": format!("http://{addr}"),
                    "model": "deepseek-flash",
                    "crossFileContext": true,
                    "crossFileChars": 2048,
                    "debounceMs": 50,
                    "maxTokens": 64,
                    "multiline": true
                }
            }
        }),
    )
    .await;

    let secret_req = read_until(&mut stdout, |m| {
        m.get("method").and_then(Value::as_str) == Some("winc/getSecret")
    })
    .await;
    write_frame(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": secret_req["id"],
            "result": { "value": "sk-test-key" }
        }),
    )
    .await;

    // Open a neighbor tab containing a shared symbol definition.
    write_frame(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "winc/documentOpened",
            "params": {
                "document": 2,
                "revision": 0,
                "name": "limits.py",
                "path": "/repo/limits.py",
                "language": "python",
                "readOnly": false,
                "modified": false,
                "text": "MAX_FIB_LIMIT = 1000\ndef fib_guard(value):\n    return value <= MAX_FIB_LIMIT\n"
            }
        }),
    )
    .await;

    // Open target tab referencing `fib_guard` and `MAX_FIB_LIMIT`.
    write_frame(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "winc/documentOpened",
            "params": {
                "document": 1,
                "revision": 0,
                "name": "fib.py",
                "path": "/repo/fib.py",
                "language": "python",
                "readOnly": false,
                "modified": false,
                "text": "from limits import fib_guard, MAX_FIB_LIMIT\n\ndef fib(a):\n    return fib(a-1) + fib(a-2)\n"
            }
        }),
    )
    .await;

    write_frame(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "winc/documentChanged",
            "params": {
                "document": 1,
                "revision": 1,
                "baseRevision": 0,
                "modified": true,
                "changes": [{
                    "start": { "line": 3, "column": 12 },
                    "end": { "line": 3, "column": 12 },
                    "text": "\n"
                }]
            }
        }),
    )
    .await;

    let full_ghost = read_until(&mut stdout, |m| {
        m.get("method").and_then(Value::as_str) == Some("winc/setGhostText")
            && m["params"]["text"]
                .as_str()
                .is_some_and(|t| t.contains("return a"))
    })
    .await;
    assert_eq!(full_ghost["params"]["document"], 1);
    assert_eq!(full_ghost["params"]["revision"], 1);
    assert_eq!(
        full_ghost["params"]["position"],
        json!({ "line": 4, "column": 1 })
    );
    assert_eq!(
        full_ghost["params"]["text"],
        "    if a <= 1:\n        return a"
    );
    assert_eq!(hit_count.load(Ordering::SeqCst), 1);

    // Prefix-eating: typing `    if` keeps remainder without re-requesting API.
    write_frame(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "winc/documentChanged",
            "params": {
                "document": 1,
                "revision": 2,
                "baseRevision": 1,
                "modified": true,
                "changes": [{
                    "start": { "line": 4, "column": 1 },
                    "end": { "line": 4, "column": 1 },
                    "text": "    if"
                }]
            }
        }),
    )
    .await;

    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(hit_count.load(Ordering::SeqCst), 1);

    // Partial accept (`accept-word`).
    write_frame(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "winc/action",
            "params": { "action": "accept-word", "context": {} }
        }),
    )
    .await;

    let edit_req = read_until(&mut stdout, |m| {
        m.get("method").and_then(Value::as_str) == Some("winc/applyEdit")
    })
    .await;
    assert_eq!(edit_req["params"]["edits"][0]["text"], " a");

    write_frame(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": edit_req["id"],
            "result": { "revision": 3 }
        }),
    )
    .await;

    let remainder_ghost = read_until(&mut stdout, |m| {
        m.get("method").and_then(Value::as_str) == Some("winc/setGhostText")
            && m["params"]["revision"] == 3
    })
    .await;
    assert_eq!(
        remainder_ghost["params"]["position"],
        json!({ "line": 4, "column": 9 })
    );
    assert_eq!(
        remainder_ghost["params"]["text"],
        " <= 1:\n        return a"
    );

    // Editor also sends the matching `winc/documentChanged` for `applyEdit`;
    // it must be reconciled cleanly without firing a second API request.
    write_frame(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "winc/documentChanged",
            "params": {
                "document": 1,
                "revision": 3,
                "baseRevision": 2,
                "modified": true,
                "changes": [{
                    "start": { "line": 4, "column": 7 },
                    "end": { "line": 4, "column": 7 },
                    "text": " a"
                }]
            }
        }),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(hit_count.load(Ordering::SeqCst), 1);

    write_frame(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "winc/exit", "params": {} }),
    )
    .await;
    let status = timeout(Duration::from_secs(3), child.wait())
        .await
        .expect("plugin did not exit")
        .unwrap();
    assert!(status.success());

    server.abort();
}

#[tokio::test]
async fn e2e_ollama_ndjson_streaming_and_status_toggle() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let mut buf = vec![0u8; 8192];
            let n = socket.read(&mut buf).await.unwrap_or(0);
            let req_text = String::from_utf8_lossy(&buf[..n]);
            assert!(
                req_text.starts_with("POST /api/generate HTTP/1.1"),
                "expected Ollama /api/generate request, got: {req_text}"
            );
            let ndjson = concat!(
                "HTTP/1.1 200 OK\r\n",
                "Content-Type: application/x-ndjson\r\n",
                "Connection: close\r\n\r\n",
                "{\"response\":\"println!(\\\"hi\\\");\",\"done\":true,\"prompt_eval_count\":50,\"eval_count\":6}\n"
            );
            let _ = socket.write_all(ndjson.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    });

    let bin = env!("CARGO_BIN_EXE_ghost-tab");
    let mut child = Command::new(bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn ghost-tab binary");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    write_frame(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "winc/initialize",
            "params": {
                "protocol": 1,
                "version": "0.3.1030",
                "capabilities": { "revision": 47 },
                "settings": {
                    "enabled": true,
                    "provider": "ollama",
                    "baseUrl": format!("http://{addr}"),
                    "model": "qwen2.5-coder:7b",
                    "crossFileContext": false,
                    "debounceMs": 50
                }
            }
        }),
    )
    .await;

    let secret_req = read_until(&mut stdout, |m| {
        m.get("method").and_then(Value::as_str) == Some("winc/getSecret")
    })
    .await;
    write_frame(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": secret_req["id"], "result": { "value": "" } }),
    )
    .await;

    write_frame(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "winc/documentOpened",
            "params": {
                "document": 1,
                "revision": 0,
                "name": "main.rs",
                "language": "rust",
                "readOnly": false,
                "text": "fn main() {\n}\n"
            }
        }),
    )
    .await;

    write_frame(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "winc/documentChanged",
            "params": {
                "document": 1,
                "revision": 1,
                "baseRevision": 0,
                "changes": [{
                    "start": { "line": 1, "column": 12 },
                    "end": { "line": 1, "column": 12 },
                    "text": "\n    "
                }]
            }
        }),
    )
    .await;

    let ghost = read_until(&mut stdout, |m| {
        m.get("method").and_then(Value::as_str) == Some("winc/setGhostText")
            && m["params"]["text"] == "println!(\"hi\");"
    })
    .await;
    assert_eq!(
        ghost["params"]["position"],
        json!({ "line": 2, "column": 5 })
    );

    // Status bar click pauses and clears ghost text.
    write_frame(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "winc/statusClicked",
            "params": { "id": "ghost-tab" }
        }),
    )
    .await;
    let cleared = read_until(&mut stdout, |m| {
        m.get("method").and_then(Value::as_str) == Some("winc/setGhostText")
            && m["params"]["text"] == ""
    })
    .await;
    assert_eq!(cleared["params"]["document"], 1);

    write_frame(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "winc/exit", "params": {} }),
    )
    .await;
    let status = timeout(Duration::from_secs(3), child.wait())
        .await
        .expect("plugin did not exit")
        .unwrap();
    assert!(status.success());

    server.abort();
}
