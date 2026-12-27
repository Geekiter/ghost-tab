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
            Self::En => "Ghost text requires Winc protocol revision >= 47.",
            Self::Zh => "行内幽灵补全需要 Winc 协议版本 >= 47。",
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
            Self::En => format!("Paused · Click or press {m}+Shift+I to resume"),
            Self::Zh => format!("已暂停 · 点击或按 {m}+Shift+I 恢复"),
        }
    }

    pub fn status_no_key_text(self) -> &'static str {
        match self {
            Self::En => "GhostTab: No Key",
            Self::Zh => "GhostTab: 缺少密钥",
        }
    }

    pub fn status_no_key_tooltip(self) -> &'static str {
        match self {
            Self::En => "Set API Key in GhostTab settings.",
            Self::Zh => "请在 GhostTab 设置中填写 API Key。",
        }
    }

    pub fn notice_no_key(self, provider: &str) -> String {
        match self {
            Self::En => {
                format!("{provider} API Key is not set. Configure it in GhostTab settings.")
            }
            Self::Zh => format!("未配置 {provider} API Key，请在 GhostTab 设置中填写。"),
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

    pub fn status_fallback_tooltip(self) -> &'static str {
        match self {
            Self::En => "GhostTab (click to pause/resume)",
            Self::Zh => "GhostTab（点击暂停或恢复）",
        }
    }

    pub fn stats_tooltip(
        self,
        provider: &str,
        model: &str,
        requests: u64,
        cache_served_local: u64,
        cache_hit_ratio: Option<f64>,
        estimated_usd: Option<f64>,
    ) -> String {
        let m = Self::mod_key();
        if requests == 0 && cache_served_local == 0 {
            return match self {
                Self::En => format!(
                    "GhostTab ({provider} / {model})\nClick to pause · {m}+\\ trigger · {m}+Right accept word"
                ),
                Self::Zh => format!(
                    "GhostTab（{provider} / {model}）\n点击暂停 · {m}+\\ 手动触发 · {m}+Right 逐词接受"
                ),
            };
        }

        let cost_suffix = match estimated_usd {
            Some(usd) => format!(" · ~${usd:.4}"),
            None => String::new(),
        };
        match self {
            Self::En => {
                let cache_str = match cache_hit_ratio {
                    Some(r) => format!("{:.0}% cache hit", r * 100.0),
                    None => "cache n/a".to_owned(),
                };
                format!(
                    "GhostTab ({provider} / {model}) · {requests} reqs ({cache_served_local} local) · {cache_str}{cost_suffix}\nClick to pause · {m}+\\ trigger · {m}+Right accept word"
                )
            }
            Self::Zh => {
                let cache_str = match cache_hit_ratio {
                    Some(r) => format!("缓存命中 {:.0}%", r * 100.0),
                    None => "缓存统计暂无".to_owned(),
                };
                format!(
                    "GhostTab（{provider} / {model}）· {requests} 次请求（本地缓存 {cache_served_local}）· {cache_str}{cost_suffix}\n点击暂停 · {m}+\\ 手动触发 · {m}+Right 逐词接受"
                )
            }
        }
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
        assert_eq!(
            UiLocale::Zh.error_label(&FimError::Unauthorized("bad".into())),
            "认证失败"
        );
    }
}
