use std::path::Path;

/// Returns the single-line comment prefix for a given Winc language ID.
pub fn comment_prefix(language: &str) -> &'static str {
    match language.to_ascii_lowercase().as_str() {
        "python" | "py" | "ruby" | "rb" | "shell" | "bash" | "sh" | "zsh" | "yaml" | "yml"
        | "toml" | "perl" | "r" | "nim" | "elixir" | "cmake" | "make" | "dockerfile" => "#",
        "lua" | "sql" | "haskell" | "hs" => "--",
        _ => "//",
    }
}

/// Returns true when two language IDs belong to the same compatible language family
/// for cross-file retrieval (e.g. TypeScript <-> TSX <-> JavaScript, C <-> C++).
pub fn languages_compatible(a: &str, b: &str) -> bool {
    let a = a.to_ascii_lowercase();
    let b = b.to_ascii_lowercase();
    if a == b {
        return true;
    }
    let group = |lang: &str| match lang {
        "typescript" | "typescriptreact" | "javascript" | "javascriptreact" | "ts" | "tsx"
        | "js" | "jsx" => Some("js"),
        "c" | "cpp" | "c++" | "objc" | "objcpp" => Some("c"),
        "python" | "py" => Some("py"),
        "rust" | "rs" => Some("rs"),
        _ => None,
    };
    group(&a).is_some() && group(&a) == group(&b)
}

/// Infers a canonical Winc language ID from a file extension so disk-loaded files
/// are parsed with their own grammar (e.g. `.tsx` vs `.ts`) rather than the caller's language.
pub fn infer_language_from_path(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "rs" => Some("rust"),
        "py" | "pyi" => Some("python"),
        "ts" | "mts" | "cts" => Some("typescript"),
        "tsx" => Some("typescriptreact"),
        "js" | "mjs" | "cjs" => Some("javascript"),
        "jsx" => Some("javascriptreact"),
        "go" => Some("go"),
        "c" | "h" => Some("c"),
        "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => Some("cpp"),
        "java" => Some("java"),
        "cs" => Some("csharp"),
        "rb" => Some("ruby"),
        "lua" => Some("lua"),
        "sh" | "bash" | "zsh" => Some("shell"),
        _ => None,
    }
}

/// Returns true if a file path looks like a secret, credential, key material, or VCS/build
/// internal directory that must never be read from disk and sent to a remote FIM provider.
pub fn is_sensitive_path(path: &Path) -> bool {
    for comp in path.components() {
        if let Some(name) = comp.as_os_str().to_str() {
            let lower = name.to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                ".git" | ".ssh" | ".aws" | ".gnupg" | "node_modules" | "target" | ".venv" | "venv"
            ) {
                return true;
            }
        }
    }

    let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
        return true;
    };
    let lower = file_name.to_ascii_lowercase();

    if lower == ".env"
        || lower.starts_with(".env.")
        || lower.ends_with(".env")
        || matches!(
            lower.as_str(),
            ".npmrc"
                | ".netrc"
                | ".pypirc"
                | "id_rsa"
                | "id_ed25519"
                | "id_ecdsa"
                | "id_dsa"
                | "credentials.json"
                | "service-account.json"
        )
    {
        return true;
    }

    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        if matches!(
            ext.to_ascii_lowercase().as_str(),
            "pem" | "key" | "p12" | "pfx" | "jks" | "keystore" | "kdbx" | "crt" | "der"
        ) {
            return true;
        }
    }

    // Block filenames explicitly indicating secrets/credentials/private keys.
    let sensitive_tokens = [
        "secret",
        "credential",
        "private_key",
        "privatekey",
        "passwd",
    ];
    sensitive_tokens.iter().any(|tok| lower.contains(tok))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infers_language_from_extensions() {
        assert_eq!(
            infer_language_from_path(Path::new("src/App.tsx")),
            Some("typescriptreact")
        );
        assert_eq!(
            infer_language_from_path(Path::new("src/util.ts")),
            Some("typescript")
        );
        assert_eq!(infer_language_from_path(Path::new("main.rs")), Some("rust"));
        assert_eq!(
            infer_language_from_path(Path::new("mod.py")),
            Some("python")
        );
    }

    #[test]
    fn blocks_sensitive_files_and_allows_normal_source_files() {
        assert!(is_sensitive_path(Path::new("/repo/.env")));
        assert!(is_sensitive_path(Path::new("/repo/.env.local")));
        assert!(is_sensitive_path(Path::new("/repo/config/secrets.ts")));
        assert!(is_sensitive_path(Path::new("/repo/certs/server.pem")));
        assert!(is_sensitive_path(Path::new("/repo/id_rsa")));
        assert!(is_sensitive_path(Path::new("/repo/.git/config")));
        assert!(is_sensitive_path(Path::new(
            "/repo/node_modules/pkg/index.js"
        )));

        assert!(!is_sensitive_path(Path::new("/repo/src/context.rs")));
        assert!(!is_sensitive_path(Path::new(
            "/repo/src/auth_middleware.ts"
        )));
        assert!(!is_sensitive_path(Path::new("/repo/src/tokenizer.py")));
    }
}
