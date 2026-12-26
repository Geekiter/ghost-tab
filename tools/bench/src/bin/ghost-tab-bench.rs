use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use ghost_tab::config::{FimProvider, DEEPSEEK_BETA_URL};
use ghost_tab::context::{format_cross_file_header, ContextEngine};
use ghost_tab::document::{DocumentState, DocumentStore};
use ghost_tab::fim::{FimClient, FimRequest, TokenUsage};
use ghost_tab::postprocess::clean_completion;
use ghost_tab::rpc::Position;
use ghost_tab_bench::{make_bench_doc, normalized_edit_similarity};

struct CrossFileTask {
    file_path: PathBuf,
    target_symbol: String,
    def_line_text: String,
    cursor: Position,
    expected_line_rest: String,
    doc_index: usize,
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut repo_dir = PathBuf::from(".");
    let mut live_mode = false;
    let mut live_limit = 12usize;
    let mut model = "deepseek-flash".to_owned();

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--repo" if i + 1 < args.len() => {
                repo_dir = PathBuf::from(&args[i + 1]);
                i += 2;
            }
            "--live" => {
                live_mode = true;
                i += 1;
            }
            "--limit" if i + 1 < args.len() => {
                live_limit = args[i + 1].parse().unwrap_or(12);
                i += 2;
            }
            "--model" if i + 1 < args.len() => {
                model = args[i + 1].clone();
                i += 2;
            }
            _ => i += 1,
        }
    }

    let repo_dir = fs::canonicalize(&repo_dir).unwrap_or(repo_dir);
    let files = collect_rs_files(&repo_dir);
    println!("========================================================================");
    println!("GhostTab Benchmark Suite");
    println!("Repo: {} ({} .rs files)", repo_dir.display(), files.len());
    println!("========================================================================\n");

    if files.len() < 2 {
        eprintln!("Need at least 2 .rs files to run cross-file benchmark.");
        std::process::exit(1);
    }

    let docs = load_documents(&files);
    let tasks = mine_cross_file_tasks(&docs);

    run_retrieval_benchmark(&repo_dir, &docs, &tasks);
    run_kv_cache_benchmark(&repo_dir, &docs);

    if live_mode {
        run_live_fim_benchmark(&repo_dir, &docs, &tasks, &model, live_limit).await;
    } else {
        println!("\nTip: Run with `DEEPSEEK_API_KEY=sk-... cargo run --release --bin ghost-tab-bench -- --live --repo <dir>`");
        println!("     to measure real DeepSeek-Flash EM / Edit Similarity / TTFT / KV Cache Hit Tokens.");
    }
}

fn collect_rs_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if path.is_dir() {
                if matches!(name_str.as_ref(), "target" | ".git" | "node_modules") {
                    continue;
                }
                stack.push(path);
            } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                if let Ok(meta) = entry.metadata() {
                    if meta.len() > 200 && meta.len() <= 64 * 1024 {
                        out.push(path);
                    }
                }
            }
        }
    }
    out.sort();
    out
}

fn load_documents(paths: &[PathBuf]) -> Vec<DocumentState> {
    paths
        .iter()
        .enumerate()
        .filter_map(|(idx, path)| {
            let text = fs::read_to_string(path).ok()?;
            Some(make_bench_doc(
                (idx + 1) as u64,
                path.clone(),
                "rust",
                &text,
            ))
        })
        .collect()
}

/// Mines real cross-file symbol usage sites where a struct/enum/trait/fn defined in file A
/// is referenced inside file B (and not defined in file B).
fn mine_cross_file_tasks(docs: &[DocumentState]) -> Vec<CrossFileTask> {
    let mut defs: HashMap<String, (usize, String)> = HashMap::new();
    for (idx, doc) in docs.iter().enumerate() {
        let text = doc.rope.to_string();
        for line in text.lines() {
            let trimmed = line.trim();
            for kw in [
                "pub struct ",
                "pub enum ",
                "pub trait ",
                "pub(crate) struct ",
                "pub(super) struct ",
            ] {
                if let Some(rest) = trimmed.strip_prefix(kw) {
                    let end = rest
                        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                        .unwrap_or(rest.len());
                    let sym = &rest[..end];
                    if sym.len() >= 5 && sym.chars().next().is_some_and(char::is_uppercase) {
                        defs.entry(sym.to_owned())
                            .or_insert_with(|| (idx, trimmed.to_owned()));
                    }
                }
            }
        }
    }

    let mut tasks = Vec::new();
    for (doc_idx, doc) in docs.iter().enumerate() {
        let text = doc.rope.to_string();
        let mut used_syms_in_doc = HashSet::new();
        for (line_idx, line) in text.lines().enumerate() {
            let trimmed = line.trim();
            // Skip imports, comments, and tests to focus on real body usages.
            if trimmed.starts_with("//")
                || trimmed.starts_with("use ")
                || trimmed.starts_with("mod ")
                || trimmed.starts_with("#[")
                || trimmed.len() < 16
            {
                continue;
            }
            for (sym, (def_idx, def_line)) in &defs {
                if *def_idx == doc_idx || used_syms_in_doc.contains(sym) {
                    continue;
                }
                if let Some(byte_pos) = line.find(sym.as_str()) {
                    let after_sym = byte_pos + sym.len();
                    let next_ch = line[after_sym..].chars().next();
                    // Look for constructor / method / path usage like `Symbol::` or `Symbol {`
                    if matches!(next_ch, Some(':') | Some(' ') | Some('('))
                        && after_sym + 4 < line.len()
                    {
                        let col = line[..after_sym].chars().count() + 1;
                        let expected = line[after_sym..].to_owned();
                        if expected.trim().len() >= 3 {
                            used_syms_in_doc.insert(sym.clone());
                            tasks.push(CrossFileTask {
                                file_path: doc.path.clone().unwrap(),
                                target_symbol: sym.clone(),
                                def_line_text: def_line.clone(),
                                cursor: Position {
                                    line: line_idx + 1,
                                    column: col,
                                },
                                expected_line_rest: expected,
                                doc_index: doc_idx,
                            });
                            break;
                        }
                    }
                }
            }
        }
    }
    tasks
}

fn run_retrieval_benchmark(repo_dir: &Path, docs: &[DocumentState], tasks: &[CrossFileTask]) {
    println!(
        "1) Cross-File Definition Recall & Retrieval Latency ({} mined real tasks)",
        tasks.len()
    );
    println!("------------------------------------------------------------------------");
    if tasks.is_empty() {
        println!("No cross-file tasks mined in this directory.\n");
        return;
    }

    let mut all_open_store = DocumentStore::default();
    for d in docs {
        all_open_store.insert_state(d.clone());
    }

    let mut single_hits = 0usize;
    let mut disk_import_hits = 0usize;
    let mut open_tabs_hits = 0usize;
    let mut latencies_us = Vec::with_capacity(tasks.len());
    let mut avg_xfile_chars = 0usize;

    let mut ctx_single_tab = ContextEngine::new(Some(repo_dir.to_path_buf()));
    let mut ctx_all_tabs = ContextEngine::new(Some(repo_dir.to_path_buf()));

    for task in tasks {
        let current = &docs[task.doc_index];
        let base_ctx = current
            .extract_fim_context(task.cursor, 4096, 1024, true)
            .unwrap();

        if base_ctx.prefix.contains(&task.def_line_text) {
            single_hits += 1;
        }

        // Mode A: Only current tab open (relies purely on GhostTab's local import disk resolver!)
        let mut only_current = DocumentStore::default();
        only_current.insert_state(current.clone());
        let snips_disk =
            ctx_single_tab.retrieve_snippets(current, task.cursor, &only_current, 2048);
        let header_disk = format_cross_file_header(current, Some(repo_dir), &snips_disk, 2048);
        if header_disk.contains(&task.def_line_text)
            || base_ctx.prefix.contains(&task.def_line_text)
        {
            disk_import_hits += 1;
        }

        // Mode B: Neighbor tabs open + local imports (full GhostTab)
        let t0 = Instant::now();
        let snips_all = ctx_all_tabs.retrieve_snippets(current, task.cursor, &all_open_store, 2048);
        let header_all = format_cross_file_header(current, Some(repo_dir), &snips_all, 2048);
        latencies_us.push(t0.elapsed().as_micros() as u64);
        avg_xfile_chars += header_all.len();

        if header_all.contains(&task.def_line_text) || base_ctx.prefix.contains(&task.def_line_text)
        {
            open_tabs_hits += 1;
        }
    }

    latencies_us.sort_unstable();
    let p50 = latencies_us[latencies_us.len() / 2];
    let p95 = latencies_us[(latencies_us.len() * 95 / 100).min(latencies_us.len() - 1)];
    let n = tasks.len() as f64;

    println!(
        "  Single-File Only (baseline):       {:>3}/{:<3} ({:>5.1}% def recall)",
        single_hits,
        tasks.len(),
        single_hits as f64 * 100.0 / n
    );
    println!(
        "  GhostTab (1 tab + local imports):  {:>3}/{:<3} ({:>5.1}% def recall)",
        disk_import_hits,
        tasks.len(),
        disk_import_hits as f64 * 100.0 / n
    );
    println!(
        "  GhostTab (open tabs + imports):    {:>3}/{:<3} ({:>5.1}% def recall)",
        open_tabs_hits,
        tasks.len(),
        open_tabs_hits as f64 * 100.0 / n
    );
    println!(
        "  Avg cross-file header: {} chars (~{} tokens) | Retrieval latency: p50={}µs, p95={}µs\n",
        avg_xfile_chars / tasks.len(),
        (avg_xfile_chars / tasks.len()) / 4,
        p50,
        p95
    );
}

/// Simulates 120 sequential keystrokes inside a large real file and compares
/// exact byte-level Prefix KV-Cache hit ratio and estimated USD cost per 1,000 completions.
fn run_kv_cache_benchmark(repo_dir: &Path, docs: &[DocumentState]) {
    println!(
        "2) Prefix KV-Cache Hit Rate & DeepSeek-Flash Cost Simulation (120 sequential keystrokes)"
    );
    println!("------------------------------------------------------------------------");

    // Pick the largest file (>120 lines) so prefix windowing actually triggers.
    let target_idx = docs
        .iter()
        .enumerate()
        .max_by_key(|(_, d)| d.rope.len_chars())
        .map(|(i, _)| i)
        .unwrap_or(0);

    let mut store = DocumentStore::default();
    for d in docs {
        store.insert_state(d.clone());
    }

    let original = docs[target_idx].clone();
    let total_lines = original.rope.len_lines();
    let edit_line = (total_lines * 3 / 4).max(1);
    let edit_start_char = original.rope.line_to_char(edit_line.saturating_sub(1));

    // Simulate typing 120 realistic Rust chars over ~3 lines.
    let typed_stream = "let next_ctx = engine.build_pinned_header(&doc, pos, &store, 2048, false);\nif !next_ctx.is_empty() {\n    prompt.push_str(&next_ctx);\n}\n";
    let typed_chars: Vec<char> = typed_stream.chars().take(120).collect();

    let mut naive_prompts = Vec::with_capacity(typed_chars.len());
    let mut dynamic_xfile_prompts = Vec::with_capacity(typed_chars.len());
    let mut ghost_tab_prompts = Vec::with_capacity(typed_chars.len());

    let mut dyn_engine = ContextEngine::new(Some(repo_dir.to_path_buf()));
    let mut pinned_engine = ContextEngine::new(Some(repo_dir.to_path_buf()));

    let mut sim_doc = original.clone();
    let mut inserted_so_far = String::new();

    for (step, &ch) in typed_chars.iter().enumerate() {
        inserted_so_far.push(ch);
        let mut rope = original.rope.clone();
        rope.insert(edit_start_char, &inserted_so_far);
        sim_doc.rope = rope;
        sim_doc.revision = (step + 1) as u64;

        let cursor_char = edit_start_char + inserted_so_far.chars().count();
        let line_idx = sim_doc.rope.char_to_line(cursor_char);
        let col = cursor_char - sim_doc.rope.line_to_char(line_idx) + 1;
        let pos = Position {
            line: line_idx + 1,
            column: col,
        };

        // Strategy 1: Naive unaligned char window (slides every keystroke once > 4096 chars!)
        let naive_start = cursor_char.saturating_sub(4096);
        let naive_prefix = sim_doc.rope.slice(naive_start..cursor_char).to_string();
        naive_prompts.push(naive_prefix.clone());

        // Strategy 2: Naive dynamic cross-file (re-ranks by score order every keystroke, no pinning + unaligned prefix)
        let mut snips = dyn_engine.retrieve_snippets(&sim_doc, pos, &store, 2048);
        // Simulate typical score-order output (not path-sorted, not pinned)
        snips.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let dyn_header = format_cross_file_header(&sim_doc, Some(repo_dir), &snips, 2048);
        dynamic_xfile_prompts.push(format!("{dyn_header}{naive_prefix}"));

        // Strategy 3: GhostTab (Epoch-Pinned Cross-File + 32-line aligned prefix)
        let fim_ctx = sim_doc.extract_fim_context(pos, 4096, 1024, true).unwrap();
        let pin_header = pinned_engine.build_pinned_header(&sim_doc, pos, &store, 2048, false);
        ghost_tab_prompts.push(format!("{pin_header}{}", fim_ctx.prefix));
    }

    report_cache_strategy("Naive Sliding Window (single-file) ", &naive_prompts);
    report_cache_strategy(
        "Dynamic Cross-File (unpinned)      ",
        &dynamic_xfile_prompts,
    );
    report_cache_strategy("GhostTab (Epoch-Pinned + 32L Align)", &ghost_tab_prompts);
    println!();
}

fn report_cache_strategy(label: &str, prompts: &[String]) {
    let mut total_tokens = 0u64;
    let mut hit_tokens = 0u64;
    let mut prev: Option<&str> = None;

    for p in prompts {
        let p_tokens = (p.len() / 4).max(1) as u64;
        total_tokens += p_tokens;
        if let Some(prev_s) = prev {
            let lcp_bytes = longest_common_prefix_bytes(prev_s, p);
            // DeepSeek KV cache operates in 64-token blocks (~256 bytes per block).
            let cached_blocks = (lcp_bytes / 256) as u64;
            let hit = (cached_blocks * 64).min(p_tokens);
            hit_tokens += hit;
        }
        prev = Some(p.as_str());
    }

    let hit_ratio = hit_tokens as f64 / total_tokens.max(1) as f64;
    let avg_prompt_tokens = total_tokens as f64 / prompts.len() as f64;
    let miss_tokens_1k = (avg_prompt_tokens * (1.0 - hit_ratio) * 1000.0) as u64;
    let hit_tokens_1k = (avg_prompt_tokens * hit_ratio * 1000.0) as u64;
    // Assume 24 output tokens average per completion.
    let usage_1k = TokenUsage {
        prompt_tokens: miss_tokens_1k + hit_tokens_1k,
        completion_tokens: 24 * 1000,
        cache_hit_tokens: hit_tokens_1k,
        cache_miss_tokens: miss_tokens_1k,
    };
    let cost_1k = usage_1k.estimated_usd_deepseek_flash();

    println!(
        "  {} | KV Cache Hit: {:>5.1}% | Avg Prompt: {:>4.0} tok | Est. Cost/1k reqs: ${:.4} (peak)",
        label,
        hit_ratio * 100.0,
        avg_prompt_tokens,
        cost_1k
    );
}

fn longest_common_prefix_bytes(a: &str, b: &str) -> usize {
    a.as_bytes()
        .iter()
        .zip(b.as_bytes())
        .take_while(|(x, y)| x == y)
        .count()
}

async fn run_live_fim_benchmark(
    repo_dir: &Path,
    docs: &[DocumentState],
    tasks: &[CrossFileTask],
    model: &str,
    limit: usize,
) {
    let Ok(api_key) = std::env::var("DEEPSEEK_API_KEY") else {
        eprintln!("--live requires DEEPSEEK_API_KEY environment variable.");
        return;
    };
    let client = FimClient::new().expect("http client");

    let mut store = DocumentStore::default();
    for d in docs {
        store.insert_state(d.clone());
    }
    let mut ctx_engine = ContextEngine::new(Some(repo_dir.to_path_buf()));

    let subset: Vec<&CrossFileTask> = tasks.iter().take(limit).collect();
    println!(
        "3) LIVE DeepSeek FIM Benchmark ({} tasks, model={})",
        subset.len(),
        model
    );
    println!("------------------------------------------------------------------------");

    let mut single_em = 0usize;
    let mut single_es_sum = 0.0f64;
    let mut xfile_em = 0usize;
    let mut xfile_es_sum = 0.0f64;
    let mut total_usage = TokenUsage::default();

    for (idx, task) in subset.iter().enumerate() {
        let doc = &docs[task.doc_index];
        let base_ctx = doc
            .extract_fim_context(task.cursor, 4096, 1024, false)
            .unwrap();
        // Mask the rest of the current line from suffix so the model must truly predict it!
        let suffix_after_line = base_ctx
            .suffix
            .split_once('\n')
            .map(|(_, rest)| format!("\n{rest}"))
            .unwrap_or_default();

        let single_req = FimRequest {
            provider: FimProvider::DeepSeek,
            base_url: DEEPSEEK_BETA_URL.to_owned(),
            api_key: api_key.clone(),
            model: model.to_owned(),
            prompt: base_ctx.prefix.clone(),
            suffix: suffix_after_line.clone(),
            max_tokens: 48,
            single_line: true,
            max_bytes: 4096,
            max_lines: 1,
        };
        let single_out = client
            .complete_streaming(&single_req, |_| {})
            .await
            .ok()
            .and_then(|r| clean_completion(&r.text, &suffix_after_line, true, 4096, 1))
            .unwrap_or_default();

        let snips = ctx_engine.retrieve_snippets(doc, task.cursor, &store, 2048);
        let header = format_cross_file_header(doc, Some(repo_dir), &snips, 2048);
        let xfile_req = FimRequest {
            prompt: format!("{header}{}", base_ctx.prefix),
            ..single_req
        };
        let xfile_resp = client.complete_streaming(&xfile_req, |_| {}).await.ok();
        if let Some(ref r) = xfile_resp {
            if let Some(ref u) = r.usage {
                total_usage.prompt_tokens += u.prompt_tokens;
                total_usage.completion_tokens += u.completion_tokens;
                total_usage.cache_hit_tokens += u.cache_hit_tokens;
                total_usage.cache_miss_tokens += u.cache_miss_tokens;
            }
        }
        let xfile_out = xfile_resp
            .and_then(|r| clean_completion(&r.text, &suffix_after_line, true, 4096, 1))
            .unwrap_or_default();

        let expected = task.expected_line_rest.trim();
        let s_es = normalized_edit_similarity(single_out.trim(), expected);
        let x_es = normalized_edit_similarity(xfile_out.trim(), expected);
        if single_out.trim() == expected {
            single_em += 1;
        }
        if xfile_out.trim() == expected {
            xfile_em += 1;
        }
        single_es_sum += s_es;
        xfile_es_sum += x_es;

        println!(
            "  [{:02}] {} ({}) | Single ES={:.0}% vs GhostTab ES={:.0}%",
            idx + 1,
            task.target_symbol,
            task.file_path.file_name().unwrap().to_string_lossy(),
            s_es * 100.0,
            x_es * 100.0
        );
    }

    let n = subset.len().max(1) as f64;
    println!("------------------------------------------------------------------------");
    println!(
        "  Single-File Only : EM={:.1}% | Edit Similarity={:.1}%",
        single_em as f64 * 100.0 / n,
        single_es_sum * 100.0 / n
    );
    println!(
        "  GhostTab X-File  : EM={:.1}% | Edit Similarity={:.1}%",
        xfile_em as f64 * 100.0 / n,
        xfile_es_sum * 100.0 / n
    );
    println!(
        "  DeepSeek Usage   : prompt={} (hit={} miss={}) out={} | cost=${:.5}",
        total_usage.prompt_tokens,
        total_usage.cache_hit_tokens,
        total_usage.cache_miss_tokens,
        total_usage.completion_tokens,
        total_usage.estimated_usd_deepseek_flash()
    );
}
