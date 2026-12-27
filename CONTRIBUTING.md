# Contributing to GhostTab

Thank you for your interest in contributing to **GhostTab**!

## Development Setup

- **Rust**: 1.82+ (stable toolchain with `rustfmt` and `clippy`)
- **Build & load locally in Winc**:
  ```bash
  cargo build --release
  mkdir -p plugins/ghost-tab/.winc-bin
  cp target/release/ghost-tab plugins/ghost-tab/.winc-bin/ghost-tab
  ```
  *(On Windows, copy `target/release/ghost-tab.exe` to `plugins/ghost-tab/.winc-bin/ghost-tab.exe`.)*

  Then in Winc: **Settings → Plugins → Add Plugin → Load Development Plugin** and select `plugins/ghost-tab`.

- **Run all quality checks before opening a PR**:
  ```bash
  cargo fmt --all -- --check
  cargo clippy --all-targets -- -D warnings
  cargo test
  winc plugin check plugins/ghost-tab   # when Winc CLI is installed
  ```

## Codebase Layout

```text
src/
├── main.rs            # Minimal stdio JSON-RPC event loop entry point
├── engine/            # Core state machine (mod.rs, status.rs, lsp.rs, tests.rs)
├── config.rs          # Provider defaults, context presets, and strict validation
├── document.rs        # Rope-backed document store & 32-line aligned FIM context slicing
├── context/           # Cross-file engine: mod.rs, bm25.rs, imports.rs, formatter.rs
├── ignore.rs          # Built-in + per-project `.ghosttabignore` sensitive-file matcher
├── lsp_context.rs     # LSP position encoding, symbol targeting, URI/hover parsing
├── syntax.rs          # Lightweight universal scope headers, skeleton extraction, and tail truncation
├── fim.rs             # Streaming SSE & Ollama NDJSON FIM client + session usage stats
├── postprocess.rs     # Sentinel stripping, delimiter-safe suffix trimming, LRU cache
├── i18n.rs            # Runtime status bar & notice localization (en / zh)
├── language.rs        # Shared language compatibility, extension inference, built-in sensitive rules
├── logging.rs         # GHOST_TAB_LOG leveled stderr macros
└── rpc.rs             # Content-Length framed JSON-RPC transport
```

## Adding Support for a New Language

1. **Language metadata** (`src/language.rs`): Add comment prefix, extension mapping (`infer_language_from_path`), and family grouping (`languages_compatible`).
2. **Symbol & import heuristics** (`src/context/bm25.rs`, `src/context/imports.rs`): Add declaration keywords in `extract_defined_symbol` and relative import resolution in `resolve_imported_and_sibling_files` (always route disk candidates through `push_if_inside`).
3. **Scope / definition rules** (`src/syntax.rs`): Only needed if the language is indentation-scoped (`is_indent_scoped`) or uses non-standard scope headers (`is_scope_header_line`).
4. **Tests**: Add unit tests covering symbol extraction, import resolution, and definition extraction where applicable.

## Release Checklist (Maintainers)

1. Bump `version` in `Cargo.toml` and `plugins/ghost-tab/plugin.json` together, and add a matching `## <version>` section in `plugins/ghost-tab/CHANGELOG.md`.
2. Verify `cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, `cargo build --release`, and `winc plugin check plugins/ghost-tab` all pass.
3. Push `main` and push tag `v<version>`. The `Release` workflow verifies tag / `Cargo.toml` / `plugins/ghost-tab/plugin.json` / `plugins/ghost-tab/CHANGELOG.md` parity, builds all 6 platform binaries (`macos-arm64`, `macos-x64`, `linux-x64`, `linux-arm64`, `windows-x64`, `windows-arm64`), publishes the GitHub Release, and commits the synced `plugins/ghost-tab/plugin.json` checksums back to `main`.
4. When submitting/updating the plugin in `winc-registry`, pin `path = "plugins/ghost-tab"` and the **post-sync commit SHA** printed in the workflow summary (so `plugins/ghost-tab/plugin.json` already contains the matching `v<version>` `main.binaries` checksums).

## Pull Request Checklist

- Keep PRs focused and small; avoid mixing refactors with unrelated feature changes.
- Add or update unit/E2E tests for every bug fix or behavior change.
- Never commit secrets (`.env*`) or local build outputs (`.winc-bin/`, `target/`, `dist/`).
- Ensure `cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, and `cargo build --release` all pass.
