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

    pub fn display_name(self) -> &'static str {
        match self {
            Self::DeepSeek => "DeepSeek",
            Self::Codestral => "Codestral",
            Self::Ollama => "Ollama",
            Self::Custom => "Custom",
        }
    }

    pub fn requires_api_key(self) -> bool {
        matches!(self, Self::DeepSeek | Self::Codestral)
    }

    pub fn default_model(self) -> Option<&'static str> {
        match self {
            Self::DeepSeek => Some(DEFAULT_DEEPSEEK_MODEL),
            Self::Codestral => Some(DEFAULT_CODESTRAL_MODEL),
            Self::Ollama => Some(DEFAULT_OLLAMA_MODEL),
            Self::Custom => None,
        }
    }

    pub fn default_base_url(self) -> Option<&'static str> {
        match self {
            Self::DeepSeek => Some(DEEPSEEK_BETA_URL),
            Self::Codestral => Some(CODESTRAL_API_URL),
            Self::Ollama => Some(OLLAMA_DEFAULT_URL),
            Self::Custom => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigIssue {
    MissingBaseUrl,
    MissingModel,
    MissingApiKey,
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
            Self::Compact => (3072, 768, 1536, 128),
            Self::Balanced => (8192, 2048, 4096, 256),
            Self::Large => (16384, 4096, 8192, 512),
        }
    }
}

/// Plugin settings mirroring the exact keys declared in `plugin.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginConfig {
    pub provider: FimProvider,
    pub base_url: String,
    pub model_override: String,
    pub context_size: ContextSize,
    pub multiline: bool,
    pub debounce_ms: u64,
    pub disabled_languages: Vec<String>,
}

impl Default for PluginConfig {
    fn default() -> Self {
        Self {
            provider: FimProvider::DeepSeek,
            base_url: String::new(),
            model_override: String::new(),
            context_size: ContextSize::Balanced,
            multiline: true,
            debounce_ms: 250,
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
        }
        if let Some(v) = obj.get("multiline").and_then(Value::as_bool) {
            cfg.multiline = v;
        }
        if let Some(v) = obj.get("debounceMs").and_then(Value::as_u64) {
            cfg.debounce_ms = v.clamp(50, 3000);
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

    pub fn prefix_chars(&self) -> usize {
        self.context_size.budgets().0
    }

    pub fn suffix_chars(&self) -> usize {
        self.context_size.budgets().1
    }

    pub fn cross_file_chars(&self) -> usize {
        self.context_size.budgets().2
    }

    pub fn max_tokens(&self) -> u32 {
        self.context_size.budgets().3
    }

    /// Returns the effective API base URL, or `None` when `custom` has no URL configured.
    pub fn effective_base_url(&self) -> Option<&str> {
        match self.provider {
            FimProvider::DeepSeek => Some(DEEPSEEK_BETA_URL),
            FimProvider::Codestral => Some(CODESTRAL_API_URL),
            FimProvider::Ollama => {
                if self.base_url.is_empty() {
                    Some(OLLAMA_DEFAULT_URL)
                } else {
                    Some(&self.base_url)
                }
            }
            FimProvider::Custom => (!self.base_url.is_empty()).then_some(self.base_url.as_str()),
        }
    }

    /// Returns the effective model identifier, or `None` when `custom` has no model configured.
    pub fn effective_model(&self) -> Option<&str> {
        if !self.model_override.is_empty() {
            Some(&self.model_override)
        } else {
            self.provider.default_model()
        }
    }

    /// Validates required provider settings before any network request can be issued.
    pub fn config_issue(&self, has_api_key: bool) -> Option<ConfigIssue> {
        if self.effective_base_url().is_none() {
            return Some(ConfigIssue::MissingBaseUrl);
        }
        if self.effective_model().is_none() {
            return Some(ConfigIssue::MissingModel);
        }
        if self.provider.requires_api_key() && !has_api_key {
            return Some(ConfigIssue::MissingApiKey);
        }
        None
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
    fn parses_and_clamps_ui_settings_only() {
        let val = json!({
            "provider": "custom",
            "baseUrl": "http://localhost:11434/v1/",
            "model": "qwen2.5-coder:7b",
            "contextSize": "large",
            "debounceMs": 10,
            "multiline": false,
            "disabledLanguages": "Markdown, PlainText , json",
            // Legacy/unknown keys must be ignored cleanly
            "enabled": false,
            "maxTokens": 9999,
            "prefixChars": 100
        });
        let cfg = PluginConfig::from_settings(&val);
        assert_eq!(cfg.provider, FimProvider::Custom);
        assert_eq!(cfg.effective_base_url(), Some("http://localhost:11434/v1"));
        assert_eq!(cfg.effective_model(), Some("qwen2.5-coder:7b"));
        assert_eq!(cfg.context_size, ContextSize::Large);
        assert_eq!(cfg.prefix_chars(), 16384);
        assert_eq!(cfg.suffix_chars(), 4096);
        assert_eq!(cfg.cross_file_chars(), 8192);
        assert_eq!(cfg.max_tokens(), 512);
        assert_eq!(cfg.debounce_ms, 50);
        assert!(!cfg.multiline);
        assert!(cfg.is_language_disabled("markdown"));
        assert!(cfg.is_language_disabled("JSON"));
        assert!(!cfg.is_language_disabled("rust"));
        assert_eq!(cfg.config_issue(false), None);
    }

    #[test]
    fn resolves_per_provider_defaults_and_rejects_incomplete_custom() {
        let ds = PluginConfig::default();
        assert_eq!(ds.effective_model(), Some("deepseek-flash"));
        assert_eq!(ds.effective_base_url(), Some(DEEPSEEK_BETA_URL));
        assert_eq!(ds.config_issue(false), Some(ConfigIssue::MissingApiKey));
        assert_eq!(ds.config_issue(true), None);

        let codestral = PluginConfig::from_settings(&json!({ "provider": "codestral" }));
        assert_eq!(codestral.effective_model(), Some("codestral-latest"));
        assert_eq!(codestral.effective_base_url(), Some(CODESTRAL_API_URL));

        let ollama = PluginConfig::from_settings(&json!({ "provider": "ollama" }));
        assert_eq!(ollama.effective_model(), Some("qwen2.5-coder:7b"));
        assert_eq!(ollama.effective_base_url(), Some(OLLAMA_DEFAULT_URL));
        assert_eq!(ollama.config_issue(false), None);

        // Custom must NEVER silently fall back to DeepSeek URL or model.
        let custom_empty = PluginConfig::from_settings(&json!({ "provider": "custom" }));
        assert_eq!(custom_empty.effective_base_url(), None);
        assert_eq!(custom_empty.effective_model(), None);
        assert_eq!(
            custom_empty.config_issue(true),
            Some(ConfigIssue::MissingBaseUrl)
        );

        let custom_no_model = PluginConfig::from_settings(&json!({
            "provider": "custom",
            "baseUrl": "http://localhost:8000/v1"
        }));
        assert_eq!(
            custom_no_model.effective_base_url(),
            Some("http://localhost:8000/v1")
        );
        assert_eq!(custom_no_model.effective_model(), None);
        assert_eq!(
            custom_no_model.config_issue(false),
            Some(ConfigIssue::MissingModel)
        );
    }

    #[test]
    fn applies_context_size_presets() {
        let compact = PluginConfig::from_settings(&json!({ "contextSize": "compact" }));
        assert_eq!(compact.context_size, ContextSize::Compact);
        assert_eq!(compact.prefix_chars(), 3072);
        assert_eq!(compact.suffix_chars(), 768);
        assert_eq!(compact.cross_file_chars(), 1536);
        assert_eq!(compact.max_tokens(), 128);

        let balanced = PluginConfig::default();
        assert_eq!(balanced.context_size, ContextSize::Balanced);
        assert_eq!(balanced.max_tokens(), 256);

        let large = PluginConfig::from_settings(&json!({ "contextSize": "large" }));
        assert_eq!(large.context_size, ContextSize::Large);
        assert_eq!(large.max_tokens(), 512);
    }
}
