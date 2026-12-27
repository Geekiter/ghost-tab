use serde_json::Value;

pub const DEEPSEEK_BETA_URL: &str = "https://api.deepseek.com/beta";
pub const CODESTRAL_API_URL: &str = "https://api.mistral.ai/v1";
pub const OLLAMA_DEFAULT_URL: &str = "http://localhost:11434";

pub const DEFAULT_DEEPSEEK_MODEL: &str = "deepseek-flash";
pub const DEFAULT_CODESTRAL_MODEL: &str = "codestral-latest";
pub const DEFAULT_OLLAMA_MODEL: &str = "qwen2.5-coder:7b";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FimProvider {
    DeepSeek,
    Codestral,
    Ollama,
    Custom,
}

impl FimProvider {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "codestral" | "mistral" => Self::Codestral,
            "ollama" => Self::Ollama,
            "custom" => Self::Custom,
            _ => Self::DeepSeek,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::DeepSeek => "deepseek",
            Self::Codestral => "codestral",
            Self::Ollama => "ollama",
            Self::Custom => "custom",
        }
    }

    pub fn requires_api_key(self) -> bool {
        matches!(self, Self::DeepSeek | Self::Codestral)
    }

    pub fn default_model(self) -> &'static str {
        match self {
            Self::DeepSeek => DEFAULT_DEEPSEEK_MODEL,
            Self::Codestral => DEFAULT_CODESTRAL_MODEL,
            Self::Ollama => DEFAULT_OLLAMA_MODEL,
            Self::Custom => DEFAULT_DEEPSEEK_MODEL,
        }
    }

    pub fn default_base_url(self) -> &'static str {
        match self {
            Self::DeepSeek => DEEPSEEK_BETA_URL,
            Self::Codestral => CODESTRAL_API_URL,
            Self::Ollama => OLLAMA_DEFAULT_URL,
            Self::Custom => DEEPSEEK_BETA_URL,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ContextSize {
    Compact,
    #[default]
    Balanced,
    Large,
}

impl ContextSize {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "compact" => Self::Compact,
            "large" => Self::Large,
            _ => Self::Balanced,
        }
    }

    /// Returns `(prefix_chars, suffix_chars, cross_file_chars, max_tokens)` for this preset.
    pub fn budgets(self) -> (usize, usize, usize, u32) {
        match self {
            Self::Compact => (3072, 768, 1536, 96),
            Self::Balanced => (8192, 2048, 4096, 128),
            Self::Large => (16384, 4096, 8192, 256),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginConfig {
    pub enabled: bool,
    pub provider: FimProvider,
    pub base_url: String,
    pub model_override: String,
    pub context_size: ContextSize,
    pub debounce_ms: u64,
    pub max_tokens: u32,
    pub prefix_chars: usize,
    pub suffix_chars: usize,
    pub cross_file_context: bool,
    pub cross_file_chars: usize,
    pub multiline: bool,
    pub disabled_languages: Vec<String>,
}

impl Default for PluginConfig {
    fn default() -> Self {
        let context_size = ContextSize::Balanced;
        let (prefix_chars, suffix_chars, cross_file_chars, max_tokens) = context_size.budgets();
        Self {
            enabled: true,
            provider: FimProvider::DeepSeek,
            base_url: String::new(),
            model_override: String::new(),
            context_size,
            debounce_ms: 250,
            max_tokens,
            prefix_chars,
            suffix_chars,
            cross_file_context: true,
            cross_file_chars,
            multiline: true,
            disabled_languages: vec!["markdown".to_owned(), "plaintext".to_owned()],
        }
    }
}

impl PluginConfig {
    pub fn from_settings(value: &Value) -> Self {
        let mut cfg = Self::default();
        let Some(obj) = value.as_object() else {
            return cfg;
        };

        if let Some(v) = obj.get("enabled").and_then(Value::as_bool) {
            cfg.enabled = v;
        }
        if let Some(v) = obj.get("provider").and_then(Value::as_str) {
            if !v.trim().is_empty() {
                cfg.provider = FimProvider::parse(v);
            }
        }
        if let Some(v) = obj.get("baseUrl").and_then(Value::as_str) {
            cfg.base_url = v.trim().trim_end_matches('/').to_owned();
        }
        if let Some(v) = obj.get("model").and_then(Value::as_str) {
            cfg.model_override = v.trim().to_owned();
        }
        if let Some(v) = obj.get("contextSize").and_then(Value::as_str) {
            cfg.context_size = ContextSize::parse(v);
            let (prefix, suffix, cross_file, max_tokens) = cfg.context_size.budgets();
            cfg.prefix_chars = prefix;
            cfg.suffix_chars = suffix;
            cfg.cross_file_chars = cross_file;
            cfg.max_tokens = max_tokens;
        }
        if let Some(v) = obj.get("debounceMs").and_then(Value::as_u64) {
            cfg.debounce_ms = v.clamp(50, 3000);
        }
        if let Some(v) = obj.get("maxTokens").and_then(Value::as_u64) {
            cfg.max_tokens = (v as u32).clamp(16, 1024);
        }
        if let Some(v) = obj.get("prefixChars").and_then(Value::as_u64) {
            cfg.prefix_chars = (v as usize).clamp(512, 32768);
        }
        if let Some(v) = obj.get("suffixChars").and_then(Value::as_u64) {
            cfg.suffix_chars = (v as usize).clamp(0, 16384);
        }
        if let Some(v) = obj.get("crossFileContext").and_then(Value::as_bool) {
            cfg.cross_file_context = v;
        }
        if let Some(v) = obj.get("crossFileChars").and_then(Value::as_u64) {
            cfg.cross_file_chars = (v as usize).clamp(0, 16384);
        }
        if let Some(v) = obj.get("multiline").and_then(Value::as_bool) {
            cfg.multiline = v;
        }
        if let Some(v) = obj.get("disabledLanguages").and_then(Value::as_str) {
            cfg.disabled_languages = v
                .split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
        }

        cfg
    }

    pub fn effective_base_url(&self) -> &str {
        match self.provider {
            FimProvider::DeepSeek => DEEPSEEK_BETA_URL,
            FimProvider::Codestral => CODESTRAL_API_URL,
            FimProvider::Ollama => {
                if self.base_url.is_empty() || self.base_url == DEEPSEEK_BETA_URL {
                    OLLAMA_DEFAULT_URL
                } else {
                    &self.base_url
                }
            }
            FimProvider::Custom => {
                if self.base_url.is_empty() {
                    DEEPSEEK_BETA_URL
                } else {
                    &self.base_url
                }
            }
        }
    }

    pub fn effective_model(&self) -> &str {
        if self.model_override.is_empty() {
            self.provider.default_model()
        } else {
            &self.model_override
        }
    }

    pub fn is_language_disabled(&self, language: &str) -> bool {
        let lower = language.to_ascii_lowercase();
        self.disabled_languages.iter().any(|l| l == &lower)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_and_clamps_settings() {
        let val = json!({
            "enabled": false,
            "provider": "custom",
            "baseUrl": "http://localhost:11434/v1/",
            "model": "qwen2.5-coder:7b",
            "debounceMs": 10,
            "maxTokens": 9999,
            "prefixChars": 100,
            "suffixChars": 500,
            "crossFileContext": false,
            "crossFileChars": 99999,
            "multiline": false,
            "disabledLanguages": "Markdown, PlainText , json"
        });
        let cfg = PluginConfig::from_settings(&val);
        assert!(!cfg.enabled);
        assert_eq!(cfg.provider, FimProvider::Custom);
        assert_eq!(cfg.effective_base_url(), "http://localhost:11434/v1");
        assert_eq!(cfg.effective_model(), "qwen2.5-coder:7b");
        assert_eq!(cfg.debounce_ms, 50);
        assert_eq!(cfg.max_tokens, 1024);
        assert_eq!(cfg.prefix_chars, 512);
        assert_eq!(cfg.suffix_chars, 500);
        assert!(!cfg.cross_file_context);
        assert_eq!(cfg.cross_file_chars, 16384);
        assert!(!cfg.multiline);
        assert!(cfg.is_language_disabled("markdown"));
        assert!(cfg.is_language_disabled("JSON"));
        assert!(!cfg.is_language_disabled("rust"));
    }

    #[test]
    fn resolves_per_provider_defaults() {
        let ds = PluginConfig::default();
        assert_eq!(ds.effective_model(), "deepseek-flash");
        assert_eq!(ds.effective_base_url(), DEEPSEEK_BETA_URL);

        let codestral = PluginConfig::from_settings(&json!({ "provider": "codestral" }));
        assert_eq!(codestral.effective_model(), "codestral-latest");
        assert_eq!(codestral.effective_base_url(), CODESTRAL_API_URL);

        let ollama = PluginConfig::from_settings(&json!({ "provider": "ollama" }));
        assert_eq!(ollama.effective_model(), "qwen2.5-coder:7b");
        assert_eq!(ollama.effective_base_url(), OLLAMA_DEFAULT_URL);
        assert!(!ollama.provider.requires_api_key());
    }

    #[test]
    fn applies_context_size_presets_and_allows_explicit_overrides() {
        let compact = PluginConfig::from_settings(&json!({ "contextSize": "compact" }));
        assert_eq!(compact.context_size, ContextSize::Compact);
        assert_eq!(compact.prefix_chars, 3072);
        assert_eq!(compact.suffix_chars, 768);
        assert_eq!(compact.cross_file_chars, 1536);
        assert_eq!(compact.max_tokens, 96);

        let large = PluginConfig::from_settings(&json!({
            "contextSize": "large",
            "maxTokens": 192
        }));
        assert_eq!(large.context_size, ContextSize::Large);
        assert_eq!(large.prefix_chars, 16384);
        assert_eq!(large.cross_file_chars, 8192);
        assert_eq!(large.max_tokens, 192);
    }
}
