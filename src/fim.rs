use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde::Serialize;
use serde_json::Value;

use crate::config::FimProvider;

#[derive(Debug, Clone)]
pub struct FimRequest {
    pub provider: FimProvider,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub prompt: String,
    pub suffix: String,
    pub max_tokens: u32,
    pub single_line: bool,
    pub max_bytes: usize,
    pub max_lines: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TokenUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cache_hit_tokens: u64,
    pub cache_miss_tokens: u64,
}

impl TokenUsage {
    /// Estimates cost in USD according to provider pricing:
    /// - DeepSeek Flash (peak): $0.30/1M miss, $0.006/1M hit, $1.20/1M output
    /// - Mistral Codestral: $0.30/1M miss, $0.03/1M hit, $0.90/1M output
    /// - Ollama (local): $0.00
    /// - Custom: `None` (unknown third-party / self-hosted pricing)
    pub fn estimated_usd(&self, provider: FimProvider) -> Option<f64> {
        let (miss_rate, hit_rate, out_rate) = match provider {
            FimProvider::DeepSeek => (0.30, 0.006, 1.20),
            FimProvider::Codestral => (0.30, 0.03, 0.90),
            FimProvider::Ollama => return Some(0.0),
            FimProvider::Custom => return None,
        };
        let hit = self.cache_hit_tokens as f64 * (hit_rate / 1_000_000.0);
        let miss_tokens = if self.cache_miss_tokens > 0 || self.cache_hit_tokens > 0 {
            self.cache_miss_tokens
        } else {
            self.prompt_tokens
        };
        let miss = miss_tokens as f64 * (miss_rate / 1_000_000.0);
        let out = self.completion_tokens as f64 * (out_rate / 1_000_000.0);
        Some(hit + miss + out)
    }

    pub fn estimated_usd_deepseek_flash(&self) -> f64 {
        self.estimated_usd(FimProvider::DeepSeek).unwrap_or(0.0)
    }
}

#[derive(Debug, Clone, Default)]
pub struct SessionStats {
    pub requests: u64,
    pub cache_served_local: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cache_hit_tokens: u64,
    pub cache_miss_tokens: u64,
}

impl SessionStats {
    pub fn record(&mut self, usage: &TokenUsage) {
        self.requests += 1;
        self.prompt_tokens += usage.prompt_tokens;
        self.completion_tokens += usage.completion_tokens;
        self.cache_hit_tokens += usage.cache_hit_tokens;
        self.cache_miss_tokens += usage.cache_miss_tokens;
    }

    pub fn cache_hit_ratio(&self) -> Option<f64> {
        let denom = self.cache_hit_tokens + self.cache_miss_tokens;
        if denom == 0 {
            return None;
        }
        Some(self.cache_hit_tokens as f64 / denom as f64)
    }

    pub fn estimated_usd(&self, provider: FimProvider) -> Option<f64> {
        TokenUsage {
            prompt_tokens: self.prompt_tokens,
            completion_tokens: self.completion_tokens,
            cache_hit_tokens: self.cache_hit_tokens,
            cache_miss_tokens: self.cache_miss_tokens,
        }
        .estimated_usd(provider)
    }
}

#[derive(Debug, Clone)]
pub struct FimResponse {
    pub text: String,
    pub usage: Option<TokenUsage>,
    pub ttft_ms: Option<u64>,
    pub total_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FimError {
    Unauthorized(String),
    RateLimited(String),
    HttpStatus(u16, String),
    Network(String),
}

impl FimError {
    pub fn short_label(&self) -> &'static str {
        match self {
            Self::Unauthorized(_) => "Auth Error",
            Self::RateLimited(_) => "Rate Limit",
            Self::HttpStatus(402, _) => "No Balance",
            Self::HttpStatus(_, _) => "API Error",
            Self::Network(_) => "Network Error",
        }
    }

    pub fn detail(&self) -> String {
        match self {
            Self::Unauthorized(m) | Self::RateLimited(m) | Self::Network(m) => m.clone(),
            Self::HttpStatus(code, m) => format!("HTTP {code}: {m}"),
        }
    }
}

#[derive(Serialize)]
struct OpenAiFimBody<'a> {
    model: &'a str,
    prompt: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    suffix: &'a str,
    max_tokens: u32,
    temperature: f32,
    stream: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    stop: Vec<&'a str>,
}

#[derive(Serialize)]
struct OllamaGenerateBody<'a> {
    model: &'a str,
    prompt: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    suffix: &'a str,
    stream: bool,
    options: OllamaOptions<'a>,
}

#[derive(Serialize)]
struct OllamaOptions<'a> {
    temperature: f32,
    num_predict: u32,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    stop: Vec<&'a str>,
}

/// Resolves the exact FIM endpoint URL for each provider.
pub fn resolve_fim_endpoint(provider: FimProvider, base_url: &str) -> String {
    let trimmed = base_url.trim_end_matches('/');
    match provider {
        FimProvider::DeepSeek => {
            if trimmed.ends_with("/completions") {
                trimmed.to_owned()
            } else {
                format!("{trimmed}/completions")
            }
        }
        FimProvider::Codestral => {
            if trimmed.ends_with("/fim/completions") || trimmed.ends_with("/completions") {
                trimmed.to_owned()
            } else {
                format!("{trimmed}/fim/completions")
            }
        }
        FimProvider::Ollama => {
            if trimmed.ends_with("/api/generate") || trimmed.ends_with("/completions") {
                trimmed.to_owned()
            } else {
                format!("{trimmed}/api/generate")
            }
        }
        FimProvider::Custom => {
            if trimmed.ends_with("/completions") || trimmed.ends_with("/api/generate") {
                trimmed.to_owned()
            } else {
                format!("{trimmed}/completions")
            }
        }
    }
}

#[derive(Clone)]
pub struct FimClient {
    http: reqwest::Client,
}

impl FimClient {
    pub fn new() -> Result<Self, reqwest::Error> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(25))
            .user_agent(concat!("ghost-tab/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self { http })
    }

    /// Streams FIM completion chunks from DeepSeek Beta, Mistral Codestral, Ollama native FIM,
    /// or any OpenAI-compatible FIM endpoint.
    pub async fn complete_streaming<F>(
        &self,
        req: &FimRequest,
        mut on_partial: F,
    ) -> Result<FimResponse, FimError>
    where
        F: FnMut(&str),
    {
        let started = Instant::now();
        let endpoint = resolve_fim_endpoint(req.provider, &req.base_url);
        let stop = if req.single_line {
            vec!["\n"]
        } else {
            vec!["\n\n\n"]
        };

        let effective_max_tokens = if req.single_line {
            req.max_tokens.min(48)
        } else {
            req.max_tokens
        };

        let is_ollama_native = endpoint.ends_with("/api/generate");

        let mut builder = self.http.post(&endpoint);
        if is_ollama_native {
            let body = OllamaGenerateBody {
                model: &req.model,
                prompt: &req.prompt,
                suffix: &req.suffix,
                stream: true,
                options: OllamaOptions {
                    temperature: 0.0,
                    num_predict: effective_max_tokens,
                    stop,
                },
            };
            builder = builder.json(&body);
        } else {
            let body = OpenAiFimBody {
                model: &req.model,
                prompt: &req.prompt,
                suffix: &req.suffix,
                max_tokens: effective_max_tokens,
                temperature: 0.0,
                stream: true,
                stop,
            };
            builder = builder.header("Accept", "text/event-stream").json(&body);
        }

        if !req.api_key.is_empty() {
            builder = builder.bearer_auth(&req.api_key);
        }

        let response = builder
            .send()
            .await
            .map_err(|e| FimError::Network(e.to_string()))?;

        let status = response.status();
        if !status.is_success() {
            let code = status.as_u16();
            let err_text = response.text().await.unwrap_or_default();
            let message = extract_error_message(&err_text);
            return Err(match code {
                401 | 403 => FimError::Unauthorized(message),
                429 => FimError::RateLimited(message),
                _ => FimError::HttpStatus(code, message),
            });
        }

        if is_ollama_native {
            return self
                .consume_ollama_ndjson(response, req, started, on_partial)
                .await;
        }

        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();

        if content_type.contains("application/json") {
            let text = response
                .text()
                .await
                .map_err(|e| FimError::Network(e.to_string()))?;
            let (parsed, usage) = extract_choice_and_usage(&text);
            let total_ms = started.elapsed().as_millis() as u64;
            return Ok(FimResponse {
                text: parsed.unwrap_or_default(),
                usage,
                ttft_ms: Some(total_ms),
                total_ms,
            });
        }

        let mut stream = response.bytes_stream();
        let mut line_buf = Vec::<u8>::new();
        let mut acc =
            StreamAccumulator::new(started, req.single_line, req.max_bytes, req.max_lines);

        loop {
            let next_chunk = match acc.remaining_drain_timeout() {
                Some(wait) => match tokio::time::timeout(wait, stream.next()).await {
                    Ok(item) => item,
                    Err(_) => return Ok(acc.finish()),
                },
                None => stream.next().await,
            };
            let Some(chunk_res) = next_chunk else {
                break;
            };
            let chunk = chunk_res.map_err(|e| FimError::Network(e.to_string()))?;
            if acc.stopped && acc.record_drain_bytes(chunk.len()) {
                return Ok(acc.finish());
            }
            for &byte in chunk.as_ref() {
                if byte == b'\n' {
                    let line = String::from_utf8_lossy(&line_buf);
                    let trimmed = line.trim();
                    let action = parse_sse_line(trimmed);
                    line_buf.clear();

                    match action {
                        SseAction::Done => return Ok(acc.finish()),
                        SseAction::Chunk { delta, chunk_usage } => {
                            acc.push(delta.as_deref(), chunk_usage, &mut on_partial);
                            if acc.should_abort_now() {
                                return Ok(acc.finish());
                            }
                        }
                        SseAction::Ignore => {}
                    }
                } else {
                    line_buf.push(byte);
                }
            }
        }

        if !line_buf.is_empty() {
            let line = String::from_utf8_lossy(&line_buf);
            if let SseAction::Chunk { delta, chunk_usage } = parse_sse_line(line.trim()) {
                acc.push(delta.as_deref(), chunk_usage, &mut on_partial);
            }
        }

        Ok(acc.finish())
    }

    async fn consume_ollama_ndjson<F>(
        &self,
        response: reqwest::Response,
        req: &FimRequest,
        started: Instant,
        mut on_partial: F,
    ) -> Result<FimResponse, FimError>
    where
        F: FnMut(&str),
    {
        let mut stream = response.bytes_stream();
        let mut line_buf = Vec::<u8>::new();
        let mut acc =
            StreamAccumulator::new(started, req.single_line, req.max_bytes, req.max_lines);

        loop {
            let next_chunk = match acc.remaining_drain_timeout() {
                Some(wait) => match tokio::time::timeout(wait, stream.next()).await {
                    Ok(item) => item,
                    Err(_) => return Ok(acc.finish()),
                },
                None => stream.next().await,
            };
            let Some(chunk_res) = next_chunk else {
                break;
            };
            let chunk = chunk_res.map_err(|e| FimError::Network(e.to_string()))?;
            if acc.stopped && acc.record_drain_bytes(chunk.len()) {
                return Ok(acc.finish());
            }
            for &byte in chunk.as_ref() {
                if byte == b'\n' {
                    let line = String::from_utf8_lossy(&line_buf);
                    let trimmed = line.trim();
                    let parsed = parse_ollama_line(trimmed);
                    line_buf.clear();

                    if let Some((delta, done, chunk_usage)) = parsed {
                        acc.push(Some(&delta), chunk_usage, &mut on_partial);
                        if done || acc.should_abort_now() {
                            return Ok(acc.finish());
                        }
                    }
                } else {
                    line_buf.push(byte);
                }
            }
        }

        if !line_buf.is_empty() {
            let line = String::from_utf8_lossy(&line_buf);
            if let Some((delta, _, chunk_usage)) = parse_ollama_line(line.trim()) {
                acc.push(Some(&delta), chunk_usage, &mut on_partial);
            }
        }

        Ok(acc.finish())
    }
}

/// Bounded grace limits when draining a stream after hitting a logical stop condition
/// (e.g. `\n` in single-line mode) so trailing `usage` + `[DONE]` chunks arrive cleanly
/// and HTTP keep-alive connections are reused without stalling on runaway servers.
const MAX_DRAIN_BYTES: usize = 4096;
const MAX_DRAIN_DURATION: Duration = Duration::from_millis(150);

struct StreamAccumulator {
    started: Instant,
    single_line: bool,
    max_bytes: usize,
    max_lines: usize,
    accumulated: String,
    usage: Option<TokenUsage>,
    ttft_ms: Option<u64>,
    emitted_partial: bool,
    stopped: bool,
    stopped_at: Option<Instant>,
    drain_bytes: usize,
}

impl StreamAccumulator {
    fn new(started: Instant, single_line: bool, max_bytes: usize, max_lines: usize) -> Self {
        Self {
            started,
            single_line,
            max_bytes,
            max_lines,
            accumulated: String::new(),
            usage: None,
            ttft_ms: None,
            emitted_partial: false,
            stopped: false,
            stopped_at: None,
            drain_bytes: 0,
        }
    }

    fn push<F: FnMut(&str)>(
        &mut self,
        delta: Option<&str>,
        chunk_usage: Option<TokenUsage>,
        on_partial: &mut F,
    ) {
        if let Some(u) = chunk_usage {
            self.usage = Some(u);
        }
        let Some(delta) = delta else {
            return;
        };
        if delta.is_empty() {
            return;
        }
        if self.ttft_ms.is_none() {
            self.ttft_ms = Some(self.started.elapsed().as_millis() as u64);
        }
        if self.stopped {
            self.drain_bytes += delta.len();
            return;
        }

        self.accumulated.push_str(delta);

        let hit_single_line_end = self.single_line && self.accumulated.contains('\n');
        let hit_limit = self.accumulated.len() >= self.max_bytes
            || self.accumulated.split('\n').count() > self.max_lines;

        if hit_single_line_end || hit_limit {
            if hit_single_line_end {
                if let Some(nl) = self.accumulated.find('\n') {
                    self.accumulated.truncate(nl);
                }
            }
            self.stopped = true;
            self.stopped_at = Some(Instant::now());
            if !self.emitted_partial && !self.accumulated.is_empty() {
                self.emitted_partial = true;
                on_partial(&self.accumulated);
            }
            return;
        }

        if !self.emitted_partial && self.accumulated.contains('\n') {
            self.emitted_partial = true;
            on_partial(&self.accumulated);
        }
    }

    fn record_drain_bytes(&mut self, bytes: usize) -> bool {
        self.drain_bytes += bytes;
        self.drain_bytes >= MAX_DRAIN_BYTES
    }

    fn remaining_drain_timeout(&self) -> Option<Duration> {
        let stopped_at = self.stopped_at?;
        let elapsed = stopped_at.elapsed();
        Some(MAX_DRAIN_DURATION.saturating_sub(elapsed))
    }

    fn should_abort_now(&self) -> bool {
        if !self.stopped {
            return false;
        }
        self.drain_bytes >= MAX_DRAIN_BYTES
            || self
                .stopped_at
                .is_some_and(|t| t.elapsed() >= MAX_DRAIN_DURATION)
    }

    fn finish(self) -> FimResponse {
        FimResponse {
            text: self.accumulated,
            usage: self.usage,
            ttft_ms: self.ttft_ms,
            total_ms: self.started.elapsed().as_millis() as u64,
        }
    }
}

pub fn parse_ollama_line(line: &str) -> Option<(String, bool, Option<TokenUsage>)> {
    if line.is_empty() {
        return None;
    }
    let val: Value = serde_json::from_str(line).ok()?;
    let delta = val
        .get("response")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let done = val.get("done").and_then(Value::as_bool).unwrap_or(false);
    let usage = if done {
        let prompt_tokens = val
            .get("prompt_eval_count")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let completion_tokens = val.get("eval_count").and_then(Value::as_u64).unwrap_or(0);
        if prompt_tokens > 0 || completion_tokens > 0 {
            Some(TokenUsage {
                prompt_tokens,
                completion_tokens,
                cache_hit_tokens: 0,
                cache_miss_tokens: prompt_tokens,
            })
        } else {
            None
        }
    } else {
        None
    };
    Some((delta, done, usage))
}

#[derive(Debug, PartialEq, Eq)]
pub enum SseAction {
    Chunk {
        delta: Option<String>,
        chunk_usage: Option<TokenUsage>,
    },
    Done,
    Ignore,
}

pub fn parse_sse_line(line: &str) -> SseAction {
    let Some(data) = line.strip_prefix("data:") else {
        return SseAction::Ignore;
    };
    let data = data.trim();
    if data.is_empty() {
        return SseAction::Ignore;
    }
    if data == "[DONE]" {
        return SseAction::Done;
    }
    let (delta, chunk_usage) = extract_choice_and_usage(data);
    if delta.is_none() && chunk_usage.is_none() {
        SseAction::Ignore
    } else {
        SseAction::Chunk { delta, chunk_usage }
    }
}

pub fn extract_choice_and_usage(json_str: &str) -> (Option<String>, Option<TokenUsage>) {
    let Ok(val) = serde_json::from_str::<Value>(json_str) else {
        return (None, None);
    };
    let text = val
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|choice| {
            choice
                .get("text")
                .and_then(Value::as_str)
                .or_else(|| {
                    choice
                        .get("delta")
                        .and_then(|d| d.get("content"))
                        .and_then(Value::as_str)
                })
                .or_else(|| {
                    choice
                        .get("message")
                        .and_then(|m| m.get("content"))
                        .and_then(Value::as_str)
                })
                .map(ToOwned::to_owned)
        });

    let usage = val.get("usage").and_then(|u| {
        let prompt_tokens = u.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0);
        let completion_tokens = u
            .get("completion_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cache_hit_tokens = u
            .get("prompt_cache_hit_tokens")
            .and_then(Value::as_u64)
            .or_else(|| {
                u.get("prompt_tokens_details")
                    .and_then(|d| d.get("cached_tokens"))
                    .and_then(Value::as_u64)
            })
            .unwrap_or(0);
        let cache_miss_tokens = u
            .get("prompt_cache_miss_tokens")
            .and_then(Value::as_u64)
            .unwrap_or_else(|| prompt_tokens.saturating_sub(cache_hit_tokens));
        if prompt_tokens == 0 && completion_tokens == 0 {
            None
        } else {
            Some(TokenUsage {
                prompt_tokens,
                completion_tokens,
                cache_hit_tokens,
                cache_miss_tokens,
            })
        }
    });

    (text, usage)
}

fn extract_error_message(body: &str) -> String {
    if let Ok(val) = serde_json::from_str::<Value>(body) {
        if let Some(msg) = val
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
        {
            return msg.to_owned();
        }
        if let Some(msg) = val.get("message").and_then(Value::as_str) {
            return msg.to_owned();
        }
        if let Some(msg) = val.get("error").and_then(Value::as_str) {
            return msg.to_owned();
        }
    }
    let trimmed = body.trim();
    if trimmed.is_empty() {
        "request failed".to_owned()
    } else {
        trimmed.chars().take(200).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_provider_endpoints_cleanly() {
        assert_eq!(
            resolve_fim_endpoint(FimProvider::DeepSeek, "https://api.deepseek.com/beta"),
            "https://api.deepseek.com/beta/completions"
        );
        assert_eq!(
            resolve_fim_endpoint(FimProvider::Codestral, "https://api.mistral.ai/v1"),
            "https://api.mistral.ai/v1/fim/completions"
        );
        assert_eq!(
            resolve_fim_endpoint(FimProvider::Ollama, "http://localhost:11434"),
            "http://localhost:11434/api/generate"
        );
        assert_eq!(
            resolve_fim_endpoint(
                FimProvider::Custom,
                "https://codestral.mistral.ai/v1/fim/completions"
            ),
            "https://codestral.mistral.ai/v1/fim/completions"
        );
    }

    #[test]
    fn parses_deepseek_codestral_and_ollama_chunks() {
        assert_eq!(parse_sse_line(""), SseAction::Ignore);
        assert_eq!(parse_sse_line("data: [DONE]"), SseAction::Done);
        // DeepSeek format (`choices[0].text`)
        assert_eq!(
            parse_sse_line(
                r#"data: {"id":"1","choices":[{"text":"    if a <= 1:\n"}],"usage":{"prompt_tokens":1000,"completion_tokens":12,"prompt_cache_hit_tokens":900,"prompt_cache_miss_tokens":100}}"#
            ),
            SseAction::Chunk {
                delta: Some("    if a <= 1:\n".to_owned()),
                chunk_usage: Some(TokenUsage {
                    prompt_tokens: 1000,
                    completion_tokens: 12,
                    cache_hit_tokens: 900,
                    cache_miss_tokens: 100,
                }),
            }
        );
        // Mistral Codestral SSE format (`choices[0].delta.content`)
        assert_eq!(
            parse_sse_line(
                r#"data: {"id":"2","choices":[{"index":0,"delta":{"content":"return a + b"}}]}"#
            ),
            SseAction::Chunk {
                delta: Some("return a + b".to_owned()),
                chunk_usage: None,
            }
        );
        // Mistral Codestral non-stream format (`choices[0].message.content`)
        let (msg_text, _) = extract_choice_and_usage(
            r#"{"choices":[{"message":{"role":"assistant","content":"return 42"}}]}"#,
        );
        assert_eq!(msg_text.as_deref(), Some("return 42"));
        // Ollama NDJSON format
        let (o_text, o_done, o_usage) = parse_ollama_line(
            r#"{"response":"foo()","done":true,"prompt_eval_count":200,"eval_count":8}"#,
        )
        .unwrap();
        assert_eq!(o_text, "foo()");
        assert!(o_done);
        assert_eq!(o_usage.unwrap().prompt_tokens, 200);
    }

    #[test]
    fn computes_provider_costs() {
        let u = TokenUsage {
            prompt_tokens: 1000,
            completion_tokens: 20,
            cache_hit_tokens: 900,
            cache_miss_tokens: 100,
        };
        assert!((u.estimated_usd(FimProvider::DeepSeek).unwrap() - 0.0000594).abs() < 1e-9);
        assert!((u.estimated_usd(FimProvider::Codestral).unwrap() - 0.000075).abs() < 1e-9);
        assert_eq!(u.estimated_usd(FimProvider::Ollama), Some(0.0));
        assert_eq!(u.estimated_usd(FimProvider::Custom), None);

        let mut stats = SessionStats::default();
        stats.record(&u);
        assert_eq!(stats.estimated_usd(FimProvider::Custom), None);
        assert!(stats.estimated_usd(FimProvider::DeepSeek).is_some());
    }

    #[test]
    fn stream_accumulator_freezes_single_line_and_retains_trailing_usage() {
        let mut acc = StreamAccumulator::new(Instant::now(), true, 4096, 64);
        let mut partials = Vec::new();

        acc.push(Some("return a + b\nextra_line"), None, &mut |s| {
            partials.push(s.to_owned());
        });
        assert!(acc.stopped);
        assert!(!acc.should_abort_now());
        assert_eq!(partials, vec!["return a + b"]);

        // Trailing usage chunk arriving before [DONE] must still be captured without mutating text.
        acc.push(
            Some("ignored_tail"),
            Some(TokenUsage {
                prompt_tokens: 500,
                completion_tokens: 8,
                cache_hit_tokens: 400,
                cache_miss_tokens: 100,
            }),
            &mut |s| partials.push(s.to_owned()),
        );
        let resp = acc.finish();
        assert_eq!(resp.text, "return a + b");
        assert_eq!(resp.usage.unwrap().cache_hit_tokens, 400);
        assert_eq!(partials, vec!["return a + b"]);
    }

    #[test]
    fn stream_accumulator_aborts_runaway_drain_after_byte_budget() {
        let mut acc = StreamAccumulator::new(Instant::now(), true, 4096, 64);
        let mut noop = |_: &str| {};
        acc.push(Some("line1\n"), None, &mut noop);
        assert!(acc.stopped);
        assert!(!acc.should_abort_now());
        assert!(acc.record_drain_bytes(MAX_DRAIN_BYTES));
        assert!(acc.should_abort_now());
    }

    #[test]
    fn extracts_api_error_message() {
        let body = r#"{"error":{"message":"Authentication Fails, Your api key is invalid"}}"#;
        assert_eq!(
            extract_error_message(body),
            "Authentication Fails, Your api key is invalid"
        );
    }

    async fn spawn_mock_http_server(
        raw_response: &'static str,
    ) -> (String, tokio::task::JoinHandle<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = socket.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let _ = socket.write_all(raw_response.as_bytes()).await;
            let _ = socket.shutdown().await;
            req
        });
        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn streams_codestral_sse_and_preserves_trailing_usage_on_single_line() {
        let sse = concat!(
            "HTTP/1.1 200 OK\r\n",
            "Content-Type: text/event-stream\r\n",
            "Connection: close\r\n\r\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"foo(bar)\\nignored\"}}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":200,\"completion_tokens\":5,\"prompt_cache_hit_tokens\":160,\"prompt_cache_miss_tokens\":40}}\n\n",
            "data: [DONE]\n\n"
        );
        let (base_url, srv) = spawn_mock_http_server(sse).await;
        let client = FimClient::new().unwrap();
        let req = FimRequest {
            provider: FimProvider::Codestral,
            base_url,
            api_key: "mistral-key".to_owned(),
            model: "codestral-latest".to_owned(),
            prompt: "let x = ".to_owned(),
            suffix: ";\n".to_owned(),
            max_tokens: 32,
            single_line: true,
            max_bytes: 4096,
            max_lines: 64,
        };

        let mut partials = Vec::new();
        let resp = client
            .complete_streaming(&req, |p| partials.push(p.to_owned()))
            .await
            .unwrap();
        let raw_req = srv.await.unwrap();

        assert!(raw_req.starts_with("POST /fim/completions HTTP/1.1"));
        assert_eq!(resp.text, "foo(bar)");
        assert_eq!(partials, vec!["foo(bar)"]);
        let usage = resp.usage.expect("trailing usage must be preserved");
        assert_eq!(usage.cache_hit_tokens, 160);
        assert_eq!(usage.cache_miss_tokens, 40);
    }

    #[tokio::test]
    async fn streams_ollama_ndjson_and_extracts_eval_counts() {
        let ndjson = concat!(
            "HTTP/1.1 200 OK\r\n",
            "Content-Type: application/x-ndjson\r\n",
            "Connection: close\r\n\r\n",
            "{\"response\":\"return \",\"done\":false}\n",
            "{\"response\":\"a + b\",\"done\":true,\"prompt_eval_count\":120,\"eval_count\":6}\n"
        );
        let (base_url, srv) = spawn_mock_http_server(ndjson).await;
        let client = FimClient::new().unwrap();
        let req = FimRequest {
            provider: FimProvider::Ollama,
            base_url,
            api_key: String::new(),
            model: "qwen2.5-coder:7b".to_owned(),
            prompt: "fn add(a: i32, b: i32) -> i32 {\n    ".to_owned(),
            suffix: "\n}\n".to_owned(),
            max_tokens: 32,
            single_line: false,
            max_bytes: 4096,
            max_lines: 64,
        };

        let resp = client.complete_streaming(&req, |_| {}).await.unwrap();
        let raw_req = srv.await.unwrap();

        assert!(raw_req.starts_with("POST /api/generate HTTP/1.1"));
        assert_eq!(resp.text, "return a + b");
        let usage = resp.usage.expect("ollama usage");
        assert_eq!(usage.prompt_tokens, 120);
        assert_eq!(usage.completion_tokens, 6);
    }

    #[tokio::test]
    async fn maps_http_error_statuses_to_typed_fim_errors() {
        let client = FimClient::new().unwrap();
        let cases = [
            (
                "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"error\":{\"message\":\"bad key\"}}",
                FimError::Unauthorized("bad key".to_owned()),
            ),
            (
                "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"message\":\"slow down\"}",
                FimError::RateLimited("slow down".to_owned()),
            ),
            (
                "HTTP/1.1 402 Payment Required\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"error\":\"insufficient balance\"}",
                FimError::HttpStatus(402, "insufficient balance".to_owned()),
            ),
        ];

        for (raw_resp, expected) in cases {
            let (base_url, _srv) = spawn_mock_http_server(raw_resp).await;
            let req = FimRequest {
                provider: FimProvider::DeepSeek,
                base_url,
                api_key: "sk-bad".to_owned(),
                model: "deepseek-flash".to_owned(),
                prompt: "fn main() {".to_owned(),
                suffix: String::new(),
                max_tokens: 16,
                single_line: true,
                max_bytes: 1024,
                max_lines: 16,
            };
            let err = client.complete_streaming(&req, |_| {}).await.unwrap_err();
            assert_eq!(err, expected);
        }
    }
}
