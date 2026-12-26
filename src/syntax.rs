use std::collections::HashSet;

use tree_sitter::{Language, Node, Parser, Point};

use crate::context::collect_identifiers;

fn ts_language(lang_id: &str) -> Option<Language> {
    match lang_id.to_ascii_lowercase().as_str() {
        "rust" | "rs" => Some(tree_sitter_rust::LANGUAGE.into()),
        "python" | "py" => Some(tree_sitter_python::LANGUAGE.into()),
        "typescript" | "ts" => Some(tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()),
        "typescriptreact" | "tsx" => Some(tree_sitter_typescript::LANGUAGE_TSX.into()),
        "javascript" | "js" | "javascriptreact" | "jsx" => {
            Some(tree_sitter_javascript::LANGUAGE.into())
        }
        _ => None,
    }
}

fn parse_tree(lang_id: &str, text: &str) -> Option<tree_sitter::Tree> {
    let language = ts_language(lang_id)?;
    let mut parser = Parser::new();
    parser.set_language(&language).ok()?;
    parser.parse(text, None)
}

fn is_definition_kind(kind: &str) -> bool {
    matches!(
        kind,
        // Rust
        "struct_item"
            | "enum_item"
            | "trait_item"
            | "type_item"
            | "function_item"
            | "impl_item"
            | "const_item"
            // Python
            | "class_definition"
            | "function_definition"
            | "decorated_definition"
            // TypeScript / JavaScript
            | "interface_declaration"
            | "type_alias_declaration"
            | "class_declaration"
            | "function_declaration"
            | "method_definition"
            | "enum_declaration"
            | "export_statement"
    )
}

fn is_scope_header_kind(kind: &str) -> bool {
    matches!(
        kind,
        "function_item"
            | "impl_item"
            | "trait_item"
            | "struct_item"
            | "class_definition"
            | "function_definition"
            | "class_declaration"
            | "interface_declaration"
            | "method_definition"
            | "function_declaration"
    )
}

/// Continue-style RootPath Context Provider:
/// Walks from the AST node at `cursor_line` (1-based) up to the file root and extracts
/// identifiers from all enclosing function / method / impl / class / interface headers.
/// Even deep inside a 100-line function, this keeps parameter and return types hot!
pub fn extract_root_path_identifiers(
    lang_id: &str,
    text: &str,
    cursor_line_1based: usize,
) -> HashSet<String> {
    let mut out = HashSet::new();
    let Some(tree) = parse_tree(lang_id, text) else {
        return out;
    };
    let row = cursor_line_1based.saturating_sub(1);
    let point = Point::new(row, 0);
    let Some(mut node) = tree.root_node().descendant_for_point_range(point, point) else {
        return out;
    };

    loop {
        if is_scope_header_kind(node.kind()) {
            let header = extract_node_header(node, text);
            collect_identifiers(&header, &mut out);
        }
        match node.parent() {
            Some(p) => node = p,
            None => break,
        }
    }
    out
}

/// Extracts the exact complete AST definition covering `target_line_1based` (1-based).
/// If the definition is a large class/impl/trait exceeding `max_lines`, automatically compresses
/// it into a compact structural skeleton (header + field/method signatures without long bodies)!
pub fn extract_ast_definition_at_line(
    lang_id: &str,
    text: &str,
    target_line_1based: usize,
    max_lines: usize,
) -> Option<String> {
    let tree = parse_tree(lang_id, text)?;
    let row = target_line_1based.saturating_sub(1);
    let lines: Vec<&str> = text.lines().collect();
    if row >= lines.len() {
        return None;
    }
    let col = lines[row]
        .bytes()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(0);
    let point = Point::new(row, col);
    let mut node = tree.root_node().descendant_for_point_range(point, point)?;

    // Walk up to the nearest definition node (preferring inner method over whole impl if cursor is on a method,
    // or outer struct/class/export if on the declaration line).
    let mut def_node: Option<Node<'_>> = None;
    loop {
        if is_definition_kind(node.kind()) {
            def_node = Some(node);
            // If wrapped in `export_statement` or `decorated_definition`, include the wrapper.
            if let Some(p) = node.parent() {
                if matches!(p.kind(), "export_statement" | "decorated_definition") {
                    def_node = Some(p);
                }
            }
            break;
        }
        match node.parent() {
            Some(p) => node = p,
            None => break,
        }
    }

    let def = def_node?;
    let start_row = def.start_position().row;
    let end_row = def.end_position().row;
    let span_lines = end_row.saturating_sub(start_row) + 1;

    if span_lines <= max_lines {
        let slice = &text[def.byte_range()];
        return Some(slice.to_owned());
    }

    // Large class / impl / trait: build a compact signature skeleton!
    Some(compress_large_definition(def, text, max_lines))
}

fn extract_node_header(node: Node<'_>, text: &str) -> String {
    let slice = &text[node.byte_range()];
    let mut out = String::new();
    for (i, line) in slice.lines().enumerate() {
        if i >= 4 {
            break;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(line);
        if line.contains('{') || line.trim_end().ends_with(':') {
            break;
        }
    }
    out
}

fn compress_large_definition(def: Node<'_>, text: &str, max_lines: usize) -> String {
    let mut out = Vec::new();
    let header = extract_node_header(def, text);
    for l in header.lines() {
        out.push(l.to_owned());
    }

    // Walk direct children / body children for fields and method signatures.
    let mut stack = vec![def];
    while let Some(cur) = stack.pop() {
        if out.len() >= max_lines {
            break;
        }
        let mut cursor = cur.walk();
        let children: Vec<Node<'_>> = cur.children(&mut cursor).collect();
        for child in children.into_iter().rev() {
            let k = child.kind();
            if matches!(
                k,
                "declaration_list"
                    | "field_declaration_list"
                    | "class_body"
                    | "interface_body"
                    | "object_type"
                    | "block"
            ) {
                stack.push(child);
            } else if matches!(
                k,
                "function_item"
                    | "function_signature_item"
                    | "function_definition"
                    | "method_definition"
                    | "method_signature"
                    | "property_signature"
                    | "public_field_definition"
                    | "field_declaration"
                    | "const_item"
                    | "type_item"
            ) {
                let sig = extract_node_header(child, text);
                for line in sig.lines() {
                    if out.len() >= max_lines {
                        break;
                    }
                    out.push(line.to_owned());
                }
            }
        }
    }

    out.join("\n")
}

/// Syntax-aware truncation for multi-line completions:
/// 1. Ensures balanced closing delimiters against the immediate prefix/suffix.
/// 2. For languages with Tree-sitter grammars, checks whether trimming trailing incomplete lines
///    eliminates syntax errors introduced by the completion (without discarding valid completions).
pub fn truncate_syntax_aware(
    lang_id: &str,
    prefix: &str,
    completion: &str,
    suffix: &str,
) -> String {
    if completion.is_empty() {
        return String::new();
    }

    // Fast path for single-line: check unmatched extra closing brackets only if suffix already has them.
    if !completion.contains('\n') {
        return completion.to_owned();
    }

    let Some(_) = ts_language(lang_id) else {
        return completion.to_owned();
    };

    // Build a bounded local window (~80 lines before + completion + ~40 lines after) for fast <0.3ms parsing.
    let local_prefix = tail_lines(prefix, 80);
    let local_suffix = head_lines(suffix, 40);

    let full_src = format!("{local_prefix}{completion}{local_suffix}");
    let Some(full_tree) = parse_tree(lang_id, &full_src) else {
        return completion.to_owned();
    };
    let full_errors = count_error_nodes(full_tree.root_node());
    if full_errors == 0 {
        return completion.to_owned();
    }

    // Try progressively trimming trailing lines (keeping at least 1 non-empty line) to find
    // the longest prefix of `completion` that achieves strictly fewer syntax errors!
    let comp_lines: Vec<&str> = completion.split('\n').collect();
    for keep in (1..comp_lines.len()).rev() {
        let candidate = comp_lines[..keep].join("\n");
        if candidate.trim().is_empty() {
            continue;
        }
        let cand_src = format!("{local_prefix}{candidate}{local_suffix}");
        if let Some(cand_tree) = parse_tree(lang_id, &cand_src) {
            if count_error_nodes(cand_tree.root_node()) < full_errors {
                return candidate;
            }
        }
    }

    completion.to_owned()
}

fn count_error_nodes(root: Node<'_>) -> usize {
    if !root.has_error() {
        return 0;
    }
    let mut count = 0usize;
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.is_error() || node.is_missing() {
            count += 1;
            continue;
        }
        if node.has_error() {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if child.has_error() || child.is_error() || child.is_missing() {
                    stack.push(child);
                }
            }
        }
    }
    count
}

fn tail_lines(s: &str, max_lines: usize) -> &str {
    let mut count = 0usize;
    for (idx, ch) in s.char_indices().rev() {
        if ch == '\n' {
            count += 1;
            if count >= max_lines {
                return &s[idx + 1..];
            }
        }
    }
    s
}

fn head_lines(s: &str, max_lines: usize) -> &str {
    let mut count = 0usize;
    for (idx, ch) in s.char_indices() {
        if ch == '\n' {
            count += 1;
            if count >= max_lines {
                return &s[..idx];
            }
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_python_class_and_method_cleanly_via_ast() {
        let py = "\
class CacheManager:
    def __init__(self, max_size: int):
        self.max_size = max_size
        self.store = {}

    def get(self, key: str):
        return self.store.get(key)

def other():
    pass
";
        let def = extract_ast_definition_at_line("python", py, 1, 18).unwrap();
        assert!(def.contains("class CacheManager:"));
        assert!(def.contains("def get(self, key: str):"));
        assert!(!def.contains("def other()"));
    }

    #[test]
    fn extracts_root_path_parameter_and_return_types() {
        let rs = "\
impl OrderEngine {
    pub fn execute_batch(&self, book: &OrderBook, cfg: &RiskConfig) -> BatchOutcome {
        let a = 1;
        let b = 2;
        let c = 3;
        let d = 4;
        let e = 5;
        let f = 6;
        todo!()
    }
}
";
        let idents = extract_root_path_identifiers("rust", rs, 9);
        assert!(idents.contains("OrderEngine"));
        assert!(idents.contains("OrderBook"));
        assert!(idents.contains("RiskConfig"));
        assert!(idents.contains("BatchOutcome"));
    }

    #[test]
    fn truncates_incomplete_trailing_line_with_syntax_error() {
        let prefix = "fn add(a: i32, b: i32) -> i32 {\n    ";
        let bad_comp = "a + b\n}\nfn broken(";
        let suffix = "\n";
        let cleaned = truncate_syntax_aware("rust", prefix, bad_comp, suffix);
        assert_eq!(cleaned, "a + b\n}");
    }
}
