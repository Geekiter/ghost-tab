use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::document::DocumentState;
use crate::rpc::Position;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LspEncoding {
    Utf8,
    Utf16,
    Utf32,
}

impl LspEncoding {
    pub fn from_name(name: &str) -> Self {
        match name.to_ascii_lowercase().as_str() {
            "utf-8" | "utf8" => Self::Utf8,
            "utf-32" | "utf32" => Self::Utf32,
            _ => Self::Utf16,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LspServerInfo {
    pub name: String,
    pub encoding: LspEncoding,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspTargetSymbol {
    pub symbol: String,
    /// 1-based Winc position of the symbol to query in LSP.
    pub position: Position,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspLocation {
    pub path: PathBuf,
    /// 1-based start line.
    pub start_line: usize,
    /// 1-based end line.
    pub end_line: usize,
}

#[derive(Debug, Clone)]
pub struct LspDefinitionEntry {
    pub symbol: String,
    pub display_path: String,
    pub start_line: usize,
    pub content: String,
}

/// Converts a 1-based Winc `(line, char_column)` position into a 0-based LSP `{line, character}`
/// using the server's negotiated position encoding (`utf-16`, `utf-8`, or `utf-32`).
pub fn to_lsp_position(
    doc: &DocumentState,
    pos: Position,
    encoding: LspEncoding,
) -> Option<(u32, u32)> {
    let line_idx = pos.line.checked_sub(1)?;
    if line_idx >= doc.rope.len_lines() {
        return None;
    }
    let line = doc.rope.line(line_idx);
    let target_chars = pos.column.checked_sub(1)?;
    let character = match encoding {
        LspEncoding::Utf32 => target_chars,
        LspEncoding::Utf8 => line.chars().take(target_chars).map(char::len_utf8).sum(),
        LspEncoding::Utf16 => line.chars().take(target_chars).map(char::len_utf16).sum(),
    };
    Some((line_idx as u32, character as u32))
}

/// Finds the most relevant identifier immediately before the cursor to query via
/// `textDocument/typeDefinition` and `textDocument/definition`.
///
/// Examples:
/// - `book.|` -> `book`
/// - `book.spr|` -> `book` (receiver before `.`)
/// - `FimClient::comp|` -> `FimClient`
/// - `compute_score(|` -> `compute_score`
/// - `let x: OrderBook|` -> `OrderBook`
pub fn find_lsp_query_symbol(doc: &DocumentState, pos: Position) -> Option<LspTargetSymbol> {
    let line_idx = pos.line.checked_sub(1)?;
    if line_idx >= doc.rope.len_lines() {
        return None;
    }
    let line_str = doc.rope.line(line_idx).to_string();
    let line_trimmed = line_str.trim_end_matches(['\r', '\n']);
    let col0 = pos.column.checked_sub(1)?;
    let prefix_chars: Vec<char> = line_trimmed.chars().take(col0).collect();
    if prefix_chars.is_empty() {
        return None;
    }

    // Walk backward skipping whitespace and trailing punctuation like `.`, `:`, `(`, `<`, `>`.
    let mut i = prefix_chars.len();

    // First, if currently typing an identifier right after `.` or `::` (e.g., `book.spr|`),
    // prefer querying the receiver (`book`) because its typeDefinition gives us all fields/methods!
    let mut cur_end = i;
    while cur_end > 0 && is_ident_char(prefix_chars[cur_end - 1]) {
        cur_end -= 1;
    }
    if cur_end > 0 && matches!(prefix_chars[cur_end - 1], '.' | ':' | '>') {
        // Check if there is a receiver identifier right before `.` / `::` / `->`
        let mut recv_end = cur_end;
        while recv_end > 0 && matches!(prefix_chars[recv_end - 1], '.' | ':' | '-' | '>') {
            recv_end -= 1;
        }
        if let Some((sym, col1)) = extract_ident_ending_at(&prefix_chars, recv_end) {
            return Some(LspTargetSymbol {
                symbol: sym,
                position: Position {
                    line: pos.line,
                    column: col1,
                },
            });
        }
    }

    // Otherwise skip trailing delimiters (`.`, `:`, `(`, `,`, whitespace) and grab the nearest identifier.
    while i > 0
        && (prefix_chars[i - 1].is_whitespace()
            || matches!(prefix_chars[i - 1], '.' | ':' | '(' | '[' | '<' | '-' | '>'))
    {
        i -= 1;
    }
    let (sym, col1) = extract_ident_ending_at(&prefix_chars, i)?;
    Some(LspTargetSymbol {
        symbol: sym,
        position: Position {
            line: pos.line,
            column: col1,
        },
    })
}

fn extract_ident_ending_at(chars: &[char], end: usize) -> Option<(String, usize)> {
    if end == 0 {
        return None;
    }
    let mut start = end;
    while start > 0 && is_ident_char(chars[start - 1]) {
        start -= 1;
    }
    if start == end || !is_ident_start(chars[start]) {
        return None;
    }
    let sym: String = chars[start..end].iter().collect();
    if sym.len() < 2 || is_skip_keyword(&sym) {
        return None;
    }
    // Place query position at the start of the identifier (1-based column).
    Some((sym, start + 1))
}

fn is_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn is_ident_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

fn is_skip_keyword(s: &str) -> bool {
    matches!(
        s,
        "let"
            | "mut"
            | "pub"
            | "fn"
            | "if"
            | "else"
            | "for"
            | "in"
            | "while"
            | "match"
            | "return"
            | "const"
            | "var"
            | "def"
            | "class"
            | "import"
            | "from"
            | "async"
            | "await"
            | "true"
            | "false"
            | "null"
            | "None"
            | "Some"
            | "Ok"
            | "Err"
    )
}

/// Parses LSP `Location | Location[] | LocationLink[]` from a `winc/lspRequest` reply's `result.result`.
pub fn parse_lsp_locations(lsp_result: &Value) -> Vec<LspLocation> {
    let mut out = Vec::new();
    match lsp_result {
        Value::Object(map) => {
            if let Some(loc) = parse_single_location(map) {
                out.push(loc);
            }
        }
        Value::Array(items) => {
            for item in items {
                if let Some(map) = item.as_object() {
                    if let Some(loc) = parse_single_location(map) {
                        out.push(loc);
                    }
                }
            }
        }
        _ => {}
    }
    out
}

fn parse_single_location(map: &serde_json::Map<String, Value>) -> Option<LspLocation> {
    // LocationLink uses `targetUri` + `targetRange`; Location uses `uri` + `range`.
    let uri = map
        .get("targetUri")
        .or_else(|| map.get("uri"))
        .and_then(Value::as_str)?;
    let range = map
        .get("targetRange")
        .or_else(|| map.get("targetSelectionRange"))
        .or_else(|| map.get("range"))?;
    let start_line = range.get("start")?.get("line")?.as_u64()? as usize + 1;
    let end_line = range
        .get("end")
        .and_then(|e| e.get("line"))
        .and_then(Value::as_u64)
        .map(|l| l as usize + 1)
        .unwrap_or(start_line);
    let path = file_uri_to_path(uri)?;
    Some(LspLocation {
        path,
        start_line,
        end_line,
    })
}

/// Extracts compact hover signature text from LSP `textDocument/hover` response.
pub fn parse_lsp_hover_text(lsp_result: &Value) -> Option<String> {
    let contents = lsp_result.get("contents")?;
    let raw = match contents {
        Value::String(s) => s.clone(),
        Value::Object(map) => map.get("value").and_then(Value::as_str)?.to_owned(),
        Value::Array(arr) => arr
            .iter()
            .filter_map(|v| {
                v.as_str().map(ToOwned::to_owned).or_else(|| {
                    v.get("value")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned)
                })
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };

    // Prefer the first fenced code block in hover markdown (clean type/fn signature without prose).
    if let Some((_, after_fence)) = raw.split_once("```") {
        let after_lang = after_fence
            .split_once('\n')
            .map(|(_, rest)| rest)
            .unwrap_or(after_fence);
        if let Some((code, _)) = after_lang.split_once("```") {
            let trimmed = code.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.lines().take(10).collect::<Vec<_>>().join("\n"));
            }
        }
    }

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.lines().take(6).collect::<Vec<_>>().join("\n"))
    }
}

pub fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let (host, path_part) = if let Some(after_slash) = rest.strip_prefix('/') {
        ("", format!("/{after_slash}"))
    } else if let Some((h, p)) = rest.split_once('/') {
        (h, format!("/{p}"))
    } else {
        return None;
    };

    let decoded = percent_decode(&path_part);
    if decoded.is_empty() {
        return None;
    }

    // Remote UNC host (e.g. `file://server/share/file.rs` -> `//server/share/file.rs`)
    if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
        let decoded_host = percent_decode(host);
        return Some(PathBuf::from(format!("//{decoded_host}{decoded}")));
    }

    // Windows drive-letter URI (`file:///C:/Users/...` or `file:///c%3A/Users/...`):
    // strip the leading `/` before `<drive>:/` so `PathBuf` gets `C:/Users/...`.
    if is_windows_drive_uri_path(&decoded) {
        return Some(PathBuf::from(&decoded[1..]));
    }

    Some(PathBuf::from(decoded))
}

fn is_windows_drive_uri_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
        && (bytes.len() == 3 || bytes[3] == b'/' || bytes[3] == b'\\')
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn format_display_path(path: &Path, workspace_root: Option<&Path>) -> String {
    if let Some(root) = workspace_root {
        if let Ok(rel) = path.strip_prefix(root) {
            return rel.to_string_lossy().replace('\\', "/");
        }
    }
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().replace('\\', "/"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ropey::Rope;
    use serde_json::json;

    fn make_doc(text: &str) -> DocumentState {
        DocumentState {
            id: 1,
            revision: 0,
            path: Some(PathBuf::from("/repo/src/a.rs")),
            name: "a.rs".into(),
            language: "rust".into(),
            read_only: false,
            rope: Rope::from_str(text),
            desynced: false,
        }
    }

    #[test]
    fn finds_receiver_symbol_on_member_access() {
        let doc = make_doc("fn f(book: &OrderBook) {\n    book.spr\n}\n");
        let target = find_lsp_query_symbol(
            &doc,
            Position {
                line: 2,
                column: 13,
            },
        )
        .unwrap();
        assert_eq!(target.symbol, "book");
        assert_eq!(target.position, Position { line: 2, column: 5 });

        let doc2 = make_doc("    FimClient::new(\n");
        let target2 = find_lsp_query_symbol(
            &doc2,
            Position {
                line: 1,
                column: 20,
            },
        )
        .unwrap();
        assert_eq!(target2.symbol, "new");
    }

    #[test]
    fn converts_utf16_positions_accurately_with_emoji() {
        let doc = make_doc("let s = \"🚀\"; book.\n");
        // `let s = "🚀"; ` is 14 chars, `🚀` is 2 UTF-16 units so column 15 (`b`) is UTF-16 offset 15!
        let (line, ch) = to_lsp_position(
            &doc,
            Position {
                line: 1,
                column: 15,
            },
            LspEncoding::Utf16,
        )
        .unwrap();
        assert_eq!((line, ch), (0, 15));
    }

    #[test]
    fn parses_location_and_location_link_and_hover() {
        let loc_json = json!([{
            "targetUri": "file:///repo/src/my%20file.rs",
            "targetRange": { "start": { "line": 9, "character": 0 }, "end": { "line": 14, "character": 1 } }
        }]);
        let locs = parse_lsp_locations(&loc_json);
        assert_eq!(locs.len(), 1);
        assert_eq!(locs[0].path, PathBuf::from("/repo/src/my file.rs"));
        assert_eq!(locs[0].start_line, 10);

        let hover_json = json!({
            "contents": {
                "kind": "markdown",
                "value": "```rust\npub struct OrderBook {\n    pub spread_bps: u32,\n}\n```\n---\nDoc text"
            }
        });
        assert_eq!(
            parse_lsp_hover_text(&hover_json).as_deref(),
            Some("pub struct OrderBook {\n    pub spread_bps: u32,\n}")
        );
    }

    #[test]
    fn converts_posix_windows_and_unc_file_uris() {
        assert_eq!(
            file_uri_to_path("file:///repo/src/my%20file.rs"),
            Some(PathBuf::from("/repo/src/my file.rs"))
        );
        assert_eq!(
            file_uri_to_path("file://localhost/repo/src/lib.rs"),
            Some(PathBuf::from("/repo/src/lib.rs"))
        );
        assert_eq!(
            file_uri_to_path("file:///C:/Users/dev/project/main.rs"),
            Some(PathBuf::from("C:/Users/dev/project/main.rs"))
        );
        assert_eq!(
            file_uri_to_path("file:///c%3A/Users/dev/my%20app/lib.ts"),
            Some(PathBuf::from("c:/Users/dev/my app/lib.ts"))
        );
        assert_eq!(
            file_uri_to_path("file://fileserver/share/repo/app.py"),
            Some(PathBuf::from("//fileserver/share/repo/app.py"))
        );
        assert_eq!(file_uri_to_path("https://example.com/a.rs"), None);
    }
}
