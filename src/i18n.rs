use crate::config::ConfigIssue;
use crate::fim::FimError;

/// Runtime UI locale negotiated from Winc's `winc/initialize` (`params.locale`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UiLocale {
    #[default]
    En,
    Zh,
}

impl UiLocale {
    /// Selects a supported UI locale from a BCP-47 tag (e.g. `"zh-CN"`, `"en-US"`).
    pub fn from_tag(tag: &str) -> Self {
        let lower = tag.trim().to_ascii_lowercase();
        if lower == "zh" || lower.starts_with("zh-") || lower.starts_with("zh_") {
            Self::Zh
        } else {
            Self::En
        }
    }

    fn mod_key() -> &'static str {
        if cfg!(target_os = "macos") {
            "Option"
        } else {
            "Alt"
        }
    }

    pub fn status_upgrade_text(self) -> &'static str {
        match self {
            Self::En => "GhostTab: Upgrade Winc",
            Self::Zh => "GhostTab: 请升级 Winc",
        }
    }

    pub fn status_upgrade_tooltip(self) -> &'static str {
        match self {
            Self::En => "Requires Winc >= 0.4.0\nProtocol revision >= 47 needed for ghost text",
            Self::Zh => "需要 Winc >= 0.4.0\n行内幽灵补全需要协议版本 >= 47",
        }
    }

    pub fn status_paused_text(self) -> &'static str {
        match self {
            Self::En => "GhostTab: Off",
            Self::Zh => "GhostTab: 已暂停",
        }
    }

    pub fn status_paused_tooltip(self) -> String {
        let m = Self::mod_key();
        match self {
            Self::En => format!("Paused\nClick or {m}+Shift+I to resume"),
            Self::Zh => format!("已暂停\n点击或按 {m}+Shift+I 恢复"),
        }
    }

    pub fn status_protected_text(self) -> &'static str {
        match self {
            Self::En => "GhostTab: Protected",
            Self::Zh => "GhostTab: 已保护",
        }
    }

    pub fn status_protected_tooltip(self) -> &'static str {
        match self {
            Self::En => "Sensitive file protected\nCustomize rules via .ghosttabignore",
            Self::Zh => "敏感文件已保护（不发送代码）\n可在 .ghosttabignore 中自定义规则",
        }
    }

    pub fn notice_protected_file(self) -> &'static str {
        match self {
            Self::En => {
                "GhostTab skipped this sensitive file. Add a !pattern rule in .ghosttabignore to allow it."
            }
            Self::Zh => {
                "GhostTab 已跳过此敏感文件。如需放行，可在工作区 .ghosttabignore 中添加 !路径 规则。"
            }
        }
    }

    pub fn status_config_issue_text(self, issue: ConfigIssue) -> &'static str {
        match (self, issue) {
            (Self::En, ConfigIssue::MissingApiKey) => "GhostTab: No Key",
            (Self::Zh, ConfigIssue::MissingApiKey) => "GhostTab: 缺少密钥",
            (Self::En, ConfigIssue::MissingBaseUrl) => "GhostTab: No URL",
            (Self::Zh, ConfigIssue::MissingBaseUrl) => "GhostTab: 缺少地址",
            (Self::En, ConfigIssue::MissingModel) => "GhostTab: No Model",
            (Self::Zh, ConfigIssue::MissingModel) => "GhostTab: 缺少模型",
        }
    }

    pub fn status_config_issue_tooltip(self, issue: ConfigIssue) -> &'static str {
        match (self, issue) {
            (Self::En, ConfigIssue::MissingApiKey) => {
                "API Key not set\nConfigure in GhostTab settings, or switch to Ollama (Local)"
            }
            (Self::Zh, ConfigIssue::MissingApiKey) => {
                "未配置 API Key\n请在插件设置中填写，或切换至 Ollama（本地离线）"
            }
            (Self::En, ConfigIssue::MissingBaseUrl) => {
                "Base URL not set\nOpen GhostTab settings to configure"
            }
            (Self::Zh, ConfigIssue::MissingBaseUrl) => "未配置接口地址\n请在插件设置中填写",
            (Self::En, ConfigIssue::MissingModel) => {
                "Model not set\nOpen GhostTab settings to configure"
            }
            (Self::Zh, ConfigIssue::MissingModel) => "未配置模型名称\n请在插件设置中填写",
        }
    }

    pub fn notice_config_issue(self, issue: ConfigIssue, provider: &str) -> String {
        match (self, issue) {
            (Self::En, ConfigIssue::MissingApiKey) => {
                format!(
                    "{provider} API Key is not set. Configure it in GhostTab settings, or switch Provider to Ollama (Local)."
                )
            }
            (Self::Zh, ConfigIssue::MissingApiKey) => {
                format!(
                    "未配置 {provider} API Key，请在 GhostTab 设置中填写，或将服务商切换为 Ollama（本地离线）。"
                )
            }
            (Self::En, ConfigIssue::MissingBaseUrl) => {
                "Custom endpoint Base URL is not set. Configure it in GhostTab settings.".to_owned()
            }
            (Self::Zh, ConfigIssue::MissingBaseUrl) => {
                "未配置自定义接口地址，请在 GhostTab 设置中填写。".to_owned()
            }
            (Self::En, ConfigIssue::MissingModel) => {
                "Custom endpoint Model is not set. Configure it in GhostTab settings.".to_owned()
            }
            (Self::Zh, ConfigIssue::MissingModel) => {
                "未配置自定义接口模型名称，请在 GhostTab 设置中填写。".to_owned()
            }
        }
    }

    pub fn error_label(self, err: &FimError) -> &'static str {
        match (self, err) {
            (Self::En, _) => err.short_label(),
            (Self::Zh, FimError::Unauthorized(_)) => "认证失败",
            (Self::Zh, FimError::RateLimited(_)) => "请求限流",
            (Self::Zh, FimError::HttpStatus(402, _)) => "余额不足",
            (Self::Zh, FimError::HttpStatus(_, _)) => "接口错误",
            (Self::Zh, FimError::Network(_)) => "网络错误",
        }
    }

    pub fn error_tooltip(self, detail: &str) -> String {
        let short = truncate_chars(detail.trim(), 72);
        match self {
            Self::En => format!("{short}\nClick to view details & retry"),
            Self::Zh => format!("{short}\n点击查看详情并重试"),
        }
    }

    pub fn notice_error_retry(self, label: &str, detail: &str) -> String {
        match self {
            Self::En => format!("GhostTab ({label}): {detail} — retry cooldown cleared."),
            Self::Zh => {
                format!("GhostTab（{label}）：{detail}（已重置冷却，下次输入或手动触发将重试）")
            }
        }
    }
}

/// Summary values rendered inside the hover tooltip for the normal status bar state.
pub struct StatsSummary<'a> {
    pub provider: &'a str,
    pub model: &'a str,
    pub requests: u64,
    pub cache_served_local: u64,
    pub cache_hit_ratio: Option<f64>,
    pub disabled_lang: Option<&'a str>,
}

impl UiLocale {
    /// Formats a compact status bar tooltip. Winc automatically prefixes line 1 with the
    /// localized plugin name (`<plugin.name>: `), so line 1 stays short (`Provider / model`)
    /// and details/controls sit cleanly on muted lines below.
    pub fn stats_tooltip(self, s: &StatsSummary<'_>) -> String {
        let m = Self::mod_key();
        let header = format!("{} / {}", s.provider, s.model);
        let footer = match (self, s.disabled_lang) {
            (Self::En, Some(lang)) => format!("Auto-off in {lang} · {m}+\\ trigger"),
            (Self::Zh, Some(lang)) => format!("{lang} 跳过自动补全 · {m}+\\ 触发"),
            (Self::En, None) => format!("Click to pause · {m}+\\ trigger"),
            (Self::Zh, None) => format!("点击暂停 · {m}+\\ 触发"),
        };

        if s.requests == 0 && s.cache_served_local == 0 {
            return format!("{header}\n{footer}");
        }

        let mut parts: Vec<String> = Vec::new();
        match self {
            Self::En => {
                if s.cache_served_local > 0 {
                    parts.push(format!(
                        "{} reqs ({} local)",
                        s.requests, s.cache_served_local
                    ));
                } else {
                    parts.push(format!("{} reqs", s.requests));
                }
                if let Some(r) = s.cache_hit_ratio {
                    parts.push(format!("{:.0}% KV hit", r * 100.0));
                }
            }
            Self::Zh => {
                if s.cache_served_local > 0 {
                    parts.push(format!("{} 次 (本地 {})", s.requests, s.cache_served_local));
                } else {
                    parts.push(format!("{} 次请求", s.requests));
                }
                if let Some(r) = s.cache_hit_ratio {
                    parts.push(format!("缓存命中 {:.0}%", r * 100.0));
                }
            }
        }

        format!("{header}\n{}\n{footer}", parts.join(" · "))
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let taken: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{taken}…")
    } else {
        taken
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_locale_tags_and_translates_status_strings() {
        assert_eq!(UiLocale::from_tag("zh-CN"), UiLocale::Zh);
        assert_eq!(UiLocale::from_tag("zh-Hans"), UiLocale::Zh);
        assert_eq!(UiLocale::from_tag("en-US"), UiLocale::En);
        assert_eq!(UiLocale::from_tag(""), UiLocale::En);

        assert_eq!(UiLocale::Zh.status_paused_text(), "GhostTab: 已暂停");
        assert_eq!(UiLocale::En.status_paused_text(), "GhostTab: Off");
        assert_eq!(UiLocale::Zh.status_protected_text(), "GhostTab: 已保护");
        assert_eq!(
            UiLocale::En.status_config_issue_text(ConfigIssue::MissingBaseUrl),
            "GhostTab: No URL"
        );
        assert_eq!(
            UiLocale::Zh.error_label(&FimError::Unauthorized("bad".into())),
            "认证失败"
        );
    }

    #[test]
    fn formats_compact_tooltip_without_duplicate_plugin_prefix() {
        let idle = UiLocale::Zh.stats_tooltip(&StatsSummary {
            provider: "DeepSeek",
            model: "deepseek-flash",
            requests: 0,
            cache_served_local: 0,
            cache_hit_ratio: None,
            disabled_lang: None,
        });
        assert!(idle.starts_with("DeepSeek / deepseek-flash\n"));
        assert!(!idle.contains("GhostTab"));

        let active = UiLocale::Zh.stats_tooltip(&StatsSummary {
            provider: "DeepSeek",
            model: "deepseek-flash",
            requests: 12,
            cache_served_local: 3,
            cache_hit_ratio: Some(0.85),
            disabled_lang: None,
        });
        let lines: Vec<&str> = active.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], "DeepSeek / deepseek-flash");
        assert_eq!(lines[1], "12 次 (本地 3) · 缓存命中 85%");
    }
}
