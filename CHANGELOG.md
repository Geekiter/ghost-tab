# Changelog

## 0.2.1

- Simplified plugin settings from 13 raw knobs to 8 concise controls: removed redundant `enabled` and internal char/token sliders, added localized `optionLabels`, and introduced a 3-tier `contextSize` preset (`compact` / `balanced` / `large`).
- Added runtime status bar, tooltip, and notice localization (`src/i18n.rs`, `zh-CN` / `en-US`) driven by Winc's `winc/initialize` `locale`, with macOS `Option` shortcut labels.
- Unified pause/resume toggling cleanly on the status bar button / `Alt+Shift+I` (fixing conflict with legacy `enabled: false`).
- Removed main-plugin API key environment-variable fallbacks so credentials strictly come from Winc's system keychain (`winc/getSecret`).
- Updated `.gitignore` (`/.winc-bin`), README installation docs (Install from Git + `.winc-bin` local dev setup), and `release.yml` so full offline bundles include synced `main.binaries` checksums.

## 0.2.0

### Highlights
- Rebranded to **GhostTab** (`ghost-tab`) with a minimalist monochrome linear SVG icon (`icons/ghost-tab.svg`) and status bar toggle button.
- Added built-in multi-provider FIM support: **DeepSeek FIM Beta** (`deepseek-flash`), **Mistral Codestral** (`codestral-latest`), **local Ollama** (`qwen2.5-coder:7b`), and **Custom** OpenAI-compatible endpoints.
- Added 4-stage cross-file context engine: Winc native LSP (`typeDefinition` / `definition` / `hover` fallback), Tree-sitter AST RootPath & large-definition skeleton compression, Okapi BM25 sliding-window retrieval, local import resolution, and recent cross-file edits.
- Added Epoch-Pinned cross-file prefix + **32-line** block alignment for high DeepSeek KV Context Cache hit rates, adaptive debounce, tight single-line output caps (`max_tokens <= 48`), bounded stream drain preserving trailing `usage` & HTTP keep-alive, and live session telemetry in the status bar tooltip.

### Security, Reliability & Architecture
- Hardened local import disk resolution to **fail-closed** workspace/parent boundaries and blocked sensitive files (`.env*`, `*secret*`, `*credential*`, key/cert files, `.git/`, `node_modules/`, etc.).
- Fixed Windows `file:///C:/...` and UNC URI parsing in LSP location resolution, generic Rust `pub(...)` visibility stripping, target-file language selection for AST extraction, and Unicode character-count budget accounting.
- Hardened `CompletionCache` keys to incorporate provider, base URL, and cross-file header, extended FIM sentinel token stripping, and returned `Option<f64>` cost estimation (`None` for `custom` endpoints).
- Extracted core `Engine` state machine into `src/engine.rs`, modularized `src/context/`, fixed `Alt+Right` (`accept-word`) `applyEdit` / `documentChanged` race conditions, added `pending_rpc` TTL eviction and `winc/lspServers` negative caching, graceful `winc/exit` flushing, and `GHOST_TAB_LOG` leveled logging.
- Isolated `ghost-tab-bench` and `cceval-bench` into the `tools/bench` workspace crate (`default-members = ["."]`), expanded test coverage to 52 workspace tests, and added GitHub Actions CI & release packaging workflows.

## 0.1.0

- Initial release with native Winc ghost-text inline completion (`winc/setGhostText`, protocol revision 47+).
