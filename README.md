# GhostTab

[![CI](https://github.com/hyj0824/ghost-tab/actions/workflows/ci.yml/badge.svg)](https://github.com/hyj0824/ghost-tab/actions/workflows/ci.yml)

Fast, lightweight Fill-in-the-Middle (FIM) ghost-text inline code completion for [Winc](https://github.com/DEEIX-AI/Winc), with multi-provider FIM support, cross-file LSP/AST/BM25 retrieval, and KV-cache-first cost engineering.

[中文文档](./README.zh-CN.md) · [Changelog](./CHANGELOG.md) · [Contributing](./CONTRIBUTING.md)

## Highlights

- **Native Winc Ghost Text**: Uses `winc/setGhostText` (protocol revision `>= 47`) for single-line and multi-line suggestions with native `Tab` accept, `Esc` dismiss, and flicker-free prefix-eating.
- **Multi-Provider FIM Support**: Works out of the box with **DeepSeek FIM Beta**, **Mistral Codestral**, **local Ollama**, or any OpenAI-compatible FIM endpoint (`custom`).
- **4-Stage Cross-File Context Engine**:
  - **Winc Native LSP Definitions**: Queries `textDocument/typeDefinition`, `textDocument/definition`, and `textDocument/hover` fallback via `winc/lspRequest` in parallel during the typing debounce window (zero added latency).
  - **Tree-sitter AST Context & Skeleton Compression**: Extracts enclosing RootPath signatures and exact AST definitions (Rust, Python, TypeScript/TSX, JavaScript/JSX) using each target file's own grammar, compressing large classes/impls into concise signature skeletons.
  - **Budget-Partitioned Okapi BM25 + Local Imports + Recent Edits**: Reserves 45% character budget for exact LSP/AST definitions and 55% for IDF-weighted Okapi BM25 windows across open tabs, fail-closed workspace-bounded imports, and recent cross-file edits.
  - **Syntax-Aware Multi-Line Truncation**: Uses Tree-sitter error-node detection to trim runaway incomplete trailing lines cleanly.
- **KV-Cache-First Cost Engineering**:
  - **Epoch-Pinned Cross-File Header** + **32-line aligned current-file prefix** keeps consecutive keystrokes append-only to maximize DeepSeek's KV Context Cache hit rate (`$0.006/1M` hit vs `$0.30/1M` miss).
  - Automatic `max_tokens <= 48` cap on mid-line single-line completions, bounded stream drain preserving trailing `usage` & HTTP keep-alive, cross-file-aware local LRU cache, and live session telemetry in the status bar tooltip.
- **Shortcuts & Controls** *(use `Option` for `Alt` on macOS)*:
  - `Alt+\` — Force-trigger a fresh completion immediately (bypasses `disabledLanguages` and local cache)
  - `Alt+Right` — Accept the next word/chunk incrementally
  - `Alt+Shift+I` or status bar icon — Pause / resume auto completion

## Providers & Configuration

| Provider | Default Endpoint | Default Model |
| --- | --- | --- |
| `deepseek` *(default)* | `https://api.deepseek.com/beta/completions` | `deepseek-flash` |
| `codestral` | `https://api.mistral.ai/v1/fim/completions` | `codestral-latest` |
| `ollama` | `http://localhost:11434/api/generate` | `qwen2.5-coder:7b` |
| `custom` | User-specified OpenAI-compatible or `/api/generate` URL | User-specified |

API keys are configured in Winc plugin settings and stored in your system keychain via `winc/getSecret`.

## Install

### Install from Git (Recommended)

In Winc (`>= 0.4.1-nightly.1`):

1. Open **Settings → Plugins → Add Plugin → Install from Git** and enter:
   ```text
   https://github.com/hyj0824/ghost-tab
   ```
2. Approve the requested permissions (`file`, `edit`, and `.winc-bin/ghost-tab`). Winc automatically downloads and verifies the prebuilt binary for your platform.
3. Enter your API Key in GhostTab settings (or switch **Provider** to **Ollama (Local)** for offline use).

### Build & Load Locally (Development)

```bash
cargo build --release
mkdir -p .winc-bin
cp target/release/ghost-tab .winc-bin/ghost-tab
```

*(On Windows, copy `target/release/ghost-tab.exe` to `.winc-bin/ghost-tab.exe`.)*

Then in Winc: **Settings → Plugins → Add Plugin → Load Development Plugin** and select this directory.

## Privacy & Security

- Only the current cursor prefix/suffix and selected cross-file snippets are sent to the FIM provider you configure.
- Disk-based local import resolution is **fail-closed**: reads are strictly restricted to the open workspace root (or the current file's directory when no workspace is open) and automatically filter sensitive files (`.env*`, `*secret*`, `*credential*`, `*.pem`, `*.key`, `.git/`, `node_modules/`, etc.).
- For 100% local, zero-cloud code completion, set `provider` to `ollama`.

## Debugging & Logging

By default GhostTab keeps `stderr` quiet (`warn` and `error` only). Set `GHOST_TAB_LOG` when troubleshooting:

```bash
GHOST_TAB_LOG=debug winc .
```

Supported levels: `error`, `warn` *(default)*, `info`, `debug`.

## Development & Tests

```bash
# Formatting, lints, and full test suite (49 unit + 2 E2E + 1 bench-lib tests)
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

### Architecture Overview

```text
src/
├── main.rs            # Minimal stdio JSON-RPC event loop entry point
├── engine.rs          # Core plugin state machine (RPC, debounce, LSP prefetch, ghost lifecycle)
├── config.rs          # Provider defaults and clamped plugin settings
├── document.rs        # Rope-backed document store & 32-line aligned FIM context slicing
├── context/           # Cross-file engine: mod.rs, bm25.rs, imports.rs, formatter.rs
├── lsp_context.rs     # LSP position encoding, symbol targeting, URI/hover parsing
├── syntax.rs          # Tree-sitter RootPath, AST definition/skeleton extraction, truncation
├── fim.rs             # Streaming SSE & Ollama NDJSON FIM client + session usage stats
├── postprocess.rs     # Sentinel stripping, suffix overlap trimming, partial accept, LRU cache
├── i18n.rs            # Runtime status bar & notice localization (en / zh)
├── language.rs        # Shared language compatibility, extension inference, sensitive path filter
├── logging.rs         # GHOST_TAB_LOG leveled stderr macros
└── rpc.rs             # Content-Length framed JSON-RPC transport
tools/bench/           # Isolated evaluation workspace crate (not built by default)
```

## Benchmarks

Benchmarks live in the isolated workspace crate `tools/bench` (`ghost-tab-bench`) so default plugin builds stay lean:

```bash
# Official CrossCodeEval (Python / TypeScript) offline retrieval comparison
cargo run --release -p ghost-tab-bench --bin cceval-bench -- --lang python --limit 200
cargo run --release -p ghost-tab-bench --bin cceval-bench -- --lang typescript --limit 200

# Live DeepSeek-Flash Code EM / Edit Similarity / Identifier F1 / Cost comparison
DEEPSEEK_API_KEY=sk-... cargo run --release -p ghost-tab-bench --bin cceval-bench -- --lang python --limit 50 --live

# Local Rust repository retrieval + KV-cache hit simulation
cargo run --release -p ghost-tab-bench --bin ghost-tab-bench -- --repo ./src
```

## Contributing

Contributions are welcome! See [CONTRIBUTING.md](./CONTRIBUTING.md) for development guidelines and how to add support for new languages.

## License

[MIT](./LICENSE)
