use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use crate::document::DocumentState;
use crate::ignore::SensitiveMatcher;

/// Resolves relative local imports and sibling files for `doc`, strictly bounded
/// inside `workspace_root` (or `current_path.parent()` when no workspace root is open)
/// and filtering out sensitive files (built-in + `.ghosttabignore`).
pub fn resolve_imported_and_sibling_files(
    doc: &DocumentState,
    current_path: &Path,
    workspace_root: Option<&Path>,
    sensitive: &SensitiveMatcher,
) -> Vec<(PathBuf, bool)> {
    let Some(parent_dir) = current_path.parent() else {
        return Vec::new();
    };
    // Fail-closed boundary: canonicalize the allowed root once.
    // If a workspace root is configured, all reads must stay within it;
    // otherwise restrict reads strictly to the current file's parent directory.
    let allowed_root = match workspace_root {
        Some(root) => match fs::canonicalize(root) {
            Ok(canon) => canon,
            Err(_) => return Vec::new(),
        },
        None => match fs::canonicalize(parent_dir) {
            Ok(canon) => canon,
            Err(_) => return Vec::new(),
        },
    };

    let head_text = slice_lines(&doc.rope, 0, 60.min(doc.rope.len_lines()));
    let mut found: Vec<(PathBuf, bool)> = Vec::new();
    let lang = doc.language.to_ascii_lowercase();

    match lang.as_str() {
        "rust" | "rs" => {
            let src_dir = current_path
                .ancestors()
                .find(|p| p.file_name().is_some_and(|n| n == "src"))
                .map(Path::to_path_buf);

            let mut include_siblings = false;
            for line in head_text.lines() {
                let t = line.trim();
                if let Some(rest) = t
                    .strip_prefix("mod ")
                    .or_else(|| t.strip_prefix("pub mod "))
                {
                    if let Some(name) = rest.strip_suffix(';') {
                        let name = name.trim();
                        if is_simple_segment(name) {
                            push_if_inside(
                                &mut found,
                                parent_dir.join(format!("{name}.rs")),
                                &allowed_root,
                                sensitive,
                                true,
                            );
                            push_if_inside(
                                &mut found,
                                parent_dir.join(name).join("mod.rs"),
                                &allowed_root,
                                sensitive,
                                true,
                            );
                        }
                    }
                }
                if let Some(rest) = t.strip_prefix("use ") {
                    let rest = rest.trim_end_matches(';').trim();
                    if rest.starts_with("super::*") {
                        include_siblings = true;
                        continue;
                    }
                    let segments: Vec<&str> = rest.split("::").map(str::trim).collect();
                    if segments.len() >= 2 {
                        match segments[0] {
                            "crate" => {
                                if let Some(ref src) = src_dir {
                                    resolve_rust_mod_chain(
                                        &mut found,
                                        src,
                                        &segments[1..],
                                        &allowed_root,
                                        sensitive,
                                    );
                                }
                            }
                            "super" => {
                                include_siblings = true;
                                resolve_rust_mod_chain(
                                    &mut found,
                                    parent_dir,
                                    &segments[1..],
                                    &allowed_root,
                                    sensitive,
                                );
                                if let Some(grand) = parent_dir.parent() {
                                    resolve_rust_mod_chain(
                                        &mut found,
                                        grand,
                                        &segments[1..],
                                        &allowed_root,
                                        sensitive,
                                    );
                                }
                            }
                            "self" => {
                                resolve_rust_mod_chain(
                                    &mut found,
                                    parent_dir,
                                    &segments[1..],
                                    &allowed_root,
                                    sensitive,
                                );
                            }
                            first if is_simple_segment(first) => {
                                // Only resolve direct local child modules (skip speculative multi-root
                                // filesystem probing for external crates).
                                resolve_rust_mod_chain(
                                    &mut found,
                                    parent_dir,
                                    &segments,
                                    &allowed_root,
                                    sensitive,
                                );
                            }
                            _ => {}
                        }
                    }
                }
            }

            if include_siblings || found.len() < 4 {
                if let Ok(entries) = fs::read_dir(parent_dir) {
                    let mut siblings: Vec<PathBuf> = entries
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("rs"))
                        .collect();
                    siblings.sort();
                    for sib in siblings {
                        push_if_inside(&mut found, sib, &allowed_root, sensitive, false);
                    }
                }
            }
        }
        "typescript" | "typescriptreact" | "javascript" | "javascriptreact" | "ts" | "tsx"
        | "js" | "jsx" => {
            for line in head_text.lines() {
                if let Some(spec) = extract_quoted_relative_path(line) {
                    let base = parent_dir.join(spec);
                    for ext in [
                        "",
                        ".ts",
                        ".tsx",
                        ".js",
                        ".jsx",
                        ".mjs",
                        "/index.ts",
                        "/index.tsx",
                        "/index.js",
                    ] {
                        let mut cand_os = OsString::from(base.as_os_str());
                        cand_os.push(ext);
                        push_if_inside(
                            &mut found,
                            PathBuf::from(cand_os),
                            &allowed_root,
                            sensitive,
                            true,
                        );
                    }
                }
            }
        }
        "python" | "py" => {
            for line in head_text.lines() {
                let t = line.trim();
                if let Some(rest) = t.strip_prefix("from ") {
                    if let Some((module, _)) = rest.split_once(" import ") {
                        let module = module.trim();
                        if let Some(rel) = module.strip_prefix('.') {
                            let mut base = parent_dir.to_path_buf();
                            let extra_dots = rel.chars().take_while(|&c| c == '.').count();
                            for _ in 0..extra_dots {
                                if let Some(p) = base.parent() {
                                    base = p.to_path_buf();
                                }
                            }
                            let rel_path = rel[extra_dots..].replace('.', "/");
                            if !rel_path.is_empty() {
                                push_if_inside(
                                    &mut found,
                                    base.join(format!("{rel_path}.py")),
                                    &allowed_root,
                                    sensitive,
                                    true,
                                );
                                push_if_inside(
                                    &mut found,
                                    base.join(&rel_path).join("__init__.py"),
                                    &allowed_root,
                                    sensitive,
                                    true,
                                );
                            }
                        } else if let Some(seg) = module.split('.').next() {
                            if is_simple_segment(seg) {
                                push_if_inside(
                                    &mut found,
                                    parent_dir.join(format!("{seg}.py")),
                                    &allowed_root,
                                    sensitive,
                                    true,
                                );
                            }
                        }
                    }
                }
            }
        }
        "c" | "cpp" | "c++" => {
            for line in head_text.lines() {
                let t = line.trim();
                if let Some(rest) = t.strip_prefix("#include \"") {
                    if let Some((inc, _)) = rest.split_once('"') {
                        push_if_inside(
                            &mut found,
                            parent_dir.join(inc),
                            &allowed_root,
                            sensitive,
                            true,
                        );
                    }
                }
            }
        }
        "go" => {
            if let Ok(entries) = fs::read_dir(parent_dir) {
                let mut siblings: Vec<PathBuf> = entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.extension().and_then(|e| e.to_str()) == Some("go")
                            && !p
                                .file_name()
                                .and_then(|n| n.to_str())
                                .is_some_and(|n| n.ends_with("_test.go"))
                    })
                    .collect();
                siblings.sort();
                for sib in siblings {
                    push_if_inside(&mut found, sib, &allowed_root, sensitive, false);
                }
            }
        }
        _ => {}
    }

    found
}

pub fn slice_lines(rope: &ropey::Rope, start_line: usize, end_line: usize) -> String {
    let total = rope.len_lines();
    if start_line >= total || start_line >= end_line {
        return String::new();
    }
    let start_char = rope.line_to_char(start_line);
    let end_char = if end_line < total {
        rope.line_to_char(end_line)
    } else {
        rope.len_chars()
    };
    rope.slice(start_char..end_char).to_string()
}

fn resolve_rust_mod_chain(
    out: &mut Vec<(PathBuf, bool)>,
    base_dir: &Path,
    segments: &[&str],
    allowed_root: &Path,
    sensitive: &SensitiveMatcher,
) {
    let mut dir = base_dir.to_path_buf();
    for seg in segments {
        if !is_simple_segment(seg) {
            break;
        }
        push_if_inside(
            out,
            dir.join(format!("{seg}.rs")),
            allowed_root,
            sensitive,
            true,
        );
        push_if_inside(
            out,
            dir.join(seg).join("mod.rs"),
            allowed_root,
            sensitive,
            true,
        );
        dir = dir.join(seg);
    }
}

fn is_simple_segment(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn extract_quoted_relative_path(line: &str) -> Option<&str> {
    for quote in ['\'', '"'] {
        if let Some((_, after)) = line.split_once(quote) {
            if let Some((spec, _)) = after.split_once(quote) {
                if spec.starts_with("./") || spec.starts_with("../") {
                    return Some(spec);
                }
            }
        }
    }
    None
}

fn push_if_inside(
    out: &mut Vec<(PathBuf, bool)>,
    cand: PathBuf,
    allowed_root: &Path,
    sensitive: &SensitiveMatcher,
    direct: bool,
) {
    if !cand.is_file() || sensitive.is_sensitive_cached(&cand) {
        return;
    }
    let Ok(canon) = fs::canonicalize(&cand) else {
        return;
    };
    if sensitive.is_sensitive_cached(&canon) || !canon.starts_with(allowed_root) {
        return;
    }
    if !out.iter().any(|(p, _)| p == &canon) {
        out.push((canon, direct));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ropey::Rope;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ghost_tab_imports_{label}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn blocks_parent_traversal_without_workspace_root_and_sensitive_files() {
        let base = make_temp_dir("security");
        let sub = base.join("sub");
        fs::create_dir_all(&sub).unwrap();

        let outside = base.join("outside.ts");
        let inside = sub.join("helper.ts");
        let secret = sub.join("secrets.json");
        let main_file = sub.join("main.ts");

        fs::write(&outside, "export const OUTSIDE = 1;\n").unwrap();
        fs::write(&inside, "export const HELPER = 2;\n").unwrap();
        fs::write(&secret, "{\"API_SECRET\": \"top-secret\"}\n").unwrap();
        let src = "import '../outside';\nimport './helper';\nimport './secrets.json';\n";
        fs::write(&main_file, src).unwrap();

        let doc = DocumentState {
            id: 1,
            revision: 0,
            path: Some(main_file.clone()),
            name: "main.ts".into(),
            language: "typescript".into(),
            read_only: false,
            rope: Rope::from_str(src),
            desynced: false,
        };

        // Without workspace_root, `../outside` must be rejected and `secrets.ts` must be rejected.
        let matcher_no_ws = SensitiveMatcher::new(None);
        let found_no_ws =
            resolve_imported_and_sibling_files(&doc, &main_file, None, &matcher_no_ws);
        assert_eq!(found_no_ws.len(), 1);
        assert_eq!(found_no_ws[0].0, fs::canonicalize(&inside).unwrap());

        // With workspace_root = base, `../outside` is allowed inside workspace, `secrets.ts` still rejected.
        let matcher_ws = SensitiveMatcher::new(Some(base.clone()));
        let found_with_ws =
            resolve_imported_and_sibling_files(&doc, &main_file, Some(&base), &matcher_ws);
        assert_eq!(found_with_ws.len(), 2);
        assert!(found_with_ws
            .iter()
            .all(|(p, _)| !p.ends_with("secrets.json")));

        let _ = fs::remove_dir_all(&base);
    }
}
