# GhostTab 幽灵补全

[![CI](https://github.com/hyj0824/ghost-tab/actions/workflows/ci.yml/badge.svg)](https://github.com/hyj0824/ghost-tab/actions/workflows/ci.yml)

面向 [Winc](https://github.com/DEEIX-AI/Winc) 的高速、轻量 FIM（Fill-in-the-Middle）行内幽灵补全插件，内置多服务商 FIM 接入、跨文件 LSP/AST/BM25 上下文引擎与 KV Cache 优先的省费设计。

[English](./README.md) · [更新日志](./CHANGELOG.md) · [贡献指南](./CONTRIBUTING.md)

## 核心特性

- **原生幽灵文本**：基于 Winc `winc/setGhostText`（协议版本 `>= 47`），支持单行/多行虚拟行、`Tab` 一键接受、`Esc` 取消与边打字边保留（Prefix-Eating）。
- **多服务商开箱即用**：内置 **DeepSeek FIM Beta**、**Mistral Codestral**、**本地 Ollama**，并兼容任意 OpenAI 风格 FIM 接口（`custom`）。
- **四阶段跨文件上下文引擎**：
  - **Winc 原生 LSP 精确定义**：在输入防抖窗口内异步并行调用 `winc/lspRequest`（`textDocument/typeDefinition`、`textDocument/definition` 及 `textDocument/hover` 自动回退），零额外延迟拿回精确类型与函数签名。
  - **Tree-sitter AST 作用域与大类骨架压缩**：内置 Rust / Python / TypeScript(TSX) / JavaScript(JSX) 语法树解析，按目标文件自身语言解析定义，支持 RootPath 外层签名提取、超大类/impl 骨架压缩及**语法感知多行截断**。
  - **预算分区混合检索（LSP/AST 定义 + Okapi BM25）**：45% 字符预算保留给精准符号定义，55% 给 IDF 加权 Okapi BM25 跨文件窗口，结合安全边界受控的本地导入追踪与最近跨文件编辑记忆。
- **KV Cache 优先的省费设计**：
  - **Epoch-Pinned 跨文件前缀固化** + **32 行块边界对齐**，让连续输入严格只追加末尾，最大化命中 DeepSeek 便宜 50 倍的 KV Context Cache（命中 `$0.006/1M` vs 未命中 `$0.30/1M`）。
  - 行中单行补全自动将 `max_tokens` 限制在 `48` 以内、流式有界排空保住尾部 `usage` 与 HTTP keep-alive、感知跨文件上下文的本地 LRU 缓存，并在状态栏悬停提示实时展示缓存命中率与预估费用。
- **快捷交互**（macOS 上 `Alt` 对应 `Option` 键）：
  - `Alt+\` — 立即手动强制触发补全（绕过 `disabledLanguages` 与本地缓存）
  - `Alt+Right` — 逐词/逐段接受建议
  - `Alt+Shift+I` 或点击状态栏图标 — 一键暂停/恢复自动补全

## 服务商与配置

| 服务商（`provider`） | 默认接口地址 | 默认模型 |
| --- | --- | --- |
| `deepseek`（默认） | `https://api.deepseek.com/beta/completions` | `deepseek-flash` |
| `codestral` | `https://api.mistral.ai/v1/fim/completions` | `codestral-latest` |
| `ollama` | `http://localhost:11434/api/generate` | `qwen2.5-coder:7b` |
| `custom` | 自定义 OpenAI 兼容或 `/api/generate` 地址 | 自定义模型名 |

API Key 统一在 Winc 插件设置中填写，并通过 `winc/getSecret` 安全保存在系统钥匙串中。

## 安装

### 从 Git 安装（推荐）

在 Winc（`>= 0.4.1-nightly.1`）中：

1. 打开 **设置 → 插件 → 添加插件 → 从 Git 安装**，输入：
   ```text
   https://github.com/hyj0824/ghost-tab
   ```
2. 批准所需权限（`file`、`edit` 与 `.winc-bin/ghost-tab`），Winc 会自动下载并校验对应平台的预编译程序。
3. 在插件设置中填入 API Key（或将 **服务商** 切换为 **Ollama（本地）** 离线使用）。

### 本地构建与开发加载

```bash
cargo build --release
mkdir -p .winc-bin
cp target/release/ghost-tab .winc-bin/ghost-tab
```

*（Windows 下请复制 `target/release/ghost-tab.exe` 到 `.winc-bin/ghost-tab.exe`。）*

然后在 Winc 中打开 **设置 → 插件 → 添加插件 → 加载开发插件**，选择本目录即可。

## 隐私与安全说明

- 插件仅将当前光标前后文与检索出的跨文件代码片段发送给用户所配置的服务商。
- 本地磁盘导入解析采用 **Fail-Closed** 策略：严格限制在当前打开的工作区根目录（无工作区时仅限当前文件所在目录）内读取，并自动过滤敏感文件（`.env*`、`*secret*`、`*credential*`、`*.pem`、`*.key`、`.git/`、`node_modules/` 等）。
- 如需 100% 本地离线、零数据出网，可将 `provider` 设为 `ollama`。

## 调试日志

默认仅输出 `warn` 和 `error` 级别日志以保持 `stderr` 静默；排查问题时可通过 `GHOST_TAB_LOG` 开启详细日志：

```bash
GHOST_TAB_LOG=debug winc .
```

可选级别：`error`、`warn`（默认）、`info`、`debug`。

## 开发与测试

```bash
# 代码格式、静态检查与全量测试（49 个核心单测 + 2 个 E2E + 1 个 bench 库单测）
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

### 目录结构

```text
src/
├── main.rs            # 极简 stdio JSON-RPC 事件循环入口
├── engine.rs          # 核心插件状态机（RPC、防抖、LSP 预取、幽灵文本生命周期）
├── config.rs          # 多服务商默认值与配置解析校验
├── document.rs        # Rope 文档存储与 32 行对齐 FIM 上下文切片
├── context/           # 跨文件上下文引擎：mod.rs / bm25.rs / imports.rs / formatter.rs
├── lsp_context.rs     # LSP 位置编码转换、目标符号提取、URI 与 hover 解析
├── syntax.rs          # Tree-sitter RootPath、AST 定义/骨架压缩、语法感知截断
├── fim.rs             # SSE 与 Ollama NDJSON 流式客户端及会话统计
├── postprocess.rs     # FIM 特殊 token 清洗、后缀去重、逐词接受、LRU 缓存
├── i18n.rs            # 运行时状态栏与提示多语言（中/英）
├── language.rs        # 统一语言兼容表、扩展名推断与敏感路径过滤
├── logging.rs         # 基于 GHOST_TAB_LOG 的分级日志宏
└── rpc.rs             # Content-Length 帧封装 JSON-RPC 传输层
tools/bench/           # 独立隔离的基准评测工作区子 crate（默认构建不编入）
```

## Benchmark 基准测试

基准评测工具已隔离在独立子 crate `tools/bench`（包名 `ghost-tab-bench`）中，不污染默认插件构建：

```bash
# 官方 CrossCodeEval（Python / TypeScript）离线检索对比
cargo run --release -p ghost-tab-bench --bin cceval-bench -- --lang python --limit 200
cargo run --release -p ghost-tab-bench --bin cceval-bench -- --lang typescript --limit 200

# 实测 deepseek-flash 的真实 Code EM / Edit Similarity / Identifier F1 / 费用
DEEPSEEK_API_KEY=sk-... cargo run --release -p ghost-tab-bench --bin cceval-bench -- --lang python --limit 50 --live

# 本地 Rust 代码库跨文件定义召回与 KV Cache 命中率模拟
cargo run --release -p ghost-tab-bench --bin ghost-tab-bench -- --repo ./src
```

## 参与贡献

欢迎提交 Issue 与 Pull Request，开发规范与新增语言支持指南见 [CONTRIBUTING.md](./CONTRIBUTING.md)。

## 许可证

[MIT](./LICENSE)
