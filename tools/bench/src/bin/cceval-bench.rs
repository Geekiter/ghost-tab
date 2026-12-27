use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::Deserialize;

use ghost_tab::config::FimProvider;
use ghost_tab::context::{collect_identifiers, format_cross_file_header, ContextEngine};
use ghost_tab::document::{DocumentState, DocumentStore};
use ghost_tab::fim::{FimClient, FimRequest, TokenUsage};
use ghost_tab::postprocess::clean_completion_with_syntax;
use ghost_tab::rpc::Position;
use ghost_tab::syntax;
use ghost_tab_bench::{make_bench_doc, normalized_edit_similarity};

const HF_CCEVAL_BASE: &str =
    "https://huggingface.co/datasets/Vincentvmt/CrossCodeEval/resolve/main/crosscodeeval_data";

#[derive(Debug, Deserialize)]
struct CcevalRow {
    prompt: String,
    groundtruth: String,
    #[serde(default)]
    right_context: String,
    metadata: CcevalMeta,
    #[serde(default)]
    crossfile_context: Option<CcevalCrossFile>,
}

#[derive(Debug, Deserialize)]
struct CcevalMeta {
    repository: String,
    file: String,
}

#[derive(Debug, Deserialize)]
struct CcevalCrossFile {
    #[serde(default)]
    text: String,
    #[serde(default)]
    list: Vec<CcevalChunk>,
}

#[derive(Debug, Deserialize)]
struct CcevalChunk {
    filename: String,
    retrieved_chunk: String,
}

#[derive(Default)]
struct StrategyMetrics {
    tasks: usize,
    errors: usize,
    // Offline retrieval quality: fraction of groundtruth identifiers present in prompt!
    gt_ident_recall_sum: f64,
    // Live generation metrics (official CrossCodeEval metrics)
    code_em: usize,
    code_es_sum: f64,
    id_em: usize,
    id_f1_sum: f64,
    prompt_chars_sum: usize,
    retrieval_us_sum: u128,
    usage: TokenUsage,
    ttft_ms_sum: u64,
    total_ms_sum: u64,
    ttft_samples: Vec<u64>,
    total_samples: Vec<u64>,
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut lang = "python".to_owned();
    let mut limit = 100usize;
    let mut live = false;
    let mut provider = FimProvider::DeepSeek;
    let mut base_url_override: Option<String> = None;
    let mut model_override: Option<String> = None;
    let mut delay_ms_override: Option<u64> = None;
    let mut xfile_budget = 4096usize;
    let mut prefix_chars = 8192usize;
    let mut suffix_chars = 2048usize;
    let mut pair_only = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--lang" if i + 1 < args.len() => {
                lang = args[i + 1].to_ascii_lowercase();
                i += 2;
            }
            "--limit" if i + 1 < args.len() => {
                limit = args[i + 1].parse().unwrap_or(100);
                i += 2;
            }
            "--live" => {
                live = true;
                i += 1;
            }
            "--pair" => {
                pair_only = true;
                live = true;
                i += 1;
            }
            "--provider" if i + 1 < args.len() => {
                provider = FimProvider::parse(&args[i + 1]);
                i += 2;
            }
            "--base-url" if i + 1 < args.len() => {
                base_url_override = Some(args[i + 1].clone());
                i += 2;
            }
            "--model" if i + 1 < args.len() => {
                model_override = Some(args[i + 1].clone());
                i += 2;
            }
            "--delay-ms" if i + 1 < args.len() => {
                delay_ms_override = args[i + 1].parse().ok();
                i += 2;
            }
            "--budget" if i + 1 < args.len() => {
                xfile_budget = args[i + 1].parse().unwrap_or(4096);
                i += 2;
            }
            "--prefix-chars" if i + 1 < args.len() => {
                prefix_chars = args[i + 1].parse().unwrap_or(8192);
                i += 2;
            }
            "--suffix-chars" if i + 1 < args.len() => {
                suffix_chars = args[i + 1].parse().unwrap_or(2048);
                i += 2;
            }
            _ => i += 1,
        }
    }

    let model = model_override.unwrap_or_else(|| provider.default_model().to_owned());
    let base_url = base_url_override.unwrap_or_else(|| provider.default_base_url().to_owned());
    let delay_ms = delay_ms_override.unwrap_or(match provider {
        FimProvider::Codestral => 1100, // Respect Mistral Free Tier ~1 req/s rate limit
        _ => 0,
    });

    let dataset_path = ensure_dataset_cached(&lang).await;
    let raw = fs::read_to_string(&dataset_path).expect("read cached CrossCodeEval JSONL");
    let all_rows: Vec<CcevalRow> = raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<CcevalRow>(l).ok())
        .collect();

    println!("=============================================================================");
    println!("CrossCodeEval Official Benchmark Suite (4-Strategy Controlled Comparison)");
    println!(
        "Language: {} | Loaded: {} rows | Evaluating: {} tasks | Prefix/Suffix/XFile: {}/{}/{} chars | Mode: {}",
        lang,
        all_rows.len(),
        limit.min(all_rows.len()),
        prefix_chars,
        suffix_chars,
        xfile_budget,
        if live { format!("LIVE ({model})") } else { "OFFLINE RETRIEVAL".to_owned() }
    );
    println!("=============================================================================\n");

    // Reconstruct per-repository file pools from all CrossCodeEval rows in the same repo
    // (combining other files' full source + BM25 chunks) so each strategy retrieves from a
    // realistic multi-file repository view!
    let repo_pools = build_repo_pools(&all_rows);

    let api_key = if live {
        if !provider.requires_api_key() {
            Some(String::new())
        } else {
            let env_vars = bench_env_var_names(provider);
            let found = env_vars
                .iter()
                .find_map(|name| std::env::var(name).ok().filter(|v| !v.trim().is_empty()));
            Some(found.unwrap_or_else(|| {
                panic!(
                    "--live with provider={} requires one of env vars: {:?}",
                    provider.as_str(),
                    env_vars
                )
            }))
        }
    } else {
        None
    };
    let client = if live {
        Some(FimClient::new().expect("http client"))
    } else {
        None
    };

    let mut m_infile = StrategyMetrics::default();
    let mut m_bm25 = StrategyMetrics::default();
    let mut m_continue = StrategyMetrics::default();
    let mut m_ghosttab = StrategyMetrics::default();

    let eval_rows = &all_rows[..limit.min(all_rows.len())];
    if pair_only {
        run_pair(
            eval_rows,
            &repo_pools,
            &lang,
            prefix_chars,
            suffix_chars,
            xfile_budget,
            client.as_ref().unwrap(),
            provider,
            &base_url,
            api_key.as_deref().unwrap(),
            &model,
            delay_ms,
        )
        .await;
        return;
    }
    for (idx, row) in eval_rows.iter().enumerate() {
        let full_text = format!("{}{}", row.prompt, row.right_context);
        let cursor_char = row.prompt.chars().count();
        let current_doc = make_doc(1, &row.metadata.file, &lang, &full_text);
        let line_idx = current_doc.rope.char_to_line(cursor_char);
        let line_start = current_doc.rope.line_to_char(line_idx);
        let cursor = Position {
            line: line_idx + 1,
            column: (cursor_char - line_start) + 1,
        };

        let base_ctx = current_doc
            .extract_fim_context(cursor, prefix_chars, suffix_chars, false)
            .unwrap();

        // Build simulated open-tabs DocumentStore for this repository (excluding current file).
        let mut repo_store = DocumentStore::default();
        repo_store.insert_state(current_doc.clone());
        let mut next_id = 2u64;
        if let Some(files) = repo_pools.get(&row.metadata.repository) {
            for (fname, content) in files {
                if fname == &row.metadata.file {
                    continue;
                }
                repo_store.insert_state(make_doc(next_id, fname, &lang, content));
                next_id += 1;
            }
        }
        // Also ensure the task's own CrossCodeEval BM25 candidate files are in the pool
        // so all retrievers compete on the exact same candidate universe!
        if let Some(ref cc) = row.crossfile_context {
            for chunk in &cc.list {
                if chunk.filename != row.metadata.file
                    && !repo_store.iter().any(|(_, d)| d.name == chunk.filename)
                {
                    repo_store.insert_state(make_doc(
                        next_id,
                        &chunk.filename,
                        &lang,
                        &chunk.retrieved_chunk,
                    ));
                    next_id += 1;
                }
            }
        }

        // Strategy 1: In-File Only
        let p_infile = base_ctx.prefix.clone();

        // Strategy 2: Official CrossCodeEval RG-1 BM25 (truncated to same xfile_budget for fair budget comparison)
        let t_bm25 = Instant::now();
        let bm25_header = row
            .crossfile_context
            .as_ref()
            .map(|cc| truncate_chars(&cc.text, xfile_budget))
            .unwrap_or_default();
        let bm25_us = t_bm25.elapsed().as_micros();
        let p_bm25 = format!("{bm25_header}\n{}", base_ctx.prefix);

        // Strategy 3: Continue-style (Plain Neighbor-Tab Jaccard + Tree-sitter RootPath header)
        let t_cont = Instant::now();
        let cont_header =
            build_continue_style_header(&current_doc, cursor, &repo_store, xfile_budget);
        let cont_us = t_cont.elapsed().as_micros();
        let p_continue = format!("{cont_header}{}", base_ctx.prefix);

        // Strategy 4: GhostTab (AST Definition Extraction + RootPath + Symbol-Boosted Jaccard)
        let t_gt = Instant::now();
        let mut engine = ContextEngine::new(None);
        let snips = engine.retrieve_snippets(&current_doc, cursor, &repo_store, xfile_budget);
        let gt_header = format_cross_file_header(&current_doc, None, &snips, xfile_budget);
        let gt_us = t_gt.elapsed().as_micros();
        let p_ghosttab = format!("{gt_header}{}", base_ctx.prefix);

        // Record offline ground-truth identifier recall (what % of identifiers in `groundtruth`
        // were surfaced in the prompt!).
        record_offline(&mut m_infile, &p_infile, &row.groundtruth, 0);
        record_offline(&mut m_bm25, &p_bm25, &row.groundtruth, bm25_us);
        record_offline(&mut m_continue, &p_continue, &row.groundtruth, cont_us);
        record_offline(&mut m_ghosttab, &p_ghosttab, &row.groundtruth, gt_us);

        if let (Some(ref c), Some(ref key)) = (&client, &api_key) {
            let live_cfg = LiveEvalCfg {
                client: c,
                provider,
                base_url: &base_url,
                api_key: key,
                model: &model,
                lang: &lang,
                suffix: &base_ctx.suffix,
                groundtruth: row.groundtruth.trim(),
                delay_ms,
            };
            eval_live_one(&live_cfg, &p_infile, &mut m_infile).await;
            eval_live_one(&live_cfg, &p_bm25, &mut m_bm25).await;
            eval_live_one(&live_cfg, &p_continue, &mut m_continue).await;
            eval_live_one(&live_cfg, &p_ghosttab, &mut m_ghosttab).await;

            if (idx + 1) % 10 == 0 || idx + 1 == eval_rows.len() {
                println!(
                    "  Progress {:>3}/{} | Live EM so far: InFile={:.1}% BM25={:.1}% Continue={:.1}% GhostTab={:.1}%",
                    idx + 1,
                    eval_rows.len(),
                    pct(m_infile.code_em, m_infile.tasks),
                    pct(m_bm25.code_em, m_bm25.tasks),
                    pct(m_continue.code_em, m_continue.tasks),
                    pct(m_ghosttab.code_em, m_ghosttab.tasks),
                );
            }
        }
    }

    print_summary_table(
        &[
            ("1. In-File Only (baseline)     ", &m_infile),
            ("2. CrossCodeEval Official BM25 ", &m_bm25),
            ("3. Continue-Style (Jaccard+AST)", &m_continue),
            ("4. GhostTab (AST Defs+Hybrid)  ", &m_ghosttab),
        ],
        live,
        provider,
    );

    if !live {
        println!("\nRun live DeepSeek-Flash EM / ES / Identifier-F1 comparison with:");
        println!(
            "  DEEPSEEK_API_KEY=sk-... cargo run --release --bin cceval-bench -- --lang {} --limit 50 --live",
            lang
        );
    }
}

async fn ensure_dataset_cached(lang: &str) -> PathBuf {
    let cache_dir = PathBuf::from(".bench-cache/crosscodeeval");
    let _ = fs::create_dir_all(&cache_dir);
    let target = cache_dir.join(format!("{lang}_rg1_bm25.jsonl"));
    if target.is_file() && fs::metadata(&target).is_ok_and(|m| m.len() > 1024) {
        return target;
    }
    let url = format!("{HF_CCEVAL_BASE}/{lang}/line_completion_rg1_bm25.jsonl");
    println!("Downloading official CrossCodeEval ({lang}) dataset from HuggingFace...");
    let resp = reqwest::get(&url).await.expect("download CrossCodeEval");
    assert!(
        resp.status().is_success(),
        "failed to download {url}: HTTP {}",
        resp.status()
    );
    let bytes = resp.bytes().await.expect("read dataset bytes");
    fs::write(&target, &bytes).expect("cache dataset locally");
    println!(
        "Cached {} ({:.1} MB)\n",
        target.display(),
        bytes.len() as f64 / (1024.0 * 1024.0)
    );
    target
}

fn build_repo_pools(rows: &[CcevalRow]) -> HashMap<String, Vec<(String, String)>> {
    let mut by_repo: HashMap<String, HashMap<String, String>> = HashMap::new();
    for row in rows {
        let repo_map = by_repo.entry(row.metadata.repository.clone()).or_default();
        let full = format!("{}{}{}", row.prompt, row.groundtruth, row.right_context);
        repo_map
            .entry(row.metadata.file.clone())
            .and_modify(|e| {
                if full.len() > e.len() {
                    *e = full.clone();
                }
            })
            .or_insert(full);

        if let Some(ref cc) = row.crossfile_context {
            for chunk in &cc.list {
                repo_map
                    .entry(chunk.filename.clone())
                    .and_modify(|e| {
                        if !e.contains(chunk.retrieved_chunk.trim()) && e.len() < 32 * 1024 {
                            e.push_str("\n\n");
                            e.push_str(&chunk.retrieved_chunk);
                        }
                    })
                    .or_insert_with(|| chunk.retrieved_chunk.clone());
            }
        }
    }
    by_repo
        .into_iter()
        .map(|(repo, map)| {
            let mut list: Vec<(String, String)> = map.into_iter().collect();
            list.sort_by(|a, b| a.0.cmp(&b.0));
            (repo, list)
        })
        .collect()
}

/// Reproduces Continue's core autocomplete context strategy:
/// plain sliding-window Jaccard over neighbor tabs + Tree-sitter RootPath identifiers (no AST definition extraction).
fn build_continue_style_header(
    current: &DocumentState,
    cursor: Position,
    store: &DocumentStore,
    budget_chars: usize,
) -> String {
    let mut query = HashSet::new();
    let total = current.rope.len_lines();
    let line_idx = cursor.line.saturating_sub(1).min(total.saturating_sub(1));
    let start_l = line_idx.saturating_sub(30);
    let end_l = (line_idx + 10).min(total);
    let start_c = current.rope.line_to_char(start_l);
    let end_c = if end_l < total {
        current.rope.line_to_char(end_l)
    } else {
        current.rope.len_chars()
    };
    collect_identifiers(&current.rope.slice(start_c..end_c).to_string(), &mut query);
    let root_idents = syntax::extract_root_path_identifiers(
        &current.language,
        &current.rope.to_string(),
        cursor.line,
    );
    query.extend(root_idents);

    let mut scored: Vec<(f64, String, String)> = Vec::new();
    for (&id, other) in store.iter() {
        if id == current.id {
            continue;
        }
        let text = other.rope.to_string();
        let lines: Vec<&str> = text.lines().collect();
        let mut s = 0usize;
        while s < lines.len() {
            let e = (s + 40).min(lines.len());
            let chunk = lines[s..e].join("\n");
            let mut w = HashSet::new();
            collect_identifiers(&chunk, &mut w);
            if !w.is_empty() {
                let inter = w.intersection(&query).count();
                if inter > 0 {
                    let union = w.len() + query.len() - inter;
                    let j = inter as f64 / union.max(1) as f64;
                    scored.push((j, other.name.clone(), chunk));
                }
            }
            if e >= lines.len() {
                break;
            }
            s += 20;
        }
    }
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));

    let comment = if current.language == "python" {
        "#"
    } else {
        "//"
    };
    let mut out = String::new();
    for (_, fname, chunk) in scored.into_iter().take(4) {
        if out.len() + chunk.len() + fname.len() + 24 > budget_chars {
            break;
        }
        out.push_str(comment);
        out.push_str(" Path: ");
        out.push_str(&fname);
        out.push('\n');
        for l in chunk.lines() {
            out.push_str(comment);
            out.push(' ');
            out.push_str(l);
            out.push('\n');
        }
        out.push('\n');
    }
    out
}

fn record_offline(m: &mut StrategyMetrics, prompt: &str, groundtruth: &str, retrieval_us: u128) {
    m.tasks += 1;
    m.prompt_chars_sum += prompt.len();
    m.retrieval_us_sum += retrieval_us;

    let mut gt_idents = HashSet::new();
    collect_identifiers(groundtruth, &mut gt_idents);
    if gt_idents.is_empty() {
        m.gt_ident_recall_sum += 1.0;
        return;
    }
    let found = gt_idents
        .iter()
        .filter(|id| prompt.contains(id.as_str()))
        .count();
    m.gt_ident_recall_sum += found as f64 / gt_idents.len() as f64;
}

struct LiveEvalCfg<'a> {
    client: &'a FimClient,
    provider: FimProvider,
    base_url: &'a str,
    api_key: &'a str,
    model: &'a str,
    lang: &'a str,
    suffix: &'a str,
    groundtruth: &'a str,
    delay_ms: u64,
}

async fn eval_live_one(cfg: &LiveEvalCfg<'_>, prompt: &str, m: &mut StrategyMetrics) {
    let _ = eval_live_returning(cfg, prompt, m).await;
}

fn identifier_em_f1(pred: &str, gt: &str) -> (bool, f64) {
    let mut p = HashSet::new();
    let mut g = HashSet::new();
    collect_identifiers(pred, &mut p);
    collect_identifiers(gt, &mut g);
    if g.is_empty() && p.is_empty() {
        return (true, 1.0);
    }
    let inter = p.intersection(&g).count() as f64;
    let prec = if p.is_empty() {
        0.0
    } else {
        inter / p.len() as f64
    };
    let rec = if g.is_empty() {
        0.0
    } else {
        inter / g.len() as f64
    };
    let f1 = if prec + rec == 0.0 {
        0.0
    } else {
        2.0 * prec * rec / (prec + rec)
    };
    (p == g, f1)
}

fn make_doc(id: u64, name: &str, lang: &str, text: &str) -> DocumentState {
    let mut doc = make_bench_doc(id, name, lang, text);
    doc.name = name.to_owned();
    doc
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max_chars));
    for line in s.lines() {
        if out.len() + line.len() + 1 > max_chars {
            break;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(line);
    }
    out
}

fn pct(num: usize, den: usize) -> f64 {
    if den == 0 {
        0.0
    } else {
        num as f64 * 100.0 / den as f64
    }
}

fn percentile(samples: &[u64], p: f64) -> u64 {
    if samples.is_empty() {
        return 0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let idx = (((sorted.len() - 1) as f64) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn print_summary_table(rows: &[(&str, &StrategyMetrics)], live: bool, provider: FimProvider) {
    println!("------------------------------------------------------------------------------------------------------------------");
    if live {
        println!(
            "Strategy                        | GT-ID | Code EM | Code ES | ID F1  | TTFT(avg/p50) | Total(avg/p50) | Tok  | Cost / 1k"
        );
        println!(
            "--------------------------------+-------+---------+---------+--------+---------------+----------------+------+----------"
        );
        for (name, m) in rows {
            let n = m.tasks.max(1) as f64;
            let ok = m.ttft_samples.len().max(1) as f64;
            let cost_str = match m.usage.estimated_usd(provider) {
                Some(total_usd) => format!("${:.4}", total_usd * (1000.0 / n)),
                None => "n/a".to_owned(),
            };
            let avg_tok = if m.usage.prompt_tokens > 0 {
                m.usage.prompt_tokens as f64 / ok
            } else {
                (m.prompt_chars_sum as f64 / n) / 4.0
            };
            println!(
                "{} | {:>4.1}% |  {:>5.1}% |  {:>5.1}% | {:>5.1}% | {:>5.0}/{:>5}ms | {:>6.0}/{:>5}ms | {:>4.0} | {:>8}",
                name,
                m.gt_ident_recall_sum * 100.0 / n,
                pct(m.code_em, m.tasks),
                m.code_es_sum * 100.0 / n,
                m.id_f1_sum * 100.0 / n,
                m.ttft_ms_sum as f64 / ok,
                percentile(&m.ttft_samples, 0.50),
                m.total_ms_sum as f64 / ok,
                percentile(&m.total_samples, 0.50),
                avg_tok,
                cost_str,
            );
            if m.errors > 0 {
                println!("  [WARN] {} had {} API errors", name.trim(), m.errors);
            }
        }
        println!(
            "  (Usage totals: {})",
            rows.iter()
                .map(|(n, m)| {
                    let cost = match m.usage.estimated_usd(provider) {
                        Some(usd) => format!("${usd:.5}"),
                        None => "n/a".to_owned(),
                    };
                    format!(
                        "{}: in={} hit={} out={} {}",
                        n.trim(),
                        m.usage.prompt_tokens,
                        m.usage.cache_hit_tokens,
                        m.usage.completion_tokens,
                        cost,
                    )
                })
                .collect::<Vec<_>>()
                .join(" | ")
        );
    } else {
        println!("Strategy                        | GT-ID Recall | Avg Prompt | Avg Retr Latency");
        println!("--------------------------------+--------------+------------+-----------------");
        for (name, m) in rows {
            let n = m.tasks.max(1) as f64;
            println!(
                "{} |    {:>6.2}%   | {:>6.0} tok | {:>8.1} ms",
                name,
                m.gt_ident_recall_sum * 100.0 / n,
                (m.prompt_chars_sum as f64 / n) / 4.0,
                (m.retrieval_us_sum as f64 / n) / 1000.0,
            );
        }
    }
    println!("------------------------------------------------------------------------------------------------------------------");
}

#[allow(clippy::too_many_arguments)]
async fn run_pair(
    eval_rows: &[CcevalRow],
    repo_pools: &HashMap<String, Vec<(String, String)>>,
    lang: &str,
    prefix_chars: usize,
    suffix_chars: usize,
    xfile_budget: usize,
    client: &FimClient,
    provider: FimProvider,
    base_url: &str,
    api_key: &str,
    model: &str,
    delay_ms: u64,
) {
    let mut m_infile = StrategyMetrics::default();
    let mut m_ghosttab = StrategyMetrics::default();
    let mut wins = Vec::new();
    let mut regressions = Vec::new();
    let mut total_wins = 0usize;
    let mut total_regressions = 0usize;
    let mut total_both = 0usize;

    for (idx, row) in eval_rows.iter().enumerate() {
        let full_text = format!("{}{}", row.prompt, row.right_context);
        let cursor_char = row.prompt.chars().count();
        let current_doc = make_doc(1, &row.metadata.file, lang, &full_text);
        let line_idx = current_doc.rope.char_to_line(cursor_char);
        let line_start = current_doc.rope.line_to_char(line_idx);
        let cursor = Position {
            line: line_idx + 1,
            column: (cursor_char - line_start) + 1,
        };
        let base_ctx = current_doc
            .extract_fim_context(cursor, prefix_chars, suffix_chars, false)
            .unwrap();

        let mut repo_store = DocumentStore::default();
        repo_store.insert_state(current_doc.clone());
        let mut next_id = 2u64;
        if let Some(files) = repo_pools.get(&row.metadata.repository) {
            for (fname, content) in files {
                if fname == &row.metadata.file {
                    continue;
                }
                repo_store.insert_state(make_doc(next_id, fname, lang, content));
                next_id += 1;
            }
        }
        if let Some(ref cc) = row.crossfile_context {
            for chunk in &cc.list {
                if chunk.filename != row.metadata.file
                    && !repo_store.iter().any(|(_, d)| d.name == chunk.filename)
                {
                    repo_store.insert_state(make_doc(
                        next_id,
                        &chunk.filename,
                        lang,
                        &chunk.retrieved_chunk,
                    ));
                    next_id += 1;
                }
            }
        }

        let t_gt = Instant::now();
        let mut engine = ContextEngine::new(None);
        let snips = engine.retrieve_snippets(&current_doc, cursor, &repo_store, xfile_budget);
        let h_raw = format_cross_file_header(&current_doc, None, &snips, xfile_budget);
        let gt_us = t_gt.elapsed().as_micros();

        let p_infile = base_ctx.prefix.clone();
        let p_ghosttab = format!("{h_raw}{}", base_ctx.prefix);

        record_offline(&mut m_infile, &p_infile, &row.groundtruth, 0);
        record_offline(&mut m_ghosttab, &p_ghosttab, &row.groundtruth, gt_us);

        let live_cfg = LiveEvalCfg {
            client,
            provider,
            base_url,
            api_key,
            model,
            lang,
            suffix: &base_ctx.suffix,
            groundtruth: row.groundtruth.trim(),
            delay_ms,
        };

        let pred_in = eval_live_returning(&live_cfg, &p_infile, &mut m_infile).await;
        let pred_gt = eval_live_returning(&live_cfg, &p_ghosttab, &mut m_ghosttab).await;

        let in_ok = pred_in == live_cfg.groundtruth;
        let gt_ok = pred_gt == live_cfg.groundtruth;
        if in_ok && gt_ok {
            total_both += 1;
        } else if !in_ok && gt_ok {
            total_wins += 1;
            if wins.len() < 8 {
                wins.push((
                    idx + 1,
                    row.metadata.file.clone(),
                    live_cfg.groundtruth.to_owned(),
                    pred_in,
                    snips.len(),
                ));
            }
        } else if in_ok && !gt_ok {
            total_regressions += 1;
            if regressions.len() < 8 {
                regressions.push((
                    idx + 1,
                    row.metadata.file.clone(),
                    live_cfg.groundtruth.to_owned(),
                    pred_gt,
                    snips.len(),
                ));
            }
        }

        if (idx + 1) % 10 == 0 || idx + 1 == eval_rows.len() {
            println!(
                "  Pair {:>2}/{} | EM: InFile={:.1}% GhostTab={:.1}% (+{} wins / -{} reg)",
                idx + 1,
                eval_rows.len(),
                pct(m_infile.code_em, m_infile.tasks),
                pct(m_ghosttab.code_em, m_ghosttab.tasks),
                total_wins,
                total_regressions,
            );
        }
    }

    print_summary_table(
        &[
            ("1. In-File Only (baseline)     ", &m_infile),
            ("2. GhostTab (Raw Multi-File)   ", &m_ghosttab),
        ],
        true,
        provider,
    );
    println!(
        "EM Breakdown ({} tasks): Both={} | GhostTab Wins=+{} | Regressions=-{} | Net={:+}",
        eval_rows.len(),
        total_both,
        total_wins,
        total_regressions,
        total_wins as isize - total_regressions as isize,
    );
    if !wins.is_empty() {
        println!("\nSample WINS (GhostTab exact match where InFile missed):");
        for (i, file, gt, pred_in, n) in &wins {
            println!("  #{i} [{file}] ({n} snips) GT={gt:?} | InFile={pred_in:?}");
        }
    }
    if !regressions.is_empty() {
        println!("\nSample REGRESSIONS (InFile exact match where GhostTab missed):");
        for (i, file, gt, pred_g, n) in &regressions {
            println!("  #{i} [{file}] ({n} snips) GT={gt:?} | GhostTab={pred_g:?}");
        }
    }
}

async fn eval_live_returning(
    cfg: &LiveEvalCfg<'_>,
    prompt: &str,
    m: &mut StrategyMetrics,
) -> String {
    if cfg.delay_ms > 0 {
        tokio::time::sleep(Duration::from_millis(cfg.delay_ms)).await;
    }
    let req = FimRequest {
        provider: cfg.provider,
        base_url: cfg.base_url.to_owned(),
        api_key: cfg.api_key.to_owned(),
        model: cfg.model.to_owned(),
        prompt: prompt.to_owned(),
        suffix: cfg.suffix.to_owned(),
        max_tokens: 48,
        single_line: true,
        max_bytes: 4096,
        max_lines: 1,
    };
    let mut resp_opt = None;
    for attempt in 0..2 {
        match cfg.client.complete_streaming(&req, |_| {}).await {
            Ok(r) => {
                resp_opt = Some(r);
                break;
            }
            Err(e) => {
                if attempt == 0 {
                    tokio::time::sleep(Duration::from_millis(600)).await;
                } else {
                    m.errors += 1;
                    eprintln!("  [API ERR] {}: {}", cfg.provider.as_str(), e.detail());
                }
            }
        }
    }
    let Some(resp) = resp_opt else {
        return String::new();
    };
    let ttft = resp.ttft_ms.unwrap_or(resp.total_ms);
    m.ttft_ms_sum += ttft;
    m.total_ms_sum += resp.total_ms;
    m.ttft_samples.push(ttft);
    m.total_samples.push(resp.total_ms);
    if let Some(ref u) = resp.usage {
        m.usage.prompt_tokens += u.prompt_tokens;
        m.usage.completion_tokens += u.completion_tokens;
        m.usage.cache_hit_tokens += u.cache_hit_tokens;
        m.usage.cache_miss_tokens += u.cache_miss_tokens;
    }

    let pred =
        clean_completion_with_syntax(cfg.lang, prompt, &resp.text, cfg.suffix, true, 4096, 1)
            .unwrap_or_default();
    let pred = pred.trim().to_owned();

    if pred == cfg.groundtruth {
        m.code_em += 1;
    }
    m.code_es_sum += normalized_edit_similarity(&pred, cfg.groundtruth);
    let (id_em, id_f1) = identifier_em_f1(&pred, cfg.groundtruth);
    if id_em {
        m.id_em += 1;
    }
    m.id_f1_sum += id_f1;
    pred
}

fn bench_env_var_names(provider: FimProvider) -> &'static [&'static str] {
    match provider {
        FimProvider::DeepSeek => &["DEEPSEEK_API_KEY"],
        FimProvider::Codestral => &["MISTRAL_API_KEY", "CODESTRAL_API_KEY"],
        FimProvider::Ollama => &[],
        FimProvider::Custom => &["GHOST_TAB_API_KEY", "DEEPSEEK_API_KEY", "MISTRAL_API_KEY"],
    }
}
