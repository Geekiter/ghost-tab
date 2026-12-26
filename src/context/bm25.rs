use std::collections::{HashMap, HashSet};

/// Collects useful identifier tokens from `text` into `out`.
pub fn collect_identifiers(text: &str, out: &mut HashSet<String>) {
    let mut start: Option<usize> = None;
    for (idx, ch) in text.char_indices() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            if start.is_none() && (ch.is_ascii_alphabetic() || ch == '_') {
                start = Some(idx);
            }
        } else if let Some(s) = start.take() {
            let tok = &text[s..idx];
            if is_useful_ident(tok) {
                out.insert(tok.to_owned());
            }
        }
    }
    if let Some(s) = start {
        let tok = &text[s..];
        if is_useful_ident(tok) {
            out.insert(tok.to_owned());
        }
    }
}

/// Zero-allocation TF collector: only inserts into `tf` when a token is in `query`,
/// avoiding thousands of useless HashMap insertions on non-query identifiers.
pub fn collect_query_ident_tf<'a>(
    text: &'a str,
    query: &HashMap<String, f64>,
    tf: &mut HashMap<&'a str, u32>,
    total: &mut usize,
) {
    let mut start: Option<usize> = None;
    for (idx, ch) in text.char_indices() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            if start.is_none() && (ch.is_ascii_alphabetic() || ch == '_') {
                start = Some(idx);
            }
        } else if let Some(s) = start.take() {
            let tok = &text[s..idx];
            if is_useful_ident(tok) {
                *total += 1;
                if query.contains_key(tok) {
                    *tf.entry(tok).or_insert(0) += 1;
                }
            }
        }
    }
    if let Some(s) = start {
        let tok = &text[s..];
        if is_useful_ident(tok) {
            *total += 1;
            if query.contains_key(tok) {
                *tf.entry(tok).or_insert(0) += 1;
            }
        }
    }
}

/// Captures the ending line index (exclusive) of a definition starting at `start`
/// as a fallback when no Tree-sitter grammar is available for the language.
pub fn capture_definition_end(lines: &[&str], start: usize, max_lines: usize) -> usize {
    let limit = (start + max_lines).min(lines.len());
    let mut brace_depth = 0i32;
    let mut saw_open_brace = false;
    let mut end = start + 1;

    for (offset, &line) in lines[start..limit].iter().enumerate() {
        for ch in line.chars() {
            if ch == '{' {
                brace_depth += 1;
                saw_open_brace = true;
            } else if ch == '}' {
                brace_depth -= 1;
            }
        }
        end = start + offset + 1;
        if saw_open_brace && brace_depth <= 0 {
            break;
        }
        if !saw_open_brace && offset > 0 && line.trim().is_empty() {
            break;
        }
        if !saw_open_brace && line.trim_end().ends_with(';') {
            break;
        }
    }
    end
}

/// Extracts `(symbol_name, is_type_def)` from a declaration line across
/// Rust, TypeScript/JavaScript, Python, Go, and Java/C#.
pub fn extract_defined_symbol(line: &str) -> Option<(&str, bool)> {
    let rest = strip_declaration_modifiers(line.trim());

    const TYPE_KWS: &[&str] = &[
        "struct ",
        "enum ",
        "trait ",
        "type ",
        "interface ",
        "class ",
    ];
    const FN_KWS: &[&str] = &["fn ", "function ", "def ", "func "];

    for kw in TYPE_KWS {
        if let Some(after) = rest.strip_prefix(kw) {
            return parse_leading_ident(after).map(|id| (id, true));
        }
    }
    for kw in FN_KWS {
        if let Some(after) = rest.strip_prefix(kw) {
            // Handle Go receiver methods: `func (r *Recv) Name(...)`
            let target = if *kw == "func " && after.trim_start().starts_with('(') {
                after
                    .split_once(')')
                    .map(|(_, tail)| tail.trim_start())
                    .unwrap_or(after)
            } else {
                after
            };
            return parse_leading_ident(target).map(|id| (id, false));
        }
    }
    if let Some(after) = rest.strip_prefix("const ") {
        // Only treat `pub const` / `export const` / top-level typed constants as defs,
        // avoiding noisy local `const x = ...` unless exported/public.
        let trimmed = line.trim();
        if trimmed.starts_with("pub") || trimmed.starts_with("export ") {
            return parse_leading_ident(after).map(|id| (id, false));
        }
    }
    None
}

/// Strips leading visibility & declaration qualifiers such as `pub`, `pub(crate)`,
/// `pub(in crate::foo::bar)`, `export default`, `async`, `unsafe`, `declare`, `abstract`, etc.
fn strip_declaration_modifiers(mut s: &str) -> &str {
    loop {
        s = s.trim_start();

        // Generic Rust `pub(...)` visibility specifier
        if let Some(after_pub) = s.strip_prefix("pub(") {
            if let Some((_, tail)) = after_pub.split_once(')') {
                s = tail;
                continue;
            }
        }

        let mut stripped = false;
        for kw in [
            "pub ",
            "export ",
            "default ",
            "declare ",
            "abstract ",
            "async ",
            "unsafe ",
            "public ",
            "private ",
            "protected ",
            "internal ",
            "static ",
            "final ",
        ] {
            if let Some(tail) = s.strip_prefix(kw) {
                s = tail;
                stripped = true;
                break;
            }
        }
        if !stripped {
            break;
        }
    }
    s.trim_start()
}

fn parse_leading_ident(rest: &str) -> Option<&str> {
    let rest = rest.trim_start();
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    (end >= 3).then_some(&rest[..end])
}

fn is_useful_ident(tok: &str) -> bool {
    if tok.len() < 3 || tok.len() > 64 {
        return false;
    }
    !matches!(
        tok,
        "let"
            | "mut"
            | "pub"
            | "const"
            | "static"
            | "fn"
            | "return"
            | "if"
            | "else"
            | "for"
            | "while"
            | "loop"
            | "match"
            | "use"
            | "mod"
            | "crate"
            | "super"
            | "self"
            | "Self"
            | "true"
            | "false"
            | "Some"
            | "None"
            | "Ok"
            | "Err"
            | "Result"
            | "Option"
            | "String"
            | "str"
            | "Vec"
            | "usize"
            | "u64"
            | "u32"
            | "i32"
            | "i64"
            | "bool"
            | "async"
            | "await"
            | "impl"
            | "struct"
            | "enum"
            | "trait"
            | "type"
            | "where"
            | "import"
            | "export"
            | "from"
            | "default"
            | "function"
            | "class"
            | "interface"
            | "null"
            | "undefined"
            | "this"
            | "new"
            | "var"
            | "def"
            | "pass"
            | "not"
            | "and"
            | "try"
            | "except"
            | "with"
            | "std"
            | "ref"
            | "move"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_symbols_with_generic_visibility_modifiers() {
        assert_eq!(
            extract_defined_symbol("pub(in crate::deep::nested) struct OrderBook {"),
            Some(("OrderBook", true))
        );
        assert_eq!(
            extract_defined_symbol("pub(crate) async unsafe fn compute_spread() {"),
            Some(("compute_spread", false))
        );
        assert_eq!(
            extract_defined_symbol("export default abstract class BaseController {"),
            Some(("BaseController", true))
        );
        assert_eq!(
            extract_defined_symbol("func (s *Server) HandleRequest(ctx Context) {"),
            Some(("HandleRequest", false))
        );
        assert_eq!(extract_defined_symbol("const localVar = 42;"), None);
        assert_eq!(
            extract_defined_symbol("export const MAX_RETRIES = 3;"),
            Some(("MAX_RETRIES", false))
        );
    }
}
