use std::path::PathBuf;

use ropey::Rope;

use ghost_tab::document::DocumentState;

/// Creates an in-memory [`DocumentState`] for offline/live benchmark evaluation.
pub fn make_bench_doc(id: u64, path: impl Into<PathBuf>, lang: &str, text: &str) -> DocumentState {
    let path = path.into();
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned());
    DocumentState {
        id,
        revision: 0,
        path: Some(path),
        name,
        language: lang.to_owned(),
        read_only: false,
        rope: Rope::from_str(text),
        desynced: false,
    }
}

/// Computes normalized Levenshtein edit similarity in `[0.0, 1.0]`.
pub fn normalized_edit_similarity(a: &str, b: &str) -> f64 {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let max_len = a.len().max(b.len());
    if max_len == 0 {
        return 1.0;
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    1.0 - (prev[b.len()] as f64 / max_len as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_similarity_handles_exact_and_partial_matches() {
        assert!((normalized_edit_similarity("abc", "abc") - 1.0).abs() < 1e-9);
        assert!((normalized_edit_similarity("", "") - 1.0).abs() < 1e-9);
        assert!((normalized_edit_similarity("abcd", "abce") - 0.75).abs() < 1e-9);
    }
}
