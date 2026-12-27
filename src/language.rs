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
/// are processed with their own language metadata (e.g. `.tsx` vs `.ts`).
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
/// internal directory that must never be sent to a remote FIM provider.
///
/// Substring keyword rules (`secret`, `credential`, `private_key`, `passwd`) apply only to
/// config/data/script/extensionless files so normal source files such as `src/secret_manager.rs`
/// or `src/credential_store.ts` are not falsely locked out.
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
        || lower == ".envrc"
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

    let ext_lower = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);

    if let Some(ref ext) = ext_lower {
        if matches!(
            ext.as_str(),
            "pem" | "key" | "p8" | "p12" | "pfx" | "jks" | "keystore" | "kdbx" | "crt" | "der"
        ) {
            return true;
        }
    }

    // Apply filename keyword matching only to config/data/script/extensionless files.
    let is_config_or_data = match ext_lower.as_deref() {
        None => true,
        Some(ext) => matches!(
            ext,
            "json"
                | "jsonc"
                | "yaml"
                | "yml"
                | "toml"
                | "ini"
                | "cfg"
                | "conf"
                | "env"
                | "txt"
                | "xml"
                | "properties"
                | "plist"
                | "csv"
                | "sql"
                | "bak"
                | "log"
                | "sh"
                | "bash"
                | "zsh"
                | "ps1"
                | "bat"
                | "cmd"
                | "tf"
                | "tfvars"
        ),
    };
    if is_config_or_data {
        let sensitive_tokens = [
            "secret",
            "credential",
            "private_key",
            "privatekey",
            "passwd",
        ];
        return sensitive_tokens.iter().any(|tok| lower.contains(tok));
    }
    false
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
    fn blocks_sensitive_files_without_false_positives_on_source_code() {
        assert!(is_sensitive_path(Path::new("/repo/.env")));
        assert!(is_sensitive_path(Path::new("/repo/.env.local")));
        assert!(is_sensitive_path(Path::new("/repo/config/secrets.yaml")));
        assert!(is_sensitive_path(Path::new("/repo/config/secrets.json")));
        assert!(is_sensitive_path(Path::new("/repo/db_credentials.toml")));
        assert!(is_sensitive_path(Path::new("/repo/export_secrets.sh")));
        assert!(is_sensitive_path(Path::new("/repo/passwd")));
        assert!(is_sensitive_path(Path::new("/repo/certs/server.pem")));
        assert!(is_sensitive_path(Path::new("/repo/id_rsa")));
        assert!(is_sensitive_path(Path::new("/repo/.git/config")));
        assert!(is_sensitive_path(Path::new(
            "/repo/node_modules/pkg/index.js"
        )));

        // Normal source files whose names mention secret/credential must remain editable.
        assert!(!is_sensitive_path(Path::new("/repo/src/secret_manager.rs")));
        assert!(!is_sensitive_path(Path::new(
            "/repo/src/credential_store.ts"
        )));
        assert!(!is_sensitive_path(Path::new("/repo/src/context.rs")));
        assert!(!is_sensitive_path(Path::new(
            "/repo/src/auth_middleware.ts"
        )));
    }
}
