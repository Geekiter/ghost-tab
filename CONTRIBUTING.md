# Contributing to GhostTab

Thank you for your interest in contributing to **GhostTab**!

## Development Setup

- **Rust**: 1.82+ (stable toolchain with `rustfmt` and `clippy`)
- **Build the plugin binary only**:
  ```bash
  cargo build --release
  ```
- **Run all checks before opening a PR**:
  ```bash
  cargo fmt --all -- --check
  cargo clippy --workspace --all-targets -- -D warnings
  cargo test --workspace
  ```

## Codebase Layout

- `src/main.rs`: Minimal stdio JSON-RPC transport glue.
- `src/engine.rs`: Core state machine handling Winc protocol notifications, debounce scheduling, LSP prefetching, partial accept, and worker events.
- `src/context/`: Cross-file context engine (`mod.rs` orchestrator & pinning, `bm25.rs` tokenization & symbol extraction, `imports.rs` fail-closed local import resolver, `formatter.rs` prompt formatting).
- `src/fim.rs`: Streaming OpenAI/DeepSeek/Codestral SSE and Ollama NDJSON HTTP client.
- `src/postprocess.rs`: Sentinel stripping, repetition & suffix overlap trimming, partial accept word splitting, and LRU cache.
- `src/syntax.rs`: Tree-sitter RootPath, AST definition extraction/skeleton compression, and syntax-aware multi-line truncation.
- `src/language.rs`: Centralized language compatibility, comment prefixes, file extension inference, and sensitive path filtering.
- `src/lsp_context.rs`: LSP position encoding (`utf-8`/`utf-16`/`utf-32`), receiver symbol targeting, and URI/hover parsing.
- `tools/bench/`: Isolated evaluation crate (`ghost-tab-bench`, `cceval-bench`).

## Adding Support for a New Language

1. **Language metadata** (`src/language.rs`): Add comment prefix, extension mapping (`infer_language_from_path`), and family grouping (`languages_compatible`).
2. **Symbol & import heuristics** (`src/context/bm25.rs`, `src/context/imports.rs`): Add declaration keywords in `extract_defined_symbol` and relative import resolution in `resolve_imported_and_sibling_files` (always route disk candidates through `push_if_inside`).
3. **Optional Tree-sitter grammar** (`src/syntax.rs`): Wire the grammar in `ts_language`, `is_definition_kind`, and `is_scope_header_kind` — consider binary size impact before adding heavy grammars.
4. **Tests**: Add unit tests covering symbol extraction, import resolution, and AST truncation where applicable.

## Pull Request Checklist

- Keep PRs focused and small; avoid mixing refactors with unrelated feature changes.
- Add or update unit/E2E tests for every bug fix or behavior change.
- Never commit secrets (`.env*`), local build outputs (`bin/`, `target/`, `dist/`), or downloaded datasets (`.bench-cache/`).
- Ensure `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, and `cargo build --release` all pass.
