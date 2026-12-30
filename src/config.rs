use serde_json::Value;

pub const DEEPSEEK_BETA_URL: &str = "https://api.deepseek.com/beta";
pub const CODESTRAL_API_URL: &str = "https://api.mistral.ai/v1";
pub const FRIDAY_API_URL: &str = "https://aigc.sankuai.com/v1/openai/native";
pub const OLLAMA_DEFAULT_URL: &str = "http://localhost:11434";

pub const DEFAULT_DEEPSEEK_MODEL: &str = "deepseek-flash";
pub const DEFAULT_CODESTRAL_MODEL: &str = "codestral-latest";
pub const DEFAULT_FRIDAY_MODEL: &str = "LongCat-Flash-Chat";
pub const DEFAULT_OLLAMA_MODEL: &str = "qwen2.5-coder:7b";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FimProvider {
    DeepSeek,
    Codestral,
    Friday,
    Ollama,
    Custom,
}

impl FimProvider {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "codestral" | "mistral" => Self::Codestral,
            "friday" => Self::Friday,
            "ollama" => Self::Ollama,
            "custom" => Self::Custom,
            _ => Self::DeepSeek,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::DeepSeek => "deepseek",
            Self::Codestral => "codestral",
            Self::Friday => "friday",
            Self::Ollama => "ollama",
            Self::Custom => "custom",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::DeepSeek => "DeepSeek",
            Self::Codestral => "Codestral",
            Self::Friday => "Friday",
            Self::Ollama => "Ollama",
            Self::Custom => "Custom",
        }
    }

    pub fn requires_api_key(self) -> bool {
        matches!(self, Self::DeepSeek | Self::Codestral | Self::Friday)
    }

    /// Returns the isolated Winc keychain secret key for this provider, or `None` for Ollama
    /// (which never reads or transmits an API key).
    pub fn api_key_secret_key(self) -> Option<&'static str> {
        match self {
            Self::DeepSeek => Some("deepseekApiKey"),
            Self::Codestral => Some("codestralApiKey"),
            Self::Friday => Some("fridayApiKey"),
            Self::Custom => Some("customApiKey"),
            Self::Ollama => None,
        }
    }

    pub fn default_model(self) -> Option<&'static str> {
        match self {
            Self::DeepSeek => Some(DEFAULT_DEEPSEEK_MODEL),
            Self::Codestral => Some(DEFAULT_CODESTRAL_MODEL),
            Self::Friday => Some(DEFAULT_FRIDAY_MODEL),
            Self::Ollama => Some(DEFAULT_OLLAMA_MODEL),
            Self::Custom => None,
        }
    }

    pub fn default_base_url(self) -> Option<&'static str> {
        match self {
            Self::DeepSeek => Some(DEEPSEEK_BETA_URL),
            Self::Codestral => Some(CODESTRAL_API_URL),
            Self::Friday => Some(FRIDAY_API_URL),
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
            FimProvider::Friday => {
                if self.base_url.is_empty() {
                    Some(FRIDAY_API_URL)
                } else {
                    Some(&self.base_url)
                }
            }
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

    /// Returns whether the active configuration requires an API key.
    /// Friday accepts unauthenticated requests when pointed at a loopback gateway (e.g. Magpie).
    pub fn requires_api_key(&self) -> bool {
        self.provider.requires_api_key()
            && !(self.provider == FimProvider::Friday && self.is_loopback_base_url())
    }

    /// Returns `true` when `base_url` explicitly targets a local loopback host.
    pub fn is_loopback_base_url(&self) -> bool {
        let Some(rest) = self
            .base_url
            .strip_prefix("http://")
            .or_else(|| self.base_url.strip_prefix("https://"))
        else {
            return false;
        };
        let host_port = rest.split('/').next().unwrap_or("");
        if let Some(after_bracket) = host_port.strip_prefix("[::1]") {
            return after_bracket.is_empty() || after_bracket.starts_with(':');
        }
        let host = host_port.split(':').next().unwrap_or("");
        host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1"
    }

    /// Validates required provider settings before any network request can be issued.
    pub fn config_issue(&self, has_api_key: bool) -> Option<ConfigIssue> {
        if self.effective_base_url().is_none() {
            return Some(ConfigIssue::MissingBaseUrl);
        }
        if self.effective_model().is_none() {
            return Some(ConfigIssue::MissingModel);
        }
        if self.requires_api_key() && !has_api_key {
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
    fn validates_provider_rules_secret_isolation_and_clamping() {
        // Custom must never silently fall back to DeepSeek URL or model.
        let custom_empty = PluginConfig::from_settings(&json!({ "provider": "custom" }));
        assert_eq!(
            custom_empty.config_issue(true),
            Some(ConfigIssue::MissingBaseUrl)
        );
        let custom_no_model = PluginConfig::from_settings(&json!({
            "provider": "custom",
            "baseUrl": "http://localhost:8000/v1/"
        }));
        assert_eq!(
            custom_no_model.effective_base_url(),
            Some("http://localhost:8000/v1")
        );
        assert_eq!(
            custom_no_model.config_issue(false),
            Some(ConfigIssue::MissingModel)
        );

        // Distinct keychain slots per provider; Ollama never uses a secret.
        assert_eq!(
            FimProvider::DeepSeek.api_key_secret_key(),
            Some("deepseekApiKey")
        );
        assert_eq!(
            FimProvider::Codestral.api_key_secret_key(),
            Some("codestralApiKey")
        );
        assert_eq!(
            FimProvider::Friday.api_key_secret_key(),
            Some("fridayApiKey")
        );
        assert_eq!(
            FimProvider::Custom.api_key_secret_key(),
            Some("customApiKey")
        );
        let friday = PluginConfig::from_settings(&json!({ "provider": "friday" }));
        assert_eq!(friday.effective_base_url(), Some(FRIDAY_API_URL));
        assert_eq!(friday.effective_model(), Some(DEFAULT_FRIDAY_MODEL));
        assert_eq!(friday.config_issue(false), Some(ConfigIssue::MissingApiKey));
        assert_eq!(friday.config_issue(true), None);
        let friday_override = PluginConfig::from_settings(&json!({
            "provider": "friday",
            "baseUrl": "http://127.0.0.1:8787/v1/",
            "model": "deepseek-chat"
        }));
        assert_eq!(
            friday_override.effective_base_url(),
            Some("http://127.0.0.1:8787/v1")
        );
        assert_eq!(friday_override.effective_model(), Some("deepseek-chat"));
        assert!(friday_override.is_loopback_base_url());
        assert_eq!(friday_override.config_issue(false), None);
        let friday_evil = PluginConfig::from_settings(&json!({
            "provider": "friday",
            "baseUrl": "http://127.0.0.1.evil.com/v1"
        }));
        assert!(!friday_evil.is_loopback_base_url());
        assert_eq!(
            friday_evil.config_issue(false),
            Some(ConfigIssue::MissingApiKey)
        );
        assert_eq!(FimProvider::Ollama.api_key_secret_key(), None);
        assert_eq!(
            PluginConfig::from_settings(&json!({ "provider": "ollama" })).config_issue(false),
            None
        );

        // Clamping, case-insensitive disabledLanguages, and ignoring legacy/unknown keys.
        let cfg = PluginConfig::from_settings(&json!({
            "provider": "custom",
            "baseUrl": "http://localhost:11434/v1/",
            "model": "qwen2.5-coder:7b",
            "contextSize": "large",
            "debounceMs": 10,
            "disabledLanguages": "Markdown, JSON",
            "enabled": false,
            "maxTokens": 9999
        }));
        assert_eq!(cfg.debounce_ms, 50);
        assert_eq!(cfg.max_tokens(), 512);
        assert!(cfg.is_language_disabled("json"));
        assert_eq!(cfg.config_issue(false), None);
    }
}
