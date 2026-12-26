pub mod bm25;
pub mod formatter;
pub mod imports;

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crate::document::{DocumentState, DocumentStore};
use crate::language::{infer_language_from_path, is_sensitive_path, languages_compatible};
use crate::lsp_context::LspDefinitionEntry;
use crate::rpc::Position;
use crate::syntax;

pub use bm25::collect_identifiers;
pub use formatter::format_cross_file_header;

use bm25::{capture_definition_end, collect_query_ident_tf, extract_defined_symbol};
use formatter::truncate_lines_to_chars;
use imports::{resolve_imported_and_sibling_files, slice_lines};

const WINDOW_LINES: usize = 32;
const WINDOW_STRIDE: usize = 16;
const MAX_DEF_LINES: usize = 18;
const MAX_SNIPPETS: usize = 5;
const MAX_DISK_FILE_BYTES: u64 = 64 * 1024;
const MAX_IMPORT_FILES: usize = 12;
const PIN_LINE_BUCKET: usize = 16;
const PIN_TTL: Duration = Duration::from_secs(45);

#[derive(Debug, Clone)]
pub struct RetrievedSnippet {
    pub display_path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub content: String,
    pub score: f64,
    pub source: SnippetSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnippetSource {
    LspDef,
    SymbolDef,
    ImportedFile,
    OpenTab,
    RecentEdit,
}

#[derive(Debug, Clone)]
struct RecentEdit {
    document_id: u64,
    display_path: String,
    language: String,
    start_line: usize,
    snippet: String,
    at: Instant,
}

struct CachedDiskFile {
    modified: Option<SystemTime>,
    content: String,
}

#[derive(Debug, Clone)]
struct PinnedHeader {
    document_id: u64,
    line_bucket: usize,
    cross_file_epoch: u64,
    budget_chars: usize,
    created_at: Instant,
    header_text: String,
}

struct QuerySignals {
    /// Identifiers on the cursor line, previous 4 lines, and Tree-sitter RootPath enclosing headers.
    hot: HashSet<String>,
    /// Weighted term frequencies across the local cursor window + top import lines.
    weights: HashMap<String, f64>,
}

struct CandidateSource {
    display_path: String,
    language: String,
    content: String,
    source: SnippetSource,
    weight: f64,
}

/// First-class cross-file context engine combining:
/// 0. Winc LSP-resolved exact typeDefinition / definition / hover signatures
/// 1. IDF-calibrated AST symbol definition extraction (Tree-sitter + skeleton compression)
/// 2. Okapi BM25 sliding-window retrieval across open tabs & local imports/siblings
/// 3. Recent cross-file edit memory
/// 4. Epoch-pinned prefix header so consecutive keystrokes keep byte-identical prefixes
///    and hit DeepSeek's KV Context Cache (~50x cheaper input tokens).
pub struct ContextEngine {
    workspace_root: Option<PathBuf>,
    recent_edits: VecDeque<RecentEdit>,
    lsp_defs: VecDeque<(LspDefinitionEntry, Instant)>,
    disk_cache: HashMap<PathBuf, CachedDiskFile>,
    cross_file_epoch: u64,
    pinned: Option<PinnedHeader>,
}

impl Default for ContextEngine {
    fn default() -> Self {
        Self::new(None)
    }
}

impl ContextEngine {
    pub fn new(workspace_root: Option<PathBuf>) -> Self {
        Self {
            workspace_root,
            recent_edits: VecDeque::with_capacity(8),
            lsp_defs: VecDeque::with_capacity(16),
            disk_cache: HashMap::new(),
            cross_file_epoch: 0,
            pinned: None,
        }
    }

    pub fn workspace_root(&self) -> Option<&Path> {
        self.workspace_root.as_deref()
    }

    pub fn set_workspace_root(&mut self, root: Option<PathBuf>) {
        self.workspace_root = root;
        self.disk_cache.clear();
        self.pinned = None;
    }

    pub fn bump_epoch(&mut self) {
        self.cross_file_epoch += 1;
        self.pinned = None;
    }

    pub fn record_lsp_definition(&mut self, entry: LspDefinitionEntry) {
        if entry.content.trim().is_empty() {
            return;
        }
        let already_same = self.lsp_defs.iter().any(|(e, _)| {
            e.symbol == entry.symbol
                && e.display_path == entry.display_path
                && e.start_line == entry.start_line
                && e.content == entry.content
        });
        if already_same {
            return;
        }
        self.lsp_defs
            .retain(|(e, _)| !(e.symbol == entry.symbol && e.display_path == entry.display_path));
        if self.lsp_defs.len() >= 16 {
            self.lsp_defs.pop_front();
        }
        self.lsp_defs.push_back((entry, Instant::now()));
        self.cross_file_epoch += 1;
    }

    pub fn extract_definition_from_path(
        &mut self,
        path: &Path,
        line_1based: usize,
        language_hint: &str,
        docs: &DocumentStore,
    ) -> Option<String> {
        let (text, lang) = if let Some((_, open)) = docs.iter().find(|(_, d)| {
            d.path.as_deref() == Some(path)
                || d.path
                    .as_deref()
                    .and_then(|p| fs::canonicalize(p).ok())
                    .as_deref()
                    == Some(path)
        }) {
            (open.rope.to_string(), open.language.clone())
        } else {
            let content = self.read_disk_cached(path)?;
            let lang = infer_language_from_path(path)
                .unwrap_or(language_hint)
                .to_owned();
            (content, lang)
        };

        if let Some(ast_def) =
            syntax::extract_ast_definition_at_line(&lang, &text, line_1based, MAX_DEF_LINES)
        {
            return Some(ast_def);
        }
        let lines: Vec<&str> = text.lines().collect();
        let idx = line_1based.saturating_sub(1);
        if idx >= lines.len() {
            return None;
        }
        let end = capture_definition_end(&lines, idx, MAX_DEF_LINES);
        Some(lines[idx..end].join("\n"))
    }

    pub fn record_edit(&mut self, doc: &DocumentState, line: usize) {
        let total_lines = doc.rope.len_lines();
        if total_lines == 0 {
            return;
        }
        let line_idx = line.saturating_sub(1).min(total_lines - 1);
        let start = line_idx.saturating_sub(5);
        let end = (line_idx + 6).min(total_lines);
        let start_char = doc.rope.line_to_char(start);
        let end_char = if end < total_lines {
            doc.rope.line_to_char(end)
        } else {
            doc.rope.len_chars()
        };
        let snippet = doc.rope.slice(start_char..end_char).to_string();
        if snippet.trim().is_empty() {
            return;
        }

        let display_path = doc.display_path(self.workspace_root.as_deref());
        self.recent_edits
            .retain(|e| !(e.document_id == doc.id && e.start_line.abs_diff(start + 1) <= 12));
        if self.recent_edits.len() >= 6 {
            self.recent_edits.pop_front();
        }
        self.recent_edits.push_back(RecentEdit {
            document_id: doc.id,
            display_path,
            language: doc.language.clone(),
            start_line: start + 1,
            snippet,
            at: Instant::now(),
        });

        if self
            .pinned
            .as_ref()
            .is_some_and(|p| p.document_id != doc.id)
        {
            self.cross_file_epoch += 1;
        }
    }

    pub fn build_pinned_header(
        &mut self,
        current: &DocumentState,
        pos: Position,
        docs: &DocumentStore,
        budget_chars: usize,
        force_refresh: bool,
    ) -> String {
        if budget_chars < 128 {
            return String::new();
        }

        let line_bucket = pos.line.saturating_sub(1) / PIN_LINE_BUCKET;
        let now = Instant::now();

        if !force_refresh {
            if let Some(ref pin) = self.pinned {
                if pin.document_id == current.id
                    && pin.line_bucket == line_bucket
                    && pin.cross_file_epoch == self.cross_file_epoch
                    && pin.budget_chars == budget_chars
                    && now.duration_since(pin.created_at) < PIN_TTL
                {
                    return pin.header_text.clone();
                }
            }
        }

        let snippets = self.retrieve_snippets(current, pos, docs, budget_chars);
        let header_text = format_cross_file_header(
            current,
            self.workspace_root.as_deref(),
            &snippets,
            budget_chars,
        );

        self.pinned = Some(PinnedHeader {
            document_id: current.id,
            line_bucket,
            cross_file_epoch: self.cross_file_epoch,
            budget_chars,
            created_at: now,
            header_text: header_text.clone(),
        });

        header_text
    }

    /// Unified BM25 + IDF-calibrated AST definition + LSP retriever.
    pub fn retrieve_snippets(
        &mut self,
        current: &DocumentState,
        pos: Position,
        docs: &DocumentStore,
        budget_chars: usize,
    ) -> Vec<RetrievedSnippet> {
        if budget_chars < 128 {
            return Vec::new();
        }

        let signals = extract_query_signals(current, pos);
        if signals.weights.is_empty() {
            return Vec::new();
        }

        let mut seen_paths: HashSet<PathBuf> = HashSet::new();
        if let Some(ref p) = current.path {
            seen_paths.insert(p.clone());
            if let Ok(canon) = fs::canonicalize(p) {
                seen_paths.insert(canon);
            }
        }

        let mut sources: Vec<CandidateSource> = Vec::new();

        for (&other_id, other) in docs.iter() {
            if other_id == current.id || !languages_compatible(&current.language, &other.language) {
                continue;
            }
            if let Some(ref p) = other.path {
                if is_sensitive_path(p) {
                    continue;
                }
                seen_paths.insert(p.clone());
                if let Ok(canon) = fs::canonicalize(p) {
                    seen_paths.insert(canon);
                }
            }
            let display_path = other.display_path(self.workspace_root.as_deref());
            sources.push(CandidateSource {
                display_path,
                language: other.language.clone(),
                content: other.rope.to_string(),
                source: SnippetSource::OpenTab,
                weight: 1.0,
            });
        }

        if let Some(ref current_path) = current.path {
            let imported_paths = resolve_imported_and_sibling_files(
                current,
                current_path,
                self.workspace_root.as_deref(),
            );
            for (import_path, is_direct_import) in imported_paths.into_iter().take(MAX_IMPORT_FILES)
            {
                if !seen_paths.insert(import_path.clone()) {
                    continue;
                }
                if let Some(text) = self.read_disk_cached(&import_path) {
                    let display_path = self
                        .workspace_root
                        .as_deref()
                        .and_then(|r| import_path.strip_prefix(r).ok())
                        .unwrap_or(&import_path)
                        .to_string_lossy()
                        .replace('\\', "/");
                    let language = infer_language_from_path(&import_path)
                        .unwrap_or(&current.language)
                        .to_owned();
                    let weight = if is_direct_import { 1.25 } else { 1.05 };
                    sources.push(CandidateSource {
                        display_path,
                        language,
                        content: text,
                        source: SnippetSource::ImportedFile,
                        weight,
                    });
                }
            }
        }

        struct RawWindow<'a> {
            file_idx: usize,
            start_line: usize,
            end_line: usize,
            tf: HashMap<&'a str, u32>,
            doc_len: usize,
        }

        let file_lines: Vec<Vec<&str>> = sources
            .iter()
            .map(|src| src.content.lines().collect())
            .collect();

        let mut windows: Vec<RawWindow<'_>> = Vec::new();
        let mut df: HashMap<&str, usize> = HashMap::new();
        let mut total_doc_len = 0usize;

        for (file_idx, lines) in file_lines.iter().enumerate() {
            if lines.is_empty() {
                continue;
            }
            let mut s = 0usize;
            loop {
                let e = (s + WINDOW_LINES).min(lines.len());
                let mut tf: HashMap<&str, u32> = HashMap::new();
                let mut doc_len = 0usize;
                for &line in &lines[s..e] {
                    collect_query_ident_tf(line, &signals.weights, &mut tf, &mut doc_len);
                }
                if !tf.is_empty() {
                    for &term in tf.keys() {
                        *df.entry(term).or_insert(0) += 1;
                    }
                }
                if doc_len > 0 {
                    total_doc_len += doc_len;
                    if !tf.is_empty() {
                        windows.push(RawWindow {
                            file_idx,
                            start_line: s + 1,
                            end_line: e,
                            tf,
                            doc_len,
                        });
                    }
                }
                if e >= lines.len() {
                    break;
                }
                s += WINDOW_STRIDE;
            }
        }

        let n_docs = windows.len().max(1) as f64;
        let avg_dl = (total_doc_len as f64 / n_docs).max(1.0);
        let idf_of = |term: &str| -> f64 {
            let d = *df.get(term).unwrap_or(&0) as f64;
            ((n_docs - d + 0.5) / (d + 0.5) + 1.0).ln().max(0.1)
        };
        let min_bm25 = if windows.len() >= 6 { 3.5 } else { 0.4 };
        let min_def_score = if windows.len() >= 6 { 1.5 } else { 0.4 };

        let mut precision_defs: Vec<RetrievedSnippet> = Vec::new();
        let mut bm25_windows: Vec<RetrievedSnippet> = Vec::new();

        // Stage 0: Cached LSP-resolved exact definitions/typeDefinitions (highest precision).
        let now_lsp = Instant::now();
        for (entry, at) in &self.lsp_defs {
            if now_lsp.duration_since(*at) > Duration::from_secs(300) {
                continue;
            }
            let is_hot = signals.hot.contains(&entry.symbol);
            let is_warm = !is_hot && signals.weights.contains_key(&entry.symbol);
            if !is_hot && !is_warm {
                continue;
            }
            let line_count = entry.content.lines().count().max(1);
            precision_defs.push(RetrievedSnippet {
                display_path: entry.display_path.clone(),
                start_line: entry.start_line,
                end_line: entry.start_line + line_count - 1,
                content: entry.content.clone(),
                score: if is_hot { 100.0 } else { 40.0 },
                source: SnippetSource::LspDef,
            });
        }

        // Stage 1: Cheap line-level scan for hot/warm symbol definitions; lazily invoke
        // Tree-sitter on the top winning definitions using each target file's own language.
        struct DefHit {
            file_idx: usize,
            line_idx: usize,
            score: f64,
        }
        let mut def_hits: Vec<DefHit> = Vec::new();
        for (file_idx, src) in sources.iter().enumerate() {
            let lines = &file_lines[file_idx];
            for (idx, line) in lines.iter().enumerate() {
                let Some((sym, is_type_def)) = extract_defined_symbol(line) else {
                    continue;
                };
                let is_hot = signals.hot.contains(sym);
                let q_w = signals.weights.get(sym).copied().unwrap_or(0.0);
                if !is_hot && q_w <= 0.0 {
                    continue;
                }
                let sym_df = *df.get(sym).unwrap_or(&0);
                if windows.len() >= 8 && sym_df * 5 > windows.len() && !is_type_def {
                    continue;
                }
                let idf = idf_of(sym);
                let base = match (is_hot, is_type_def) {
                    (true, true) => 5.0 * idf,
                    (true, false) => 2.4 * idf,
                    (false, true) => 1.6 * idf,
                    (false, false) => 0.5 * idf,
                };
                let score = base * src.weight;
                if !is_hot && score < min_def_score {
                    continue;
                }
                def_hits.push(DefHit {
                    file_idx,
                    line_idx: idx,
                    score,
                });
            }
        }
        def_hits.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.file_idx.cmp(&b.file_idx))
                .then_with(|| a.line_idx.cmp(&b.line_idx))
        });

        let max_defs = (budget_chars / 700).clamp(3, 8);
        let max_snippets = (budget_chars / 400).clamp(MAX_SNIPPETS, 16);

        for hit in def_hits.into_iter().take(max_defs.max(4)) {
            let src = &sources[hit.file_idx];
            let lines = &file_lines[hit.file_idx];
            let content = syntax::extract_ast_definition_at_line(
                &src.language,
                &src.content,
                hit.line_idx + 1,
                MAX_DEF_LINES,
            )
            .unwrap_or_else(|| {
                let end = capture_definition_end(lines, hit.line_idx, MAX_DEF_LINES);
                lines[hit.line_idx..end].join("\n")
            });
            let end_line = hit.line_idx + content.lines().count().max(1);
            precision_defs.push(RetrievedSnippet {
                display_path: src.display_path.clone(),
                start_line: hit.line_idx + 1,
                end_line,
                content,
                score: hit.score,
                source: SnippetSource::SymbolDef,
            });
        }

        // Stage 2: Okapi BM25 scoring across all matching windows (top-2 non-overlapping per file).
        const K1: f64 = 1.2;
        const B: f64 = 0.75;
        let mut best_per_file: HashMap<usize, Vec<(f64, usize, usize)>> = HashMap::new();

        for w in &windows {
            let mut bm25 = 0.0f64;
            let dl_norm = K1 * (1.0 - B + B * (w.doc_len as f64 / avg_dl));
            for (&term, &count) in &w.tf {
                if let Some(&q_weight) = signals.weights.get(term) {
                    let tf_f = count as f64;
                    let idf = idf_of(term);
                    bm25 += q_weight * idf * (tf_f * (K1 + 1.0)) / (tf_f + dl_norm);
                }
            }
            if bm25 < min_bm25 {
                continue;
            }
            let score = bm25 * sources[w.file_idx].weight;
            best_per_file
                .entry(w.file_idx)
                .or_default()
                .push((score, w.start_line, w.end_line));
        }

        for (file_idx, mut list) in best_per_file {
            list.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
            let src = &sources[file_idx];
            let lines = &file_lines[file_idx];
            let mut kept = 0usize;
            let mut kept_ranges: Vec<(usize, usize)> = Vec::new();
            for (score, s, e) in list {
                if kept >= 2 {
                    break;
                }
                if kept_ranges.iter().any(|&(ks, ke)| ks <= e && s <= ke) {
                    continue;
                }
                kept_ranges.push((s, e));
                kept += 1;
                bm25_windows.push(RetrievedSnippet {
                    display_path: src.display_path.clone(),
                    start_line: s,
                    end_line: e,
                    content: lines[(s - 1)..e].join("\n"),
                    score,
                    source: src.source,
                });
            }
        }

        // Stage 3: Recent cross-file edits within the last 5 minutes.
        let now = Instant::now();
        for edit in &self.recent_edits {
            if edit.document_id == current.id
                || !languages_compatible(&current.language, &edit.language)
                || now.duration_since(edit.at) > Duration::from_secs(300)
            {
                continue;
            }
            let mut tf: HashMap<&str, u32> = HashMap::new();
            let mut len = 0usize;
            for l in edit.snippet.lines() {
                collect_query_ident_tf(l, &signals.weights, &mut tf, &mut len);
            }
            let dl_norm = K1 * (1.0 - B + B * (len.max(1) as f64 / avg_dl));
            let mut score = 0.0f64;
            for (&term, &count) in &tf {
                if let Some(&tw) = signals.weights.get(term) {
                    let tf_f = count as f64;
                    score += tw * idf_of(term) * (tf_f * (K1 + 1.0)) / (tf_f + dl_norm);
                }
            }
            if score >= 1.0 {
                let line_count = edit.snippet.lines().count().max(1);
                bm25_windows.push(RetrievedSnippet {
                    display_path: edit.display_path.clone(),
                    start_line: edit.start_line,
                    end_line: edit.start_line + line_count - 1,
                    content: edit.snippet.clone(),
                    score: score * 1.25,
                    source: SnippetSource::RecentEdit,
                });
            }
        }

        precision_defs.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.display_path.cmp(&b.display_path))
                .then_with(|| a.start_line.cmp(&b.start_line))
        });
        bm25_windows.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.display_path.cmp(&b.display_path))
                .then_with(|| a.start_line.cmp(&b.start_line))
        });

        let mut selected: Vec<RetrievedSnippet> = Vec::new();
        let mut used_chars = 0usize;

        // Allocate up to 45% of character budget to exact LSP / AST definitions.
        let def_budget = (budget_chars * 45 / 100).max(400).min(budget_chars);
        for cand in precision_defs {
            if selected.len() >= max_defs || used_chars >= def_budget {
                break;
            }
            let overlaps = selected.iter().any(|s| {
                s.display_path == cand.display_path
                    && s.start_line <= cand.end_line + 2
                    && cand.start_line <= s.end_line + 2
            });
            if overlaps {
                continue;
            }
            let needed = snippet_char_cost(&cand.display_path, &cand.content);
            if used_chars + needed <= def_budget || selected.is_empty() && needed <= budget_chars {
                used_chars += needed;
                selected.push(cand);
            }
        }

        // Fill the remaining character budget with top Okapi BM25 windows.
        for cand in bm25_windows {
            if selected.len() >= max_snippets {
                break;
            }
            let overlaps = selected.iter().any(|s| {
                s.display_path == cand.display_path
                    && s.start_line <= cand.end_line + 2
                    && cand.start_line <= s.end_line + 2
            });
            if overlaps {
                continue;
            }
            let path_chars = cand.display_path.chars().count();
            let needed = snippet_char_cost(&cand.display_path, &cand.content);
            if used_chars + needed > budget_chars {
                let remaining = budget_chars.saturating_sub(used_chars + path_chars + 32);
                if remaining >= 200 {
                    let truncated = truncate_lines_to_chars(&cand.content, remaining);
                    if !truncated.is_empty() {
                        used_chars += snippet_char_cost(&cand.display_path, &truncated);
                        selected.push(RetrievedSnippet {
                            content: truncated,
                            ..cand
                        });
                    }
                }
                continue;
            }
            used_chars += needed;
            selected.push(cand);
        }

        // Deterministic sort by (path, start_line) so prefix bytes stay stable for KV cache.
        selected.sort_by(|a, b| {
            a.display_path
                .cmp(&b.display_path)
                .then_with(|| a.start_line.cmp(&b.start_line))
        });

        selected
    }

    fn read_disk_cached(&mut self, path: &Path) -> Option<String> {
        if is_sensitive_path(path) {
            return None;
        }
        let meta = fs::metadata(path).ok()?;
        if !meta.is_file() || meta.len() > MAX_DISK_FILE_BYTES {
            return None;
        }
        let modified = meta.modified().ok();
        if let Some(cached) = self.disk_cache.get(path) {
            if cached.modified == modified {
                return Some(cached.content.clone());
            }
        }
        let content = fs::read_to_string(path).ok()?;
        if self.disk_cache.len() >= 128 {
            self.disk_cache.clear();
        }
        self.disk_cache.insert(
            path.to_path_buf(),
            CachedDiskFile {
                modified,
                content: content.clone(),
            },
        );
        Some(content)
    }
}

fn snippet_char_cost(display_path: &str, content: &str) -> usize {
    content.chars().count() + display_path.chars().count() + 24
}

fn extract_query_signals(doc: &DocumentState, pos: Position) -> QuerySignals {
    let total_lines = doc.rope.len_lines();
    if total_lines == 0 {
        return QuerySignals {
            hot: HashSet::new(),
            weights: HashMap::new(),
        };
    }
    let cursor_line = pos.line.saturating_sub(1).min(total_lines - 1);

    let mut hot = HashSet::new();
    let mut weights: HashMap<String, f64> = HashMap::new();

    // 1. Immediate cursor neighborhood (cursor line + 4 preceding lines) -> highest weight (2.5x)
    let hot_start = cursor_line.saturating_sub(4);
    let hot_end = (cursor_line + 2).min(total_lines);
    let hot_text = slice_lines(&doc.rope, hot_start, hot_end);
    collect_identifiers(&hot_text, &mut hot);

    // 2. Continue-style Tree-sitter RootPath enclosing function/class/impl headers -> high weight (2.0x)
    if doc.rope.len_bytes() <= 256 * 1024 {
        let full = doc.rope.to_string();
        let root_path_idents =
            syntax::extract_root_path_identifiers(&doc.language, &full, pos.line);
        for id in root_path_idents {
            *weights.entry(id.clone()).or_insert(0.0) += 2.0;
            hot.insert(id);
        }
    }

    for id in &hot {
        let entry = weights.entry(id.clone()).or_insert(0.0);
        if *entry < 2.5 {
            *entry = 2.5;
        }
    }

    // 3. Local 35-line cursor context -> weight 1.0x
    let win_start = cursor_line.saturating_sub(35);
    let win_end = (cursor_line + 10).min(total_lines);
    let local_text = slice_lines(&doc.rope, win_start, win_end);
    let mut local_set = HashSet::new();
    collect_identifiers(&local_text, &mut local_set);
    for id in local_set {
        *weights.entry(id).or_insert(0.0) += 1.0;
    }

    // 4. Top-of-file imports/declarations -> weight 0.8x
    let top_end = 40.min(total_lines);
    let mut top_set = HashSet::new();
    collect_identifiers(&slice_lines(&doc.rope, 0, top_end), &mut top_set);
    for id in top_set {
        *weights.entry(id).or_insert(0.0) += 0.8;
    }

    QuerySignals { hot, weights }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ropey::Rope;

    fn make_doc(id: u64, path: &str, lang: &str, text: &str) -> DocumentState {
        DocumentState {
            id,
            revision: 0,
            path: Some(PathBuf::from(path)),
            name: path.to_owned(),
            language: lang.to_owned(),
            read_only: false,
            rope: Rope::from_str(text),
            desynced: false,
        }
    }

    #[test]
    fn retrieves_matching_definition_from_neighbor_tab() {
        let mut store = DocumentStore::default();
        let types_doc = make_doc(
            1,
            "/repo/src/types.rs",
            "rust",
            "pub struct OrderBook {\n    pub bids: Vec<f64>,\n    pub asks: Vec<f64>,\n    pub spread_bps: u32,\n}\n",
        );
        let unrelated_doc = make_doc(
            2,
            "/repo/src/logger.rs",
            "rust",
            "pub struct TelemetrySink {\n    pub endpoint: String,\n}\n",
        );
        let current = make_doc(
            3,
            "/repo/src/engine.rs",
            "rust",
            "use crate::types::OrderBook;\n\nfn calc(book: &OrderBook) -> u32 {\n    book.\n}\n",
        );
        store.insert_state(types_doc);
        store.insert_state(unrelated_doc);
        store.insert_state(current.clone());

        let mut engine = ContextEngine::new(Some(PathBuf::from("/repo")));
        let snippets = engine.retrieve_snippets(
            &current,
            Position {
                line: 4,
                column: 10,
            },
            &store,
            2048,
        );
        assert!(!snippets.is_empty());
        assert_eq!(snippets[0].display_path, "src/types.rs");
        assert!(snippets[0].content.contains("spread_bps"));
    }

    #[test]
    fn uses_target_file_language_for_tsx_ast_extraction() {
        let mut store = DocumentStore::default();
        let tsx_doc = make_doc(
            1,
            "/repo/src/Widget.tsx",
            "typescriptreact",
            "export function PriceBadge(props: { spreadBps: number }) {\n  return <span className=\"badge\">{props.spreadBps}</span>;\n}\n",
        );
        let ts_doc = make_doc(
            2,
            "/repo/src/index.ts",
            "typescript",
            "import { PriceBadge } from './Widget';\nconst el = PriceBadge(\n",
        );
        store.insert_state(tsx_doc);
        store.insert_state(ts_doc.clone());

        let mut engine = ContextEngine::new(Some(PathBuf::from("/repo")));
        let snippets = engine.retrieve_snippets(
            &ts_doc,
            Position {
                line: 2,
                column: 23,
            },
            &store,
            2048,
        );
        assert!(snippets.iter().any(|s| s.content.contains("spreadBps")));
    }

    #[test]
    fn epoch_pinned_header_stays_byte_identical_across_keystrokes() {
        let mut store = DocumentStore::default();
        let types_doc = make_doc(
            1,
            "/repo/src/types.rs",
            "rust",
            "pub struct OrderBook {\n    pub spread_bps: u32,\n}\n",
        );
        let mut current = make_doc(
            2,
            "/repo/src/engine.rs",
            "rust",
            "use crate::types::OrderBook;\nfn f(book: &OrderBook) {\n    book.\n}\n",
        );
        store.insert_state(types_doc);
        store.insert_state(current.clone());

        let mut engine = ContextEngine::new(Some(PathBuf::from("/repo")));
        let h1 = engine.build_pinned_header(
            &current,
            Position {
                line: 3,
                column: 10,
            },
            &store,
            2048,
            false,
        );
        current.apply_full_text(
            1,
            "use crate::types::OrderBook;\nfn f(book: &OrderBook) {\n    book.spr\n}\n",
        );
        let h2 = engine.build_pinned_header(
            &current,
            Position {
                line: 3,
                column: 13,
            },
            &store,
            2048,
            false,
        );
        assert!(!h1.is_empty());
        assert_eq!(h1, h2);
    }
}
